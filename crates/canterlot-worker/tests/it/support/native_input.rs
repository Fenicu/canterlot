//! Внешний стенд ввода. В сценариях повтора двойник запускает сопровождение
//! до подключения к хабу. Для сверки запуск проходит по исходному Control.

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
    fault_injection::{Point, SjFact},
    go_declarations::{self, NativeCatalogCandidate},
    go_native_approval::{self as approval, Outcome},
    go_policy,
    go_usage::{
        self, AuthenticatedConnection, PollReplyTrust, PollStart, PollStartRequest,
        PublishedSnapshot, RecordedPollReply,
    },
    machines,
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

#[path = "native_input_http.rs"]
mod http;

#[path = "native_input_flow.rs"]
mod flow;
use flow::delegate;
pub use flow::{InputPath, exercise_native_input};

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

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum StartPath {
    Replay,
    Original,
    Reconcile,
    Http,
    HttpFree,
    HttpFreeSnapshot,
    HttpRecovery,
    Delegate { free: bool },
    Schedule { free: bool },
    HttpReconcile,
}

impl StartPath {
    fn reconciles(self) -> bool {
        matches!(self, Self::Reconcile | Self::HttpReconcile)
    }
}

fn spawn_registered_worker(
    path: StartPath,
    config: WorkerConfig,
    root: &Path,
    session: Option<SessionProbe>,
    inbox: Option<StoreProbe>,
) -> (
    watch::Sender<bool>,
    watch::Receiver<SessionState>,
    tokio::task::JoinHandle<Result<(), WorkerError>>,
) {
    let store = WorkerStore::open(&config.data_dir).unwrap();
    let store = match inbox {
        Some(probe) => store.with_probe(probe),
        None => store,
    };
    let mut worker = Worker::new(config, store)
        .with_runtime_dir(root.join("rt"))
        .with_go_catalog_source(Arc::new(UnsupportedCatalogDiscovery))
        .with_release_gates(ReleaseGates::tests_with_native_input_and_catalog());
    if path == StartPath::HttpRecovery {
        worker = worker
            .with_release_gates(ReleaseGates::tests_with_native_and_direct_poll())
            .with_catalog_retry_delays(vec![ms(350)])
            .with_native_refresh_for_tests(Duration::from_secs(4))
            .with_limits_source(Arc::new(canterlot_worker::machine::limits::NoLimitsSource));
    }
    if path.reconciles() {
        worker = worker.with_input_reconciliation_for_tests();
    }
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
        // Оба профиля стенда входят в одно поколение. Позднее разрешение
        // личности соседнего профиля заменит даже уже готовую запись цели.
        let Some((scope, catalog)) =
            hub.registry
                .test_readiness_scope(owner, machine_id, info.connection_id, restore)
        else {
            return false;
        };
        if !catalog.pending_profiles.is_empty() {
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
        let matches = hub
            .registry
            .test_readiness_scope(owner, machine_id, info.connection_id, restore)
            .is_some_and(|(current, _)| current == scope)
            && candidate.harness == pin.harness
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

async fn activate_pair(pool: &PgPool, owner: Uuid, machine_id: Uuid, account: &str) {
    sqlx::query(
        "insert into quota_pair_lifecycle
           (owner_id,provider,account,mode,origin,converted_at,confirmation_id,polling_machine_id)
         values ($1,'opencode',$2,'named','fresh',clock_timestamp(),$3,$4)",
    )
    .bind(owner)
    .bind(account)
    .bind(Uuid::now_v7())
    .bind(machine_id)
    .execute(pool)
    .await
    .unwrap();
}

async fn seed_paid_usage(
    pool: &PgPool,
    owner: Uuid,
    machine_id: Uuid,
    connection_id: Uuid,
    restore: Uuid,
    binding: &GoNativeExecutionBinding,
) {
    // Синтетические пороги и стоимость хода совпадают с хабовыми фикстурами.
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
    delegate: Option<Box<delegate::Spawn>>,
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

enum StartDelivery {
    Replay {
        original: Box<Command>,
        issuance: Uuid,
    },
    Owner(Box<testkit::NativeStartTicket>),
    Enqueued,
}

// Только повтор воспроизводит заранее записанный запуск с известным
// идентификатором исполнения и раздельной фиксацией намерения.
async fn reserve_replay(
    pool: &PgPool,
    hub: &TestHub,
    scope: approval::Scope,
    operation: Uuid,
    binding: &GoNativeExecutionBinding,
    spec: &StartSpec,
    prompts: &dyn Fn() -> Vec<String>,
) -> (Uuid, Command, Uuid) {
    let owner = scope.owner;
    let machine_id = scope.machine;
    let control = approval::ExecutionControl::capture(&hub.registry, scope).unwrap();
    let conversation = testkit::seed_conversation(pool, owner, machine_id).await;
    // Предварительная проверка ввода сверяет настройки чата с исходным
    // запуском даже после переподключения. В старом журнале OpenCode усилие пустое.
    let effort = if binding.harness == "pi" {
        spec.effort.as_str()
    } else {
        ""
    };
    sqlx::query(
        "update conversations set harness=$2, model=$3, workdir=$4,
                effort=$5, permission_mode=$6, instruction_profile='clean' where id=$1",
    )
    .bind(conversation)
    .bind(&binding.harness)
    .bind(&binding.model)
    .bind(spec.workdir.to_str().unwrap())
    .bind(effort)
    .bind(&spec.permission_mode)
    .execute(pool)
    .await
    .unwrap();
    let execution = spec.execution_id;
    sqlx::query(
        "insert into executions(id,conversation_id,generation,state) values($1,$2,1,'created')",
    )
    .bind(execution)
    .bind(conversation)
    .execute(pool)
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
                effort: effort.to_owned(),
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
    let key = testkit::NativeOperationKey {
        conversation,
        operation_id: operation,
        command: &start,
    };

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
            .fetch_one(pool)
            .await
            .unwrap();
    assert!(!unapproved_exists);
    assert!((prompts)().is_empty());

    assert_eq!(
        approval::ExecutionControl::capture(&hub.registry, scope),
        Some(control)
    );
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
    assert!(!established(pool, hub, control, key).await);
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
    (conversation, start, issuance_id)
}

async fn reserve_owner_start(
    pool: &PgPool,
    hub: &TestHub,
    request: &testkit::NativeStartRequest<'_>,
) -> testkit::NativeStartTicket {
    let limits = LimitsConfig::default();
    let reserve = async |gates, choice: &testkit::NativeStartRequest<'_>| {
        testkit::reserve_native_start(pool, &hub.registry, gates, choice, &limits)
            .await
            .unwrap()
    };
    let enabled = ReleaseGates::tests_with_go_native_execution();
    assert!(
        reserve(ReleaseGates::tests_without_go_native_execution(), request)
            .await
            .is_none()
    );
    let unapproved = testkit::NativeStartRequest {
        approval_request_id: Uuid::now_v7(),
        ..*request
    };
    assert!(reserve(enabled, &unapproved).await.is_none());
    let ticket = reserve(enabled, request)
        .await
        .expect("approved owner Start");
    assert!(reserve(enabled, request).await.is_none());
    assert_eq!(ticket.execution().generation, 1);
    ticket
}

fn assert_single_start(
    faults: &canterlot_hub::fault_injection::Faults,
    start: &Command,
    connection: Uuid,
) {
    let kind = start.kind.as_ref().map(std::mem::discriminant);
    let sent: Vec<_> = faults
        .commands()
        .into_iter()
        .filter(|trace| trace.kind == kind || trace.command_id == start.command_id)
        .collect();
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].kind, kind);
    assert_eq!(sent[0].command_id, start.command_id);
    assert_eq!(sent[0].connection_id, connection);
    assert_eq!(sent[0].dispatch_attempt, start.dispatch_attempt);
    assert_eq!(sent[0].encoded_len, start.encoded_len());
}

async fn establish_start_fixture<'a>(
    path: StartPath,
    pool: PgPool,
    mut config: WorkerConfig,
    mut pin: GoNativeExecutionBinding,
    spec: &StartSpec,
    prompts: &'a (dyn Fn() -> Vec<String> + 'a),
    launches: &'a (dyn Fn() -> usize + 'a),
) -> Established<'a> {
    let via_http = matches!(
        path,
        StartPath::Http
            | StartPath::HttpRecovery
            | StartPath::HttpFree
            | StartPath::HttpFreeSnapshot
            | StartPath::HttpReconcile
    );
    let delegating = matches!(path, StartPath::Delegate { .. });
    let scheduled = matches!(path, StartPath::Schedule { .. });
    let staged = delegating || scheduled;
    let free = matches!(
        path,
        StartPath::HttpFree
            | StartPath::HttpFreeSnapshot
            | StartPath::Delegate { free: true }
            | StartPath::Schedule { free: true }
    );
    let pricing = if free {
        // Явная цена стенда для той же модели, которую объявляет дочерний процесс.
        [(
            pin.model.clone(),
            canterlot_hub::config::PriceConfig {
                input: 0.0,
                output: 0.0,
                cache_read: None,
                cache_write: None,
            },
        )]
        .into_iter()
        .collect()
    } else {
        Default::default()
    };
    let hub = testkit::spawn_test_hub_with(
        pool.clone(),
        TestHubOptions {
            test_go_native_execution: true,
            // Согласуем протокол, замеры стенд подаёт сам.
            go_usage_poll: (path == StartPath::HttpRecovery).then(|| {
                go_usage::GoUsageSchedulerConfig {
                    candidate_limit: 0,
                    startup_invalidate: false,
                    tick: Duration::from_secs(3600),
                    ..Default::default()
                }
            }),
            http: (via_http || staged).then(testkit::test_http_config),
            // Пауза между запусками от одного родителя скрыла бы проверку отзыва.
            session_tools: if delegating {
                canterlot_hub::config::SessionToolsConfig {
                    spawn_stagger: Duration::ZERO,
                    ..Default::default()
                }
            } else {
                Default::default()
            },
            pricing,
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
    fs::write(&config.token_file, &machine.token).unwrap();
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

    if path == StartPath::HttpRecovery {
        use std::{io::Write, os::unix::fs::OpenOptionsExt};
        fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(config.data_dir.join("legacy-go-in-flight"))
            .unwrap()
            .write_all(b"archive")
            .unwrap();
    }
    let initial = SessionProbe::default();
    let inbox = StoreProbe::default();
    let (registration_shutdown, mut registration_state, registration_task) =
        spawn_registered_worker(
            path,
            config.clone(),
            &root,
            (path != StartPath::Replay).then(|| initial.clone()),
            (path != StartPath::Replay).then(|| inbox.clone()),
        );
    wait_live(&mut registration_state, "native registration live").await;
    if path != StartPath::Replay {
        use canterlot_proto::go_native_input_reconcile::CAPABILITY_GO_NATIVE_INPUT_RECONCILE_V1;
        use canterlot_worker::session::{
            CAPABILITY_GO_DECLARATIONS_V1, CAPABILITY_GO_NATIVE_CATALOG_V1,
        };

        until("authenticated Data and first heartbeat", async || {
            initial.data_attaches() != 0 && !initial.heartbeat_acks().is_empty()
        })
        .await;
        assert_eq!(initial.data_attaches(), 1);
        assert!(hub.registry.session_info(machine_id).unwrap().data_attached);
        for cap in [
            "exec_v1",
            "pilot_v1",
            canterlot_hub::session::CAPABILITY_INSTRUCTIONS_V1,
            CAPABILITY_DATA_INCARNATION_V1,
            CAPABILITY_GO_NATIVE_EXECUTION_V1,
            CAPABILITY_GO_NATIVE_INPUT_READY_V1,
        ] {
            assert!(
                hub.registry.has_capability(machine_id, cap),
                "missing {cap}"
            );
        }
        assert_eq!(
            hub.registry
                .has_capability(machine_id, CAPABILITY_GO_NATIVE_INPUT_RECONCILE_V1),
            path.reconciles(),
            "unexpected reconciliation negotiation"
        );
        let catalog = [
            CAPABILITY_GO_DECLARATIONS_V1,
            CAPABILITY_GO_NATIVE_CATALOG_V1,
        ]
        .map(|cap| hub.registry.has_capability(machine_id, cap));
        if catalog != [true, true] {
            stop_worker(registration_shutdown, registration_task).await;
            hub.shutdown.send(()).unwrap();
            timeout(WAIT, hub.join).await.unwrap().unwrap().unwrap();
            assert!(guard.members().is_empty());
            assert!(prompts().is_empty());
            panic!("first Control lacks declarations/catalog for reserved Start: {catalog:?}");
        }
    }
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
    let request_id = if staged {
        activate_pair(&pool, owner, machine_id, &candidate.usage_source).await;
        delegate::confirm(&hub, &pool, &pin).await
    } else {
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
        request_id
    };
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
        approval_request_id: request_id.to_string(),
        restore_generation: restore.to_string(),
        target_machine_id: machine_id.to_string(),
        model: pin.model.clone(),
        pricing: if free {
            GoPricing::Free
        } else {
            GoPricing::Paid
        } as i32,
    };
    assert!(valid_binding(&binding));
    if !staged {
        activate_pair(&pool, owner, machine_id, &binding.usage_source).await;
    }
    if !free {
        seed_paid_usage(&pool, owner, machine_id, connection_id, restore, &binding).await;
    }

    let operation = Uuid::now_v7();
    let control = approval::ExecutionControl::capture(&hub.registry, scope)
        .expect("live registration control before reservation");
    let workdir = spec.workdir.canonicalize().unwrap();
    // OpenCode публикует отсутствие варианта как «default». Пустая
    // строка из старого журнала не является выбором из каталога.
    let effort = if binding.harness == "pi" {
        spec.effort.as_str()
    } else {
        "default"
    };
    let request = testkit::NativeStartRequest {
        scope,
        operation_id: operation,
        approval_request_id: request_id,
        profile: &pin.profile_name,
        harness: &pin.harness,
        model: &pin.model,
        effort,
        permission_mode: if delegating {
            "bypass"
        } else {
            &spec.permission_mode
        },
        workdir: workdir.to_str().unwrap(),
    };
    // HTTP ставит билет в очередь до возврата ответа. Перехватываем
    // выдачу заранее, чтобы проверить резерв до приёма воркером.
    let dequeue =
        (path != StartPath::Replay).then(|| hub.faults.pause_next(Point::BeforeNativeStartSend));
    // Начальные снимки лимитов идут через ту же очередь. Воспроизводим
    // случай, когда один из них ещё впереди билета при установке паузы.
    let snapshot = if path == StartPath::HttpFreeSnapshot {
        let paused = hub.faults.pause_next(Point::BeforeCommandSend);
        let sent = canterlot_hub::limits::push_limits_snapshot(
            &pool,
            &hub.registry,
            "pi",
            config.account_for_harness("pi"),
        )
        .await
        .unwrap();
        assert_eq!(sent, 1);
        Some(paused)
    } else {
        None
    };
    let mut delegate = None;
    let (conversation, execution, command_id, operation, delivery) = if path == StartPath::Replay {
        let (conversation, start, issuance) =
            reserve_replay(&pool, &hub, scope, operation, &binding, spec, prompts).await;
        (
            conversation,
            spec.execution_id,
            start.command_id.parse::<Uuid>().unwrap(),
            operation,
            StartDelivery::Replay {
                original: Box::new(start),
                issuance,
            },
        )
    } else {
        assert_eq!(hub.faults.hellos().len(), 1);
        assert!(
            candidate
                .models
                .iter()
                .any(|m| m.model == request.model && m.efforts.iter().any(|e| e == effort))
        );
        if delegating {
            let (child, execution, command, spawn) = timeout(
                WAIT,
                Box::pin(delegate::spawn(
                    &hub,
                    &pool,
                    &machine.token,
                    &request,
                    &binding,
                )),
            )
            .await
            .expect("authorized AgentCall and replay");
            delegate = Some(Box::new(spawn));
            (
                child,
                execution,
                command,
                operation,
                StartDelivery::Enqueued,
            )
        } else if scheduled {
            Box::pin(flow::schedule::fire(&hub, &pool, &request, &binding)).await
        } else if via_http {
            timeout(
                WAIT,
                Box::pin(http::create(
                    &hub,
                    &pool,
                    &request,
                    &binding.usage_source,
                    free,
                )),
            )
            .await
            .expect("owner HTTP Start and replay")
        } else {
            let ticket = reserve_owner_start(&pool, &hub, &request).await;
            (
                ticket.conversation(),
                ticket.execution().execution_id,
                ticket.execution().command_id,
                operation,
                StartDelivery::Owner(Box::new(ticket)),
            )
        }
    };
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
    let start = Command::decode(STANDARD.decode(encoded.as_bytes()).unwrap().as_slice()).unwrap();
    assert!(valid_command(&start));
    assert_eq!(start.command_id, command_id.to_string());
    assert_eq!(start.execution_id, execution.to_string());
    assert_eq!(start.execution_generation, 1);
    assert_eq!(start.dispatch_attempt, 1);
    assert_eq!(STANDARD.encode(start.encode_to_vec()), encoded);
    let Some(Kind::GoNativeStart(body)) = &start.kind else {
        panic!("wrong reserved command kind");
    };
    assert_eq!(body.binding.as_ref(), Some(&binding));
    if let StartDelivery::Replay { original, .. } = &delivery {
        assert_eq!(original.encode_to_vec(), start.encode_to_vec());
    } else {
        let launch = body.start.as_ref().unwrap();
        if delegating {
            assert!(launch.isolate_mcp);
            assert!(
                launch
                    .capabilities
                    .iter()
                    .any(|c| c == canterlot_hub::session::CAPABILITY_SESSION_TOOLS_V1)
            );
        }
        if staged {
            assert!(
                !start
                    .encode_to_vec()
                    .windows(NATIVE_INPUT_PROMPT.len())
                    .any(|w| w == NATIVE_INPUT_PROMPT.as_bytes())
            );
        }
        assert_eq!(launch.conversation_id, conversation.to_string());
        assert_eq!(launch.harness, request.harness);
        assert_eq!(launch.model, request.model);
        assert_eq!(launch.effort, request.effort);
        assert_eq!(launch.permission_mode, request.permission_mode);
        assert_eq!(launch.workdir, request.workdir);
        assert_eq!(launch.instructions.as_ref().unwrap().mode, "clean");
        assert!(launch.native_conversation_id.is_empty());
        assert!(launch.fork_recipe.is_none() && launch.worktree.is_none());
    }
    let key = testkit::NativeOperationKey {
        conversation,
        operation_id: operation,
        command: &start,
    };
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
    let intent_row: (Uuid, i32, Uuid, Uuid, Uuid, Uuid) = sqlx::query_as(
        "select issuance_id,dispatch_attempt,connection_id,control_incarnation,
                restore_generation,source_profile_id
           from go_native_transfer_intents where command_id=$1",
    )
    .bind(command_id)
    .fetch_one(&pool)
    .await
    .unwrap();
    if let StartDelivery::Replay { issuance, .. } = &delivery {
        assert_eq!(intent_row.0, *issuance);
    }
    assert!(!intent_row.0.is_nil());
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

    let connected = if let Some(mut dequeue) = dequeue {
        let mut tx = pool.begin().await.unwrap();
        let eligible = testkit::check_native_reserved_eligibility_in_tx(
            &mut tx,
            &hub.registry,
            control,
            key,
            &LimitsConfig::default(),
        )
        .await
        .unwrap()
        .expect("eligible issued Start");
        let (live, _) = hub
            .registry
            .test_readiness_scope(owner, machine_id, connection_id, restore)
            .unwrap();
        assert_eq!(live, eligible.scope);
        assert_eq!(live.incarnation, control.incarnation());
        tx.rollback().await.unwrap();
        assert_eq!(hub.registry.connection_id(machine_id), Some(connection_id));
        let mut stored =
            inbox.hold_after(canterlot_worker::fault_injection::StoreAppendPoint::Inbox);
        if let StartDelivery::Owner(ticket) = delivery {
            ticket.enqueue().unwrap();
        }

        if let Some(snapshot) = snapshot {
            let first = timeout(WAIT, async {
                tokio::select! {
                    pause = snapshot => Ok(pause.unwrap()),
                    pause = &mut dequeue => Err(pause.unwrap()),
                }
            })
            .await
            .unwrap();
            let Ok(release) = first else {
                stop_worker(registration_shutdown, registration_task).await;
                hub.shutdown.send(()).unwrap();
                timeout(WAIT, hub.join).await.unwrap().unwrap().unwrap();
                assert!(guard.members().is_empty());
                assert!(hub.faults.commands().is_empty());
                assert!(facts(&pool, command_id).await.is_empty());
                drop(first);
                panic!("limits snapshot consumed the Start barrier before eligible HTTP Start");
            };
            release.send(()).unwrap();
        }
        // Следующий heartbeat обрабатывает тот же читатель Control уже после
        // решения о выдаче. Так отличаем отброшенный запуск от задержки журналов.
        let resume = timeout(WAIT, dequeue).await.unwrap().unwrap();
        let before = hub
            .registry
            .session_info(machine_id)
            .unwrap()
            .last_heartbeat;
        assert!(hub.faults.commands().is_empty());
        resume.send(()).unwrap();
        until("Start sent or next heartbeat after dequeue", async || {
            !hub.faults.commands().is_empty()
                || hub.registry.session_info(machine_id).is_some_and(|info| {
                    info.connection_id == connection_id && info.last_heartbeat > before
                })
        })
        .await;
        if hub.faults.commands().is_empty() {
            let generation = hub
                .registry
                .testkit_report_sync_state(machine_id, connection_id);
            let attached = initial.data_attaches();
            stop_worker(registration_shutdown, registration_task).await;
            hub.shutdown.send(()).unwrap();
            timeout(WAIT, hub.join).await.unwrap().unwrap().unwrap();
            assert!(guard.members().is_empty());
            assert!(prompts().is_empty());
            assert!(facts(&pool, command_id).await.is_empty());
            panic!(
                "Control consumed Start without sending it before the next heartbeat; \
                 issued generation={}, observed (generation, pending)={generation:?}, Data attaches={attached}",
                live.report_generation
            );
        }

        // Сравниваем байты на принимающей стороне до возможной очистки
        // inbox после квитанции. Содержание запуска определяет только хаб.
        timeout(WAIT, stored.reached())
            .await
            .expect("worker Start inbox");
        let journal =
            canterlot_journal::Journal::open_read_only(&config.data_dir.join("inbox")).unwrap();
        assert!(!journal.incomplete());
        assert_eq!(journal.last_seq(), 1);
        let records = journal.read_from(1, usize::MAX).unwrap();
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].payload, start.encode_to_vec());
        let delivery = staged.then(|| hub.faults.pause_next(Point::BeforePrivateDeliveryYield));
        stored.release();

        // Не принимаем запуск после потери канала даже при успешной
        // последующей доставке журналов с теми же идентификаторами.
        until("original Start history or connection loss", async || {
            let history = facts(&pool, command_id).await;
            if staged && start_evidence(&history).is_none() {
                let state: String = sqlx::query_scalar("select state from executions where id=$1")
                    .bind(execution)
                    .fetch_one(&pool)
                    .await
                    .unwrap();
                assert!(
                    !matches!(state.as_str(), "failed" | "stopped"),
                    "delegate Start {state}: {history:?}"
                );
            }
            hub.registry.connection_id(machine_id) != Some(connection_id)
                || initial.data_attaches() != 1
                || start_evidence(&history).is_some()
        })
        .await;
        assert_single_start(&hub.faults, &start, connection_id);
        if hub.registry.connection_id(machine_id) != Some(connection_id)
            || initial.data_attaches() != 1
        {
            stop_worker(registration_shutdown, registration_task).await;
            hub.shutdown.send(()).unwrap();
            timeout(WAIT, hub.join).await.unwrap().unwrap().unwrap();
            guard.cleanup();
            assert!(guard.members().is_empty());
            assert!(prompts().is_empty());
            let store = WorkerStore::open(&config.data_dir).unwrap();
            let receipt = store
                .command_state(&start.command_id)
                .unwrap()
                .expect("original Start receipt");
            assert_eq!(receipt.class, ReceiptClass::Stored);
            assert_eq!(receipt.attempt, start.dispatch_attempt);
            panic!("original Control/Data lost after one authenticated Start with Stored receipt");
        }
        let sj = start_evidence(&facts(&pool, command_id).await)
            .unwrap()
            .running
            .0;
        if let Some(delivery) = delivery {
            // До первого ввода уже есть оба журнала запуска и отдельный процесс.
            let Ok(Ok(resume)) = timeout(WAIT, delivery).await else {
                let counts = flow::conversation_counts(&pool, conversation).await;
                panic!("delegate Input missing after established Start: {counts:?}");
            };
            assert_eq!(launches(), 1);
            assert!(prompts().is_empty());
            resume.send(()).unwrap();
        }
        (
            connection_id,
            sj,
            initial,
            registration_shutdown,
            registration_state,
            registration_task,
        )
    } else {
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
            spawn_registered_worker(path, config.clone(), &root, Some(session.clone()), None);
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
        (live_connection, sj_journal, session, shutdown, state, task)
    };
    let (live_connection, sj_journal, session, shutdown, state, task) = connected;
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
    if path == StartPath::Replay {
        assert!(
            !established(&pool, &hub, control, key).await,
            "stale registration control must not establish Start"
        );
    } else {
        assert_eq!(control_now, control);
        assert_eq!(hub.faults.hellos().len(), 1);
        assert_eq!(inbox.duplicate_count(), 0);
        let launched = hub
            .registry
            .session_info(machine_id)
            .unwrap()
            .last_heartbeat;
        until("heartbeat after authenticated launch", async || {
            hub.registry.session_info(machine_id).is_some_and(|info| {
                info.connection_id == connection_id && info.last_heartbeat > launched
            })
        })
        .await;
        assert_eq!(session.data_attaches(), 1);
        assert!(established_now);
    }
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
    let counts: (i64, i64, i64, i64) = sqlx::query_as(
        "select
           (select count(*) from go_native_reservations where execution_id=$1 and start_anchor),
           (select count(*) from go_native_transfer_intents where command_id=$2),
           (select count(*) from inputs where conversation_id=$3),
           (select count(*) from quota_turn_assignments where conversation_id=$3)",
    )
    .bind(execution)
    .bind(command_id)
    .bind(conversation)
    .fetch_one(&pool)
    .await
    .unwrap();
    if staged {
        assert_eq!(counts, (1, 1, 1, 1));
    } else {
        assert_eq!(counts, (1, 1, 0, 0));
        assert!((prompts)().is_empty());
    }
    assert_eq!(guard.members().len(), 1);
    assert_eq!((launches)(), 1);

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
        delegate,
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
    path: StartPath,
    pool: PgPool,
    config: WorkerConfig,
    pin: GoNativeExecutionBinding,
    spec: &StartSpec,
    prompts: impl Fn() -> Vec<String>,
    launches: impl Fn() -> usize,
) {
    let est = establish_start_fixture(path, pool, config, pin, spec, &prompts, &launches).await;
    let Established {
        hub,
        pool,
        config,
        guard,
        secrets: _secrets,
        owner,
        machine_id,
        credential: _credential,
        delegate: _,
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
        mut state,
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
    if path != StartPath::Replay {
        assert_single_start(&hub.faults, &start, live_connection);
    }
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
