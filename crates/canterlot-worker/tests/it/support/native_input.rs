//! Внешний стенд ввода. Протокольный двойник нужен только до первого простоя:
//! настоящий хаб пока закрывает Control при NativeGoCommandOutcome запуска.

use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    os::unix::fs::PermissionsExt,
    path::Path,
    sync::Arc,
    time::Duration,
};

use base64::{Engine as _, engine::general_purpose::STANDARD};
use canterlot_hub::{
    config::LimitsConfig,
    delivery::submit::ContentBlock as InputContentBlock,
    fault_injection::{Point, SjFact},
    go_declarations::{self, NativeCatalogCandidate},
    go_native_approval::{self as approval, Outcome},
    go_policy,
    go_usage::{
        self, AuthenticatedConnection, PollReplyTrust, PollStart, PollStartRequest,
        PublishedSnapshot, RecordedPollReply,
    },
    machines,
    model::InputState,
    quota_identity::QuotaPair,
    quota_turns::{self, TurnWorkload},
    session::{
        NativeCommandEnqueueError::StaleScope, NativeCommandScope, ProbeEnded, ReadinessTarget,
        ReadyReadinessTicket,
    },
    testkit::{self, TestHub, TestHubOptions},
};
use canterlot_proto::{
    go_native_execution::{
        CAPABILITY_DATA_INCARNATION_V1, CAPABILITY_GO_NATIVE_EXECUTION_V1, valid_binding,
        valid_command,
    },
    go_native_input_readiness::CAPABILITY_GO_NATIVE_INPUT_READY_V1,
    release::ReleaseGates,
    worker::{
        ipc::OwnershipPhase,
        v1::{
            Command, ContentBlock, ControlDown, DeliverInput, GoNativeExecutionBinding,
            GoNativeInput, GoNativeStart, GoPricing, GoUsagePollResult, GoUsagePollSuccess,
            GoUsagePollWindow, GoUsageWindowStatus, Instructions, StartExecution, StopExecution,
            TextBlock, command::Kind, content_block, control_down, data_up, record_body::Body,
        },
    },
};
use canterlot_worker::{
    adapter::StartSpec,
    config::WorkerConfig,
    fault_injection::{SessionProbe, StoreProbe},
    machine::{go_discovery::UnsupportedCatalogDiscovery, go_native::acquire_profile_lease},
    session::{SessionState, Worker, WorkerError},
    store::{ReceiptClass, WorkerStore},
};
use chrono::{DateTime, TimeDelta, Utc};
use prost::Message;
use sha2::{Digest, Sha256};
use sqlx::{PgPool, types::Json};
use tokio::{sync::watch, time::timeout};
use uuid::Uuid;

use crate::process_guard::{self, ProcessGuard};
use crate::support::{Behavior, Observed, ProtocolHub, TempSecrets, seed_npm_cache};
#[path = "pilot.rs"]
mod pilot;
use pilot::{WAIT, ms, until};

pub const NATIVE_INPUT_PROMPT: &str = "synthetic native hub input";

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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct StartEvidence {
    stored: (Uuid, i64),
    opened: (Uuid, i64),
    starting: (Uuid, i64),
    running: (Uuid, i64),
}

fn start_evidence(facts: &[(String, Uuid, i64)]) -> Option<StartEvidence> {
    let mut by_fact = BTreeMap::new();
    for (fact, journal, seq) in facts {
        if by_fact.insert(fact.as_str(), (*journal, *seq)).is_some() {
            return None;
        }
    }
    Some(StartEvidence {
        stored: *by_fact.get("stored")?,
        opened: *by_fact.get("opened")?,
        starting: *by_fact.get("starting")?,
        running: *by_fact.get("running")?,
    })
}

fn assert_start_evidence(
    facts: &[(String, Uuid, i64)],
    evidence: StartEvidence,
    cj_journal: Uuid,
    sj_journal: Uuid,
) {
    assert_eq!(
        facts.len(),
        4,
        "unexpected native start journal facts: {facts:?}"
    );
    let mut names: Vec<_> = facts.iter().map(|(fact, _, _)| fact.as_str()).collect();
    names.sort_unstable();
    assert_eq!(names, ["opened", "running", "starting", "stored"]);
    assert_eq!(evidence.stored.0, cj_journal);
    assert_eq!(evidence.opened, (sj_journal, 1));
    assert_eq!(evidence.starting, (sj_journal, 2));
    assert_eq!(evidence.running.0, sj_journal);
    assert!(evidence.running.1 > 2);
}

fn spawn_registered_worker(
    config: WorkerConfig,
    root: &Path,
    session: Option<SessionProbe>,
) -> (
    watch::Sender<bool>,
    watch::Receiver<SessionState>,
    tokio::task::JoinHandle<Result<(), WorkerError>>,
) {
    let store = WorkerStore::open(&config.data_dir).unwrap();
    let mut worker = Worker::new(config, store)
        .with_runtime_dir(root.join("rt"))
        .with_go_catalog_source(Arc::new(UnsupportedCatalogDiscovery))
        .with_release_gates(ReleaseGates::tests_with_native_input_and_catalog());
    if let Some(session) = session {
        worker = worker.with_session_probe(session);
    }
    let state = worker.state();
    let (shutdown, rx) = watch::channel(false);
    let task = tokio::spawn(worker.run(rx));
    (shutdown, state, task)
}

async fn wait_live(state: &mut watch::Receiver<SessionState>, label: &str) {
    timeout(WAIT, state.wait_for(|state| *state == SessionState::Live))
        .await
        .unwrap_or_else(|_| panic!("timed out: {label}"))
        .unwrap();
}

async fn stop_worker(
    shutdown: watch::Sender<bool>,
    task: tokio::task::JoinHandle<Result<(), WorkerError>>,
) {
    shutdown.send(true).unwrap();
    timeout(WAIT, task).await.unwrap().unwrap().unwrap();
}

async fn wait_live_catalog(
    hub: &TestHub,
    pool: &PgPool,
    owner: Uuid,
    machine_id: Uuid,
    restore: Uuid,
    pin: &GoNativeExecutionBinding,
    label: &str,
) -> (Uuid, NativeCatalogCandidate) {
    let mut found = None;
    until(label, async || {
        let Some(info) = hub.registry.session_info(machine_id) else {
            return false;
        };
        if !info.data_attached || !hub.registry.is_reconciled(machine_id) {
            return false;
        }
        if hub
            .registry
            .test_readiness_scope(owner, machine_id, info.connection_id, restore)
            .is_none()
        {
            return false;
        }
        let mut conn = pool.acquire().await.unwrap();
        let candidate = go_declarations::resolve_native_candidate_in_tx(
            &mut conn,
            &hub.registry,
            owner,
            machine_id,
            info.connection_id,
            restore,
            &pin.profile_name,
        )
        .await
        .unwrap();
        let Some(candidate) = candidate else {
            return false;
        };
        let matches = candidate.harness == pin.harness
            && candidate.native_profile_id.to_string() == pin.native_profile_id
            && candidate.native_revision.to_string() == pin.native_revision
            && candidate.usage_source == pin.usage_source
            && candidate.source_profile_id.to_string() == pin.source_profile_id
            && candidate.source_binding_revision.to_string() == pin.source_binding_revision
            && candidate
                .models
                .iter()
                .any(|model| model.model == pin.model);
        if matches {
            found = Some((info.connection_id, candidate));
        }
        matches
    })
    .await;
    found.expect("live native catalog candidate")
}

fn usage_window(percent: u32, reset: DateTime<Utc>) -> GoUsagePollWindow {
    GoUsagePollWindow {
        status: GoUsageWindowStatus::Ok as i32,
        percent: Some(percent),
        resets_at_seconds: u64::try_from(reset.timestamp()).unwrap(),
        resets_at_nanos: reset.timestamp_subsec_nanos(),
    }
}

async fn publish_named_poll(
    pool: &PgPool,
    owner: Uuid,
    machine_id: Uuid,
    connection_id: Uuid,
    restore: Uuid,
    binding: &GoNativeExecutionBinding,
    percents: [u32; 3],
) -> PublishedSnapshot {
    let started: DateTime<Utc> = sqlx::query_scalar("select statement_timestamp()")
        .fetch_one(pool)
        .await
        .unwrap();
    let mut tx = pool.begin().await.unwrap();
    go_usage::request_poll_in_tx(&mut tx, owner, &binding.usage_source, started)
        .await
        .unwrap();
    let request = PollStartRequest {
        owner_id: owner,
        account: binding.usage_source.clone(),
        connection: AuthenticatedConnection {
            machine_id,
            connection_id,
        },
        restore_generation: restore,
        reply_deadline: started + TimeDelta::minutes(1),
    };
    let poll = match go_usage::start_poll_in_tx(&mut tx, &request, started)
        .await
        .unwrap()
    {
        PollStart::Started(poll) => poll,
        other => panic!("synthetic named poll did not start: {other:?}"),
    };
    tx.commit().await.unwrap();
    let wire = poll.to_wire();
    let reply = GoUsagePollResult {
        account: wire.account,
        profile_id: wire.profile_id,
        binding_revision: wire.binding_revision,
        attempt: wire.attempt,
        restore_generation: wire.restore_generation,
        connection_id: wire.connection_id,
        success: Some(GoUsagePollSuccess {
            fetched_at_ms: u64::try_from(started.timestamp_millis()).unwrap(),
            rolling: Some(usage_window(percents[0], started + TimeDelta::hours(4))),
            weekly: Some(usage_window(percents[1], started + TimeDelta::days(6))),
            monthly: Some(usage_window(percents[2], started + TimeDelta::days(20))),
        }),
        failure: None,
    };
    let mut tx = pool.begin().await.unwrap();
    let recorded = go_usage::record_reply_in_tx(
        &mut tx,
        PollReplyTrust {
            owner_id: owner,
            connection: AuthenticatedConnection {
                machine_id,
                connection_id,
            },
            restore_generation: restore,
            hub_received_at: started,
            next_due_at: started,
        },
        &reply,
    )
    .await
    .unwrap();
    let snapshot = match recorded {
        RecordedPollReply::Published { snapshot, .. } => *snapshot,
        other => panic!("synthetic named poll did not publish: {other:?}"),
    };
    tx.commit().await.unwrap();
    snapshot
}

async fn seed_paid_usage(
    pool: &PgPool,
    owner: Uuid,
    machine_id: Uuid,
    connection_id: Uuid,
    restore: Uuid,
    binding: &GoNativeExecutionBinding,
) {
    // Синтетические пороги/стоимость хода и активация пары: как в хабовых фикстурах.
    sqlx::query("update owners set routing_policy=$2 where id=$1")
        .bind(owner)
        .bind(serde_json::json!({
            "providers": {"opencode": {
                "max_weekly_percent": 100.0,
                "max_monthly_percent": 100.0,
            }}
        }))
        .execute(pool)
        .await
        .unwrap();
    let now: DateTime<Utc> = sqlx::query_scalar("select statement_timestamp()")
        .fetch_one(pool)
        .await
        .unwrap();
    let mut tx = pool.begin().await.unwrap();
    go_policy::save_turn_cost_in_tx(&mut tx, owner, 5, 0, now)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    sqlx::query(
        "insert into quota_pair_lifecycle
           (owner_id,provider,account,mode,origin,converted_at,confirmation_id,polling_machine_id)
         values ($1,'opencode',$2,'named','fresh',clock_timestamp(),$3,$4)",
    )
    .bind(owner)
    .bind(&binding.usage_source)
    .bind(Uuid::now_v7())
    .bind(machine_id)
    .execute(pool)
    .await
    .unwrap();

    // Синтетический успешный именованный замер через настоящие переходы опроса.
    let snapshot = publish_named_poll(
        pool,
        owner,
        machine_id,
        connection_id,
        restore,
        binding,
        [5, 25, 55],
    )
    .await;
    assert_eq!(snapshot.owner_id, owner);
    assert_eq!(snapshot.machine_id, machine_id);
    assert_eq!(snapshot.connection_id, connection_id);
    assert_eq!(snapshot.profile_id.to_string(), binding.source_profile_id);
    assert_eq!(
        snapshot.binding_revision.to_string(),
        binding.source_binding_revision
    );
    assert!(snapshot.attempt > 0);
    let mut conn = pool.acquire().await.unwrap();
    assert!(
        go_usage::has_current_named_provenance_in_tx(
            &mut conn,
            owner,
            &binding.usage_source,
            snapshot.attempt,
        )
        .await
        .unwrap()
    );
}

async fn facts(pool: &PgPool, command_id: Uuid) -> Vec<(String, Uuid, i64)> {
    sqlx::query_as(
        "select fact,journal_id,seq from go_native_journal_facts
          where command_id=$1 order by fact",
    )
    .bind(command_id)
    .fetch_all(pool)
    .await
    .unwrap()
}

async fn cursor_row(
    pool: &PgPool,
    machine_id: Uuid,
    journal_id: Uuid,
) -> Option<(String, i64, Option<Uuid>, bool, bool)> {
    sqlx::query_as(
        "select kind,committed_seq,execution_id,closed,discarded from journal_cursors
          where machine_id=$1 and journal_id=$2",
    )
    .bind(machine_id)
    .bind(journal_id)
    .fetch_optional(pool)
    .await
    .unwrap()
}

async fn operation_image(pool: &PgPool, command_id: Uuid) -> serde_json::Value {
    let Json(image) = sqlx::query_scalar::<_, Json<serde_json::Value>>(
        "select jsonb_build_array(
           (select to_jsonb(c) from commands c where c.id=$1),
           (select to_jsonb(r) from go_native_reservations r where r.command_id=$1),
           (select to_jsonb(i) from go_native_transfer_intents i where i.command_id=$1))",
    )
    .bind(command_id)
    .fetch_one(pool)
    .await
    .unwrap();
    image
}

async fn established(
    pool: &PgPool,
    hub: &TestHub,
    control: approval::ExecutionControl,
    key: testkit::NativeOperationKey<'_>,
) -> bool {
    let mut tx = pool.begin().await.unwrap();
    let result = testkit::native_start_established_in_tx(
        &mut tx,
        &hub.registry,
        control,
        key,
        &LimitsConfig::default(),
    )
    .await
    .unwrap();
    tx.rollback().await.unwrap();
    result
}

async fn wait_stored_fact(
    pool: &PgPool,
    command_id: Uuid,
    machine_id: Uuid,
    cj_journal: Uuid,
) -> i64 {
    let mut seq = None;
    until("authenticated Start storage", async || {
        let observed = facts(pool, command_id).await;
        let stored = observed
            .iter()
            .find(|(fact, journal, _)| fact == "stored" && *journal == cj_journal)
            .map(|(_, _, seq)| *seq);
        let cursor = cursor_row(pool, machine_id, cj_journal).await;
        let ready = stored.is_some_and(|seq| {
            cursor
                .as_ref()
                .is_some_and(|(kind, committed, _, closed, discarded)| {
                    kind == "cj" && *committed >= seq && !*closed && !*discarded
                })
        });
        if ready {
            seq = stored;
        }
        ready
    })
    .await;
    seq.expect("stored fact sequence")
}

async fn wait_start_evidence(
    pool: &PgPool,
    command_id: Uuid,
    machine_id: Uuid,
    execution: Uuid,
    sj_journal: Uuid,
) -> StartEvidence {
    let mut evidence = None;
    until("authenticated Start history", async || {
        let Some(candidate) = start_evidence(&facts(pool, command_id).await) else {
            return false;
        };
        let state: Option<String> = sqlx::query_scalar("select state from executions where id=$1")
            .bind(execution)
            .fetch_one(pool)
            .await
            .unwrap();
        let cursor = cursor_row(pool, machine_id, sj_journal).await;
        let ready = state.as_deref() == Some("running")
            && cursor
                .as_ref()
                .is_some_and(|(kind, committed, target, closed, discarded)| {
                    kind == "sj"
                        && *target == Some(execution)
                        && *committed >= candidate.running.1
                        && !*closed
                        && !*discarded
                });
        if ready {
            evidence = Some(candidate);
        }
        ready
    })
    .await;
    evidence.expect("authenticated Start evidence")
}

async fn assert_healthy_start_cursors(
    pool: &PgPool,
    machine_id: Uuid,
    cj_journal: Uuid,
    sj_journal: Uuid,
    execution: Uuid,
    evidence: StartEvidence,
) -> Vec<(Uuid, i64, i64)> {
    let (kind, committed, _, closed, discarded) = cursor_row(pool, machine_id, cj_journal)
        .await
        .expect("CJ cursor");
    assert_eq!(kind, "cj");
    assert!(committed >= evidence.stored.1);
    assert!(!closed && !discarded);
    let (kind, committed, target, closed, discarded) = cursor_row(pool, machine_id, sj_journal)
        .await
        .expect("SJ cursor");
    assert_eq!(kind, "sj");
    assert_eq!(target, Some(execution));
    assert!(committed >= evidence.running.1);
    assert!(!closed && !discarded);
    let losses: Vec<(Uuid, i64, i64)> = sqlx::query_as(
        "select journal_id, last_intact_seq, committed_seq from journal_losses
          where journal_id in ($1,$2)",
    )
    .bind(cj_journal)
    .bind(sj_journal)
    .fetch_all(pool)
    .await
    .unwrap();
    assert!(
        losses.iter().all(|(_, last, committed)| last >= committed),
        "actual journal loss behind hub cursor: {losses:?}"
    );
    let stops: i64 =
        sqlx::query_scalar("select count(*) from journal_stops where journal_id in ($1,$2)")
            .bind(cj_journal)
            .bind(sj_journal)
            .fetch_one(pool)
            .await
            .unwrap();
    assert_eq!(stops, 0);
    losses
}

#[derive(Clone)]
struct InputDraft {
    operation: Uuid,
    command: Uuid,
    input: Uuid,
    key: String,
    content: Vec<InputContentBlock>,
    received: DateTime<Utc>,
    correlation: Uuid,
}

impl InputDraft {
    fn new(text: &str) -> Self {
        Self {
            operation: Uuid::now_v7(),
            command: Uuid::now_v7(),
            input: Uuid::now_v7(),
            key: Uuid::now_v7().to_string(),
            content: vec![InputContentBlock::Text { text: text.into() }],
            received: Utc::now(),
            correlation: Uuid::now_v7(),
        }
    }

    fn request<'a>(
        &'a self,
        owner: Uuid,
        conversation: Uuid,
        execution: Uuid,
        binding: &'a GoNativeExecutionBinding,
    ) -> testkit::NativeInputRequest<'a> {
        testkit::NativeInputRequest {
            owner,
            conversation,
            execution,
            execution_generation: 1,
            binding,
            operation_id: self.operation,
            command_id: self.command,
            input_id: self.input,
            idempotency_key: &self.key,
            content: &self.content,
            received_at: self.received,
            correlation_id: self.correlation,
            origin: None,
            authority: testkit::OperationAuthority::DirectOwner { owner },
        }
    }

    fn expected_command(
        &self,
        conversation: Uuid,
        execution: Uuid,
        binding: &GoNativeExecutionBinding,
    ) -> Command {
        Command {
            command_id: self.command.to_string(),
            dispatch_attempt: 1,
            execution_id: execution.to_string(),
            execution_generation: 1,
            kind: Some(Kind::GoNativeInput(GoNativeInput {
                binding: Some(binding.clone()),
                input: Some(DeliverInput {
                    input_id: self.input.to_string(),
                    conversation_id: conversation.to_string(),
                    content: self
                        .content
                        .iter()
                        .map(InputContentBlock::to_proto)
                        .collect(),
                    settings: None,
                    merge_branches: Vec::new(),
                    direct_owner_input: false,
                }),
            })),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, sqlx::FromRow)]
struct InputRow {
    id: Uuid,
    conversation_id: Uuid,
    owner_id: Uuid,
    input_seq: i64,
    idempotency_key: String,
    client_idempotency_key: Option<String>,
    content: Json<serde_json::Value>,
    state: String,
    command_id: Uuid,
    cancel_requested: bool,
    service_note: bool,
    owner_authored: bool,
    direct_owner_input: bool,
    origin: Option<serde_json::Value>,
    retry_of: Option<Uuid>,
    reject_reason: Option<String>,
}

async fn input_row(pool: &PgPool, input_id: Uuid) -> InputRow {
    sqlx::query_as(
        "select id,conversation_id,owner_id,input_seq,idempotency_key,client_idempotency_key,
                content,state,command_id,cancel_requested,service_note,owner_authored,
                direct_owner_input,origin,retry_of,reject_reason
           from inputs where id=$1",
    )
    .bind(input_id)
    .fetch_one(pool)
    .await
    .unwrap()
}

#[derive(Debug, Clone, PartialEq, Eq, sqlx::FromRow)]
struct AssignmentRow {
    state: String,
    billing: String,
    subscription: String,
    account: String,
    harness: String,
    owner_id: Uuid,
    conversation_id: Uuid,
    completion_seq: Option<i64>,
    transmission_started_at: Option<DateTime<Utc>>,
    completed_at: Option<DateTime<Utc>>,
    completion_machine_id: Option<Uuid>,
    completion_profile_id: Option<Uuid>,
    completion_binding_revision: Option<Uuid>,
    completion_account_revision: Option<i64>,
    completion_activation_epoch: Option<Uuid>,
    completion_restore_generation: Option<Uuid>,
    confirmed_source_pin_id: Option<i64>,
    through_pin_id: Option<i64>,
}

async fn assignment_row(pool: &PgPool, command_id: Uuid) -> AssignmentRow {
    sqlx::query_as(
        "select state,billing,subscription,account,harness,owner_id,conversation_id,
                completion_seq,transmission_started_at,completed_at,completion_machine_id,
                completion_profile_id,completion_binding_revision,completion_account_revision,
                completion_activation_epoch,completion_restore_generation,
                confirmed_source_pin_id,through_pin_id
           from quota_turn_assignments where turn_id=$1",
    )
    .bind(command_id)
    .fetch_one(pool)
    .await
    .unwrap()
}

#[derive(Debug, Clone, PartialEq, Eq, sqlx::FromRow)]
struct ConversationCounts {
    commands: i64,
    reservations: i64,
    inputs: i64,
    assignments: i64,
    intents: i64,
    start_intents: i64,
    input_events: i64,
    next_seq: i64,
}

async fn conversation_counts(pool: &PgPool, conversation: Uuid) -> ConversationCounts {
    sqlx::query_as(
        "select
           (select count(*) from commands where conversation_id=$1) as commands,
           (select count(*) from go_native_reservations where conversation_id=$1) as reservations,
           (select count(*) from inputs where conversation_id=$1) as inputs,
           (select count(*) from quota_turn_assignments where conversation_id=$1) as assignments,
           (select count(*) from go_native_transfer_intents i
              join go_native_reservations r using(command_id)
              join commands c on c.id=r.command_id
             where r.conversation_id=$1 and c.kind='go_native_input') as intents,
           (select count(*) from go_native_transfer_intents i
              join go_native_reservations r using(command_id)
              join commands c on c.id=r.command_id
             where r.conversation_id=$1 and c.kind='go_native_start') as start_intents,
           (select count(*) from events where conversation_id=$1
              and kind in ('input_queued','input_state_changed')) as input_events,
           (select next_input_seq from queue_state where conversation_id=$1) as next_seq",
    )
    .bind(conversation)
    .fetch_one(pool)
    .await
    .unwrap()
}

async fn slot(pool: &PgPool, conversation: Uuid) -> (String, Option<Uuid>, Option<i32>) {
    sqlx::query_as(
        "select run_slot,run_slot_input_id,run_slot_attempt from queue_state
          where conversation_id=$1",
    )
    .bind(conversation)
    .fetch_one(pool)
    .await
    .unwrap()
}

async fn input_facts(pool: &PgPool, command_id: Uuid) -> Vec<(String, Uuid, i64)> {
    sqlx::query_as(
        "select fact,journal_id,seq from go_native_input_facts
          where command_id=$1 order by seq",
    )
    .bind(command_id)
    .fetch_all(pool)
    .await
    .unwrap()
}

async fn runs_for_conversation(
    pool: &PgPool,
    conversation: Uuid,
) -> Vec<(Uuid, Uuid, Uuid, Option<String>, bool, i32, bool)> {
    sqlx::query_as(
        "select input_command_id,execution_id,conversation_id,outcome,
                finished_at is not null,finish_count,forced_close
           from runs where conversation_id=$1",
    )
    .bind(conversation)
    .fetch_all(pool)
    .await
    .unwrap()
}

async fn workload(pool: &PgPool, owner: Uuid, binding: &GoNativeExecutionBinding) -> TurnWorkload {
    let mut tx = pool.begin().await.unwrap();
    let pair = QuotaPair::new("opencode", &binding.usage_source).unwrap();
    let load = quota_turns::turn_workload_in_tx(&mut tx, owner, &pair)
        .await
        .unwrap();
    tx.rollback().await.unwrap();
    load
}

async fn load_poll_state(
    pool: &PgPool,
    owner: Uuid,
    binding: &GoNativeExecutionBinding,
) -> go_usage::PollState {
    let mut conn = pool.acquire().await.unwrap();
    go_usage::load_poll_state_in_tx(&mut *conn, owner, &binding.usage_source)
        .await
        .unwrap()
        .expect("named poll state")
}

async fn stored_native_command(pool: &PgPool, command_id: Uuid) -> Command {
    let (encoded, exact): (Option<String>, bool) = sqlx::query_as(
        "select payload->>'native_command',
                payload = jsonb_build_object('native_command', payload->>'native_command')
           from commands where id=$1",
    )
    .bind(command_id)
    .fetch_one(pool)
    .await
    .unwrap();
    assert!(
        exact,
        "native command payload must contain only its exact immutable image"
    );
    let encoded = encoded.expect("native command payload");
    let bytes = STANDARD.decode(encoded.as_bytes()).unwrap();
    Command::decode(bytes.as_slice()).unwrap()
}

fn control_for(est: &Established<'_>, connection: Uuid) -> approval::ExecutionControl {
    approval::ExecutionControl::capture(
        &est.hub.registry,
        approval::Scope {
            owner: est.owner,
            machine: est.machine_id,
            control: connection,
            restore: est.restore,
        },
    )
    .expect("live registration control")
}

async fn heartbeat(est: &Established<'_>, connection: Uuid) {
    let count = est.session.heartbeat_acks().len();
    until("next heartbeat acknowledgement", async || {
        est.session.heartbeat_acks().len() > count
    })
    .await;
    assert_eq!(
        est.hub.registry.connection_id(est.machine_id),
        Some(connection)
    );
}

async fn fresh_readiness_scope(est: &Established<'_>) -> NativeCommandScope {
    let mut scope = None;
    until("fresh readiness scope", async || {
        let Some(info) = est.hub.registry.session_info(est.machine_id) else {
            return false;
        };
        if info.connection_id != est.connection
            || !info.data_attached
            || !est.hub.registry.is_reconciled(est.machine_id)
        {
            return false;
        }
        let Some((candidate, catalog)) = est.hub.registry.test_readiness_scope(
            est.owner,
            est.machine_id,
            info.connection_id,
            est.restore,
        ) else {
            return false;
        };
        let matches = catalog.pending_profiles.is_empty()
            && catalog.entries.iter().any(|entry| {
                entry.native_profile_id == est.binding.native_profile_id
                    && entry.native_revision == est.binding.native_revision
                    && entry.profile_name == est.binding.profile_name
                    && entry.harness == est.binding.harness
                    && entry.usage_source == est.binding.usage_source
            });
        if matches {
            scope = Some(candidate);
        }
        matches
    })
    .await;
    scope.expect("fresh readiness scope")
}

async fn probe(
    hub: &TestHub,
    credential: &[u8],
    target: ReadinessTarget,
    command: &Command,
) -> Result<ReadyReadinessTicket, ProbeEnded> {
    hub.registry
        .start_test_input_probe(
            ReleaseGates::tests_with_native_input_and_catalog(),
            target,
            credential,
            command,
        )
        .unwrap()
        .wait()
        .await
}

fn record_at(
    hub: &TestHub,
    journal_id: &str,
    seq: u64,
) -> Option<canterlot_hub::fault_injection::RecordTrace> {
    for batch in hub.faults.batches() {
        if batch.journal_id == journal_id {
            if let Some(record) = batch.records.into_iter().find(|record| record.seq == seq) {
                return Some(record);
            }
        }
    }
    None
}

fn acknowledged(hub: &TestHub, journal_id: &str, seq: i64) -> bool {
    let seq = u64::try_from(seq).expect("positive fact sequence");
    hub.faults.grants().into_iter().any(|grant| {
        grant.journal_id == journal_id && grant.committed_seq >= seq && grant.up_to_seq >= seq
    })
}

fn input_record_counts(hub: &TestHub, command_id: &str) -> (usize, usize) {
    let mut stored = 0;
    let mut transmitted = 0;
    for batch in hub.faults.batches() {
        for record in batch.records {
            if record
                .stored_command
                .as_ref()
                .is_some_and(|(id, attempt)| id == command_id && *attempt == 1)
            {
                stored += 1;
            }
            if record.sj_fact == Some(SjFact::TransmissionStarted(command_id.to_owned(), 1)) {
                transmitted += 1;
            }
        }
    }
    (stored, transmitted)
}

struct Established<'a> {
    hub: TestHub,
    pool: PgPool,
    config: WorkerConfig,
    guard: ProcessGuard,
    #[allow(dead_code)]
    secrets: TempSecrets,
    owner: Uuid,
    machine_id: Uuid,
    credential: Vec<u8>,
    binding: GoNativeExecutionBinding,
    conversation: Uuid,
    execution: Uuid,
    start: Command,
    start_operation: Uuid,
    cj_journal: Uuid,
    sj_journal: Uuid,
    restore: Uuid,
    connection: Uuid,
    control_now: approval::ExecutionControl,
    established_now: bool,
    established_facts: Vec<(String, Uuid, i64)>,
    loss_checkpoints: Vec<(Uuid, i64, i64)>,
    image: serde_json::Value,
    session: SessionProbe,
    shutdown: watch::Sender<bool>,
    state: watch::Receiver<SessionState>,
    task: tokio::task::JoinHandle<Result<(), WorkerError>>,
    prompts: &'a (dyn Fn() -> Vec<String> + 'a),
    launches: &'a (dyn Fn() -> usize + 'a),
}

async fn wait_input_completed(
    est: &Established<'_>,
    draft: &InputDraft,
) -> Vec<(String, Uuid, i64)> {
    let mut polls = 0u32;
    let mut observed = None;
    until(
        "native input accepted, completed, idle and slot released",
        async || {
            polls += 1;
            let input_state: Option<String> =
                sqlx::query_scalar("select state from inputs where id=$1")
                    .bind(draft.input)
                    .fetch_optional(&est.pool)
                    .await
                    .unwrap();
            let assignment: Option<(String, Option<i64>)> = sqlx::query_as(
                "select state,completion_seq from quota_turn_assignments where turn_id=$1",
            )
            .bind(draft.command)
            .fetch_optional(&est.pool)
            .await
            .unwrap();
            let slot = slot(&est.pool, est.conversation).await;
            let input_facts = input_facts(&est.pool, draft.command).await;
            let runs = runs_for_conversation(&est.pool, est.conversation).await;
            let execution_row: (String, Option<String>) =
                sqlx::query_as("select state,phase from executions where id=$1")
                    .bind(est.execution)
                    .fetch_one(&est.pool)
                    .await
                    .unwrap();
            let cursor = cursor_row(&est.pool, est.machine_id, est.sj_journal).await;
            let done = input_state.as_deref() == Some("accepted")
                && assignment
                    .as_ref()
                    .is_some_and(|(state, seq)| state == "completed" && *seq == Some(1))
                && slot == ("free".to_owned(), None, None)
                && runs.len() == 1
                && runs[0].0 == draft.command
                && runs[0].3.as_deref() == Some("completed")
                && runs[0].4
                && runs[0].5 == 1
                && !runs[0].6
                && input_facts.len() == 3
                && execution_row.0 == "running"
                && execution_row.1.as_deref() == Some("awaiting_input")
                && cursor
                    .as_ref()
                    .is_some_and(|(kind, committed, target, closed, discarded)| {
                        kind == "sj"
                            && *target == Some(est.execution)
                            && *committed
                                >= input_facts
                                    .last()
                                    .map(|(_, _, seq)| *seq)
                                    .unwrap_or(i64::MAX)
                            && !*closed
                            && !*discarded
                    });
            if done {
                observed = Some(input_facts);
                return true;
            }
            let terminal_bad = matches!(
                input_state.as_deref(),
                Some("cancelled" | "rejected" | "acceptance_unconfirmed")
            ) || matches!(
                assignment.as_ref().map(|(state, _)| state.as_str()),
                Some("cancelled" | "uncertain")
            );
            if terminal_bad || polls >= 1000 {
                let journal_facts = facts(&est.pool, draft.command).await;
                let cj = cursor_row(&est.pool, est.machine_id, est.cj_journal).await;
                let sj = cursor_row(&est.pool, est.machine_id, est.sj_journal).await;
                let prompts = (est.prompts)();
                let launches = (est.launches)();
                let supervisors = est.guard.members().len();
                panic!(
                    "native input did not complete cleanly: polls={polls}; \
                 input_state={input_state:?}; assignment={assignment:?}; slot={slot:?}; \
                 input_facts={input_facts:?}; journal_facts={journal_facts:?}; \
                 runs={runs:?}; execution={execution_row:?}; cj_cursor={cj:?}; \
                 sj_cursor={sj:?}; prompts={prompts:?}; launches={launches}; \
                 supervisors={supervisors}"
                );
            }
            false
        },
    )
    .await;
    observed.expect("completed input facts")
}

async fn establish_start_fixture<'a>(
    pool: PgPool,
    mut config: WorkerConfig,
    mut pin: GoNativeExecutionBinding,
    spec: &StartSpec,
    prompts: &'a (dyn Fn() -> Vec<String> + 'a),
    launches: &'a (dyn Fn() -> usize + 'a),
) -> Established<'a> {
    let hub = testkit::spawn_test_hub_with(
        pool.clone(),
        TestHubOptions {
            test_go_native_execution: true,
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
    config.timers.range_ack = WAIT;
    config.timers.backoff_min = ms(100);
    config.timers.backoff_max = ms(500);
    seed_npm_cache(&config.data_dir, "");
    pin.target_machine_id = machine_id.to_string();
    pin.restore_generation = config.restore_generation.to_string();
    let restore = config.restore_generation;

    let (registration_shutdown, mut registration_state, registration_task) =
        spawn_registered_worker(config.clone(), &root, None);
    wait_live(&mut registration_state, "native registration live").await;
    let (connection_id, candidate) = wait_live_catalog(
        &hub,
        &pool,
        owner,
        machine_id,
        restore,
        &pin,
        "registered native profile",
    )
    .await;
    let cj_journal: Uuid =
        sqlx::query_scalar::<_, Option<Uuid>>("select cj_journal_id from machines where id=$1")
            .bind(machine_id)
            .fetch_one(&pool)
            .await
            .unwrap()
            .expect("registered machine CJ journal");

    let scope = approval::Scope {
        owner,
        machine: machine_id,
        control: connection_id,
        restore,
    };
    let preview = approval::preview(&pool, &hub.registry, scope, &candidate.profile_name)
        .await
        .unwrap()
        .expect("native profile approval preview");
    let request_id = Uuid::now_v7();
    let Outcome::Applied(receipt) =
        approval::confirm(&pool, &hub.registry, owner, &preview, request_id)
            .await
            .unwrap()
    else {
        panic!("native profile approval was not applied");
    };
    assert_eq!(receipt.request_id, request_id);
    let pair_generation: i64 = sqlx::query_scalar(
        "select pair_generation from go_native_owner_approvals
          where owner_id=$1 and request_id=$2",
    )
    .bind(owner)
    .bind(request_id)
    .fetch_one(&pool)
    .await
    .unwrap();
    let binding = GoNativeExecutionBinding {
        profile_name: candidate.profile_name.clone(),
        harness: candidate.harness.clone(),
        native_profile_id: candidate.native_profile_id.to_string(),
        native_revision: candidate.native_revision.to_string(),
        usage_source: candidate.usage_source.clone(),
        source_profile_id: candidate.source_profile_id.to_string(),
        source_binding_revision: candidate.source_binding_revision.to_string(),
        account_revision: candidate.account_revision,
        pair_generation,
        approval_request_id: receipt.request_id.to_string(),
        restore_generation: restore.to_string(),
        target_machine_id: machine_id.to_string(),
        model: pin.model.clone(),
        pricing: GoPricing::Paid as i32,
    };
    assert!(valid_binding(&binding));
    seed_paid_usage(&pool, owner, machine_id, connection_id, restore, &binding).await;

    let conversation = testkit::seed_conversation(&pool, owner, machine_id).await;
    sqlx::query("update conversations set harness=$2, model=$3, workdir=$4 where id=$1")
        .bind(conversation)
        .bind(&binding.harness)
        .bind(&binding.model)
        .bind(spec.workdir.to_str().unwrap())
        .execute(&pool)
        .await
        .unwrap();
    let execution = spec.execution_id;
    sqlx::query(
        "insert into executions(id,conversation_id,generation,state) values($1,$2,1,'created')",
    )
    .bind(execution)
    .bind(conversation)
    .execute(&pool)
    .await
    .unwrap();
    let start = Command {
        command_id: Uuid::now_v7().to_string(),
        dispatch_attempt: 1,
        execution_id: execution.to_string(),
        execution_generation: 1,
        kind: Some(Kind::GoNativeStart(GoNativeStart {
            binding: Some(binding.clone()),
            start: Some(StartExecution {
                conversation_id: conversation.to_string(),
                harness: binding.harness.clone(),
                model: binding.model.clone(),
                permission_mode: spec.permission_mode.clone(),
                effort: if binding.harness == "pi" {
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
        })),
    };
    assert!(valid_command(&start));
    let operation = Uuid::now_v7();
    let key = testkit::NativeOperationKey {
        conversation,
        operation_id: operation,
        command: &start,
    };

    let control = approval::ExecutionControl::capture(&hub.registry, scope)
        .expect("live registration control");
    let mut unapproved = start.clone();
    unapproved.command_id = Uuid::now_v7().to_string();
    let Some(Kind::GoNativeStart(body)) = &mut unapproved.kind else {
        unreachable!()
    };
    body.binding.as_mut().unwrap().approval_request_id = Uuid::now_v7().to_string();
    let mut tx = pool.begin().await.unwrap();
    let refused = testkit::reserve_native_in_tx(
        &mut tx,
        &hub.registry,
        control,
        testkit::NativeOperationKey {
            conversation,
            operation_id: Uuid::now_v7(),
            command: &unapproved,
        },
        testkit::OperationAuthority::DirectOwner { owner },
        &LimitsConfig::default(),
    )
    .await
    .unwrap();
    assert!(
        refused.is_none(),
        "an unapproved native Start must be refused before delivery"
    );
    tx.rollback().await.unwrap();
    let unapproved_exists: bool =
        sqlx::query_scalar("select exists(select 1 from commands where id=$1)")
            .bind(unapproved.command_id.parse::<Uuid>().unwrap())
            .fetch_one(&pool)
            .await
            .unwrap();
    assert!(!unapproved_exists);
    assert!((prompts)().is_empty());

    let control = approval::ExecutionControl::capture(&hub.registry, scope)
        .expect("live registration control before reservation");
    let mut tx = pool.begin().await.unwrap();
    let reserved = testkit::reserve_native_in_tx(
        &mut tx,
        &hub.registry,
        control,
        key,
        testkit::OperationAuthority::DirectOwner { owner },
        &LimitsConfig::default(),
    )
    .await
    .unwrap()
    .expect("exact native Start reservation");
    assert!(reserved.assignment.is_none());
    tx.commit().await.unwrap();
    let command_id = start.command_id.parse::<Uuid>().unwrap();
    let command_row: (String, Option<String>, i32, String, Option<Uuid>, i64) = sqlx::query_as(
        "select kind, payload->>'native_command', dispatch_attempt, delivery_state,
                    execution_id, execution_generation
               from commands where id=$1",
    )
    .bind(command_id)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(command_row.0, "go_native_start");
    assert_eq!(command_row.2, 1);
    assert_eq!(command_row.3, "native_reserved");
    assert_eq!(command_row.4, Some(execution));
    assert_eq!(command_row.5, 1);
    let encoded = command_row.1.expect("native command payload");
    let expected = STANDARD.encode(start.encode_to_vec());
    assert_eq!(encoded, expected);
    let payload_exact: bool = sqlx::query_scalar(
        "select payload = jsonb_build_object('native_command',$2::text)
           from commands where id=$1",
    )
    .bind(command_id)
    .bind(&encoded)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert!(payload_exact);
    let decoded = Command::decode(STANDARD.decode(encoded.as_bytes()).unwrap().as_slice()).unwrap();
    assert_eq!(decoded.encode_to_vec(), start.encode_to_vec());
    let reservation: (Uuid, Vec<u8>, Uuid, Option<Uuid>, bool) = sqlx::query_as(
        "select operation_id, binding, conversation_id, input_id, start_anchor
           from go_native_reservations where command_id=$1",
    )
    .bind(command_id)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(reservation.0, operation);
    assert_eq!(reservation.1, binding.encode_to_vec());
    assert_eq!(reservation.2, conversation);
    assert!(reservation.3.is_none());
    assert!(reservation.4);
    assert!(!established(&pool, &hub, control, key).await);
    let issuance_id = Uuid::now_v7();
    let mut tx = pool.begin().await.unwrap();
    let intent = testkit::record_native_transfer_intent_in_tx(
        &mut tx,
        &hub.registry,
        control,
        key,
        issuance_id,
        &LimitsConfig::default(),
    )
    .await
    .unwrap();
    assert_eq!(
        intent,
        Some(testkit::TransferIntentResult::Recorded),
        "exact committed Start must record its single transfer intent"
    );
    tx.commit().await.unwrap();
    let intent_row: (Uuid, i32, Uuid, Uuid, Uuid, Uuid) = sqlx::query_as(
        "select issuance_id,dispatch_attempt,connection_id,control_incarnation,
                restore_generation,source_profile_id
           from go_native_transfer_intents where command_id=$1",
    )
    .bind(command_id)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(intent_row.0, issuance_id);
    assert_eq!(intent_row.1, 1);
    assert_eq!(intent_row.2, connection_id);
    assert_eq!(intent_row.3, control.incarnation());
    assert_eq!(intent_row.4, restore);
    assert_eq!(
        intent_row.5,
        binding.source_profile_id.parse::<Uuid>().unwrap()
    );
    assert!(!established(&pool, &hub, control, key).await);
    let image = operation_image(&pool, command_id).await;
    assert_eq!(guard.members().len(), 0);
    assert_eq!((launches)(), 0);
    assert!((prompts)().is_empty());

    stop_worker(registration_shutdown, registration_task).await;
    until("registration connection gone", async || {
        hub.registry.session_info(machine_id).is_none()
    })
    .await;

    bootstrap(&config, &root, start.clone()).await;
    assert_eq!(guard.members().len(), 1);
    assert_eq!((launches)(), 1);
    assert!((prompts)().is_empty());
    assert!(hub.registry.session_info(machine_id).is_none());
    assert!(facts(&pool, command_id).await.is_empty());
    assert!(!established(&pool, &hub, control, key).await);
    let sj_journal: Uuid = {
        let store = WorkerStore::open(&config.data_dir).unwrap();
        store
            .ownership()
            .get(execution)
            .expect("supervisor ownership after bootstrap")
            .sj_journal_id
            .parse()
            .unwrap()
    };

    let cj_pause = hub.faults.pause_next(Point::BeforeCjCommit);
    let sj_pause = hub.faults.pause_next(Point::BeforeSjCommit);
    let session = SessionProbe::default();
    let (shutdown, mut state, task) =
        spawn_registered_worker(config.clone(), &root, Some(session.clone()));
    let cj_release = timeout(WAIT, cj_pause)
        .await
        .expect("CJ commit barrier")
        .unwrap();
    assert!(
        !cj_release.is_closed(),
        "CJ pause receiver was cancelled before release"
    );
    assert!(facts(&pool, command_id).await.is_empty());
    assert_eq!((launches)(), 1);
    assert!((prompts)().is_empty());
    cj_release.send(()).unwrap();
    let sj_release = timeout(WAIT, sj_pause)
        .await
        .expect("SJ commit barrier")
        .unwrap();
    assert!(
        !sj_release.is_closed(),
        "SJ pause receiver was cancelled before release"
    );
    let stored_seq = wait_stored_fact(&pool, command_id, machine_id, cj_journal).await;
    assert_eq!(
        facts(&pool, command_id).await,
        vec![("stored".to_owned(), cj_journal, stored_seq)]
    );
    wait_live(&mut state, "reconnected worker live").await;
    let (live_connection, _) = wait_live_catalog(
        &hub,
        &pool,
        owner,
        machine_id,
        restore,
        &pin,
        "reconnected native profile",
    )
    .await;
    assert_ne!(live_connection, connection_id);
    let live_control = approval::ExecutionControl::capture(
        &hub.registry,
        approval::Scope {
            owner,
            machine: machine_id,
            control: live_connection,
            restore,
        },
    )
    .expect("reconnected live control");
    assert!(
        !established(&pool, &hub, live_control, key).await,
        "CJ storage without authenticated SJ running evidence must not establish Start"
    );
    sj_release.send(()).unwrap();
    let evidence = wait_start_evidence(&pool, command_id, machine_id, execution, sj_journal).await;
    let established_facts = facts(&pool, command_id).await;
    assert_start_evidence(&established_facts, evidence, cj_journal, sj_journal);
    let loss_checkpoints = assert_healthy_start_cursors(
        &pool, machine_id, cj_journal, sj_journal, execution, evidence,
    )
    .await;
    let control_now = approval::ExecutionControl::capture(
        &hub.registry,
        approval::Scope {
            owner,
            machine: machine_id,
            control: live_connection,
            restore,
        },
    )
    .expect("live control for established proof");
    let eligibility = {
        let mut tx = pool.begin().await.unwrap();
        let eligible = testkit::check_native_reserved_eligibility_in_tx(
            &mut tx,
            &hub.registry,
            control_now,
            key,
            &LimitsConfig::default(),
        )
        .await
        .unwrap()
        .is_some();
        tx.rollback().await.unwrap();
        eligible
    };
    assert!(
        eligibility,
        "live reservation eligibility must hold before the established predicate"
    );
    let authority = {
        let mut tx = pool.begin().await.unwrap();
        let valid = testkit::revalidate_native_authority_in_tx(
            &mut tx,
            &hub.registry,
            control_now,
            key,
            &LimitsConfig::default(),
        )
        .await
        .unwrap();
        tx.rollback().await.unwrap();
        valid
    };
    assert!(
        authority,
        "live reservation authority must hold before the established predicate"
    );
    let established_now = established(&pool, &hub, control_now, key).await;
    assert!(
        !established(&pool, &hub, control, key).await,
        "stale registration control must not establish Start"
    );
    let mut foreign = start.clone();
    foreign.command_id = Uuid::now_v7().to_string();
    let foreign_key = testkit::NativeOperationKey {
        conversation,
        operation_id: operation,
        command: &foreign,
    };
    assert!(!established(&pool, &hub, control_now, foreign_key).await);
    let stale_operation_key = testkit::NativeOperationKey {
        conversation,
        operation_id: Uuid::now_v7(),
        command: &start,
    };
    assert!(!established(&pool, &hub, control_now, stale_operation_key).await);
    assert_eq!(operation_image(&pool, command_id).await, image);
    let counts: (i64, i64, i64) = sqlx::query_as(
        "select
           (select count(*) from go_native_reservations where execution_id=$1 and start_anchor),
           (select count(*) from go_native_transfer_intents where command_id=$2),
           (select count(*) from inputs where conversation_id=$3)",
    )
    .bind(execution)
    .bind(command_id)
    .bind(conversation)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(counts, (1, 1, 0));
    assert_eq!(guard.members().len(), 1);
    assert_eq!((launches)(), 1);
    assert!((prompts)().is_empty());

    Established {
        hub,
        pool,
        config,
        guard,
        secrets,
        owner,
        machine_id,
        credential,
        binding,
        conversation,
        execution,
        start,
        start_operation: operation,
        cj_journal,
        sj_journal,
        restore,
        connection: live_connection,
        control_now,
        established_now,
        established_facts,
        loss_checkpoints,
        image,
        session,
        shutdown,
        state,
        task,
        prompts,
        launches,
    }
}

pub async fn establish_start(
    pool: PgPool,
    config: WorkerConfig,
    pin: GoNativeExecutionBinding,
    spec: &StartSpec,
    prompts: impl Fn() -> Vec<String>,
    launches: impl Fn() -> usize,
) {
    let est = establish_start_fixture(pool, config, pin, spec, &prompts, &launches).await;
    let Established {
        hub,
        pool,
        config,
        guard,
        secrets: _secrets,
        owner,
        machine_id,
        credential: _credential,
        binding,
        conversation,
        execution,
        start,
        start_operation: operation,
        cj_journal,
        sj_journal,
        restore,
        connection: live_connection,
        control_now,
        established_now,
        established_facts,
        loss_checkpoints,
        image,
        session: _session,
        shutdown,
        state: mut state,
        task,
        prompts,
        launches,
    } = est;
    let command_id = start.command_id.parse::<Uuid>().unwrap();
    let key = testkit::NativeOperationKey {
        conversation,
        operation_id: operation,
        command: &start,
    };
    let cursors_before = (
        cursor_row(&pool, machine_id, cj_journal).await,
        cursor_row(&pool, machine_id, sj_journal).await,
    );
    hub.faults.fail_control(tonic::Code::Unavailable);
    until("worker control reconnected", async || {
        hub.registry
            .session_info(machine_id)
            .is_some_and(|info| info.connection_id != live_connection)
    })
    .await;
    let (replayed_connection, _) = wait_live_catalog(
        &hub,
        &pool,
        owner,
        machine_id,
        restore,
        &binding,
        "replayed native profile",
    )
    .await;
    wait_live(&mut state, "replayed worker live").await;
    let replayed_control = approval::ExecutionControl::capture(
        &hub.registry,
        approval::Scope {
            owner,
            machine: machine_id,
            control: replayed_connection,
            restore,
        },
    )
    .expect("replayed live control");
    assert_eq!(operation_image(&pool, command_id).await, image);
    assert_eq!(facts(&pool, command_id).await, established_facts);
    assert_eq!(
        cursor_row(&pool, machine_id, cj_journal).await,
        cursors_before.0
    );
    assert_eq!(
        cursor_row(&pool, machine_id, sj_journal).await,
        cursors_before.1
    );
    assert_eq!(guard.members().len(), 1);
    assert_eq!(launches(), 1);
    assert!(prompts().is_empty());
    let established_replayed = established(&pool, &hub, replayed_control, key).await;
    assert!(!established(&pool, &hub, control_now, key).await);

    let stop = Command {
        command_id: Uuid::now_v7().to_string(),
        dispatch_attempt: 1,
        execution_id: execution.to_string(),
        execution_generation: 1,
        kind: Some(Kind::StopExecution(StopExecution { force: true })),
    };
    hub.registry
        .command_sender(machine_id)
        .unwrap()
        .try_send(frame(stop))
        .unwrap();
    until("Stop committed and supervisor exited", async || {
        if !guard.members().is_empty() {
            return false;
        }
        sqlx::query_scalar::<_, bool>(
            "select exists(select 1 from journal_cursors j
              join executions e on e.id=j.execution_id
             where e.id=$1 and j.journal_id=$2 and j.closed and e.state='stopped')",
        )
        .bind(execution)
        .bind(sj_journal)
        .fetch_one(&pool)
        .await
        .unwrap()
    })
    .await;
    let stop_control = approval::ExecutionControl::capture(
        &hub.registry,
        approval::Scope {
            owner,
            machine: machine_id,
            control: replayed_connection,
            restore,
        },
    )
    .expect("live control after Stop");
    assert!(
        !established(&pool, &hub, stop_control, key).await,
        "stopped Start must not remain established"
    );
    assert_eq!(operation_image(&pool, command_id).await, image);
    assert_eq!(facts(&pool, command_id).await, established_facts);
    assert_eq!(launches(), 1);
    assert!(prompts().is_empty());

    stop_worker(shutdown, task).await;
    assert!(guard.members().is_empty());
    assert_eq!(launches(), 1);
    assert!(prompts().is_empty());
    let store = WorkerStore::open(&config.data_dir).unwrap();
    let ownership = store
        .ownership()
        .get(execution)
        .expect("durable ownership record");
    assert_eq!(ownership.phase, OwnershipPhase::Released as i32);
    let receipt = store
        .command_state(&start.command_id)
        .unwrap()
        .expect("durable Start receipt");
    assert_eq!(receipt.attempt, start.dispatch_attempt);
    assert_eq!(receipt.class, ReceiptClass::Stored);
    drop(store);
    hub.shutdown.send(()).unwrap();
    timeout(WAIT, hub.join).await.unwrap().unwrap().unwrap();
    let final_cj_cursor = cursor_row(&pool, machine_id, cj_journal).await;
    let final_sj_cursor = cursor_row(&pool, machine_id, sj_journal).await;
    assert!(
        established_now && established_replayed,
        "actual authenticated worker and supervisor history must establish Start; \
         before_restart={established_now}; after_restart={established_replayed}; \
         journal_loss_checkpoints={loss_checkpoints:?}; facts={established_facts:?}; \
         cj_cursor={final_cj_cursor:?}; sj_cursor={final_sj_cursor:?}"
    );
}

pub async fn exercise_native_input(
    pool: PgPool,
    config: WorkerConfig,
    pin: GoNativeExecutionBinding,
    spec: &StartSpec,
    prompts: impl Fn() -> Vec<String>,
    launches: impl Fn() -> usize,
) {
    let mut est = establish_start_fixture(pool, config, pin, spec, &prompts, &launches).await;
    let start_command_id: Uuid = est.start.command_id.parse().unwrap();
    assert!(
        est.established_now,
        "actual authenticated Start must hold before persisted native input; facts={:?}",
        est.established_facts
    );
    assert_eq!(est.guard.members().len(), 1);
    assert_eq!((est.launches)(), 1);
    assert!((est.prompts)().is_empty());
    let before = conversation_counts(&est.pool, est.conversation).await;
    assert_eq!(
        before,
        ConversationCounts {
            commands: 1,
            reservations: 1,
            inputs: 0,
            assignments: 0,
            intents: 0,
            start_intents: 1,
            input_events: 0,
            next_seq: 1,
        }
    );
    for cap in [
        CAPABILITY_GO_NATIVE_EXECUTION_V1,
        CAPABILITY_GO_NATIVE_INPUT_READY_V1,
    ] {
        assert!(
            est.hub.registry.has_capability(est.machine_id, cap),
            "live worker must negotiate {cap}"
        );
    }
    let scope = fresh_readiness_scope(&est).await;
    let control = control_for(&est, est.connection);
    heartbeat(&est, est.connection).await;

    let draft = InputDraft::new(NATIVE_INPUT_PROMPT);
    let input_command_id = draft.command.to_string();
    let request = draft.request(est.owner, est.conversation, est.execution, &est.binding);
    let mut tx = est.pool.begin().await.unwrap();
    let outcome = testkit::submit_native_input_in_tx(
        &mut tx,
        &est.hub.registry,
        control,
        &request,
        &LimitsConfig::default(),
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();
    assert!(!outcome.replayed);
    assert_eq!(outcome.submitted.input_id, draft.input);
    assert_eq!(outcome.submitted.command_id, draft.command);
    assert_eq!(outcome.submitted.input_seq, 1);
    assert_eq!(outcome.submitted.state, InputState::Queued);
    assert_eq!(
        outcome.submitted.go_account.as_deref(),
        Some(est.binding.usage_source.as_str())
    );
    assert!(outcome.submitted.go_confirmed);
    let submitted = conversation_counts(&est.pool, est.conversation).await;
    assert_eq!(submitted.commands, before.commands + 1);
    assert_eq!(submitted.reservations, before.reservations + 1);
    assert_eq!(submitted.inputs, before.inputs + 1);
    assert_eq!(submitted.assignments, before.assignments + 1);
    assert_eq!(submitted.intents, before.intents);
    assert_eq!(submitted.start_intents, before.start_intents);
    assert_eq!(submitted.input_events, before.input_events + 1);
    assert_eq!(submitted.next_seq, before.next_seq + 1);

    let command_row: (String, String, i32, Option<Uuid>, i64, Option<Uuid>) = sqlx::query_as(
        "select kind,delivery_state,dispatch_attempt,execution_id,
                    execution_generation,conversation_id
               from commands where id=$1",
    )
    .bind(draft.command)
    .fetch_one(&est.pool)
    .await
    .unwrap();
    assert_eq!(command_row.0, "go_native_input");
    assert_eq!(command_row.1, "native_reserved");
    assert_eq!(command_row.2, 1);
    assert_eq!(command_row.3, Some(est.execution));
    assert_eq!(command_row.4, 1);
    assert_eq!(command_row.5, Some(est.conversation));
    let persisted = stored_native_command(&est.pool, draft.command).await;
    assert!(valid_command(&persisted));
    let expected = draft.expected_command(est.conversation, est.execution, &est.binding);
    assert_eq!(persisted.encode_to_vec(), expected.encode_to_vec());
    assert_eq!(persisted.command_id, input_command_id);

    let reservation: (
        Uuid,
        Vec<u8>,
        Uuid,
        Option<Uuid>,
        bool,
        Option<Uuid>,
        Option<Uuid>,
    ) = sqlx::query_as(
        "select operation_id,binding,conversation_id,input_id,start_anchor,
                    target_command_id,running_command_id
               from go_native_reservations where command_id=$1",
    )
    .bind(draft.command)
    .fetch_one(&est.pool)
    .await
    .unwrap();
    assert_eq!(reservation.0, draft.operation);
    assert_eq!(reservation.1, est.binding.encode_to_vec());
    assert_eq!(reservation.2, est.conversation);
    assert_eq!(reservation.3, Some(draft.input));
    assert!(!reservation.4);
    assert!(reservation.5.is_none());
    assert!(reservation.6.is_none());
    let reservation_auth: (String, Uuid, Uuid, i64, Uuid, Uuid) = sqlx::query_as(
        "select authority_actor,execution_id,machine_id,execution_generation,
                activation_epoch,owner_id
           from go_native_reservations where command_id=$1",
    )
    .bind(draft.command)
    .fetch_one(&est.pool)
    .await
    .unwrap();
    assert_eq!(reservation_auth.0, "owner");
    assert_eq!(reservation_auth.1, est.execution);
    assert_eq!(reservation_auth.2, est.machine_id);
    assert_eq!(reservation_auth.3, 1);
    let activation_epoch = reservation_auth.4;
    assert_eq!(reservation_auth.5, est.owner);

    let assigned = assignment_row(&est.pool, draft.command).await;
    assert_eq!(assigned.state, "assigned");
    assert_eq!(assigned.billing, "paid");
    assert_eq!(assigned.subscription, "opencode");
    assert_eq!(assigned.account, est.binding.usage_source);
    assert_eq!(assigned.harness, est.binding.harness);
    assert_eq!(assigned.owner_id, est.owner);
    assert_eq!(assigned.conversation_id, est.conversation);
    assert_eq!(assigned.completion_seq, None);
    assert_eq!(assigned.transmission_started_at, None);
    assert_eq!(assigned.completed_at, None);
    assert_eq!(assigned.completion_machine_id, Some(est.machine_id));
    assert_eq!(
        assigned.completion_profile_id,
        Some(est.binding.source_profile_id.parse::<Uuid>().unwrap())
    );
    assert_eq!(
        assigned.completion_binding_revision,
        Some(est.binding.source_binding_revision.parse::<Uuid>().unwrap())
    );
    assert_eq!(
        assigned.completion_account_revision,
        Some(est.binding.account_revision)
    );
    assert_eq!(assigned.completion_activation_epoch, Some(activation_epoch));
    assert_eq!(assigned.completion_restore_generation, Some(est.restore));
    assert_eq!(assigned.confirmed_source_pin_id, None);
    assert_eq!(assigned.through_pin_id, None);

    let input = input_row(&est.pool, draft.input).await;
    assert_eq!(input.id, draft.input);
    assert_eq!(input.conversation_id, est.conversation);
    assert_eq!(input.owner_id, est.owner);
    assert_eq!(input.input_seq, 1);
    assert_eq!(input.idempotency_key, draft.key);
    assert_eq!(input.client_idempotency_key, Some(draft.key.clone()));
    assert_eq!(
        input.content.0,
        serde_json::json!([{"type": "text", "text": NATIVE_INPUT_PROMPT}])
    );
    assert_eq!(input.state, "queued");
    assert_eq!(input.command_id, draft.command);
    assert!(!input.cancel_requested);
    assert!(!input.service_note);
    assert!(input.owner_authored);
    assert!(input.direct_owner_input);
    assert!(input.origin.is_none());
    assert!(input.retry_of.is_none());
    assert!(input.reject_reason.is_none());
    let head: Option<(Uuid, Uuid)> = sqlx::query_as(
        "select id,command_id from inputs
          where conversation_id=$1 and state='queued' and quota_wake_revoked_at is null
          order by input_seq limit 1",
    )
    .bind(est.conversation)
    .fetch_optional(&est.pool)
    .await
    .unwrap();
    assert_eq!(head, Some((draft.input, draft.command)));
    assert_eq!(
        slot(&est.pool, est.conversation).await,
        ("free".into(), None, None)
    );
    assert_eq!(
        workload(&est.pool, est.owner, &est.binding).await,
        TurnWorkload {
            active_paid: 1,
            awaiting_reflection_paid: 0,
            free: 0,
            uncertain_paid: 0,
        }
    );
    let input_image = operation_image(&est.pool, draft.command).await;

    let mut tx = est.pool.begin().await.unwrap();
    let replayed = testkit::submit_native_input_in_tx(
        &mut tx,
        &est.hub.registry,
        control_for(&est, est.connection),
        &request,
        &LimitsConfig::default(),
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();
    assert!(replayed.replayed);
    assert_eq!(replayed.submitted, outcome.submitted);
    assert_eq!(
        conversation_counts(&est.pool, est.conversation).await,
        submitted
    );
    assert_eq!(operation_image(&est.pool, draft.command).await, input_image);
    assert_eq!(assignment_row(&est.pool, draft.command).await, assigned);
    assert_eq!(input_row(&est.pool, draft.input).await, input);
    assert!((est.prompts)().is_empty());

    let conflict = InputDraft {
        operation: Uuid::now_v7(),
        command: Uuid::now_v7(),
        input: Uuid::now_v7(),
        key: draft.key.clone(),
        content: vec![InputContentBlock::Text {
            text: "changed native hub input".into(),
        }],
        received: draft.received,
        correlation: Uuid::now_v7(),
    };
    let conflict_request =
        conflict.request(est.owner, est.conversation, est.execution, &est.binding);
    let mut tx = est.pool.begin().await.unwrap();
    let error = testkit::submit_native_input_in_tx(
        &mut tx,
        &est.hub.registry,
        control_for(&est, est.connection),
        &conflict_request,
        &LimitsConfig::default(),
    )
    .await;
    assert!(matches!(error, Err(testkit::NativeInputError::Conflict)));
    tx.rollback().await.unwrap();
    assert_eq!(
        conversation_counts(&est.pool, est.conversation).await,
        submitted
    );
    assert_eq!(operation_image(&est.pool, draft.command).await, input_image);
    assert!((est.prompts)().is_empty());

    let key = testkit::NativeOperationKey {
        conversation: est.conversation,
        operation_id: draft.operation,
        command: &persisted,
    };
    let mut tx = est.pool.begin().await.unwrap();
    let eligible = testkit::check_native_reserved_eligibility_in_tx(
        &mut tx,
        &est.hub.registry,
        control,
        key,
        &LimitsConfig::default(),
    )
    .await
    .unwrap()
    .expect("exact native input is eligible");
    tx.rollback().await.unwrap();
    assert_eq!(eligible.scope.owner, scope.owner);
    assert_eq!(eligible.scope.machine, scope.machine);
    assert_eq!(eligible.scope.connection, scope.connection);
    assert_eq!(eligible.scope.restore, scope.restore);
    assert_eq!(eligible.scope.incarnation, control.incarnation());
    assert_eq!(eligible.scope.report_generation, scope.report_generation);
    let mut tx = est.pool.begin().await.unwrap();
    let authority = testkit::revalidate_native_authority_in_tx(
        &mut tx,
        &est.hub.registry,
        control,
        key,
        &LimitsConfig::default(),
    )
    .await
    .unwrap();
    tx.rollback().await.unwrap();
    assert!(authority, "direct owner authority must remain valid");

    let target = ReadinessTarget {
        scope,
        conversation: est.conversation,
        operation: draft.operation,
        execution: est.execution,
        generation: 1,
        command: draft.command,
        attempt: 1,
    };
    let obsolete = probe(&est.hub, &est.credential, target, &persisted)
        .await
        .unwrap();
    assert!(obsolete.is_current());
    let cancelled = probe(&est.hub, &est.credential, target, &persisted)
        .await
        .unwrap();
    assert!(cancelled.is_current());
    assert!(!obsolete.is_current());
    assert_eq!(
        obsolete.enqueue_test_input(draft.operation, &est.credential, persisted.clone()),
        Err(StaleScope)
    );
    assert_eq!(
        conversation_counts(&est.pool, est.conversation).await,
        submitted
    );
    let blocked = est.hub.faults.pause_next(Point::BeforeCommandSend);
    cancelled
        .enqueue_test_input(draft.operation, &est.credential, persisted.clone())
        .unwrap();
    let resume = timeout(WAIT, blocked).await.unwrap().unwrap();
    cancelled.cancel();
    resume.send(()).unwrap();
    heartbeat(&est, est.connection).await;
    assert!(!cancelled.is_current());
    assert!((est.prompts)().is_empty());
    assert_eq!((est.launches)(), 1);
    assert_eq!(est.guard.members().len(), 1);
    assert_eq!(
        conversation_counts(&est.pool, est.conversation).await,
        submitted
    );
    assert_eq!(operation_image(&est.pool, draft.command).await, input_image);
    assert_eq!(
        slot(&est.pool, est.conversation).await,
        ("free".into(), None, None)
    );
    assert_eq!(input_row(&est.pool, draft.input).await, input);
    assert!(facts(&est.pool, draft.command).await.is_empty());
    assert!(input_facts(&est.pool, draft.command).await.is_empty());
    let intents: i64 =
        sqlx::query_scalar("select count(*) from go_native_transfer_intents where command_id=$1")
            .bind(draft.command)
            .fetch_one(&est.pool)
            .await
            .unwrap();
    assert_eq!(intents, 0);
    assert_eq!(input_record_counts(&est.hub, &input_command_id), (0, 0));
    let state_events: i64 = sqlx::query_scalar(
        "select count(*) from events where conversation_id=$1
          and kind in ('input_queued','input_state_changed')
          and payload->>'input_id'=$2 and payload->>'state'<>'queued'",
    )
    .bind(est.conversation)
    .bind(draft.input.to_string())
    .fetch_one(&est.pool)
    .await
    .unwrap();
    assert_eq!(
        state_events, 0,
        "cancelled or obsolete Ready must not issue or charge"
    );

    let winning = probe(&est.hub, &est.credential, target, &persisted)
        .await
        .unwrap();
    assert!(winning.is_current());
    let issue_control = control_for(&est, est.connection);
    let mut tx = est.pool.begin().await.unwrap();
    let eligible = testkit::check_native_reserved_eligibility_in_tx(
        &mut tx,
        &est.hub.registry,
        issue_control,
        key,
        &LimitsConfig::default(),
    )
    .await
    .unwrap()
    .expect("native input remains eligible after probes");
    tx.rollback().await.unwrap();
    assert_eq!(eligible.scope.connection, target.scope.connection);
    assert_eq!(eligible.scope.incarnation, issue_control.incarnation());
    assert_eq!(
        eligible.scope.report_generation,
        target.scope.report_generation
    );
    assert_eq!(eligible.scope.restore, target.scope.restore);

    let issuance_id = Uuid::now_v7();
    let mut tx = est.pool.begin().await.unwrap();
    let issued = testkit::materialize_native_input_issue_in_tx(
        &mut tx,
        &est.hub.registry,
        issue_control,
        key,
        issuance_id,
        &LimitsConfig::default(),
    )
    .await
    .unwrap();
    assert_eq!(issued, Some(testkit::NativeIssueOutcome::Issued));
    tx.commit().await.unwrap();
    let intent: (Uuid, i32, Uuid, Uuid, String, Uuid, Uuid) = sqlx::query_as(
        "select issuance_id,dispatch_attempt,connection_id,control_incarnation,
                report_generation::text,restore_generation,source_profile_id
           from go_native_transfer_intents where command_id=$1",
    )
    .bind(draft.command)
    .fetch_one(&est.pool)
    .await
    .unwrap();
    assert_eq!(
        intent,
        (
            issuance_id,
            1,
            target.scope.connection,
            issue_control.incarnation(),
            target.scope.report_generation.to_string(),
            est.restore,
            est.binding.source_profile_id.parse::<Uuid>().unwrap(),
        )
    );
    assert_eq!(
        slot(&est.pool, est.conversation).await,
        ("dispatching".into(), Some(draft.input), Some(1))
    );
    let dispatched = input_row(&est.pool, draft.input).await;
    assert_eq!(dispatched.state, "dispatched");
    let dispatched_events: i64 = sqlx::query_scalar(
        "select count(*) from events where conversation_id=$1 and kind='input_state_changed'
          and payload->>'input_id'=$2 and payload->>'state'='dispatched'",
    )
    .bind(est.conversation)
    .bind(draft.input.to_string())
    .fetch_one(&est.pool)
    .await
    .unwrap();
    assert_eq!(dispatched_events, 1);
    let issued_counts = conversation_counts(&est.pool, est.conversation).await;
    assert_eq!(
        issued_counts,
        ConversationCounts {
            commands: submitted.commands,
            reservations: submitted.reservations,
            inputs: submitted.inputs,
            assignments: submitted.assignments,
            intents: 1,
            start_intents: 1,
            input_events: submitted.input_events + 1,
            next_seq: submitted.next_seq,
        }
    );
    assert_eq!(assignment_row(&est.pool, draft.command).await, assigned);
    assert_eq!(
        workload(&est.pool, est.owner, &est.binding).await,
        TurnWorkload {
            active_paid: 1,
            awaiting_reflection_paid: 0,
            free: 0,
            uncertain_paid: 0,
        }
    );
    let image_after_issue = operation_image(&est.pool, draft.command).await;
    assert_ne!(image_after_issue, input_image);

    let mut tx = est.pool.begin().await.unwrap();
    let replay_issue = testkit::materialize_native_input_issue_in_tx(
        &mut tx,
        &est.hub.registry,
        issue_control,
        key,
        issuance_id,
        &LimitsConfig::default(),
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();
    assert_eq!(
        replay_issue,
        Some(testkit::NativeIssueOutcome::AlreadyIssued)
    );
    assert_eq!(
        conversation_counts(&est.pool, est.conversation).await,
        issued_counts
    );
    assert_eq!(
        operation_image(&est.pool, draft.command).await,
        image_after_issue
    );
    let mut tx = est.pool.begin().await.unwrap();
    let second_issue = testkit::materialize_native_input_issue_in_tx(
        &mut tx,
        &est.hub.registry,
        issue_control,
        key,
        Uuid::now_v7(),
        &LimitsConfig::default(),
    )
    .await
    .unwrap();
    tx.rollback().await.unwrap();
    assert_eq!(second_issue, None);
    assert_eq!(
        conversation_counts(&est.pool, est.conversation).await,
        issued_counts
    );
    assert_eq!(
        operation_image(&est.pool, draft.command).await,
        image_after_issue
    );
    assert!(winning.is_current());

    winning
        .enqueue_test_input(draft.operation, &est.credential, persisted.clone())
        .unwrap();
    assert!(!winning.is_current());
    assert_eq!(
        winning.enqueue_test_input(draft.operation, &est.credential, persisted.clone()),
        Err(StaleScope)
    );

    let completed_facts = wait_input_completed(&est, &draft).await;
    assert_eq!((est.prompts)(), vec![NATIVE_INPUT_PROMPT.to_owned()]);
    assert_eq!((est.launches)(), 1);
    assert_eq!(est.guard.members().len(), 1);

    let journal_facts = facts(&est.pool, draft.command).await;
    let input_facts_final = input_facts(&est.pool, draft.command).await;
    assert_eq!(
        journal_facts.len(),
        1,
        "unexpected native input facts: {journal_facts:?}"
    );
    assert_eq!(journal_facts[0].0, "stored");
    assert_eq!(journal_facts[0].1, est.cj_journal);
    let stored_seq = journal_facts[0].2;
    let start_stored_seq = est
        .established_facts
        .iter()
        .find_map(|(fact, _, seq)| (fact == "stored").then_some(*seq))
        .expect("Start stored fact");
    let start_running_seq = est
        .established_facts
        .iter()
        .find_map(|(fact, _, seq)| (fact == "running").then_some(*seq))
        .expect("Start running fact");
    assert!(stored_seq > start_stored_seq);
    assert_eq!(input_facts_final, completed_facts);
    assert_eq!(input_facts_final.len(), 3);
    let names: Vec<_> = input_facts_final
        .iter()
        .map(|(fact, _, _)| fact.as_str())
        .collect();
    assert_eq!(names, ["transmission", "accepted", "finished"]);
    for (_, journal, _) in &input_facts_final {
        assert_eq!(*journal, est.sj_journal);
    }
    let transmission_seq = input_facts_final[0].2;
    let accepted_seq = input_facts_final[1].2;
    let finished_seq = input_facts_final[2].2;
    assert!(transmission_seq > start_running_seq);
    assert!(transmission_seq < accepted_seq);
    assert!(accepted_seq < finished_seq);

    let cj_name = est.cj_journal.to_string();
    let sj_name = est.sj_journal.to_string();
    let stored_record = record_at(&est.hub, &cj_name, u64::try_from(stored_seq).unwrap())
        .expect("authenticated CJ record for stored input");
    assert_eq!(
        stored_record.stored_command,
        Some((input_command_id.clone(), 1))
    );
    assert!(acknowledged(&est.hub, &cj_name, stored_seq));
    let transmission_record =
        record_at(&est.hub, &sj_name, u64::try_from(transmission_seq).unwrap())
            .expect("authenticated SJ transmission record");
    assert_eq!(
        transmission_record.sj_fact,
        Some(SjFact::TransmissionStarted(input_command_id.clone(), 1))
    );
    assert_eq!(
        transmission_record.kind,
        Some(std::mem::discriminant(&Body::TransmissionStarted(
            Default::default()
        )))
    );
    assert!(acknowledged(&est.hub, &sj_name, transmission_seq));
    for (seq, body) in [
        (accepted_seq, Body::InputAccepted(Default::default())),
        (finished_seq, Body::RunFinished(Default::default())),
    ] {
        let record = record_at(&est.hub, &sj_name, u64::try_from(seq).unwrap())
            .expect("authenticated SJ record for native input");
        assert_eq!(record.kind, Some(std::mem::discriminant(&body)));
        assert!(acknowledged(&est.hub, &sj_name, seq));
    }
    assert_eq!(input_record_counts(&est.hub, &input_command_id), (1, 1));

    let cj_cursor = cursor_row(&est.pool, est.machine_id, est.cj_journal)
        .await
        .expect("CJ cursor");
    assert_eq!(cj_cursor.0, "cj");
    assert!(cj_cursor.1 >= stored_seq);
    assert!(!cj_cursor.3 && !cj_cursor.4);
    let sj_cursor = cursor_row(&est.pool, est.machine_id, est.sj_journal)
        .await
        .expect("SJ cursor");
    assert_eq!(sj_cursor.0, "sj");
    assert_eq!(sj_cursor.2, Some(est.execution));
    assert!(sj_cursor.1 >= finished_seq);
    assert!(!sj_cursor.3 && !sj_cursor.4);
    let losses: Vec<(Uuid, i64, i64)> = sqlx::query_as(
        "select journal_id,last_intact_seq,committed_seq from journal_losses
          where journal_id in ($1,$2)",
    )
    .bind(est.cj_journal)
    .bind(est.sj_journal)
    .fetch_all(&est.pool)
    .await
    .unwrap();
    assert!(
        losses.iter().all(|(_, last, committed)| last >= committed),
        "actual journal loss behind cursor: {losses:?}"
    );
    let stops: i64 =
        sqlx::query_scalar("select count(*) from journal_stops where journal_id in ($1,$2)")
            .bind(est.cj_journal)
            .bind(est.sj_journal)
            .fetch_one(&est.pool)
            .await
            .unwrap();
    assert_eq!(stops, 0);

    let completed_input = input_row(&est.pool, draft.input).await;
    assert_eq!(completed_input.state, "accepted");
    assert_eq!(completed_input.command_id, draft.command);
    assert!(!completed_input.cancel_requested);
    assert!(!completed_input.service_note);
    assert!(completed_input.owner_authored);
    assert!(completed_input.direct_owner_input);
    assert!(completed_input.origin.is_none());
    assert!(completed_input.retry_of.is_none());
    let input_times: (bool, bool, bool) = sqlx::query_as(
        "select transmitted_machine_ms is not null, agent_confirmed_machine_ms is not null,
                feed_seq is not null
           from inputs where id=$1",
    )
    .bind(draft.input)
    .fetch_one(&est.pool)
    .await
    .unwrap();
    assert_eq!(input_times, (true, true, true));
    let state_events: Vec<String> = sqlx::query_scalar(
        "select payload->>'state' from events
          where conversation_id=$1 and kind in ('input_queued','input_state_changed')
            and payload->>'input_id'=$2 order by scope_seq",
    )
    .bind(est.conversation)
    .bind(draft.input.to_string())
    .fetch_all(&est.pool)
    .await
    .unwrap();
    assert_eq!(
        state_events
            .iter()
            .filter(|state| state.as_str() == "queued")
            .count(),
        1
    );
    assert_eq!(
        state_events
            .iter()
            .filter(|state| state.as_str() == "dispatched")
            .count(),
        1
    );
    assert_eq!(
        state_events
            .iter()
            .filter(|state| state.as_str() == "transmitting")
            .count(),
        1
    );
    assert_eq!(
        state_events
            .iter()
            .filter(|state| state.as_str() == "accepted")
            .count(),
        1
    );
    assert!(
        state_events
            .iter()
            .filter(|state| state.as_str() == "on_machine")
            .count()
            <= 1
    );
    for state in &state_events {
        assert!(
            matches!(
                state.as_str(),
                "queued" | "dispatched" | "on_machine" | "transmitting" | "accepted"
            ),
            "unexpected native input state event: {state}"
        );
    }

    let completed = assignment_row(&est.pool, draft.command).await;
    assert_eq!(completed.state, "completed");
    assert_eq!(completed.billing, "paid");
    assert_eq!(completed.subscription, "opencode");
    assert_eq!(completed.account, est.binding.usage_source);
    assert_eq!(completed.harness, est.binding.harness);
    assert_eq!(completed.owner_id, est.owner);
    assert_eq!(completed.conversation_id, est.conversation);
    assert_eq!(completed.completion_seq, Some(1));
    assert!(completed.transmission_started_at.is_some());
    assert!(completed.completed_at.is_some());
    assert_eq!(completed.completion_machine_id, Some(est.machine_id));
    assert_eq!(
        completed.completion_profile_id,
        Some(est.binding.source_profile_id.parse::<Uuid>().unwrap())
    );
    assert_eq!(
        completed.completion_binding_revision,
        Some(est.binding.source_binding_revision.parse::<Uuid>().unwrap())
    );
    assert_eq!(
        completed.completion_account_revision,
        Some(est.binding.account_revision)
    );
    assert_eq!(
        completed.completion_activation_epoch,
        Some(activation_epoch)
    );
    assert_eq!(completed.completion_restore_generation, Some(est.restore));
    assert_eq!(completed.confirmed_source_pin_id, None);
    assert_eq!(completed.through_pin_id, None);

    let run_rows = runs_for_conversation(&est.pool, est.conversation).await;
    assert_eq!(
        run_rows,
        vec![(
            draft.command,
            est.execution,
            est.conversation,
            Some("completed".to_owned()),
            true,
            1,
            false
        )]
    );
    let finished_events: i64 = sqlx::query_scalar(
        "select count(*) from events where conversation_id=$1 and kind='run_finished'
          and payload->>'input_command_id'=$2",
    )
    .bind(est.conversation)
    .bind(input_command_id.clone())
    .fetch_one(&est.pool)
    .await
    .unwrap();
    assert_eq!(finished_events, 1);
    assert_eq!(
        slot(&est.pool, est.conversation).await,
        ("free".into(), None, None)
    );
    let queue: (bool, bool, bool) = sqlx::query_as(
        "select closed, pause_reasons = '[]'::jsonb, hold_reasons = '[]'::jsonb
           from queue_state where conversation_id=$1",
    )
    .bind(est.conversation)
    .fetch_one(&est.pool)
    .await
    .unwrap();
    assert_eq!(queue, (false, true, true));
    assert_eq!(
        operation_image(&est.pool, draft.command).await,
        image_after_issue
    );

    let awaiting = workload(&est.pool, est.owner, &est.binding).await;
    assert_eq!(
        awaiting,
        TurnWorkload {
            active_paid: 0,
            awaiting_reflection_paid: 1,
            free: 0,
            uncertain_paid: 0,
        }
    );
    let poll_before = load_poll_state(&est.pool, est.owner, &est.binding).await;
    assert_eq!(poll_before.completion_seq, 1);
    assert_eq!(poll_before.covered_completion_seq, 0);
    assert!(poll_before.outstanding.is_none());
    assert_eq!(poll_before.latest_attempt, 1);
    assert_eq!(poll_before.last_success_attempt, Some(1));
    assert!(poll_before.pending_refresh);
    let poll_after = publish_named_poll(
        &est.pool,
        est.owner,
        est.machine_id,
        est.connection,
        est.restore,
        &est.binding,
        [5, 25, 55],
    )
    .await;
    assert_eq!(poll_after.completion_boundary, 1);
    assert_eq!(poll_after.attempt, 2);
    assert_eq!(poll_after.machine_id, est.machine_id);
    assert_eq!(poll_after.connection_id, est.connection);
    assert_eq!(
        poll_after.profile_id.to_string(),
        est.binding.source_profile_id
    );
    assert_eq!(
        poll_after.binding_revision.to_string(),
        est.binding.source_binding_revision
    );
    let poll_retired = load_poll_state(&est.pool, est.owner, &est.binding).await;
    assert_eq!(poll_retired.completion_seq, 1);
    assert_eq!(poll_retired.covered_completion_seq, 1);
    assert!(poll_retired.outstanding.is_none());
    assert_eq!(poll_retired.last_success_attempt, Some(2));
    assert_eq!(
        workload(&est.pool, est.owner, &est.binding).await,
        TurnWorkload {
            active_paid: 0,
            awaiting_reflection_paid: 0,
            free: 0,
            uncertain_paid: 0,
        }
    );
    let poll_again = publish_named_poll(
        &est.pool,
        est.owner,
        est.machine_id,
        est.connection,
        est.restore,
        &est.binding,
        [5, 25, 55],
    )
    .await;
    assert_eq!(poll_again.completion_boundary, 1);
    assert_eq!(poll_again.attempt, 3);
    let poll_settled = load_poll_state(&est.pool, est.owner, &est.binding).await;
    assert_eq!(poll_settled.completion_seq, 1);
    assert_eq!(poll_settled.covered_completion_seq, 1);
    assert!(poll_settled.outstanding.is_none());
    assert_eq!(poll_settled.last_success_attempt, Some(3));
    assert_eq!(
        workload(&est.pool, est.owner, &est.binding).await,
        TurnWorkload {
            active_paid: 0,
            awaiting_reflection_paid: 0,
            free: 0,
            uncertain_paid: 0,
        }
    );

    let settled_counts = conversation_counts(&est.pool, est.conversation).await;
    let settled_input_facts = input_facts(&est.pool, draft.command).await;
    let settled_journal_facts = facts(&est.pool, draft.command).await;
    let settled_input_image = operation_image(&est.pool, draft.command).await;
    let settled_start_image = operation_image(&est.pool, start_command_id);
    assert_eq!(settled_input_image, image_after_issue);
    assert_eq!(settled_start_image, est.image);
    let settled_cursors = (
        cursor_row(&est.pool, est.machine_id, est.cj_journal).await,
        cursor_row(&est.pool, est.machine_id, est.sj_journal).await,
    );
    let settled_load = workload(&est.pool, est.owner, &est.binding).await;
    let settled_poll = load_poll_state(&est.pool, est.owner, &est.binding).await;
    let settled_assignment = assignment_row(&est.pool, draft.command).await;
    let settled_input = input_row(&est.pool, draft.input).await;
    let settled_runs = runs_for_conversation(&est.pool, est.conversation).await;
    let settled_prompts = (est.prompts)();
    let settled_launches = (est.launches)();
    let supervisors_before = est.guard.members();
    assert_eq!(settled_prompts, vec![NATIVE_INPUT_PROMPT.to_owned()]);
    assert_eq!(settled_launches, 1);
    assert_eq!(supervisors_before.len(), 1);

    est.hub.faults.fail_control(tonic::Code::Unavailable);
    until(
        "worker control reconnected after native input finish",
        async || {
            est.hub
                .registry
                .session_info(est.machine_id)
                .is_some_and(|info| info.connection_id != est.connection)
        },
    )
    .await;
    let (reconnected, _) = wait_live_catalog(
        &est.hub,
        &est.pool,
        est.owner,
        est.machine_id,
        est.restore,
        &est.binding,
        "reconnected native profile after input finish",
    )
    .await;
    assert_ne!(reconnected, est.connection);
    wait_live(&mut est.state, "reconnected worker live after input finish").await;
    heartbeat(&est, reconnected).await;
    assert_eq!((est.prompts)(), settled_prompts);
    assert_eq!((est.launches)(), settled_launches);
    assert_eq!(est.guard.members(), supervisors_before);
    assert_eq!(
        conversation_counts(&est.pool, est.conversation).await,
        settled_counts
    );
    assert_eq!(
        operation_image(&est.pool, draft.command).await,
        settled_input_image
    );
    assert_eq!(
        operation_image(&est.pool, start_command_id),
        settled_start_image
    );
    assert_eq!(facts(&est.pool, draft.command).await, settled_journal_facts);
    assert_eq!(facts(&est.pool, start_command_id), est.established_facts);
    assert_eq!(
        input_facts(&est.pool, draft.command).await,
        settled_input_facts
    );
    assert_eq!(
        cursor_row(&est.pool, est.machine_id, est.cj_journal).await,
        settled_cursors.0
    );
    assert_eq!(
        cursor_row(&est.pool, est.machine_id, est.sj_journal).await,
        settled_cursors.1
    );
    assert_eq!(
        assignment_row(&est.pool, draft.command).await,
        settled_assignment
    );
    assert_eq!(input_row(&est.pool, draft.input).await, settled_input);
    assert_eq!(
        workload(&est.pool, est.owner, &est.binding).await,
        settled_load
    );
    assert_eq!(
        load_poll_state(&est.pool, est.owner, &est.binding).await,
        settled_poll
    );
    assert_eq!(
        slot(&est.pool, est.conversation).await,
        ("free".into(), None, None)
    );
    assert_eq!(
        runs_for_conversation(&est.pool, est.conversation).await,
        settled_runs
    );

    let stop = Command {
        command_id: Uuid::now_v7().to_string(),
        dispatch_attempt: 1,
        execution_id: est.execution.to_string(),
        execution_generation: 1,
        kind: Some(Kind::StopExecution(StopExecution { force: true })),
    };
    est.hub
        .registry
        .command_sender(est.machine_id)
        .unwrap()
        .try_send(frame(stop))
        .unwrap();
    until("Stop committed and supervisor exited", async || {
        if !est.guard.members().is_empty() {
            return false;
        }
        sqlx::query_scalar::<_, bool>(
            "select exists(select 1 from journal_cursors j
              join executions e on e.id=j.execution_id
             where e.id=$1 and j.journal_id=$2 and j.closed and e.state='stopped')",
        )
        .bind(est.execution)
        .bind(est.sj_journal)
        .fetch_one(&est.pool)
        .await
        .unwrap()
    })
    .await;
    let stopped_cursor = cursor_row(&est.pool, est.machine_id, est.sj_journal)
        .await
        .expect("stopped SJ cursor");
    assert!(stopped_cursor.3, "SJ journal must be closed after Stop");
    let execution_state: String = sqlx::query_scalar("select state from executions where id=$1")
        .bind(est.execution)
        .fetch_one(&est.pool)
        .await
        .unwrap();
    assert_eq!(execution_state, "stopped");
    assert_eq!(
        assignment_row(&est.pool, draft.command).await,
        settled_assignment
    );
    assert_eq!(input_row(&est.pool, draft.input).await, settled_input);
    assert_eq!(
        slot(&est.pool, est.conversation).await,
        ("free".into(), None, None)
    );
    assert_eq!(
        workload(&est.pool, est.owner, &est.binding).await,
        settled_load
    );
    assert_eq!(
        runs_for_conversation(&est.pool, est.conversation).await,
        settled_runs
    );
    assert_eq!(facts(&est.pool, draft.command).await, settled_journal_facts);
    assert_eq!(
        input_facts(&est.pool, draft.command).await,
        settled_input_facts
    );
    assert_eq!((est.prompts)(), settled_prompts);
    assert_eq!((est.launches)(), settled_launches);
    assert!(est.guard.members().is_empty());

    let Established {
        hub,
        pool,
        config,
        guard,
        secrets: _secrets,
        owner: _,
        machine_id: _,
        credential: _,
        binding: _,
        conversation: _,
        execution,
        start,
        start_operation: _,
        cj_journal: _,
        sj_journal: _,
        restore: _,
        connection: _,
        control_now: _,
        established_now: _,
        established_facts: _,
        loss_checkpoints: _,
        image: _,
        session: _,
        shutdown,
        state: _state,
        task,
        prompts,
        launches,
    } = est;
    stop_worker(shutdown, task).await;
    assert!(guard.members().is_empty());
    assert_eq!(launches(), 1);
    assert_eq!(prompts(), vec![NATIVE_INPUT_PROMPT.to_owned()]);
    let store = WorkerStore::open(&config.data_dir).unwrap();
    let ownership = store
        .ownership()
        .get(execution)
        .expect("durable ownership record");
    assert_eq!(ownership.phase, OwnershipPhase::Released as i32);
    let start_receipt = store
        .command_state(&start.command_id)
        .unwrap()
        .expect("durable Start receipt");
    assert_eq!(start_receipt.attempt, start.dispatch_attempt);
    assert_eq!(start_receipt.class, ReceiptClass::Stored);
    let input_receipt = store
        .command_state(&input_command_id)
        .unwrap()
        .expect("durable native input receipt");
    assert_eq!(input_receipt.attempt, persisted.dispatch_attempt);
    assert_eq!(input_receipt.class, ReceiptClass::Stored);
    assert!(
        input_receipt.transmitted,
        "native input must be durably stored and transmitted by the worker"
    );
    drop(store);
    hub.shutdown.send(()).unwrap();
    timeout(WAIT, hub.join).await.unwrap().unwrap().unwrap();
    assert!(guard.members().is_empty());
    assert_eq!(launches(), 1);
    assert_eq!(prompts(), vec![NATIVE_INPUT_PROMPT.to_owned()]);
}
