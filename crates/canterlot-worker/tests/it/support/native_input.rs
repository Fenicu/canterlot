//! Внешний стенд ввода. Протокольный двойник нужен только до первого простоя:
//! настоящий хаб пока закрывает Control при NativeGoCommandOutcome запуска.

use std::{
    collections::BTreeSet, fs, os::unix::fs::PermissionsExt, path::Path, sync::Arc, time::Duration,
};

use canterlot_hub::{
    fault_injection::{Point, SjFact},
    machines,
    session::{
        NativeCommandEnqueueError::StaleScope, NativeCommandScope, ProbeEnded, ReadinessTarget,
        ReadyReadinessTicket,
    },
    testkit::{self, TestHub, TestHubOptions},
};
use canterlot_proto::{
    go_native_execution::{
        CAPABILITY_DATA_INCARNATION_V1, CAPABILITY_GO_NATIVE_EXECUTION_V1, valid_command,
    },
    go_native_input_readiness::CAPABILITY_GO_NATIVE_INPUT_READY_V1,
    release::ReleaseGates,
    worker::{
        ipc::OwnershipPhase,
        v1::{
            Command, ContentBlock, ControlDown, DeliverInput, GoNativeExecutionBinding,
            GoNativeInput, GoNativeStart, Instructions, StartExecution, StopExecution, TextBlock,
            command::Kind, content_block, control_down, data_up, record_body::Body,
        },
    },
};
use canterlot_worker::{
    adapter::StartSpec,
    config::WorkerConfig,
    fault_injection::{SessionProbe, StoreProbe},
    machine::{go_discovery::UnsupportedCatalogDiscovery, go_native::acquire_profile_lease},
    session::{SessionState, Worker},
    store::{ReceiptClass, WorkerStore},
};
use sha2::{Digest, Sha256};
use sqlx::PgPool;
use tokio::{sync::watch, time::timeout};
use uuid::Uuid;

use crate::process_guard::{self, ProcessGuard};
use crate::support::{Behavior, Observed, ProtocolHub, TempSecrets, seed_npm_cache};
#[path = "pilot.rs"]
mod pilot;
use pilot::{WAIT, ms, until};

fn frame(command: Command) -> ControlDown {
    ControlDown {
        msg: Some(control_down::Msg::Command(command)),
    }
}

// Никаких подтверждений журналов от двойника. С первой записи оба журнала
// примет настоящий хаб после повторного открытия хранилища и Attach.
async fn bootstrap(config: &WorkerConfig, root: &Path, start: Command) {
    let (mut peer, unused) = ProtocolHub::start(Behavior {
        generation: config.restore_generation,
        capabilities: vec![
            CAPABILITY_DATA_INCARNATION_V1.into(),
            CAPABILITY_GO_NATIVE_EXECUTION_V1.into(),
            "exec_v1".into(),
            "pilot_v1".into(),
        ],
        range_ack: false,
        sj_ack: false,
        ..Default::default()
    })
    .await;
    drop(unused);
    let mut temporary = config.clone();
    temporary.hub_url = peer.config.hub_url.clone();
    temporary.token_file = peer.config.token_file.clone();
    temporary.ca_cert = peer.config.ca_cert.clone();
    temporary.timers.range_ack = WAIT;
    let store = WorkerStore::open(&config.data_dir).unwrap();
    let worker = Worker::new(temporary, store)
        .with_runtime_dir(root.join("rt"))
        .with_release_gates(ReleaseGates::tests_with_go_native_execution());
    let mut state = worker.state();
    let (stop, shutdown) = watch::channel(false);
    let task = tokio::spawn(worker.run(shutdown));
    timeout(WAIT, state.wait_for(|s| *s == SessionState::Live))
        .await
        .unwrap()
        .unwrap();
    peer.send(frame(start)).await;
    timeout(WAIT, async {
        while let Some(event) = peer.events.recv().await {
            if let Observed::Data(message) = event
                && let Some(data_up::Msg::SjRecords(batch)) = message.msg
            {
                for record in batch.records {
                    match record.body.and_then(|r| r.body) {
                        Some(Body::PhaseChanged(f)) if f.phase == "awaiting_input" => return,
                        Some(Body::ExecutionState(f)) => assert_ne!(f.state, "failed", "{f:?}"),
                        _ => {}
                    }
                }
            }
        }
        panic!("bootstrap stream closed");
    })
    .await
    .expect("bootstrap did not reach idle");
    stop.send(true).unwrap();
    timeout(WAIT, task).await.unwrap().unwrap().unwrap();
}

struct Link<'a> {
    hub: &'a TestHub,
    data: &'a Path,
    machine: Uuid,
    credential: Vec<u8>,
    pin: GoNativeExecutionBinding,
    session: SessionProbe,
}

impl Link<'_> {
    async fn scope(&self, previous: Option<Uuid>) -> NativeCommandScope {
        let registry = &self.hub.registry;
        let current = || {
            let info = registry.session_info(self.machine)?;
            if Some(info.connection_id) == previous
                || !info.data_attached
                || !registry.is_reconciled(self.machine)
            {
                return None;
            }
            let (scope, catalog) = registry.test_readiness_scope(
                self.hub.installation.owner_id,
                self.machine,
                info.connection_id,
                self.hub.installation.restore_generation,
            )?;
            (catalog.pending_profiles.is_empty()
                && catalog.entries.iter().any(|entry| {
                    entry.native_profile_id == self.pin.native_profile_id
                        && entry.native_revision == self.pin.native_revision
                        && entry.profile_name == self.pin.profile_name
                        && entry.harness == self.pin.harness
                        && entry.usage_source == self.pin.usage_source
                }))
            .then_some(scope)
        };
        let mut observed = None;
        until("reconciled Control, Data and native report", async || {
            observed = current();
            observed.is_some()
        })
        .await;
        observed.unwrap()
    }

    async fn reconnect(&self, previous: NativeCommandScope) -> NativeCommandScope {
        // Проба каталога на новом соединении не должна запускать второй CLI
        // и менять поколение отчёта посреди проверки билета. До следующей
        // пробы ввода профиль снова свободен для исполнения.
        let mut catalog = None;
        until("idle native profile", async || {
            catalog = acquire_profile_lease(self.data, &self.pin.native_profile_id);
            catalog.is_some()
        })
        .await;
        self.hub.faults.fail_control(tonic::Code::Unavailable);
        let scope = self.scope(Some(previous.connection)).await;
        assert_ne!(previous.incarnation, scope.incarnation);
        self.heartbeat(scope.connection).await;
        drop(catalog);
        scope
    }

    async fn heartbeat(&self, connection: Uuid) {
        let count = self.session.heartbeat_acks().len();
        until("next heartbeat acknowledgement", async || {
            self.session.heartbeat_acks().len() > count
        })
        .await;
        assert_eq!(
            self.hub.registry.connection_id(self.machine),
            Some(connection)
        );
    }

    async fn probe(
        &self,
        target: ReadinessTarget,
        command: &Command,
    ) -> Result<ReadyReadinessTicket, ProbeEnded> {
        self.hub
            .registry
            .start_test_input_probe(
                ReleaseGates::tests_with_native_input_and_catalog(),
                target,
                &self.credential,
                command,
            )
            .unwrap()
            .wait()
            .await
    }

    fn transmissions(&self, command: &Command) -> BTreeSet<(String, u64)> {
        let mut records = BTreeSet::new();
        for batch in self.hub.faults.batches() {
            for record in batch.records {
                if let Some(SjFact::TransmissionStarted(id, attempt)) = record.sj_fact {
                    assert_eq!(
                        (id.as_str(), attempt),
                        (command.command_id.as_str(), command.dispatch_attempt)
                    );
                    records.insert((batch.journal_id.clone(), record.seq));
                }
            }
        }
        records
    }
}

pub async fn exercise(
    pool: PgPool,
    mut config: WorkerConfig,
    mut pin: GoNativeExecutionBinding,
    spec: &StartSpec,
    negotiated: bool,
    prompts: impl Fn() -> Vec<String>,
) {
    let hub = testkit::spawn_test_hub_with(
        pool.clone(),
        TestHubOptions {
            test_go_native_execution: negotiated,
            ..Default::default()
        },
    )
    .await;
    let root = config.data_dir.parent().unwrap().to_path_buf();
    let guard = ProcessGuard::new(&root);
    let secrets = TempSecrets::new();
    let owner = hub.installation.owner_id;
    let machine = machines::add(&pool, owner, "fixture").await.unwrap();
    let credential = Sha256::digest(machine.token.as_bytes()).to_vec();
    let machine_id = machine.machine_id;
    config.machine_id = machine_id;
    config.installation_id = hub.installation.installation_id;
    config.restore_generation = hub.installation.restore_generation;
    config.hub_url = format!("https://localhost:{}", hub.addr.port());
    config.ca_cert = root.join("ca.pem");
    config.token_file = root.join("token");
    fs::write(&config.ca_cert, &hub.pki.ca_pem).unwrap();
    fs::write(&config.token_file, machine.token).unwrap();
    fs::set_permissions(&config.token_file, fs::Permissions::from_mode(0o600)).unwrap();
    config.secrets = secrets.config();
    config.execution.supervisor_exe = Some(env!("CARGO_BIN_EXE_canterlot-worker").into());
    config.execution.allowed_workdir_roots = vec![spec.workdir.clone()];
    config.timers.heartbeat = ms(100);
    config.timers.heartbeat_ack = Duration::from_secs(5);
    config.timers.backoff_min = ms(100);
    config.timers.backoff_max = ms(500);
    seed_npm_cache(&config.data_dir, "");
    pin.target_machine_id = machine_id.to_string();
    pin.restore_generation = config.restore_generation.to_string();

    // Только адресация SJ. Нет исходящей команды, разрешения, расхода или
    // расчёта по квитанциям обычного ввода от имени нативного.
    let conversation = testkit::seed_conversation(&pool, owner, machine_id).await;
    let execution = spec.execution_id;
    sqlx::query("update conversations set harness=$2, workdir=$3 where id=$1")
        .bind(conversation)
        .bind(&pin.harness)
        .bind(spec.workdir.to_str().unwrap())
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query(
        "insert into executions(id,conversation_id,generation,state) values($1,$2,1,'created')",
    )
    .bind(execution)
    .bind(conversation)
    .execute(&pool)
    .await
    .unwrap();
    let command = |kind| Command {
        command_id: Uuid::now_v7().to_string(),
        dispatch_attempt: 1,
        execution_id: execution.to_string(),
        execution_generation: 1,
        kind: Some(kind),
    };
    let start = command(Kind::GoNativeStart(GoNativeStart {
        binding: Some(pin.clone()),
        start: Some(StartExecution {
            conversation_id: conversation.to_string(),
            harness: pin.harness.clone(),
            model: pin.model.clone(),
            permission_mode: spec.permission_mode.clone(),
            effort: if pin.harness == "pi" {
                spec.effort.clone()
            } else {
                String::new()
            },
            workdir: spec.workdir.to_str().unwrap().into(),
            instructions: Some(Instructions {
                mode: "clean".into(),
                ..Default::default()
            }),
            ..Default::default()
        }),
    }));
    let input = command(Kind::GoNativeInput(GoNativeInput {
        binding: Some(pin.clone()),
        input: Some(DeliverInput {
            input_id: Uuid::now_v7().to_string(),
            conversation_id: conversation.to_string(),
            content: vec![ContentBlock {
                block: Some(content_block::Block::Text(TextBlock {
                    text: "Say hi".into(),
                })),
            }],
            ..Default::default()
        }),
    }));
    assert!(valid_command(&start) && valid_command(&input));
    bootstrap(&config, &root, start).await;
    let supervisors = guard.members();
    assert_eq!(supervisors.len(), 1);
    assert!(prompts().is_empty());

    let session = SessionProbe::default();
    let trace = StoreProbe::default();
    let data = &config.data_dir;
    let store = WorkerStore::open(data).unwrap().with_probe(trace.clone());
    let journal = store
        .ownership()
        .get(execution)
        .unwrap()
        .sj_journal_id
        .clone();
    assert!(store.command_state(&input.command_id).unwrap().is_none());
    // На холодном соединении не даём параллельной пробе каталога
    // захватить профиль в момент подачи ввода. Отчёт остаётся настоящим,
    // но доступность модели и право расхода этот стенд не доказывает.
    let catalog = acquire_profile_lease(data, &pin.native_profile_id).unwrap();
    let worker = Worker::new(config.clone(), store)
        .with_runtime_dir(root.join("rt"))
        .with_session_probe(session.clone())
        .with_go_catalog_source(Arc::new(UnsupportedCatalogDiscovery))
        .with_release_gates(ReleaseGates::tests_with_native_input_and_catalog());
    let (shutdown, rx) = watch::channel(false);
    let task = tokio::spawn(worker.run(rx));
    let link = Link {
        hub: &hub,
        data,
        machine: machine_id,
        credential,
        pin,
        session,
    };
    until("original SJ running and idle", async || {
        sqlx::query_scalar::<_, bool>("select exists(select 1 from executions where id=$1 and state='running' and phase='awaiting_input')")
            .bind(execution).fetch_one(&pool).await.unwrap()
    }).await;
    let scope = link.scope(None).await;
    for cap in [
        CAPABILITY_GO_NATIVE_EXECUTION_V1,
        CAPABILITY_GO_NATIVE_INPUT_READY_V1,
    ] {
        assert_eq!(hub.registry.has_capability(machine_id, cap), negotiated);
    }
    link.heartbeat(scope.connection).await;
    drop(catalog);
    let mut target = ReadinessTarget {
        scope,
        conversation,
        operation: Uuid::now_v7(),
        execution,
        generation: 1,
        command: input.command_id.parse().unwrap(),
        attempt: 1,
    };
    let count = if negotiated {
        exercise_offers(&link, &mut target, &input, &prompts, &trace).await;
        1
    } else {
        assert!(matches!(
            hub.registry.start_test_input_probe(
                ReleaseGates::tests_with_native_input_and_catalog(),
                target,
                &link.credential,
                &input
            ),
            Err(StaleScope)
        ));
        0
    };
    link.heartbeat(target.scope.connection).await;
    assert_eq!(guard.members(), supervisors);
    assert_eq!(prompts(), vec!["Say hi"; count]);

    let stop = command(Kind::StopExecution(StopExecution { force: true }));
    hub.registry
        .command_sender(machine_id)
        .unwrap()
        .try_send(frame(stop))
        .unwrap();
    until("Stop committed and supervisor exited", async || {
        guard.members().is_empty() && sqlx::query_scalar::<_,bool>(
            "select exists(select 1 from journal_cursors j join executions e on e.id=j.execution_id
             where e.id=$1 and j.journal_id=$2 and j.closed and e.state='stopped')"
        ).bind(execution).bind(journal.parse::<Uuid>().unwrap()).fetch_one(&pool).await.unwrap()
    })
    .await;
    link.heartbeat(target.scope.connection).await;
    shutdown.send(true).unwrap();
    timeout(WAIT, task).await.unwrap().unwrap().unwrap();
    assert!(guard.members().is_empty());
    assert_eq!(prompts(), vec!["Say hi"; count]);
    let store = WorkerStore::open(data).unwrap();
    assert_eq!(
        store.ownership().get(execution).unwrap().phase,
        OwnershipPhase::Released as i32
    );
    let mut stored = BTreeSet::new();
    let mut accepted = BTreeSet::new();
    let mut finished = BTreeSet::new();
    for batch in hub.faults.batches() {
        for record in batch.records {
            if let Some((id, attempt)) = record.stored_command
                && id == input.command_id
            {
                assert_eq!(attempt, input.dispatch_attempt);
                assert_eq!(batch.journal_id, store.cj_journal_id().unwrap().to_string());
                stored.insert(record.seq);
            }
            if batch.journal_id == journal {
                if record.kind
                    == Some(std::mem::discriminant(&Body::InputAccepted(
                        Default::default(),
                    )))
                {
                    accepted.insert(record.seq);
                }
                if record.kind
                    == Some(std::mem::discriminant(&Body::RunFinished(
                        Default::default(),
                    )))
                {
                    finished.insert(record.seq);
                }
            }
        }
    }
    assert_eq!(
        (stored.len(), accepted.len(), finished.len()),
        (count, count, count)
    );
    let receipt = store.command_state(&input.command_id).unwrap();
    if negotiated {
        let receipt = receipt.unwrap();
        assert_eq!(receipt.attempt, input.dispatch_attempt);
        assert_eq!(receipt.class, ReceiptClass::Stored);
        assert!(receipt.transmitted);
    } else {
        assert!(receipt.is_none());
    }
    let transmissions = link.transmissions(&input);
    assert_eq!(transmissions.len(), count);
    assert!(transmissions.iter().all(|(id, _)| id == &journal));
    if negotiated {
        assert!(transmissions.first().unwrap().1 < *accepted.first().unwrap());
        assert!(accepted.first() < finished.first());
    }
    hub.shutdown.send(()).unwrap();
    timeout(WAIT, hub.join).await.unwrap().unwrap().unwrap();
}

async fn exercise_offers(
    link: &Link<'_>,
    target: &mut ReadinessTarget,
    input: &Command,
    prompts: &impl Fn() -> Vec<String>,
    trace: &StoreProbe,
) {
    let operation = target.operation;
    let enqueue = |ticket: &ReadyReadinessTicket| {
        ticket.enqueue_test_input(operation, &link.credential, input.clone())
    };
    let obsolete = link.probe(*target, input).await.unwrap();
    let cancelled = link.probe(*target, input).await.unwrap();
    assert_eq!(enqueue(&obsolete), Err(StaleScope));
    let blocked = link.hub.faults.pause_next(Point::BeforeCommandSend);
    enqueue(&cancelled).unwrap();
    let resume = timeout(WAIT, blocked).await.unwrap().unwrap();
    cancelled.cancel();
    resume.send(()).unwrap();
    link.heartbeat(target.scope.connection).await;
    assert!(prompts().is_empty());

    // Следующая проба проходит ту же очередь и оба канала до сопровождения.
    let disconnected = link.probe(*target, input).await.unwrap();
    assert!(disconnected.is_current());
    let restored = link.reconnect(target.scope).await;
    assert_eq!(enqueue(&disconnected), Err(StaleScope));
    assert!(matches!(
        link.hub.registry.start_test_input_probe(
            ReleaseGates::tests_with_native_input_and_catalog(),
            *target,
            &link.credential,
            input
        ),
        Err(StaleScope)
    ));
    target.scope = restored;
    let fresh = link.probe(*target, input).await.unwrap();
    link.heartbeat(restored.connection).await;
    assert!(prompts().is_empty());
    assert!(link.transmissions(input).is_empty());
    assert!(
        trace
            .snapshots()
            .iter()
            .all(|s| s.inbox.iter().all(|c| c.command_id != input.command_id))
    );
    assert!(fresh.is_current());
    enqueue(&fresh).unwrap();
    assert_eq!(enqueue(&fresh), Err(StaleScope));

    let finished = std::mem::discriminant(&Body::RunFinished(Default::default()));
    until("committed CommandStored and RunFinished", async || {
        let grants = link.hub.faults.grants();
        let mut stored = false;
        let mut completed = false;
        for batch in link.hub.faults.batches() {
            for record in batch.records {
                if grants.iter().any(|grant| {
                    grant.journal_id == batch.journal_id
                        && grant.committed_seq >= record.seq
                        && grant.up_to_seq >= record.seq
                }) {
                    stored |= record.stored_command.as_ref().is_some_and(|(id, attempt)| {
                        id == &input.command_id && *attempt == input.dispatch_attempt
                    });
                    completed |= record.kind == Some(finished);
                }
            }
        }
        stored && completed
    })
    .await;
    assert_eq!(prompts(), ["Say hi"]);
    assert_eq!(link.transmissions(input).len(), 1);
    target.scope = link.reconnect(restored).await;
    assert!(matches!(
        link.probe(*target, input).await,
        Err(ProbeEnded::Stale)
    ));
    assert_eq!(enqueue(&fresh), Err(StaleScope));
    assert_eq!(prompts(), ["Say hi"]);
}
