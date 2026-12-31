//! Сквозной путь `job_quiet_v1` с настоящим Control-потоком хаба: согласование,
//! подтверждение границы журнала, смена/обрыв соединения, отказ и точное снятие
//! только после доказанной отмены до передачи.

use std::{
    future::Future,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use canterlot_hub::{
    grpc::PROTOCOL_VERSION,
    inplace_jobs::facts,
    machines::{self, NewMachine},
    maintenance::{self, AttemptKind, MaintenanceOwner},
    maintenance_quiet::{self, QuietBlocker},
    session::Registry,
    testkit::{self, TestHub},
};
use canterlot_proto::{
    job_quiet::{self, CAPABILITY_JOB_QUIET_V1},
    worker::v1::{
        self as pb, JobQuietAction, JobQuietDrainState, JobQuietFenceState, JobQuietReply,
        JobQuietRequest, control_down::Msg as Down, control_up::Msg as Up,
    },
};
use chrono::{DateTime, Utc};
use sqlx::PgPool;
use tokio::{
    sync::{Notify, mpsc},
    task::JoinHandle,
    time::timeout,
};
use tokio_stream::wrappers::ReceiverStream;
use tonic::{
    Request,
    transport::{Certificate, ClientTlsConfig, Endpoint},
};
use uuid::Uuid;

const WAIT: Duration = Duration::from_secs(10);

async fn within<T>(phase: &str, action: impl Future<Output = T>) -> T {
    timeout(WAIT, action)
        .await
        .unwrap_or_else(|_| panic!("timed out: {phase}"))
}

async fn until(phase: &str, mut condition: impl FnMut() -> bool) {
    within(phase, async {
        while !condition() {
            tokio::task::yield_now().await;
        }
    })
    .await;
}

async fn finish_hub(hub: TestHub) {
    hub.shutdown.send(()).unwrap();
    within("hub shutdown", hub.join).await.unwrap().unwrap();
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Mode {
    Drained,
    PendingFactWrite,
    MalformedChallenge,
    Silent,
    SilentRelease,
    Hold,
}

struct ReplyState {
    mode: Mutex<Mode>,
    journal: String,
    last_seq: Mutex<u64>,
    fence_process_generation: String,
    fence_lease_generation: String,
    connection: Uuid,
    seen: AtomicUsize,
    replied: AtomicUsize,
    requests: Mutex<Vec<JobQuietRequest>>,
    start_commands: Mutex<Vec<pb::StartInPlaceJob>>,
    held: Mutex<Option<JobQuietRequest>>,
    release_held: Notify,
    last_ack: Mutex<Option<u64>>,
    fence_open: AtomicUsize,
    worker_version: Mutex<String>,
}

struct QuietPeer {
    tx: mpsc::Sender<pb::ControlUp>,
    task: JoinHandle<()>,
    state: Arc<ReplyState>,
}

struct PeerSpec {
    journal: Uuid,
    last_seq: u64,
    process_generation: Uuid,
    lease_generation: Uuid,
    fence_process_generation: Uuid,
    fence_lease_generation: Uuid,
    offer_quiet: bool,
}

impl QuietPeer {
    async fn connect(hub: &TestHub, machine: &NewMachine, spec: PeerSpec) -> Self {
        let PeerSpec {
            journal,
            last_seq,
            process_generation,
            lease_generation,
            fence_process_generation,
            fence_lease_generation,
            offer_quiet,
        } = spec;
        let connection = Uuid::now_v7();
        let hello = pb::Hello {
            installation_id: hub.installation.installation_id.to_string(),
            restore_generation: hub.installation.restore_generation.to_string(),
            machine_id: machine.machine_id.to_string(),
            connection_id: connection.to_string(),
            cj_journal_id: journal.to_string(),
            boot_id: Uuid::now_v7().to_string(),
            protocol_version: PROTOCOL_VERSION,
            stream_kind: pb::StreamKind::Control as i32,
            optional_capabilities: if offer_quiet {
                vec![CAPABILITY_JOB_QUIET_V1.into()]
            } else {
                Vec::new()
            },
            job_quiet: if offer_quiet {
                Some(pb::JobQuietAnnouncement {
                    process_generation: process_generation.to_string(),
                    lease_generation: lease_generation.to_string(),
                })
            } else {
                None
            },
            ..Default::default()
        };
        let channel = within(
            "connect TLS",
            Endpoint::from_shared(format!("https://{}", hub.addr))
                .unwrap()
                .tls_config(
                    ClientTlsConfig::new()
                        .ca_certificate(Certificate::from_pem(&hub.pki.ca_pem))
                        .domain_name("localhost"),
                )
                .unwrap()
                .connect(),
        )
        .await
        .unwrap();
        let (tx, incoming) = mpsc::channel(16);
        tx.send(pb::ControlUp {
            msg: Some(Up::Hello(hello.clone())),
        })
        .await
        .unwrap();
        let mut rx = pb::worker_control_client::WorkerControlClient::new(channel)
            .control(authenticated(ReceiverStream::new(incoming), machine))
            .await
            .expect("open Control")
            .into_inner();
        let accepted = match within("hello", rx.message()).await.unwrap().unwrap().msg {
            Some(Down::HelloReply(pb::HelloReply {
                result: Some(pb::hello_reply::Result::Accepted(accepted)),
            })) => accepted,
            other => panic!("unexpected hello reply: {other:?}"),
        };
        assert_eq!(
            accepted
                .capabilities
                .iter()
                .any(|cap| cap == CAPABILITY_JOB_QUIET_V1),
            offer_quiet
        );
        let state = Arc::new(ReplyState {
            mode: Mutex::new(Mode::Drained),
            journal: journal.to_string(),
            last_seq: Mutex::new(last_seq),
            fence_process_generation: fence_process_generation.to_string(),
            fence_lease_generation: fence_lease_generation.to_string(),
            connection,
            seen: AtomicUsize::new(0),
            replied: AtomicUsize::new(0),
            requests: Mutex::new(Vec::new()),
            start_commands: Mutex::new(Vec::new()),
            held: Mutex::new(None),
            release_held: Notify::new(),
            last_ack: Mutex::new(None),
            fence_open: AtomicUsize::new(0),
            worker_version: Mutex::new(env!("CARGO_PKG_VERSION").to_owned()),
        });
        let reply_tx = tx.clone();
        let task_state = state.clone();
        let task = tokio::spawn(async move {
            while let Ok(Some(message)) = rx.message().await {
                match message.msg {
                    Some(Down::HeartbeatAck(ack)) => {
                        *task_state.last_ack.lock().unwrap() = Some(ack.seq);
                    }
                    Some(Down::JobQuietRequest(request)) => {
                        task_state.requests.lock().unwrap().push(request.clone());
                        task_state.seen.fetch_add(1, Ordering::SeqCst);
                        let mode = *task_state.mode.lock().unwrap();
                        if mode == Mode::Silent
                            || (mode == Mode::SilentRelease
                                && JobQuietAction::try_from(request.action).ok()
                                    == Some(JobQuietAction::Release))
                        {
                            continue;
                        }
                        let (request, reply_mode) = if mode == Mode::Hold {
                            *task_state.held.lock().unwrap() = Some(request);
                            task_state.release_held.notified().await;
                            (
                                task_state
                                    .held
                                    .lock()
                                    .unwrap()
                                    .take()
                                    .expect("held request"),
                                Mode::Drained,
                            )
                        } else {
                            (request, mode)
                        };
                        let reply = make_reply(&request, &task_state, reply_mode);
                        if reply_tx
                            .send(pb::ControlUp {
                                msg: Some(Up::JobQuietReply(reply)),
                            })
                            .await
                            .is_err()
                        {
                            break;
                        }
                        task_state.replied.fetch_add(1, Ordering::SeqCst);
                    }
                    Some(Down::Command(command)) => {
                        if let Some(pb::command::Kind::StartInPlaceJob(start)) = command.kind {
                            task_state.start_commands.lock().unwrap().push(start);
                        }
                    }
                    _ => {}
                }
            }
        });
        let registry = &hub.registry;
        until("registered control connection", || {
            registry.connection_id(machine.machine_id) == Some(connection)
        })
        .await;
        Self { tx, task, state }
    }

    fn set_mode(&self, mode: Mode) {
        *self.state.mode.lock().unwrap() = mode;
    }

    fn set_sequence(&self, seq: u64) {
        *self.state.last_seq.lock().unwrap() = seq;
    }

    fn set_worker_version(&self, version: &str) {
        *self.state.worker_version.lock().unwrap() = version.to_owned();
    }

    fn requests(&self) -> Vec<JobQuietRequest> {
        self.state.requests.lock().unwrap().clone()
    }

    fn start_commands(&self) -> Vec<pb::StartInPlaceJob> {
        self.state.start_commands.lock().unwrap().clone()
    }

    async fn wait_seen(&self, expected: usize) {
        within("quiet request seen", async {
            while self.state.seen.load(Ordering::SeqCst) < expected {
                tokio::task::yield_now().await;
            }
        })
        .await;
    }

    async fn wait_replied(&self, expected: usize) {
        within("quiet reply sent", async {
            while self.state.replied.load(Ordering::SeqCst) < expected {
                tokio::task::yield_now().await;
            }
        })
        .await;
    }

    fn release_held(&self) {
        self.state.release_held.notify_one();
    }

    async fn sync_heartbeat(&self, seq: u64) {
        self.tx
            .send(pb::ControlUp {
                msg: Some(Up::Heartbeat(pb::Heartbeat {
                    seq,
                    machine_time_ms: 0,
                })),
            })
            .await
            .unwrap();
        within("heartbeat ack", async {
            loop {
                if *self.state.last_ack.lock().unwrap() == Some(seq) {
                    return;
                }
                tokio::task::yield_now().await;
            }
        })
        .await;
    }

    async fn close(self, hub: &TestHub, machine: Uuid) {
        let Self { tx, task, .. } = self;
        task.abort();
        let _ = task.await;
        drop(tx);
        until("control stream closed", || {
            hub.registry.connection_id(machine).is_none()
        })
        .await;
    }
}

fn authenticated<T>(value: T, machine: &NewMachine) -> Request<T> {
    let mut request = Request::new(value);
    let mut token: tonic::metadata::MetadataValue<_> =
        format!("Bearer {}", machine.token).parse().unwrap();
    token.set_sensitive(true);
    request.metadata_mut().insert("authorization", token);
    request
}

fn make_reply(request: &JobQuietRequest, state: &ReplyState, mode: Mode) -> JobQuietReply {
    let seq = *state.last_seq.lock().unwrap();
    let mut reply = JobQuietReply {
        request_id: request.request_id.clone(),
        challenge: if mode == Mode::MalformedChallenge {
            Uuid::now_v7().to_string()
        } else {
            request.challenge.clone()
        },
        installation_id: request.installation_id.clone(),
        machine_id: request.machine_id.clone(),
        restore_generation: request.restore_generation.clone(),
        operation_id: request.operation_id.clone(),
        round: request.round,
        admission_generation: request.admission_generation,
        connection_id: request.connection_id.clone(),
        process_generation: request.process_generation.clone(),
        lease_generation: request.lease_generation.clone(),
        fence_process_generation: state.fence_process_generation.clone(),
        fence_lease_generation: state.fence_lease_generation.clone(),
        state: JobQuietFenceState::Closed as i32,
        drain: JobQuietDrainState::Drained as i32,
        cj_journal_id: state.journal.clone(),
        cj_last_seq: seq,
        cj_acknowledged_seq: seq,
        scope_digest: request.scope_digest.clone(),
        code: "ok".into(),
        worker_version: state.worker_version.lock().unwrap().clone(),
        ..Default::default()
    };
    if mode == Mode::PendingFactWrite {
        reply.pending_fact_writes = 1;
    }
    let action = JobQuietAction::try_from(request.action).ok();
    if action == Some(JobQuietAction::Reconcile) && state.fence_open.load(Ordering::SeqCst) != 0 {
        reply.state = JobQuietFenceState::Open as i32;
        reply.drain = JobQuietDrainState::Open as i32;
    }
    if action == Some(JobQuietAction::Release) {
        if request.release_proof.is_empty() {
            reply.state = JobQuietFenceState::Closed as i32;
            reply.code = "proof_required".into();
        } else {
            state.fence_open.store(1, Ordering::SeqCst);
            reply.state = JobQuietFenceState::Open as i32;
            reply.drain = JobQuietDrainState::Open as i32;
        }
    }
    reply
}

async fn owner_for(hub: &TestHub, machine: Uuid, round: i64) -> MaintenanceOwner {
    MaintenanceOwner {
        installation_id: hub.installation.installation_id,
        operation_id: Uuid::from_u128(0x9500 + round as u128),
        round,
        coordinator_id: Uuid::from_u128(0x9600),
        coordinator_generation: Uuid::from_u128(0x9601),
        carrier_id: machine,
    }
}

async fn setup(pool: &PgPool) -> (TestHub, NewMachine, Uuid) {
    let hub = testkit::spawn_test_hub(pool.clone(), Default::default()).await;
    let machine = machines::add(pool, hub.installation.owner_id, "quiet-worker")
        .await
        .unwrap();
    sqlx::query(
        "update machines set role='worker', availability='available',
           capabilities=array['jobs_inplace_v1'], allowed_roots='[\"/tmp\"]'
         where id=$1",
    )
    .bind(machine.machine_id)
    .execute(pool)
    .await
    .unwrap();
    let journal = Uuid::now_v7();
    sqlx::query(
        "insert into journal_cursors(machine_id, journal_id, kind, committed_seq)
         values($1, $2, 'cj', 4)",
    )
    .bind(machine.machine_id)
    .bind(journal)
    .execute(pool)
    .await
    .unwrap();
    (hub, machine, journal)
}

#[tokio::test]
async fn real_control_proof_verifies_boundary_and_invalidates_on_replacement_or_gap() {
    let pool = testkit::db().await;
    let (hub, machine, journal) = setup(&pool).await;
    let owner = owner_for(&hub, machine.machine_id, 1).await;
    maintenance::begin(&pool, &owner, "upgrade").await.unwrap();

    let process = Uuid::now_v7();
    let lease = Uuid::now_v7();
    let peer = QuietPeer::connect(
        &hub,
        &machine,
        PeerSpec {
            journal,
            last_seq: 4,
            process_generation: process,
            lease_generation: lease,
            fence_process_generation: process,
            fence_lease_generation: lease,
            offer_quiet: true,
        },
    )
    .await;

    let ready = maintenance_quiet::begin_worker_quiet(&pool, &hub.registry, &owner)
        .await
        .unwrap();
    assert!(ready.ready, "blockers: {:?}", ready.blockers);
    let token = ready.token.as_ref().expect("verified token");
    assert!(
        maintenance_quiet::verify_quiet_token(&pool, &hub.registry, token)
            .await
            .unwrap()
    );

    // Повтор запроса идемпотентен и по-прежнему доказывает тишину.
    let again = maintenance_quiet::check_worker_quiet(&pool, &hub.registry, &owner)
        .await
        .unwrap();
    assert!(again.ready, "blockers: {:?}", again.blockers);

    // Недописанный факт до барьера не даёт готовности.
    peer.set_mode(Mode::PendingFactWrite);
    let pending = maintenance_quiet::check_worker_quiet(&pool, &hub.registry, &owner)
        .await
        .unwrap();
    assert!(!pending.ready);
    assert!(
        pending
            .blockers
            .iter()
            .any(|blocker| matches!(blocker, QuietBlocker::WorkerNotQuiet { .. }))
    );

    // Устаревший/искажённый ответ не становится доказательством.
    peer.set_mode(Mode::MalformedChallenge);
    let stale = maintenance_quiet::check_worker_quiet(&pool, &hub.registry, &owner)
        .await
        .unwrap();
    assert!(!stale.ready);
    assert!(
        stale
            .blockers
            .iter()
            .any(|blocker| matches!(blocker, QuietBlocker::WorkerReplyRejected { .. }))
    );

    // Разрыв между локальной границей журнала и коммитом в базе закрывает готовность.
    peer.set_mode(Mode::Drained);
    peer.set_sequence(5);
    let gap = maintenance_quiet::check_worker_quiet(&pool, &hub.registry, &owner)
        .await
        .unwrap();
    assert!(!gap.ready);
    assert!(
        gap.blockers
            .iter()
            .any(|blocker| matches!(blocker, QuietBlocker::JournalNotCommitted { .. }))
    );
    peer.set_sequence(4);
    let restored = maintenance_quiet::check_worker_quiet(&pool, &hub.registry, &owner)
        .await
        .unwrap();
    assert!(restored.ready, "blockers: {:?}", restored.blockers);

    // Смена соединения обесценивает прежний токен; новый живой поток доказывается заново.
    let old_token = restored.token.clone().unwrap();
    peer.close(&hub, machine.machine_id).await;
    assert!(
        !maintenance_quiet::verify_quiet_token(&pool, &hub.registry, &old_token)
            .await
            .unwrap()
    );
    let offline = maintenance_quiet::check_worker_quiet(&pool, &hub.registry, &owner)
        .await
        .unwrap();
    assert!(!offline.ready);

    // Рестарт воркера меняет поколение процесса и не может опереться на прежний барьер.
    let new_process = Uuid::now_v7();
    let restarted = QuietPeer::connect(
        &hub,
        &machine,
        PeerSpec {
            journal,
            last_seq: 4,
            process_generation: new_process,
            lease_generation: lease,
            fence_process_generation: process,
            fence_lease_generation: lease,
            offer_quiet: true,
        },
    )
    .await;
    let cross_restart = maintenance_quiet::check_worker_quiet(&pool, &hub.registry, &owner)
        .await
        .unwrap();
    assert!(!cross_restart.ready);
    assert!(
        cross_restart
            .blockers
            .iter()
            .any(|blocker| matches!(blocker, QuietBlocker::GenerationMismatch { .. }))
    );
    restarted.close(&hub, machine.machine_id).await;
    finish_hub(hub).await;
}

#[tokio::test]
async fn lost_reply_and_missing_capability_do_not_prove_quiet() {
    let pool = testkit::db().await;
    let (hub, machine, journal) = setup(&pool).await;
    let process = Uuid::now_v7();
    let lease = Uuid::now_v7();
    let owner = owner_for(&hub, machine.machine_id, 1).await;
    maintenance::begin(&pool, &owner, "upgrade").await.unwrap();
    let peer = QuietPeer::connect(
        &hub,
        &machine,
        PeerSpec {
            journal,
            last_seq: 4,
            process_generation: process,
            lease_generation: lease,
            fence_process_generation: process,
            fence_lease_generation: lease,
            offer_quiet: true,
        },
    )
    .await;
    peer.set_mode(Mode::Silent);
    let lost = maintenance_quiet::check_worker_quiet(&pool, &hub.registry, &owner)
        .await
        .unwrap();
    assert!(!lost.ready);
    assert!(
        lost.blockers.iter().any(|blocker| matches!(
            blocker,
            QuietBlocker::RequestFailed {
                reason: "timeout",
                ..
            }
        )),
        "{:?}",
        lost.blockers
    );
    peer.close(&hub, machine.machine_id).await;

    // Соединение без согласованной возможности не доказывает тишину.
    let plain = QuietPeer::connect(
        &hub,
        &machine,
        PeerSpec {
            journal,
            last_seq: 4,
            process_generation: process,
            lease_generation: lease,
            fence_process_generation: process,
            fence_lease_generation: lease,
            offer_quiet: false,
        },
    )
    .await;
    let missing = maintenance_quiet::check_worker_quiet(&pool, &hub.registry, &owner)
        .await
        .unwrap();
    assert!(!missing.ready);
    assert!(
        missing
            .blockers
            .iter()
            .any(|blocker| matches!(blocker, QuietBlocker::MissingCapability { .. }))
    );
    plain.close(&hub, machine.machine_id).await;
    finish_hub(hub).await;
}

#[tokio::test]
async fn release_requires_exact_abort_and_unknown_handoff_stays_closed() {
    let pool = testkit::db().await;
    let (hub, machine, journal) = setup(&pool).await;
    let process = Uuid::now_v7();
    let lease = Uuid::now_v7();
    let owner = owner_for(&hub, machine.machine_id, 1).await;
    maintenance::begin(&pool, &owner, "upgrade").await.unwrap();
    let peer = QuietPeer::connect(
        &hub,
        &machine,
        PeerSpec {
            journal,
            last_seq: 4,
            process_generation: process,
            lease_generation: lease,
            fence_process_generation: process,
            fence_lease_generation: lease,
            offer_quiet: true,
        },
    )
    .await;

    // До отмены освобождение запрещено: запрос не выдаётся как успешный.
    let held = maintenance_quiet::release_worker_after_abort(&pool, &hub.registry, &owner)
        .await
        .unwrap();
    assert!(!held.released);
    assert!(
        held.blockers
            .iter()
            .any(|blocker| matches!(blocker, QuietBlocker::NotAborted))
    );

    // Точная отмена до передачи с доказательством области снимает запрет воркера.
    maintenance::abort_pre_handoff(&pool, &owner, "cancel")
        .await
        .unwrap();
    let released = maintenance_quiet::release_worker_after_abort(&pool, &hub.registry, &owner)
        .await
        .unwrap();
    assert!(released.released, "blockers: {:?}", released.blockers);
    let second = maintenance_quiet::release_worker_after_abort(&pool, &hub.registry, &owner)
        .await
        .unwrap();
    assert!(second.released, "duplicate release is idempotent");

    // Новый раунд с неизвестной передачей не освобождается никогда.
    let next = owner_for(&hub, machine.machine_id, 2).await;
    maintenance::begin(&pool, &next, "upgrade 2").await.unwrap();
    maintenance::mark_handoff_unknown(&pool, &next)
        .await
        .unwrap();
    let unknown = maintenance_quiet::release_worker_after_abort(&pool, &hub.registry, &next)
        .await
        .unwrap();
    assert!(!unknown.released);
    assert!(
        unknown
            .blockers
            .iter()
            .any(|blocker| matches!(blocker, QuietBlocker::HandoffUnknown))
    );
    peer.close(&hub, machine.machine_id).await;
    finish_hub(hub).await;
}

async fn setup_two_members(pool: &PgPool) -> (TestHub, NewMachine, NewMachine, Uuid, Uuid) {
    let hub = testkit::spawn_test_hub(pool.clone(), Default::default()).await;
    let carrier = machines::add(pool, hub.installation.owner_id, "quiet-carrier")
        .await
        .unwrap();
    sqlx::query(
        "update machines set role='worker', availability='available',
           capabilities=array['jobs_inplace_v1'], allowed_roots='[\"/tmp\"]'
         where id=$1",
    )
    .bind(carrier.machine_id)
    .execute(pool)
    .await
    .unwrap();
    let runner = machines::add(pool, hub.installation.owner_id, "quiet-runner")
        .await
        .unwrap();
    sqlx::query(
        "update machines set role='runner', parent_machine_id=$2, root_dir='/tmp',
           availability='available', capabilities=array['jobs_inplace_v1'],
           allowed_roots='[\"/tmp\"]', accepts_remote_work=true where id=$1",
    )
    .bind(runner.machine_id)
    .bind(carrier.machine_id)
    .execute(pool)
    .await
    .unwrap();
    let carrier_journal = Uuid::now_v7();
    let runner_journal = Uuid::now_v7();
    for (machine, journal) in [
        (carrier.machine_id, carrier_journal),
        (runner.machine_id, runner_journal),
    ] {
        sqlx::query(
            "insert into journal_cursors(machine_id, journal_id, kind, committed_seq)
             values($1, $2, 'cj', 4)",
        )
        .bind(machine)
        .bind(journal)
        .execute(pool)
        .await
        .unwrap();
    }
    (hub, carrier, runner, carrier_journal, runner_journal)
}

fn peer_spec(journal: Uuid, process: Uuid, lease: Uuid, last_seq: u64) -> PeerSpec {
    PeerSpec {
        journal,
        last_seq,
        process_generation: process,
        lease_generation: lease,
        fence_process_generation: process,
        fence_lease_generation: lease,
        offer_quiet: true,
    }
}

#[tokio::test]
async fn journal_boundary_requires_live_cj_and_accepts_missing_zero_cursor() {
    let pool = testkit::db().await;
    let (hub, machine, journal) = setup(&pool).await;
    sqlx::query("delete from journal_cursors where machine_id=$1 and journal_id=$2")
        .bind(machine.machine_id)
        .bind(journal)
        .execute(&pool)
        .await
        .unwrap();
    let process = Uuid::now_v7();
    let lease = Uuid::now_v7();
    let peer = QuietPeer::connect(&hub, &machine, peer_spec(journal, process, lease, 0)).await;
    let owner = owner_for(&hub, machine.machine_id, 1).await;
    maintenance::begin(&pool, &owner, "upgrade").await.unwrap();

    let ready = maintenance_quiet::begin_worker_quiet(&pool, &hub.registry, &owner)
        .await
        .unwrap();
    assert!(
        ready.ready,
        "missing zero cursor must be valid: {:?}",
        ready.blockers
    );
    let token = ready.token.clone().unwrap();
    assert!(
        maintenance_quiet::verify_quiet_token(&pool, &hub.registry, &token)
            .await
            .unwrap()
    );

    sqlx::query(
        "insert into journal_cursors(machine_id, journal_id, kind, committed_seq)
         values($1, $2, 'cj', 0)",
    )
    .bind(machine.machine_id)
    .bind(journal)
    .execute(&pool)
    .await
    .unwrap();
    let ready = maintenance_quiet::check_worker_quiet(&pool, &hub.registry, &owner)
        .await
        .unwrap();
    assert!(ready.ready, "{:?}", ready.blockers);
    let token = ready.token.unwrap();

    sqlx::query("update journal_cursors set committed_seq=1 where machine_id=$1 and journal_id=$2")
        .bind(machine.machine_id)
        .bind(journal)
        .execute(&pool)
        .await
        .unwrap();
    let gap = maintenance_quiet::check_worker_quiet(&pool, &hub.registry, &owner)
        .await
        .unwrap();
    assert!(!gap.ready);
    assert!(
        gap.blockers
            .iter()
            .any(|blocker| matches!(blocker, QuietBlocker::JournalNotCommitted { .. }))
    );
    assert!(
        !maintenance_quiet::verify_quiet_token(&pool, &hub.registry, &token)
            .await
            .unwrap()
    );
    sqlx::query("update journal_cursors set committed_seq=0 where machine_id=$1 and journal_id=$2")
        .bind(machine.machine_id)
        .bind(journal)
        .execute(&pool)
        .await
        .unwrap();

    sqlx::query(
        "insert into journal_stops(journal_id, machine_id, kind, seq, reason)
         values($1, $2, 'cj', 1, 'synthetic_stop')",
    )
    .bind(journal)
    .bind(machine.machine_id)
    .execute(&pool)
    .await
    .unwrap();
    let stopped = maintenance_quiet::check_worker_quiet(&pool, &hub.registry, &owner)
        .await
        .unwrap();
    assert!(!stopped.ready);
    assert!(
        stopped
            .blockers
            .iter()
            .any(|blocker| matches!(blocker, QuietBlocker::JournalStopped { .. }))
    );
    sqlx::query("delete from journal_stops where journal_id=$1")
        .bind(journal)
        .execute(&pool)
        .await
        .unwrap();

    for update in [
        "update journal_cursors set kind='sj' where machine_id=$1 and journal_id=$2",
        "update journal_cursors set kind='cj', discarded=true where machine_id=$1 and journal_id=$2",
        "update journal_cursors set discarded=false, closed=true where machine_id=$1 and journal_id=$2",
    ] {
        sqlx::query(update)
            .bind(machine.machine_id)
            .bind(journal)
            .execute(&pool)
            .await
            .unwrap();
        let invalid = maintenance_quiet::check_worker_quiet(&pool, &hub.registry, &owner)
            .await
            .unwrap();
        assert!(!invalid.ready, "{update}: {:?}", invalid.blockers);
        assert!(
            invalid
                .blockers
                .iter()
                .any(|blocker| matches!(blocker, QuietBlocker::JournalInvalid { .. })),
            "{update}: {:?}",
            invalid.blockers
        );
    }
    sqlx::query("update journal_cursors set closed=false where machine_id=$1 and journal_id=$2")
        .bind(machine.machine_id)
        .bind(journal)
        .execute(&pool)
        .await
        .unwrap();
    let restored = maintenance_quiet::check_worker_quiet(&pool, &hub.registry, &owner)
        .await
        .unwrap();
    assert!(restored.ready, "{:?}", restored.blockers);
    peer.close(&hub, machine.machine_id).await;
    finish_hub(hub).await;
}

#[tokio::test]
async fn two_member_probe_rechecks_answered_peer_after_second_waits() {
    let pool = testkit::db().await;
    let (hub, carrier, runner, carrier_journal, runner_journal) = setup_two_members(&pool).await;
    let process_a = Uuid::now_v7();
    let lease_a = Uuid::now_v7();
    let process_b = Uuid::now_v7();
    let lease_b = Uuid::now_v7();
    let peer_a = QuietPeer::connect(
        &hub,
        &carrier,
        peer_spec(carrier_journal, process_a, lease_a, 4),
    )
    .await;
    let peer_b = QuietPeer::connect(
        &hub,
        &runner,
        peer_spec(runner_journal, process_b, lease_b, 4),
    )
    .await;
    peer_b.set_mode(Mode::Hold);
    let owner = owner_for(&hub, carrier.machine_id, 1).await;
    maintenance::begin(&pool, &owner, "upgrade").await.unwrap();
    let check = {
        let pool = pool.clone();
        let registry = hub.registry.clone();
        let owner = owner.clone();
        tokio::spawn(async move {
            maintenance_quiet::check_worker_quiet(&pool, &registry, &owner).await
        })
    };
    peer_b.wait_seen(1).await;
    peer_a.close(&hub, carrier.machine_id).await;
    peer_b.release_held();
    let outcome = within("two-member probe", check).await.unwrap().unwrap();
    assert!(!outcome.ready);
    assert!(!outcome.blockers.is_empty());
    peer_b.close(&hub, runner.machine_id).await;
    finish_hub(hub).await;
}

#[tokio::test]
async fn dropped_probe_clears_waiter_and_does_not_stick_busy() {
    let pool = testkit::db().await;
    let (hub, machine, journal) = setup(&pool).await;
    let process = Uuid::now_v7();
    let lease = Uuid::now_v7();
    let peer = QuietPeer::connect(&hub, &machine, peer_spec(journal, process, lease, 4)).await;
    peer.set_mode(Mode::Hold);
    let owner = owner_for(&hub, machine.machine_id, 1).await;
    maintenance::begin(&pool, &owner, "upgrade").await.unwrap();
    let check = {
        let pool = pool.clone();
        let registry = hub.registry.clone();
        let owner = owner.clone();
        tokio::spawn(async move {
            maintenance_quiet::check_worker_quiet(&pool, &registry, &owner).await
        })
    };
    peer.wait_seen(1).await;
    check.abort();
    let _ = check.await;
    peer.release_held();
    peer.wait_replied(1).await;
    peer.set_mode(Mode::Drained);
    peer.sync_heartbeat(1).await;
    let after = maintenance_quiet::check_worker_quiet(&pool, &hub.registry, &owner)
        .await
        .unwrap();
    assert!(after.ready, "{:?}", after.blockers);
    peer.close(&hub, machine.machine_id).await;
    finish_hub(hub).await;
}

type CommandSnapshot = (
    Uuid,
    Uuid,
    String,
    String,
    String,
    i32,
    i32,
    Option<DateTime<Utc>>,
    Option<DateTime<Utc>>,
);

async fn command_snapshots(pool: &PgPool) -> Vec<CommandSnapshot> {
    sqlx::query_as(
        "select id, machine_id, kind, delivery_state, payload::text, dispatch_attempt,
                proven_unsent_through, dispatch_claimed_at, completed_at
           from commands order by id",
    )
    .fetch_all(pool)
    .await
    .unwrap()
}

async fn command_snapshot(pool: &PgPool, id: Uuid) -> CommandSnapshot {
    sqlx::query_as(
        "select id, machine_id, kind, delivery_state, payload::text, dispatch_attempt,
                proven_unsent_through, dispatch_claimed_at, completed_at
           from commands where id=$1",
    )
    .bind(id)
    .fetch_one(pool)
    .await
    .unwrap()
}

async fn insert_unresolved_job(
    pool: &PgPool,
    owner_id: Uuid,
    machine: Uuid,
    claimed: bool,
) -> (Uuid, Uuid) {
    let job = Uuid::now_v7();
    let command = Uuid::now_v7();
    sqlx::query(
        "insert into jobs
           (id, owner_id, domain, machine_id, workdir, shell, timeout_seconds, state, attempt)
         values ($1, $2, 'personal', $3, '/tmp/w', 'true', 60, 'dispatched', 1)",
    )
    .bind(job)
    .bind(owner_id)
    .bind(machine)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        "insert into commands
           (id, machine_id, kind, payload, delivery_state, dispatch_attempt,
            proven_unsent_through, dispatch_claimed_at)
         values ($1, $2, 'start_inplace_job',
                 jsonb_build_object('job_id', $3::text, 'attempt', 1),
                 'pending',
                 case when $4::bool then 1 else 0 end,
                 0,
                 case when $4::bool then clock_timestamp() else null end)",
    )
    .bind(command)
    .bind(machine)
    .bind(job)
    .bind(claimed)
    .execute(pool)
    .await
    .unwrap();
    (job, command)
}

async fn finish_claimed_job(pool: &PgPool, machine: Uuid, job: Uuid) {
    let fact = pb::JobFinished {
        job_id: job.to_string(),
        attempt: 1,
        outcome: pb::JobOutcome::Succeeded as i32,
        exit_code: Some(0),
        duration_ms: 25,
        log_bytes: 5,
        tail: b"done\n".to_vec(),
        truncated: false,
    };
    canterlot_hub::db::in_tx(pool, move |conn| {
        Box::pin(async move { facts::apply_finished(conn, machine, &fact, Uuid::now_v7()).await })
    })
    .await
    .unwrap();
}

async fn sync_heartbeat_without_start(peer: &QuietPeer, seq: u64) {
    // Heartbeat-барьер: после ack все отправленные до него кадры уже обработаны.
    peer.sync_heartbeat(seq).await;
    assert!(
        peer.start_commands().is_empty(),
        "unexpected StartInPlaceJob: {:?}",
        peer.start_commands()
    );
}

fn assert_bound_begin(
    peer: &QuietPeer,
    machine: Uuid,
    view: &maintenance::MaintenanceView,
    process: Uuid,
    lease: Uuid,
) {
    let requests = peer.requests();
    assert_eq!(requests.len(), 1, "expected one request: {requests:?}");
    let request = &requests[0];
    let member = view
        .members
        .iter()
        .find(|member| member.machine_id == machine)
        .expect("member is in the maintenance scope");
    assert_eq!(
        JobQuietAction::try_from(request.action).ok(),
        Some(JobQuietAction::Begin)
    );
    assert_eq!(
        request.installation_id,
        view.owner.installation_id.to_string()
    );
    assert_eq!(request.machine_id, machine.to_string());
    assert_eq!(
        request.restore_generation,
        view.restore_generation.to_string()
    );
    assert_eq!(request.operation_id, view.owner.operation_id.to_string());
    assert_eq!(request.round, u64::try_from(view.owner.round).unwrap());
    assert_eq!(request.admission_generation, member.admission_generation);
    assert_eq!(request.connection_id, peer.state.connection.to_string());
    assert_eq!(request.process_generation, process.to_string());
    assert_eq!(request.lease_generation, lease.to_string());
    assert_eq!(
        request.scope_digest,
        job_quiet::scope_digest_hex(&view.scope_digest)
    );
    assert!(request.release_proof.is_empty());
    assert!(!request.request_id.is_empty());
    assert!(!request.challenge.is_empty());
}

#[tokio::test]
async fn begin_with_unfinished_work_contacts_all_members_and_waits_for_drain() {
    let pool = testkit::db().await;
    let (hub, carrier, runner, carrier_journal, runner_journal) = setup_two_members(&pool).await;
    let owner = owner_for(&hub, carrier.machine_id, 1).await;
    let (pending_job, pending_command) =
        insert_unresolved_job(&pool, hub.installation.owner_id, carrier.machine_id, false).await;
    let (claimed_job, claimed_command) =
        insert_unresolved_job(&pool, hub.installation.owner_id, runner.machine_id, true).await;
    // Фикстура и реальный begin создаются до подключения участников: без живого
    // сеанса фоновая выдача не захватит старт, а поднятый запрет удержит его позже.
    let view = maintenance::begin(&pool, &owner, "upgrade with work")
        .await
        .unwrap();
    assert_eq!(view.unresolved_attempts, 2, "{view:?}");
    assert_eq!(view.pending_undelivered_starts, 1, "{view:?}");
    let pending_attempt = view
        .attempts
        .iter()
        .find(|attempt| attempt.job_id == pending_job)
        .expect("pending job captured");
    assert_eq!(pending_attempt.issue, AttemptKind::PendingUndeliveredStart);
    assert_eq!(pending_attempt.command_id, Some(pending_command));
    assert_eq!(pending_attempt.command_dispatch_attempt, Some(0));
    assert!(!pending_attempt.resolved);
    let claimed_attempt = view
        .attempts
        .iter()
        .find(|attempt| attempt.job_id == claimed_job)
        .expect("claimed job captured");
    assert_eq!(claimed_attempt.issue, AttemptKind::ClaimedStart);
    assert_eq!(claimed_attempt.command_id, Some(claimed_command));
    assert_eq!(claimed_attempt.command_dispatch_attempt, Some(1));
    assert!(!claimed_attempt.resolved);

    record_lease_wait(&pool, runner.machine_id, claimed_job).await;
    let view = maintenance::inspect(&pool).await.unwrap().unwrap();
    let process_a = Uuid::now_v7();
    let lease_a = Uuid::now_v7();
    let process_b = Uuid::now_v7();
    let lease_b = Uuid::now_v7();
    let peer_a = QuietPeer::connect(
        &hub,
        &carrier,
        peer_spec(carrier_journal, process_a, lease_a, 4),
    )
    .await;
    let peer_b = QuietPeer::connect(
        &hub,
        &runner,
        peer_spec(runner_journal, process_b, lease_b, 4),
    )
    .await;

    let jobs_before: Vec<(Uuid, String, i32)> =
        sqlx::query_as("select id, state, attempt from jobs order by id")
            .fetch_all(&pool)
            .await
            .unwrap();
    let commands_before = command_snapshots(&pool).await;
    let pending_job_before: (String, i32, Option<DateTime<Utc>>) =
        sqlx::query_as("select state, attempt, finished_at from jobs where id=$1")
            .bind(pending_job)
            .fetch_one(&pool)
            .await
            .unwrap();
    let pending_command_before = command_snapshot(&pool, pending_command).await;
    let attempts_before = view.attempts.clone();

    let blocked = maintenance_quiet::begin_worker_quiet(&pool, &hub.registry, &owner)
        .await
        .unwrap();
    assert!(!blocked.ready);
    assert!(blocked.token.is_none());
    assert_eq!(
        blocked.blockers,
        vec![
            QuietBlocker::UnresolvedAttempts { count: 2 },
            QuietBlocker::PendingStarts { count: 1 },
        ],
        "both drained replies must not hide initial work blockers"
    );
    sync_heartbeat_without_start(&peer_a, 1).await;
    sync_heartbeat_without_start(&peer_b, 1).await;
    assert_bound_begin(&peer_a, carrier.machine_id, &view, process_a, lease_a);
    assert_bound_begin(&peer_b, runner.machine_id, &view, process_b, lease_b);

    let jobs_after_probe: Vec<(Uuid, String, i32)> =
        sqlx::query_as("select id, state, attempt from jobs order by id")
            .fetch_all(&pool)
            .await
            .unwrap();
    let commands_after_probe = command_snapshots(&pool).await;
    let attempts_after_probe = maintenance::inspect(&pool).await.unwrap().unwrap().attempts;
    assert_eq!(jobs_after_probe, jobs_before);
    assert_eq!(commands_after_probe, commands_before);
    assert_eq!(attempts_after_probe, attempts_before);

    // Завершается только уже выданная (claimed) попытка; ожидающий старт не трогаем.
    finish_claimed_job(&pool, runner.machine_id, claimed_job).await;
    let after = maintenance::inspect(&pool).await.unwrap().unwrap();
    assert_eq!(after.unresolved_attempts, 1, "{after:?}");
    assert_eq!(after.pending_undelivered_starts, 1, "{after:?}");
    let pending_after = after
        .attempts
        .iter()
        .find(|attempt| attempt.job_id == pending_job)
        .expect("pending job captured");
    assert!(!pending_after.resolved);
    let claimed_after = after
        .attempts
        .iter()
        .find(|attempt| attempt.job_id == claimed_job)
        .expect("claimed job captured");
    assert!(claimed_after.resolved);
    let pending_job_after: (String, i32, Option<DateTime<Utc>>) =
        sqlx::query_as("select state, attempt, finished_at from jobs where id=$1")
            .bind(pending_job)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(pending_job_after, pending_job_before);
    assert_eq!(
        command_snapshot(&pool, pending_command).await,
        pending_command_before
    );
    assert_eq!(command_snapshots(&pool).await.len(), commands_before.len());
    let claimed_command_after = command_snapshot(&pool, claimed_command).await;
    assert_eq!(claimed_command_after.3, "completed");
    assert_eq!(claimed_command_after.5, 1);
    assert!(claimed_command_after.8.is_some());
    let claimed_job_row: (String, Option<i32>) =
        sqlx::query_as("select state, exit_code from jobs where id=$1")
            .bind(claimed_job)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(claimed_job_row, ("succeeded".into(), Some(0)));

    let stuck = maintenance_quiet::check_worker_quiet(&pool, &hub.registry, &owner)
        .await
        .unwrap();
    assert!(!stuck.ready);
    assert!(stuck.token.is_none());
    assert_eq!(
        stuck.blockers,
        vec![
            QuietBlocker::UnresolvedAttempts { count: 1 },
            QuietBlocker::PendingStarts { count: 1 },
        ]
    );
    sync_heartbeat_without_start(&peer_a, 2).await;
    sync_heartbeat_without_start(&peer_b, 2).await;
    assert_eq!(peer_a.requests().len(), 1);
    assert_eq!(peer_b.requests().len(), 1);
    peer_a.close(&hub, carrier.machine_id).await;
    peer_b.close(&hub, runner.machine_id).await;
    finish_hub(hub).await;
}

#[tokio::test]
async fn begin_with_work_and_missing_peer_contacts_reachable_sibling() {
    let pool = testkit::db().await;
    let (hub, carrier, runner, carrier_journal, _runner_journal) = setup_two_members(&pool).await;
    let owner = owner_for(&hub, carrier.machine_id, 1).await;
    let _unresolved =
        insert_unresolved_job(&pool, hub.installation.owner_id, carrier.machine_id, false).await;
    let view = maintenance::begin(&pool, &owner, "upgrade with missing peer")
        .await
        .unwrap();
    assert_eq!(view.unresolved_attempts, 1, "{view:?}");
    assert_eq!(view.pending_undelivered_starts, 1, "{view:?}");
    let process = Uuid::now_v7();
    let lease = Uuid::now_v7();
    let peer = QuietPeer::connect(
        &hub,
        &carrier,
        peer_spec(carrier_journal, process, lease, 4),
    )
    .await;

    let outcome = maintenance_quiet::begin_worker_quiet(&pool, &hub.registry, &owner)
        .await
        .unwrap();
    assert!(!outcome.ready);
    assert!(outcome.token.is_none());
    assert!(
        outcome
            .blockers
            .contains(&QuietBlocker::UnresolvedAttempts { count: 1 })
    );
    assert!(
        outcome
            .blockers
            .contains(&QuietBlocker::PendingStarts { count: 1 })
    );
    assert!(
        outcome.blockers.contains(&QuietBlocker::MissingSession {
            machine_id: runner.machine_id,
        }),
        "{:?}",
        outcome.blockers
    );
    sync_heartbeat_without_start(&peer, 1).await;
    assert_bound_begin(&peer, carrier.machine_id, &view, process, lease);
    peer.close(&hub, carrier.machine_id).await;
    finish_hub(hub).await;
}

#[tokio::test]
async fn begin_with_claimed_start_contacts_peer_then_fresh_status_after_fact() {
    let pool = testkit::db().await;
    let (hub, machine, journal) = setup(&pool).await;
    let owner = owner_for(&hub, machine.machine_id, 1).await;
    let (claimed_job, claimed_command) =
        insert_unresolved_job(&pool, hub.installation.owner_id, machine.machine_id, true).await;
    // Реальный begin до подключения пира не даёт фоновой выдаче перехватить старт.
    let view = maintenance::begin(&pool, &owner, "upgrade with claimed start")
        .await
        .unwrap();
    assert_eq!(view.unresolved_attempts, 1, "{view:?}");
    assert_eq!(view.pending_undelivered_starts, 0, "{view:?}");
    let attempt = view
        .attempts
        .iter()
        .find(|attempt| attempt.job_id == claimed_job)
        .expect("claimed job captured");
    assert_eq!(attempt.issue, AttemptKind::ClaimedStart);
    assert_eq!(attempt.command_id, Some(claimed_command));
    assert_eq!(attempt.command_dispatch_attempt, Some(1));
    assert!(!attempt.resolved);
    record_lease_wait(&pool, machine.machine_id, claimed_job).await;
    let process = Uuid::now_v7();
    let lease = Uuid::now_v7();
    let peer = QuietPeer::connect(&hub, &machine, peer_spec(journal, process, lease, 4)).await;
    peer.set_mode(Mode::Hold);

    let mut begin = tokio::spawn({
        let pool = pool.clone();
        let registry = hub.registry.clone();
        let owner = owner.clone();
        async move { maintenance_quiet::begin_worker_quiet(&pool, &registry, &owner).await }
    });
    let early = tokio::select! {
        result = &mut begin => Some(result.unwrap().unwrap()),
        _ = peer.wait_seen(1) => None,
    };
    if let Some(outcome) = early {
        sync_heartbeat_without_start(&peer, 1).await;
        assert!(!outcome.ready);
        assert!(outcome.token.is_none());
        assert!(
            peer.requests().iter().any(|request| {
                JobQuietAction::try_from(request.action).ok() == Some(JobQuietAction::Begin)
            }),
            "Begin returned without reaching the live peer: {:?}",
            outcome.blockers
        );
        panic!(
            "Begin returned before the held peer reply: {:?}",
            outcome.blockers
        );
    }
    assert_bound_begin(&peer, machine.machine_id, &view, process, lease);
    assert!(
        !begin.is_finished(),
        "checked Begin must wait for the held peer reply"
    );

    finish_claimed_job(&pool, machine.machine_id, claimed_job).await;
    let after = maintenance::inspect(&pool).await.unwrap().unwrap();
    assert_eq!(after.unresolved_attempts, 0, "{after:?}");
    assert_eq!(after.pending_undelivered_starts, 0, "{after:?}");
    assert!(after.attempts.iter().all(|attempt| attempt.resolved));
    let job_row: (String, Option<i32>) =
        sqlx::query_as("select state, exit_code from jobs where id=$1")
            .bind(claimed_job)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(job_row, ("succeeded".into(), Some(0)));
    let command_after = command_snapshot(&pool, claimed_command).await;
    assert_eq!(command_after.3, "completed");
    assert_eq!(command_after.5, 1);
    assert!(command_after.8.is_some());
    assert!(
        !begin.is_finished(),
        "Begin must still await the held reply after the fact commits"
    );

    peer.release_held();
    let outcome = within("held begin reply", begin).await.unwrap().unwrap();
    assert!(!outcome.ready);
    assert!(outcome.token.is_none());
    assert_eq!(
        outcome.blockers,
        vec![QuietBlocker::UnresolvedAttempts { count: 1 }],
        "initial work blocker must survive completion during Begin"
    );

    peer.set_mode(Mode::Drained);
    let fresh = maintenance_quiet::check_worker_quiet(&pool, &hub.registry, &owner)
        .await
        .unwrap();
    assert!(
        fresh.ready,
        "blockers after committed completion: {:?}",
        fresh.blockers
    );
    let token = fresh.token.as_ref().expect("fresh verified token");
    assert!(
        maintenance_quiet::verify_quiet_token(&pool, &hub.registry, token)
            .await
            .unwrap()
    );
    sync_heartbeat_without_start(&peer, 2).await;
    let requests = peer.requests();
    assert_eq!(requests.len(), 2, "{requests:?}");
    assert_eq!(
        JobQuietAction::try_from(requests[1].action).ok(),
        Some(JobQuietAction::Status)
    );
    peer.close(&hub, machine.machine_id).await;
    finish_hub(hub).await;
}

async fn assert_work_with_hard_blocker_sends_no_begin(pool: &PgPool, hard_blocker: &str) {
    let (hub, machine, journal) = setup(pool).await;
    let owner = owner_for(&hub, machine.machine_id, 1).await;
    let _unresolved =
        insert_unresolved_job(pool, hub.installation.owner_id, machine.machine_id, false).await;
    // Реальный begin до подключения пира исключает фоновый захват старта.
    let view = maintenance::begin(pool, &owner, "upgrade with work")
        .await
        .unwrap();
    assert_eq!(view.unresolved_attempts, 1, "{view:?}");
    assert_eq!(view.pending_undelivered_starts, 1, "{view:?}");
    let probe_owner = if hard_blocker == "wrong_owner" {
        owner_for(&hub, machine.machine_id, 2).await
    } else {
        owner.clone()
    };
    if hard_blocker == "scope_drift" {
        sqlx::query(
            "update machines
                set remote_admission_generation = remote_admission_generation + 1
              where id=$1",
        )
        .bind(machine.machine_id)
        .execute(pool)
        .await
        .unwrap();
    } else if hard_blocker == "unknown_handoff" {
        maintenance::mark_handoff_unknown(pool, &owner)
            .await
            .unwrap();
    }
    let process = Uuid::now_v7();
    let lease = Uuid::now_v7();
    let peer = QuietPeer::connect(&hub, &machine, peer_spec(journal, process, lease, 4)).await;
    let outcome = maintenance_quiet::begin_worker_quiet(pool, &hub.registry, &probe_owner)
        .await
        .unwrap();
    assert!(!outcome.ready, "{hard_blocker}: {:?}", outcome.blockers);
    assert!(outcome.token.is_none(), "{hard_blocker}");
    assert!(
        outcome
            .blockers
            .iter()
            .any(|blocker| matches!(blocker, QuietBlocker::UnresolvedAttempts { count: 1 })),
        "{hard_blocker}: {:?}",
        outcome.blockers
    );
    assert!(
        outcome
            .blockers
            .iter()
            .any(|blocker| matches!(blocker, QuietBlocker::PendingStarts { count: 1 })),
        "{hard_blocker}: {:?}",
        outcome.blockers
    );
    let hard_present = match hard_blocker {
        "wrong_owner" => outcome.blockers.iter().any(|blocker| {
            matches!(
                blocker,
                QuietBlocker::ScopeChanged { reason } if reason == "owner_mismatch"
            )
        }),
        "scope_drift" => outcome
            .blockers
            .iter()
            .any(|blocker| matches!(blocker, QuietBlocker::ScopeChanged { .. })),
        "unknown_handoff" => outcome
            .blockers
            .iter()
            .any(|blocker| matches!(blocker, QuietBlocker::HandoffUnknown)),
        other => panic!("unknown case {other}"),
    };
    assert!(hard_present, "{hard_blocker}: {:?}", outcome.blockers);
    // Heartbeat-барьер: отсутствие Begin проверяется после обработки всех
    // отправленных до ack кадров того же потока пира.
    sync_heartbeat_without_start(&peer, 1).await;
    assert!(
        peer.requests().is_empty(),
        "{hard_blocker} must not send Begin: {:?}",
        peer.requests()
    );
    peer.close(&hub, machine.machine_id).await;
    finish_hub(hub).await;
}

#[tokio::test]
async fn begin_with_work_and_wrong_owner_sends_no_begin() {
    let pool = testkit::db().await;
    assert_work_with_hard_blocker_sends_no_begin(&pool, "wrong_owner").await;
}

#[tokio::test]
async fn begin_with_work_and_unknown_handoff_sends_no_begin() {
    let pool = testkit::db().await;
    assert_work_with_hard_blocker_sends_no_begin(&pool, "unknown_handoff").await;
}

#[tokio::test]
async fn begin_with_work_and_scope_drift_sends_no_begin() {
    let pool = testkit::db().await;
    assert_work_with_hard_blocker_sends_no_begin(&pool, "scope_drift").await;
}

async fn ready_zero_token(
    pool: &PgPool,
    registry: &Registry,
    owner: &MaintenanceOwner,
) -> maintenance_quiet::VerifiedQuiet {
    let outcome = maintenance_quiet::check_worker_quiet(pool, registry, owner)
        .await
        .unwrap();
    assert!(outcome.ready, "blockers: {:?}", outcome.blockers);
    outcome.token.expect("ready token")
}

async fn assert_zero_tail_blocked(
    pool: &PgPool,
    registry: &Registry,
    owner: &MaintenanceOwner,
    expected: QuietBlocker,
) {
    let outcome = maintenance_quiet::check_worker_quiet(pool, registry, owner)
        .await
        .unwrap();
    assert!(!outcome.ready, "blockers: {:?}", outcome.blockers);
    assert!(outcome.token.is_none());
    assert_eq!(outcome.blockers, vec![expected]);
}

async fn assert_token_rejected_without_probe(
    pool: &PgPool,
    registry: &Registry,
    token: &maintenance_quiet::VerifiedQuiet,
    peer: &QuietPeer,
    heartbeat_seq: u64,
    expected_requests: usize,
) {
    assert!(
        !maintenance_quiet::verify_quiet_token(pool, registry, token)
            .await
            .unwrap()
    );
    // Heartbeat-барьер: проверка токена не должна порождать новых запросов пиру.
    peer.sync_heartbeat(heartbeat_seq).await;
    assert_eq!(peer.requests().len(), expected_requests);
    assert!(peer.start_commands().is_empty());
}

#[tokio::test]
async fn zero_tail_proof_rejects_global_journal_conflicts_and_ignores_unrelated() {
    let pool = testkit::db().await;
    let (hub, machine, journal) = setup(&pool).await;
    let owner = owner_for(&hub, machine.machine_id, 1).await;
    let other = machines::add(&pool, hub.installation.owner_id, "quiet-other")
        .await
        .unwrap();
    let other_journal = Uuid::now_v7();
    let unrelated_stop_journal = Uuid::now_v7();
    sqlx::query("update machines set cj_journal_id=$2 where id=$1")
        .bind(other.machine_id)
        .bind(other_journal)
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query(
        "insert into journal_cursors(machine_id, journal_id, kind, committed_seq)
         values($1, $2, 'cj', 5)",
    )
    .bind(other.machine_id)
    .bind(other_journal)
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        "insert into journal_stops(journal_id, machine_id, kind, seq, reason)
         values($1, $2, 'cj', 2, 'unrelated_stop')",
    )
    .bind(unrelated_stop_journal)
    .bind(other.machine_id)
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query("delete from journal_cursors where machine_id=$1 and journal_id=$2")
        .bind(machine.machine_id)
        .bind(journal)
        .execute(&pool)
        .await
        .unwrap();

    let process = Uuid::now_v7();
    let lease = Uuid::now_v7();
    let peer = QuietPeer::connect(&hub, &machine, peer_spec(journal, process, lease, 0)).await;
    maintenance::begin(&pool, &owner, "upgrade zero tail")
        .await
        .unwrap();

    let token = ready_zero_token(&pool, &hub.registry, &owner).await;
    assert!(
        maintenance_quiet::verify_quiet_token(&pool, &hub.registry, &token)
            .await
            .unwrap()
    );

    // Чужой курсор того же journal_id блокирует и токен, и свежий STATUS.
    sqlx::query(
        "insert into journal_cursors(machine_id, journal_id, kind, committed_seq)
         values($1, $2, 'cj', 0)",
    )
    .bind(other.machine_id)
    .bind(journal)
    .execute(&pool)
    .await
    .unwrap();
    assert_token_rejected_without_probe(&pool, &hub.registry, &token, &peer, 1, 1).await;
    assert_zero_tail_blocked(
        &pool,
        &hub.registry,
        &owner,
        QuietBlocker::JournalNotCurrent {
            machine_id: machine.machine_id,
        },
    )
    .await;
    sqlx::query("delete from journal_cursors where machine_id=$1 and journal_id=$2")
        .bind(other.machine_id)
        .bind(journal)
        .execute(&pool)
        .await
        .unwrap();
    let token = ready_zero_token(&pool, &hub.registry, &owner).await;

    // Чужая остановка того же journal_id блокирует независимо от владельца строки.
    sqlx::query(
        "insert into journal_stops(journal_id, machine_id, kind, seq, reason)
         values($1, $2, 'cj', 3, 'foreign_stop')",
    )
    .bind(journal)
    .bind(other.machine_id)
    .execute(&pool)
    .await
    .unwrap();
    assert_token_rejected_without_probe(&pool, &hub.registry, &token, &peer, 2, 3).await;
    assert_zero_tail_blocked(
        &pool,
        &hub.registry,
        &owner,
        QuietBlocker::JournalStopped {
            machine_id: machine.machine_id,
        },
    )
    .await;
    sqlx::query("delete from journal_stops where journal_id=$1")
        .bind(journal)
        .execute(&pool)
        .await
        .unwrap();
    let token = ready_zero_token(&pool, &hub.registry, &owner).await;

    // Дублирующийся указатель текущего CJ на другой машине при отсутствии курсора и нуле.
    sqlx::query("update machines set cj_journal_id=$2 where id=$1")
        .bind(other.machine_id)
        .bind(journal)
        .execute(&pool)
        .await
        .unwrap();
    assert_token_rejected_without_probe(&pool, &hub.registry, &token, &peer, 3, 5).await;
    assert_zero_tail_blocked(
        &pool,
        &hub.registry,
        &owner,
        QuietBlocker::JournalNotCurrent {
            machine_id: machine.machine_id,
        },
    )
    .await;
    sqlx::query("update machines set cj_journal_id=$2 where id=$1")
        .bind(other.machine_id)
        .bind(other_journal)
        .execute(&pool)
        .await
        .unwrap();
    let token = ready_zero_token(&pool, &hub.registry, &owner).await;

    // Неверный вид и отрицательный курсор текущей машины — отказ без запроса.
    sqlx::query(
        "insert into journal_cursors(machine_id, journal_id, kind, committed_seq)
         values($1, $2, 'sj', 0)",
    )
    .bind(machine.machine_id)
    .bind(journal)
    .execute(&pool)
    .await
    .unwrap();
    assert_token_rejected_without_probe(&pool, &hub.registry, &token, &peer, 4, 7).await;
    sqlx::query(
        "update journal_cursors set kind='cj', committed_seq=-1
          where machine_id=$1 and journal_id=$2",
    )
    .bind(machine.machine_id)
    .bind(journal)
    .execute(&pool)
    .await
    .unwrap();
    assert_token_rejected_without_probe(&pool, &hub.registry, &token, &peer, 5, 7).await;
    assert_zero_tail_blocked(
        &pool,
        &hub.registry,
        &owner,
        QuietBlocker::JournalInvalid {
            machine_id: machine.machine_id,
        },
    )
    .await;
    sqlx::query("delete from journal_cursors where machine_id=$1 and journal_id=$2")
        .bind(machine.machine_id)
        .bind(journal)
        .execute(&pool)
        .await
        .unwrap();
    let token = ready_zero_token(&pool, &hub.registry, &owner).await;
    assert!(
        maintenance_quiet::verify_quiet_token(&pool, &hub.registry, &token)
            .await
            .unwrap()
    );
    peer.sync_heartbeat(6).await;
    assert_eq!(peer.requests().len(), 9);
    assert!(peer.start_commands().is_empty());
    peer.close(&hub, machine.machine_id).await;
    finish_hub(hub).await;
}

#[tokio::test]
async fn validation_uses_consistent_journal_snapshot_for_mixed_state() {
    let pool = testkit::db().await;
    let (hub, machine, journal) = setup(&pool).await;
    let owner = owner_for(&hub, machine.machine_id, 1).await;
    sqlx::query(
        "update journal_cursors set committed_seq=3
          where machine_id=$1 and journal_id=$2",
    )
    .bind(machine.machine_id)
    .bind(journal)
    .execute(&pool)
    .await
    .unwrap();
    let process = Uuid::now_v7();
    let lease = Uuid::now_v7();
    let peer = QuietPeer::connect(&hub, &machine, peer_spec(journal, process, lease, 4)).await;
    peer.set_mode(Mode::Hold);
    maintenance::begin(&pool, &owner, "upgrade mixed snapshot")
        .await
        .unwrap();
    let check = tokio::spawn({
        let pool = pool.clone();
        let registry = hub.registry.clone();
        let owner = owner.clone();
        async move { maintenance_quiet::check_worker_quiet(&pool, &registry, &owner).await }
    });
    peer.wait_seen(1).await;

    // Пир уже подключён и получил запрос; блокировка таблицы берётся только теперь,
    // до отпускания ответа, чтобы чтение курсора гарантированно упёрлось в неё.
    let mut lock = canterlot_hub::db::begin(&pool).await.unwrap();
    within("lock journal cursors", async {
        sqlx::query("lock table journal_cursors in access exclusive mode")
            .execute(&mut *lock)
            .await
            .unwrap();
    })
    .await;
    let locker_pid: i32 = sqlx::query_scalar("select pg_backend_pid()")
        .fetch_one(&mut *lock)
        .await
        .unwrap();
    peer.release_held();

    within("cursor waiter", async {
        loop {
            let waiter: Option<i32> = sqlx::query_scalar(
                "select pid from pg_stat_activity
                  where datname = current_database()
                    and wait_event_type = 'Lock'
                    and $1 = any(pg_blocking_pids(pid))
                    and query like '%from journal_cursors%'
                  order by pid limit 1",
            )
            .bind(locker_pid)
            .fetch_optional(&pool)
            .await
            .unwrap();
            if waiter.is_some() {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await;

    // Фиксация переводит курсор в 4 и одновременно ставит остановку: ни старое,
    // ни новое состояние не является валидным доказательством.
    sqlx::query(
        "update journal_cursors set committed_seq=4
          where machine_id=$1 and journal_id=$2",
    )
    .bind(machine.machine_id)
    .bind(journal)
    .execute(&mut *lock)
    .await
    .unwrap();
    sqlx::query(
        "insert into journal_stops(journal_id, machine_id, kind, seq, reason)
         values($1, $2, 'cj', 5, 'mixed_snapshot')",
    )
    .bind(journal)
    .bind(machine.machine_id)
    .execute(&mut *lock)
    .await
    .unwrap();
    lock.commit().await.unwrap();

    let outcome = within("mixed snapshot check", check)
        .await
        .unwrap()
        .unwrap();
    assert!(!outcome.ready);
    assert!(outcome.token.is_none());
    assert_eq!(
        outcome.blockers,
        vec![QuietBlocker::JournalNotCommitted {
            machine_id: machine.machine_id,
            local: 4,
            committed: Some(3),
        }]
    );
    peer.close(&hub, machine.machine_id).await;
    finish_hub(hub).await;
}

#[tokio::test]
async fn mixed_pending_and_claimed_work_withdraws_exact_pending_then_finishes_claimed() {
    let pool = testkit::db().await;
    let (hub, carrier, runner, carrier_journal, runner_journal) = setup_two_members(&pool).await;
    let owner = owner_for(&hub, carrier.machine_id, 1).await;
    let (pending_job, pending_command) =
        insert_unresolved_job(&pool, hub.installation.owner_id, carrier.machine_id, false).await;
    let (claimed_job, claimed_command) =
        insert_unresolved_job(&pool, hub.installation.owner_id, runner.machine_id, true).await;
    sqlx::query(
        "update commands
            set payload = payload || jsonb_build_object(
                'workdir','/tmp/w','shell','true','env','[]'::jsonb,
                'timeout_seconds',60,'lease','none')
          where id=$1",
    )
    .bind(pending_command)
    .execute(&pool)
    .await
    .unwrap();

    let view = maintenance::begin(&pool, &owner, "upgrade mixed work")
        .await
        .unwrap();
    assert_eq!(view.unresolved_attempts, 2, "{view:?}");
    assert_eq!(view.pending_undelivered_starts, 1, "{view:?}");
    let pending_attempt = view
        .attempts
        .iter()
        .find(|attempt| attempt.job_id == pending_job)
        .expect("pending attempt captured")
        .clone();
    let claimed_attempt = view
        .attempts
        .iter()
        .find(|attempt| attempt.job_id == claimed_job)
        .expect("claimed attempt captured")
        .clone();
    assert_eq!(pending_attempt.issue, AttemptKind::PendingUndeliveredStart);
    assert_eq!(claimed_attempt.issue, AttemptKind::ClaimedStart);
    let start = maintenance::MaintenanceStart {
        job_id: pending_attempt.job_id,
        attempt: pending_attempt.attempt,
        machine_id: pending_attempt.machine_id,
        command_id: pending_attempt
            .command_id
            .expect("pending command identity"),
        dispatch_attempt: pending_attempt
            .command_dispatch_attempt
            .expect("pending dispatch generation"),
    };

    record_lease_wait(&pool, runner.machine_id, claimed_job).await;
    let process_a = Uuid::now_v7();
    let lease_a = Uuid::now_v7();
    let process_b = Uuid::now_v7();
    let lease_b = Uuid::now_v7();
    let peer_a = QuietPeer::connect(
        &hub,
        &carrier,
        peer_spec(carrier_journal, process_a, lease_a, 4),
    )
    .await;
    let peer_b = QuietPeer::connect(
        &hub,
        &runner,
        peer_spec(runner_journal, process_b, lease_b, 4),
    )
    .await;

    let blocked = maintenance_quiet::begin_worker_quiet(&pool, &hub.registry, &owner)
        .await
        .unwrap();
    assert!(!blocked.ready);
    assert!(blocked.token.is_none());
    assert_eq!(
        blocked.blockers,
        vec![
            QuietBlocker::UnresolvedAttempts { count: 2 },
            QuietBlocker::PendingStarts { count: 1 },
        ]
    );
    sync_heartbeat_without_start(&peer_a, 1).await;
    sync_heartbeat_without_start(&peer_b, 1).await;
    assert_bound_begin(&peer_a, carrier.machine_id, &view, process_a, lease_a);
    assert_bound_begin(&peer_b, runner.machine_id, &view, process_b, lease_b);

    let evidence_before: i64 =
        sqlx::query_scalar("select count(*) from maintenance_fence_withdrawals")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(evidence_before, 0);
    let inspected = maintenance::inspect(&pool).await.unwrap().unwrap();
    assert_eq!(inspected.unresolved_attempts, 2, "{inspected:?}");
    assert_eq!(inspected.pending_undelivered_starts, 1, "{inspected:?}");
    let still_blocked = maintenance_quiet::check_worker_quiet(&pool, &hub.registry, &owner)
        .await
        .unwrap();
    assert!(!still_blocked.ready);
    assert!(still_blocked.token.is_none());
    assert_eq!(
        still_blocked.blockers,
        vec![
            QuietBlocker::UnresolvedAttempts { count: 2 },
            QuietBlocker::PendingStarts { count: 1 },
        ]
    );
    assert_eq!(peer_a.requests().len(), 1);
    assert_eq!(peer_b.requests().len(), 1);
    let evidence_after_probe: i64 =
        sqlx::query_scalar("select count(*) from maintenance_fence_withdrawals")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(evidence_after_probe, 0);

    let parked = maintenance::park_undelivered_start(&pool, &owner, &start, "proven never sent")
        .await
        .unwrap();
    assert_eq!(parked.pending_undelivered_starts, 0, "{parked:?}");
    assert_eq!(parked.unresolved_attempts, 1, "{parked:?}");
    let pending_after = parked
        .attempts
        .iter()
        .find(|attempt| attempt.job_id == pending_job)
        .expect("pending attempt still recorded");
    assert!(pending_after.resolved, "{pending_after:?}");
    assert_eq!(pending_after.current_job_state.as_deref(), Some("queued"));
    let claimed_after = parked
        .attempts
        .iter()
        .find(|attempt| attempt.job_id == claimed_job)
        .expect("claimed attempt still recorded");
    assert!(!claimed_after.resolved, "{claimed_after:?}");
    let pending_state: String = sqlx::query_scalar("select state from jobs where id=$1")
        .bind(pending_job)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(pending_state, "queued");
    let pending_command_state: String =
        sqlx::query_scalar("select delivery_state from commands where id=$1")
            .bind(pending_command)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(pending_command_state, "completed");

    let waiting = maintenance_quiet::check_worker_quiet(&pool, &hub.registry, &owner)
        .await
        .unwrap();
    assert!(!waiting.ready);
    assert!(waiting.token.is_none());
    assert_eq!(
        waiting.blockers,
        vec![QuietBlocker::UnresolvedAttempts { count: 1 }],
        "{:?}",
        waiting.blockers
    );
    assert_eq!(peer_a.requests().len(), 1);
    assert_eq!(peer_b.requests().len(), 1);
    assert!(peer_a.start_commands().is_empty());
    assert!(peer_b.start_commands().is_empty());

    finish_claimed_job(&pool, runner.machine_id, claimed_job).await;
    let claimed_command_after: String =
        sqlx::query_scalar("select delivery_state from commands where id=$1")
            .bind(claimed_command)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(claimed_command_after, "completed");
    let resolved = maintenance::inspect(&pool).await.unwrap().unwrap();
    assert_eq!(resolved.unresolved_attempts, 0, "{resolved:?}");
    assert_eq!(resolved.pending_undelivered_starts, 0, "{resolved:?}");
    assert!(resolved.attempts.iter().all(|attempt| attempt.resolved));

    let fresh = maintenance_quiet::check_worker_quiet(&pool, &hub.registry, &owner)
        .await
        .unwrap();
    assert!(
        fresh.ready,
        "blockers after completion: {:?}",
        fresh.blockers
    );
    let token = fresh.token.as_ref().expect("fresh verified token");
    assert!(
        maintenance_quiet::verify_quiet_token(&pool, &hub.registry, token)
            .await
            .unwrap()
    );
    sync_heartbeat_without_start(&peer_a, 2).await;
    sync_heartbeat_without_start(&peer_b, 2).await;
    let requests_a = peer_a.requests();
    assert_eq!(requests_a.len(), 2, "{requests_a:?}");
    assert_eq!(
        JobQuietAction::try_from(requests_a[1].action).ok(),
        Some(JobQuietAction::Status)
    );
    let requests_b = peer_b.requests();
    assert_eq!(requests_b.len(), 2, "{requests_b:?}");
    assert_eq!(
        JobQuietAction::try_from(requests_b[1].action).ok(),
        Some(JobQuietAction::Status)
    );
    peer_a.close(&hub, carrier.machine_id).await;
    peer_b.close(&hub, runner.machine_id).await;
    finish_hub(hub).await;
}

async fn barrier_lock(
    pool: &PgPool,
    key: &str,
) -> (sqlx::Transaction<'static, sqlx::Postgres>, i32) {
    let mut tx = canterlot_hub::db::begin(pool).await.unwrap();
    sqlx::query("select pg_advisory_xact_lock(hashtextextended($1,0))")
        .bind(key)
        .execute(&mut *tx)
        .await
        .unwrap();
    let pid: i32 = sqlx::query_scalar("select pg_backend_pid()")
        .fetch_one(&mut *tx)
        .await
        .unwrap();
    (tx, pid)
}

async fn wait_for_advisory_query(pool: &PgPool, barrier_pid: i32, pattern: &str, expected: i64) {
    within("advisory lock waiter", async {
        loop {
            let count: i64 = sqlx::query_scalar(
                "select count(*) from pg_stat_activity
                  where datname = current_database()
                    and wait_event_type = 'Lock'
                    and wait_event = 'advisory'
                    and $1 = any(pg_blocking_pids(pid))
                    and query like $2",
            )
            .bind(barrier_pid)
            .bind(pattern)
            .fetch_one(pool)
            .await
            .unwrap();
            if count >= expected {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await;
}

async fn start_consume_waiting_on_machine(
    pool: &PgPool,
    registry: &Registry,
    owner: &MaintenanceOwner,
    token: &maintenance_quiet::VerifiedQuiet,
    machine: Uuid,
) -> (
    sqlx::Transaction<'static, sqlx::Postgres>,
    tokio::task::JoinHandle<
        Result<maintenance_quiet::HandoffDecision, maintenance_quiet::HandoffError>,
    >,
) {
    let key = format!("canterlot:jobs:{machine}");
    let (barrier, pid) = barrier_lock(pool, &key).await;
    let task = tokio::spawn({
        let pool = pool.clone();
        let registry = registry.clone();
        let owner = owner.clone();
        let token = token.clone();
        async move {
            maintenance_quiet::consume_handoff_decision(&pool, &registry, &owner, &token).await
        }
    });
    wait_for_advisory_query(pool, pid, "%canterlot:jobs:%", 1).await;
    (barrier, task)
}

#[tokio::test]
async fn consume_handoff_has_single_winner_for_simultaneous_identical_clones() {
    let pool = testkit::db().await;
    let (hub, machine, journal) = setup(&pool).await;
    let owner = owner_for(&hub, machine.machine_id, 1).await;
    maintenance::begin(&pool, &owner, "upgrade").await.unwrap();
    let process = Uuid::now_v7();
    let lease = Uuid::now_v7();
    let peer = QuietPeer::connect(&hub, &machine, peer_spec(journal, process, lease, 4)).await;
    let token = ready_zero_token(&pool, &hub.registry, &owner).await;

    let (barrier, pid) = barrier_lock(&pool, "canterlot:job-maintenance:fence").await;
    let first = tokio::spawn({
        let pool = pool.clone();
        let registry = hub.registry.clone();
        let owner = owner.clone();
        let token = token.clone();
        async move {
            maintenance_quiet::consume_handoff_decision(&pool, &registry, &owner, &token).await
        }
    });
    let second = tokio::spawn({
        let pool = pool.clone();
        let registry = hub.registry.clone();
        let owner = owner.clone();
        let token = token.clone();
        async move {
            maintenance_quiet::consume_handoff_decision(&pool, &registry, &owner, &token).await
        }
    });
    wait_for_advisory_query(&pool, pid, "%job-maintenance:fence%", 2).await;
    barrier.commit().await.unwrap();

    let first = within("first consumer", first).await.unwrap();
    let second = within("second consumer", second).await.unwrap();
    let mut winners = 0;
    let mut already_consumed = 0;
    for outcome in [first, second] {
        match outcome {
            Ok(decision) => {
                winners += 1;
                assert_eq!(decision.owner(), &owner);
            }
            Err(maintenance_quiet::HandoffError::AlreadyConsumed) => already_consumed += 1,
            Err(other) => panic!("unexpected competitor refusal: {other:?}"),
        }
    }
    assert_eq!(winners, 1, "exactly one competitor must win");
    assert_eq!(already_consumed, 1, "the other competitor must see refusal");

    let view = maintenance::inspect(&pool).await.unwrap().unwrap();
    assert_eq!(view.owner, owner);
    assert_eq!(view.state, maintenance::MaintenanceState::Held);
    assert_eq!(view.handoff, maintenance::HandoffState::Unknown);
    assert!(view.handoff_unknown_at.is_some());

    let retry = maintenance_quiet::consume_handoff_decision(&pool, &hub.registry, &owner, &token)
        .await
        .expect_err("identical clone cannot grant twice");
    match retry {
        maintenance_quiet::HandoffError::Blocked(blockers) => {
            assert!(
                blockers.contains(&QuietBlocker::HandoffUnknown),
                "{blockers:?}"
            );
        }
        other => panic!("unexpected retry refusal: {other:?}"),
    }
    peer.close(&hub, machine.machine_id).await;
    finish_hub(hub).await;
}

#[tokio::test]
async fn consume_handoff_cannot_recover_lost_success() {
    let pool = testkit::db().await;
    let (hub, machine, journal) = setup(&pool).await;
    let owner = owner_for(&hub, machine.machine_id, 1).await;
    maintenance::begin(&pool, &owner, "upgrade").await.unwrap();
    let process = Uuid::now_v7();
    let lease = Uuid::now_v7();
    let peer = QuietPeer::connect(&hub, &machine, peer_spec(journal, process, lease, 4)).await;
    let token = ready_zero_token(&pool, &hub.registry, &owner).await;

    let decision =
        maintenance_quiet::consume_handoff_decision(&pool, &hub.registry, &owner, &token)
            .await
            .unwrap();
    assert_eq!(decision.owner(), &owner);
    drop(decision);

    let retry = maintenance_quiet::consume_handoff_decision(&pool, &hub.registry, &owner, &token)
        .await
        .expect_err("lost decision must not be recoverable");
    match retry {
        maintenance_quiet::HandoffError::Blocked(blockers) => {
            assert!(
                blockers.contains(&QuietBlocker::HandoffUnknown),
                "{blockers:?}"
            );
        }
        other => panic!("unexpected lost-success refusal: {other:?}"),
    }
    let outcome = maintenance_quiet::check_worker_quiet(&pool, &hub.registry, &owner)
        .await
        .unwrap();
    assert!(!outcome.ready);
    assert!(outcome.token.is_none());
    assert!(outcome.blockers.contains(&QuietBlocker::HandoffUnknown));
    let abort = maintenance::abort_pre_handoff(&pool, &owner, "late cancel")
        .await
        .expect_err("unknown handoff cannot be aborted");
    assert!(matches!(
        abort,
        canterlot_hub::maintenance::MaintenanceError::HandoffUnknown
    ));
    let release = maintenance_quiet::release_worker_after_abort(&pool, &hub.registry, &owner)
        .await
        .unwrap();
    assert!(!release.released);
    assert!(release.blockers.contains(&QuietBlocker::HandoffUnknown));
    let view = maintenance::inspect(&pool).await.unwrap().unwrap();
    assert_eq!(view.state, maintenance::MaintenanceState::Held);
    assert_eq!(view.handoff, maintenance::HandoffState::Unknown);
    peer.close(&hub, machine.machine_id).await;
    finish_hub(hub).await;
}

#[tokio::test]
async fn consume_handoff_refuses_marker_only_unknown() {
    let pool = testkit::db().await;
    let (hub, machine, journal) = setup(&pool).await;
    let owner = owner_for(&hub, machine.machine_id, 1).await;
    maintenance::begin(&pool, &owner, "upgrade").await.unwrap();
    let process = Uuid::now_v7();
    let lease = Uuid::now_v7();
    let peer = QuietPeer::connect(&hub, &machine, peer_spec(journal, process, lease, 4)).await;
    let token = ready_zero_token(&pool, &hub.registry, &owner).await;

    let marked = maintenance::mark_handoff_unknown(&pool, &owner)
        .await
        .unwrap();
    assert_eq!(marked.handoff, maintenance::HandoffState::Unknown);
    let marked_again = maintenance::mark_handoff_unknown(&pool, &owner)
        .await
        .unwrap();
    assert_eq!(marked_again.handoff, maintenance::HandoffState::Unknown);
    assert_eq!(marked_again.handoff_unknown_at, marked.handoff_unknown_at);

    let refused = maintenance_quiet::consume_handoff_decision(&pool, &hub.registry, &owner, &token)
        .await
        .expect_err("marker-only unknown is not a grant");
    match refused {
        maintenance_quiet::HandoffError::Blocked(blockers) => {
            assert!(
                blockers.contains(&QuietBlocker::HandoffUnknown),
                "{blockers:?}"
            );
        }
        other => panic!("unexpected marker-only refusal: {other:?}"),
    }
    let view = maintenance::inspect(&pool).await.unwrap().unwrap();
    assert_eq!(view.state, maintenance::MaintenanceState::Held);
    assert_eq!(view.handoff, maintenance::HandoffState::Unknown);
    assert!(view.handoff_unknown_at.is_some());
    peer.close(&hub, machine.machine_id).await;
    finish_hub(hub).await;
}

#[tokio::test]
async fn consume_handoff_refuses_wrong_owner_round_and_scope() {
    let pool = testkit::db().await;
    let (hub, machine, journal) = setup(&pool).await;
    let owner = owner_for(&hub, machine.machine_id, 1).await;
    maintenance::begin(&pool, &owner, "upgrade").await.unwrap();
    let process = Uuid::now_v7();
    let lease = Uuid::now_v7();
    let peer = QuietPeer::connect(&hub, &machine, peer_spec(journal, process, lease, 4)).await;
    let token = ready_zero_token(&pool, &hub.registry, &owner).await;

    let wrong_owners = [
        MaintenanceOwner {
            installation_id: Uuid::now_v7(),
            ..owner.clone()
        },
        MaintenanceOwner {
            operation_id: Uuid::now_v7(),
            ..owner.clone()
        },
        MaintenanceOwner {
            round: owner.round + 1,
            ..owner.clone()
        },
        MaintenanceOwner {
            coordinator_id: Uuid::now_v7(),
            ..owner.clone()
        },
        MaintenanceOwner {
            coordinator_generation: Uuid::now_v7(),
            ..owner.clone()
        },
        MaintenanceOwner {
            carrier_id: Uuid::now_v7(),
            ..owner.clone()
        },
    ];
    for wrong in wrong_owners {
        let refused =
            maintenance_quiet::consume_handoff_decision(&pool, &hub.registry, &wrong, &token)
                .await
                .expect_err("wrong owner must not consume the exact owner's proof");
        assert!(
            matches!(&refused, maintenance_quiet::HandoffError::StaleProof),
            "{refused:?}"
        );
        let view = maintenance::inspect(&pool).await.unwrap().unwrap();
        assert_eq!(view.state, maintenance::MaintenanceState::Held);
        assert_eq!(view.handoff, maintenance::HandoffState::None);
        assert!(view.handoff_unknown_at.is_none());
    }

    sqlx::query(
        "update machines
            set remote_admission_generation = remote_admission_generation + 1
          where id=$1",
    )
    .bind(machine.machine_id)
    .execute(&pool)
    .await
    .unwrap();
    let drift = maintenance_quiet::consume_handoff_decision(&pool, &hub.registry, &owner, &token)
        .await
        .expect_err("scope drift invalidates the proof");
    match drift {
        maintenance_quiet::HandoffError::Blocked(blockers) => {
            assert!(
                blockers
                    .iter()
                    .any(|blocker| matches!(blocker, QuietBlocker::ScopeChanged { .. })),
                "{blockers:?}"
            );
        }
        other => panic!("unexpected scope refusal: {other:?}"),
    }
    let view = maintenance::inspect(&pool).await.unwrap().unwrap();
    assert_eq!(view.state, maintenance::MaintenanceState::Held);
    assert_eq!(view.handoff, maintenance::HandoffState::None);
    assert!(view.scope_changed);
    peer.close(&hub, machine.machine_id).await;
    finish_hub(hub).await;
}

#[tokio::test]
async fn consume_handoff_refuses_abort_winning_first() {
    let pool = testkit::db().await;
    let (hub, machine, journal) = setup(&pool).await;
    let owner = owner_for(&hub, machine.machine_id, 1).await;
    maintenance::begin(&pool, &owner, "upgrade").await.unwrap();
    let process = Uuid::now_v7();
    let lease = Uuid::now_v7();
    let peer = QuietPeer::connect(&hub, &machine, peer_spec(journal, process, lease, 4)).await;
    let token = ready_zero_token(&pool, &hub.registry, &owner).await;

    let aborted = maintenance::abort_pre_handoff(&pool, &owner, "cancel first")
        .await
        .unwrap();
    assert_eq!(aborted.state, maintenance::MaintenanceState::Aborted);
    assert_eq!(aborted.handoff, maintenance::HandoffState::None);
    let refused = maintenance_quiet::consume_handoff_decision(&pool, &hub.registry, &owner, &token)
        .await
        .expect_err("abort winning first closes the round without a permit");
    match refused {
        maintenance_quiet::HandoffError::Blocked(blockers) => {
            assert!(
                blockers.contains(&QuietBlocker::FenceNotHeld),
                "{blockers:?}"
            );
        }
        other => panic!("unexpected abort-first refusal: {other:?}"),
    }
    let view = maintenance::inspect(&pool).await.unwrap().unwrap();
    assert_eq!(view.state, maintenance::MaintenanceState::Aborted);
    assert_eq!(view.handoff, maintenance::HandoffState::None);
    assert!(view.handoff_unknown_at.is_none());
    peer.close(&hub, machine.machine_id).await;
    finish_hub(hub).await;
}

#[tokio::test]
async fn consume_handoff_refuses_disconnect_replacement_and_journal_gap() {
    let pool = testkit::db().await;
    let (hub, machine, journal) = setup(&pool).await;
    let owner = owner_for(&hub, machine.machine_id, 1).await;
    maintenance::begin(&pool, &owner, "upgrade").await.unwrap();
    let process = Uuid::now_v7();
    let lease = Uuid::now_v7();
    let peer = QuietPeer::connect(&hub, &machine, peer_spec(journal, process, lease, 4)).await;
    let token = ready_zero_token(&pool, &hub.registry, &owner).await;

    sqlx::query(
        "update journal_cursors set committed_seq=5
          where machine_id=$1 and journal_id=$2",
    )
    .bind(machine.machine_id)
    .bind(journal)
    .execute(&pool)
    .await
    .unwrap();
    let gap = maintenance_quiet::consume_handoff_decision(&pool, &hub.registry, &owner, &token)
        .await
        .expect_err("journal gap must refuse consumption");
    match gap {
        maintenance_quiet::HandoffError::Blocked(blockers) => {
            assert!(
                blockers
                    .iter()
                    .any(|blocker| matches!(blocker, QuietBlocker::JournalNotCommitted { .. })),
                "{blockers:?}"
            );
        }
        other => panic!("unexpected journal gap refusal: {other:?}"),
    }
    sqlx::query(
        "update journal_cursors set committed_seq=4
          where machine_id=$1 and journal_id=$2",
    )
    .bind(machine.machine_id)
    .bind(journal)
    .execute(&pool)
    .await
    .unwrap();

    peer.close(&hub, machine.machine_id).await;
    let disconnected =
        maintenance_quiet::consume_handoff_decision(&pool, &hub.registry, &owner, &token)
            .await
            .expect_err("disconnect invalidates the proof");
    match disconnected {
        maintenance_quiet::HandoffError::Blocked(blockers) => {
            assert!(
                blockers.iter().any(|blocker| matches!(
                    blocker,
                    QuietBlocker::EvidenceChanged { machine_id } if *machine_id == machine.machine_id
                )),
                "{blockers:?}"
            );
        }
        other => panic!("unexpected disconnect refusal: {other:?}"),
    }

    let replacement =
        QuietPeer::connect(&hub, &machine, peer_spec(journal, process, lease, 4)).await;
    let replaced =
        maintenance_quiet::consume_handoff_decision(&pool, &hub.registry, &owner, &token)
            .await
            .expect_err("replacement connection invalidates the old proof");
    match replaced {
        maintenance_quiet::HandoffError::Blocked(blockers) => {
            assert!(
                blockers.iter().any(|blocker| matches!(
                    blocker,
                    QuietBlocker::EvidenceChanged { machine_id } if *machine_id == machine.machine_id
                )),
                "{blockers:?}"
            );
        }
        other => panic!("unexpected replacement refusal: {other:?}"),
    }
    let fresh = ready_zero_token(&pool, &hub.registry, &owner).await;
    assert!(
        maintenance_quiet::verify_quiet_token(&pool, &hub.registry, &fresh)
            .await
            .unwrap()
    );
    let view = maintenance::inspect(&pool).await.unwrap().unwrap();
    assert_eq!(view.state, maintenance::MaintenanceState::Held);
    assert_eq!(view.handoff, maintenance::HandoffState::None);
    replacement.close(&hub, machine.machine_id).await;
    finish_hub(hub).await;
}

#[tokio::test]
async fn consume_handoff_rechecks_state_after_lock_waits() {
    let pool = testkit::db().await;
    let (hub, machine, journal) = setup(&pool).await;
    let owner = owner_for(&hub, machine.machine_id, 1).await;
    let (pending_job, pending_command) =
        insert_unresolved_job(&pool, hub.installation.owner_id, machine.machine_id, false).await;
    sqlx::query(
        "update commands
            set payload = payload || jsonb_build_object(
                'workdir','/tmp/w','shell','true','env','[]'::jsonb,
                'timeout_seconds',60,'lease','none')
          where id=$1",
    )
    .bind(pending_command)
    .execute(&pool)
    .await
    .unwrap();
    let view = maintenance::begin(&pool, &owner, "upgrade with parked work")
        .await
        .unwrap();
    let pending = view
        .attempts
        .iter()
        .find(|attempt| attempt.job_id == pending_job)
        .expect("pending attempt captured");
    let start = maintenance::MaintenanceStart {
        job_id: pending.job_id,
        attempt: pending.attempt,
        machine_id: pending.machine_id,
        command_id: pending.command_id.expect("pending command"),
        dispatch_attempt: pending
            .command_dispatch_attempt
            .expect("pending dispatch attempt"),
    };
    let parked = maintenance::park_undelivered_start(&pool, &owner, &start, "never sent")
        .await
        .unwrap();
    assert_eq!(parked.pending_undelivered_starts, 0);
    let process = Uuid::now_v7();
    let lease = Uuid::now_v7();
    let peer = QuietPeer::connect(&hub, &machine, peer_spec(journal, process, lease, 4)).await;

    // Смена поколения допуска во время ожидания машинного замка не должна
    // остаться незамеченной из-за чтения до ожидания.
    let token = ready_zero_token(&pool, &hub.registry, &owner).await;
    let old_generation: i64 =
        sqlx::query_scalar("select remote_admission_generation from machines where id=$1")
            .bind(machine.machine_id)
            .fetch_one(&pool)
            .await
            .unwrap();
    let (mut barrier, task) =
        start_consume_waiting_on_machine(&pool, &hub.registry, &owner, &token, machine.machine_id)
            .await;
    sqlx::query(
        "update machines
            set remote_admission_generation = remote_admission_generation + 1
          where id=$1",
    )
    .bind(machine.machine_id)
    .execute(&mut *barrier)
    .await
    .unwrap();
    barrier.commit().await.unwrap();
    let refused = within("membership wait", task).await.unwrap();
    assert!(
        matches!(
            &refused,
            Err(maintenance_quiet::HandoffError::Maintenance(
                canterlot_hub::maintenance::MaintenanceError::MembershipChanged
            ))
        ),
        "{refused:?}"
    );
    sqlx::query("update machines set remote_admission_generation=$2 where id=$1")
        .bind(machine.machine_id)
        .bind(old_generation)
        .execute(&pool)
        .await
        .unwrap();
    let view = maintenance::inspect(&pool).await.unwrap().unwrap();
    assert_eq!(view.handoff, maintenance::HandoffState::None);
    assert!(!view.scope_changed);

    // Пробел журнала, зафиксированный во время ожидания машинного замка.
    let token = ready_zero_token(&pool, &hub.registry, &owner).await;
    let (mut barrier, task) =
        start_consume_waiting_on_machine(&pool, &hub.registry, &owner, &token, machine.machine_id)
            .await;
    sqlx::query(
        "update journal_cursors set committed_seq=5
          where machine_id=$1 and journal_id=$2",
    )
    .bind(machine.machine_id)
    .bind(journal)
    .execute(&mut *barrier)
    .await
    .unwrap();
    barrier.commit().await.unwrap();
    let refused = within("journal wait", task).await.unwrap();
    match refused {
        Err(maintenance_quiet::HandoffError::Blocked(blockers)) => {
            assert!(
                blockers.iter().any(|blocker| matches!(
                    blocker,
                    QuietBlocker::JournalNotCommitted {
                        machine_id,
                        local: 4,
                        committed: Some(5)
                    } if *machine_id == machine.machine_id
                )),
                "{blockers:?}"
            );
        }
        other => panic!("unexpected journal wait result: {other:?}"),
    }
    sqlx::query(
        "update journal_cursors set committed_seq=4
          where machine_id=$1 and journal_id=$2",
    )
    .bind(machine.machine_id)
    .bind(journal)
    .execute(&pool)
    .await
    .unwrap();
    let view = maintenance::inspect(&pool).await.unwrap().unwrap();
    assert_eq!(view.handoff, maintenance::HandoffState::None);

    // Отзыв невыданного старта и его команда перепроверяются под переходом.
    let token = ready_zero_token(&pool, &hub.registry, &owner).await;
    let (mut barrier, task) =
        start_consume_waiting_on_machine(&pool, &hub.registry, &owner, &token, machine.machine_id)
            .await;
    sqlx::query(
        "delete from maintenance_fence_withdrawals
          where installation_id=$1 and round=$2 and job_id=$3",
    )
    .bind(owner.installation_id)
    .bind(owner.round)
    .bind(pending_job)
    .execute(&mut *barrier)
    .await
    .unwrap();
    sqlx::query(
        "update commands
            set delivery_state='pending', completed_at=null,
                last_status=null, last_status_rank=0, result=null
          where id=$1",
    )
    .bind(pending_command)
    .execute(&mut *barrier)
    .await
    .unwrap();
    barrier.commit().await.unwrap();
    let refused = within("withdrawal wait", task).await.unwrap();
    match refused {
        Err(maintenance_quiet::HandoffError::Blocked(blockers)) => {
            assert!(
                blockers.contains(&QuietBlocker::UnresolvedAttempts { count: 1 }),
                "{blockers:?}"
            );
            assert!(
                blockers.contains(&QuietBlocker::PendingStarts { count: 1 }),
                "{blockers:?}"
            );
        }
        other => panic!("unexpected withdrawal wait result: {other:?}"),
    }
    let view = maintenance::inspect(&pool).await.unwrap().unwrap();
    assert_eq!(view.state, maintenance::MaintenanceState::Held);
    assert_eq!(view.handoff, maintenance::HandoffState::None);
    peer.close(&hub, machine.machine_id).await;
    finish_hub(hub).await;
}

#[tokio::test]
async fn consume_handoff_succeeds_after_withdrawal_and_claimed_finish() {
    let pool = testkit::db().await;
    let (hub, machine, journal) = setup(&pool).await;
    let owner = owner_for(&hub, machine.machine_id, 1).await;
    let (pending_job, pending_command) =
        insert_unresolved_job(&pool, hub.installation.owner_id, machine.machine_id, false).await;
    let (claimed_job, _claimed_command) =
        insert_unresolved_job(&pool, hub.installation.owner_id, machine.machine_id, true).await;
    sqlx::query(
        "update commands
            set payload = payload || jsonb_build_object(
                'workdir','/tmp/w','shell','true','env','[]'::jsonb,
                'timeout_seconds',60,'lease','none')
          where id=$1",
    )
    .bind(pending_command)
    .execute(&pool)
    .await
    .unwrap();
    let view = maintenance::begin(&pool, &owner, "upgrade mixed work")
        .await
        .unwrap();
    assert_eq!(view.unresolved_attempts, 2);
    assert_eq!(view.pending_undelivered_starts, 1);
    let pending = view
        .attempts
        .iter()
        .find(|attempt| attempt.job_id == pending_job)
        .expect("pending attempt captured");
    let start = maintenance::MaintenanceStart {
        job_id: pending.job_id,
        attempt: pending.attempt,
        machine_id: pending.machine_id,
        command_id: pending.command_id.expect("pending command"),
        dispatch_attempt: pending
            .command_dispatch_attempt
            .expect("pending dispatch attempt"),
    };
    maintenance::park_undelivered_start(&pool, &owner, &start, "never sent")
        .await
        .unwrap();
    finish_claimed_job(&pool, machine.machine_id, claimed_job).await;
    let process = Uuid::now_v7();
    let lease = Uuid::now_v7();
    let peer = QuietPeer::connect(&hub, &machine, peer_spec(journal, process, lease, 4)).await;
    let ready = maintenance::inspect(&pool).await.unwrap().unwrap();
    assert_eq!(ready.unresolved_attempts, 0, "{ready:?}");
    assert_eq!(ready.pending_undelivered_starts, 0, "{ready:?}");
    let token = ready_zero_token(&pool, &hub.registry, &owner).await;
    let jobs_before: Vec<(Uuid, String, i32)> =
        sqlx::query_as("select id, state, attempt from jobs order by id")
            .fetch_all(&pool)
            .await
            .unwrap();
    let commands_before = command_snapshots(&pool).await;

    let decision =
        maintenance_quiet::consume_handoff_decision(&pool, &hub.registry, &owner, &token)
            .await
            .unwrap();
    assert_eq!(decision.owner(), &owner);
    assert_eq!(
        decision.restore_generation(),
        hub.installation.restore_generation
    );
    assert_eq!(decision.scope_digest(), ready.scope_digest.as_slice());
    let jobs_after: Vec<(Uuid, String, i32)> =
        sqlx::query_as("select id, state, attempt from jobs order by id")
            .fetch_all(&pool)
            .await
            .unwrap();
    let commands_after = command_snapshots(&pool).await;
    assert_eq!(jobs_after, jobs_before);
    assert_eq!(commands_after, commands_before);
    let view = maintenance::inspect(&pool).await.unwrap().unwrap();
    assert_eq!(view.state, maintenance::MaintenanceState::Held);
    assert_eq!(view.handoff, maintenance::HandoffState::Unknown);
    assert!(view.handoff_unknown_at.is_some());

    let retry = maintenance_quiet::consume_handoff_decision(&pool, &hub.registry, &owner, &token)
        .await
        .expect_err("committed unknown cannot grant again");
    assert!(matches!(retry, maintenance_quiet::HandoffError::Blocked(_)));
    let abort = maintenance::abort_pre_handoff(&pool, &owner, "too late")
        .await
        .expect_err("committed unknown remains closed");
    assert!(matches!(
        abort,
        canterlot_hub::maintenance::MaintenanceError::HandoffUnknown
    ));
    let release = maintenance_quiet::release_worker_after_abort(&pool, &hub.registry, &owner)
        .await
        .unwrap();
    assert!(!release.released);
    assert!(release.blockers.contains(&QuietBlocker::HandoffUnknown));
    let status = maintenance_quiet::check_worker_quiet(&pool, &hub.registry, &owner)
        .await
        .unwrap();
    assert!(!status.ready);
    assert!(status.token.is_none());
    assert!(status.blockers.contains(&QuietBlocker::HandoffUnknown));
    peer.close(&hub, machine.machine_id).await;
    finish_hub(hub).await;
}

#[tokio::test]
async fn consume_handoff_denies_permit_on_postcommit_journal_contradiction() {
    let pool = testkit::db().await;
    let (hub, machine, journal) = setup(&pool).await;
    let owner = owner_for(&hub, machine.machine_id, 1).await;
    maintenance::begin(&pool, &owner, "upgrade").await.unwrap();
    let process = Uuid::now_v7();
    let lease = Uuid::now_v7();
    let peer = QuietPeer::connect(&hub, &machine, peer_spec(journal, process, lease, 4)).await;
    let token = ready_zero_token(&pool, &hub.registry, &owner).await;
    sqlx::query(
        "create function synthetic_handoff_journal_gap() returns trigger
         language plpgsql as $$
         begin
           if new.handoff = 'unknown' and old.handoff = 'none' then
             update journal_cursors
                set committed_seq = committed_seq + 1
              where machine_id = old.carrier_id;
           end if;
           return new;
         end
         $$",
    )
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        "create trigger synthetic_handoff_journal_gap
           after update of handoff on maintenance_fences
           for each row execute function synthetic_handoff_journal_gap()",
    )
    .execute(&pool)
    .await
    .unwrap();

    let refused = maintenance_quiet::consume_handoff_decision(&pool, &hub.registry, &owner, &token)
        .await
        .expect_err("postcommit journal contradiction must not return a permit");
    match refused {
        maintenance_quiet::HandoffError::PostCommitInvalidated(blockers) => {
            assert!(
                blockers
                    .iter()
                    .any(|blocker| matches!(blocker, QuietBlocker::JournalNotCommitted { .. })),
                "{blockers:?}"
            );
        }
        other => panic!("unexpected postcommit refusal: {other:?}"),
    }
    let view = maintenance::inspect(&pool).await.unwrap().unwrap();
    assert_eq!(view.state, maintenance::MaintenanceState::Held);
    assert_eq!(view.handoff, maintenance::HandoffState::Unknown);
    assert!(view.handoff_unknown_at.is_some());
    let retry = maintenance_quiet::consume_handoff_decision(&pool, &hub.registry, &owner, &token)
        .await
        .expect_err("closed unknown cannot be replayed");
    assert!(matches!(retry, maintenance_quiet::HandoffError::Blocked(_)));
    let abort = maintenance::abort_pre_handoff(&pool, &owner, "after contradiction")
        .await
        .expect_err("contradiction still leaves unknown closed");
    assert!(matches!(
        abort,
        canterlot_hub::maintenance::MaintenanceError::HandoffUnknown
    ));
    peer.close(&hub, machine.machine_id).await;
    finish_hub(hub).await;
}

#[tokio::test]
async fn consume_handoff_denies_permit_on_postcommit_registry_invalidation() {
    let pool = testkit::db().await;
    let (hub, machine, journal) = setup(&pool).await;
    let owner = owner_for(&hub, machine.machine_id, 1).await;
    maintenance::begin(&pool, &owner, "upgrade").await.unwrap();
    let process = Uuid::now_v7();
    let lease = Uuid::now_v7();
    let peer = QuietPeer::connect(&hub, &machine, peer_spec(journal, process, lease, 4)).await;
    let token = ready_zero_token(&pool, &hub.registry, &owner).await;
    sqlx::query(
        "create function synthetic_handoff_pause() returns trigger
         language plpgsql as $$
         begin
           perform pg_advisory_xact_lock(
             hashtextextended('canterlot:test:handoff-pause',0));
           return new;
         end
         $$",
    )
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        "create trigger synthetic_handoff_pause
           before update of handoff on maintenance_fences
           for each row execute function synthetic_handoff_pause()",
    )
    .execute(&pool)
    .await
    .unwrap();
    let (barrier, pid) = barrier_lock(&pool, "canterlot:test:handoff-pause").await;
    let task = tokio::spawn({
        let pool = pool.clone();
        let registry = hub.registry.clone();
        let owner = owner.clone();
        let token = token.clone();
        async move {
            maintenance_quiet::consume_handoff_decision(&pool, &registry, &owner, &token).await
        }
    });
    wait_for_advisory_query(&pool, pid, "%update maintenance_fences%", 1).await;
    peer.close(&hub, machine.machine_id).await;
    barrier.commit().await.unwrap();

    let refused = within("postcommit registry invalidation", task)
        .await
        .unwrap()
        .expect_err("disconnect during transition must not return a permit");
    match refused {
        maintenance_quiet::HandoffError::PostCommitInvalidated(blockers) => {
            assert!(
                blockers.iter().any(|blocker| matches!(
                    blocker,
                    QuietBlocker::EvidenceChanged { machine_id } if *machine_id == machine.machine_id
                )),
                "{blockers:?}"
            );
        }
        other => panic!("unexpected postcommit registry refusal: {other:?}"),
    }
    let view = maintenance::inspect(&pool).await.unwrap().unwrap();
    assert_eq!(view.state, maintenance::MaintenanceState::Held);
    assert_eq!(view.handoff, maintenance::HandoffState::Unknown);
    assert!(view.handoff_unknown_at.is_some());
    finish_hub(hub).await;
}

#[tokio::test]
async fn consume_handoff_rejects_older_token_after_newer_status_on_two_members() {
    let pool = testkit::db().await;
    let (hub, carrier, runner, carrier_journal, runner_journal) = setup_two_members(&pool).await;
    let owner = owner_for(&hub, carrier.machine_id, 1).await;
    maintenance::begin(&pool, &owner, "upgrade two members")
        .await
        .unwrap();
    let process_a = Uuid::now_v7();
    let lease_a = Uuid::now_v7();
    let process_b = Uuid::now_v7();
    let lease_b = Uuid::now_v7();
    let peer_a = QuietPeer::connect(
        &hub,
        &carrier,
        peer_spec(carrier_journal, process_a, lease_a, 4),
    )
    .await;
    let peer_b = QuietPeer::connect(
        &hub,
        &runner,
        peer_spec(runner_journal, process_b, lease_b, 4),
    )
    .await;
    let view_before = maintenance::inspect(&pool).await.unwrap().unwrap();

    let older = ready_zero_token(&pool, &hub.registry, &owner).await;
    let view_older = maintenance::inspect(&pool).await.unwrap().unwrap();
    assert_eq!(view_older.members, view_before.members);
    assert_eq!(
        view_older.restore_generation,
        view_before.restore_generation
    );
    assert_eq!(view_older.scope_digest, view_before.scope_digest);
    assert_eq!(peer_a.requests().len(), 1);
    assert_eq!(peer_b.requests().len(), 1);

    let newer = ready_zero_token(&pool, &hub.registry, &owner).await;
    let view_newer = maintenance::inspect(&pool).await.unwrap().unwrap();
    assert_eq!(view_newer.members, view_before.members);
    assert_eq!(
        view_newer.restore_generation,
        view_before.restore_generation
    );
    assert_eq!(view_newer.scope_digest, view_before.scope_digest);
    for peer in [&peer_a, &peer_b] {
        let requests = peer.requests();
        assert_eq!(requests.len(), 2, "{requests:?}");
        assert!(requests.iter().all(|request| {
            JobQuietAction::try_from(request.action).ok() == Some(JobQuietAction::Status)
        }));
        assert_eq!(requests[0].connection_id, requests[1].connection_id);
        assert_eq!(
            requests[0].process_generation,
            requests[1].process_generation
        );
        assert_eq!(requests[0].lease_generation, requests[1].lease_generation);
        assert_ne!(requests[0].request_id, requests[1].request_id);
        assert_ne!(requests[0].challenge, requests[1].challenge);
    }
    assert!(
        !maintenance_quiet::verify_quiet_token(&pool, &hub.registry, &older)
            .await
            .unwrap()
    );
    assert!(
        maintenance_quiet::verify_quiet_token(&pool, &hub.registry, &newer)
            .await
            .unwrap()
    );

    let refused = maintenance_quiet::consume_handoff_decision(&pool, &hub.registry, &owner, &older)
        .await
        .expect_err("older token must not win after a newer Status");
    match refused {
        maintenance_quiet::HandoffError::Blocked(blockers) => {
            assert!(
                blockers.iter().any(|blocker| matches!(
                    blocker,
                    QuietBlocker::EvidenceChanged { machine_id }
                        if *machine_id == carrier.machine_id
                            || *machine_id == runner.machine_id
                )),
                "{blockers:?}"
            );
        }
        other => panic!("unexpected older-token refusal: {other:?}"),
    }
    let intact = maintenance::inspect(&pool).await.unwrap().unwrap();
    assert_eq!(intact.state, maintenance::MaintenanceState::Held);
    assert_eq!(intact.handoff, maintenance::HandoffState::None);
    assert!(intact.handoff_unknown_at.is_none());

    let decision =
        maintenance_quiet::consume_handoff_decision(&pool, &hub.registry, &owner, &newer)
            .await
            .unwrap();
    assert_eq!(decision.owner(), &owner);
    let view = maintenance::inspect(&pool).await.unwrap().unwrap();
    assert_eq!(view.state, maintenance::MaintenanceState::Held);
    assert_eq!(view.handoff, maintenance::HandoffState::Unknown);
    assert!(view.handoff_unknown_at.is_some());
    peer_a.close(&hub, carrier.machine_id).await;
    peer_b.close(&hub, runner.machine_id).await;
    finish_hub(hub).await;
}

#[tokio::test]
async fn consume_handoff_waits_for_runner_lock_and_rechecks_admission_generation() {
    let pool = testkit::db().await;
    let (hub, carrier, runner, carrier_journal, runner_journal) = setup_two_members(&pool).await;
    let owner = owner_for(&hub, carrier.machine_id, 1).await;
    maintenance::begin(&pool, &owner, "upgrade runner wait")
        .await
        .unwrap();
    let process_a = Uuid::now_v7();
    let lease_a = Uuid::now_v7();
    let process_b = Uuid::now_v7();
    let lease_b = Uuid::now_v7();
    let peer_a = QuietPeer::connect(
        &hub,
        &carrier,
        peer_spec(carrier_journal, process_a, lease_a, 4),
    )
    .await;
    let peer_b = QuietPeer::connect(
        &hub,
        &runner,
        peer_spec(runner_journal, process_b, lease_b, 4),
    )
    .await;
    let token = ready_zero_token(&pool, &hub.registry, &owner).await;
    let runner_generation: i64 =
        sqlx::query_scalar("select remote_admission_generation from machines where id=$1")
            .bind(runner.machine_id)
            .fetch_one(&pool)
            .await
            .unwrap();
    let (mut barrier, task) =
        start_consume_waiting_on_machine(&pool, &hub.registry, &owner, &token, runner.machine_id)
            .await;
    sqlx::query(
        "update machines
            set remote_admission_generation = remote_admission_generation + 1
          where id=$1",
    )
    .bind(runner.machine_id)
    .execute(&mut *barrier)
    .await
    .unwrap();
    barrier.commit().await.unwrap();
    let outcome = within("runner lock wait", task).await.unwrap();
    match outcome {
        Err(maintenance_quiet::HandoffError::Maintenance(
            canterlot_hub::maintenance::MaintenanceError::MembershipChanged,
        )) => {}
        other => panic!("unexpected runner-lock outcome: {other:?}"),
    }
    let view = maintenance::inspect(&pool).await.unwrap().unwrap();
    assert_eq!(view.state, maintenance::MaintenanceState::Held);
    assert_eq!(view.handoff, maintenance::HandoffState::None);
    assert!(view.handoff_unknown_at.is_none());
    assert!(view.scope_changed);
    let current_generation: i64 =
        sqlx::query_scalar("select remote_admission_generation from machines where id=$1")
            .bind(runner.machine_id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(current_generation, runner_generation + 1);
    assert_eq!(
        view.members
            .iter()
            .find(|member| member.machine_id == runner.machine_id)
            .expect("runner is in scope")
            .admission_generation,
        runner_generation
    );
    peer_a.close(&hub, carrier.machine_id).await;
    peer_b.close(&hub, runner.machine_id).await;
    finish_hub(hub).await;
}

#[tokio::test]
async fn consume_handoff_succeeds_on_two_members_after_withdrawal_and_runner_finish() {
    let pool = testkit::db().await;
    let (hub, carrier, runner, carrier_journal, runner_journal) = setup_two_members(&pool).await;
    let owner = owner_for(&hub, carrier.machine_id, 1).await;
    let (pending_job, pending_command) =
        insert_unresolved_job(&pool, hub.installation.owner_id, carrier.machine_id, false).await;
    let (claimed_job, claimed_command) =
        insert_unresolved_job(&pool, hub.installation.owner_id, runner.machine_id, true).await;
    sqlx::query(
        "update commands
            set payload = payload || jsonb_build_object(
                'workdir','/tmp/w','shell','true','env','[]'::jsonb,
                'timeout_seconds',60,'lease','none')
          where id=$1",
    )
    .bind(pending_command)
    .execute(&pool)
    .await
    .unwrap();
    let view = maintenance::begin(&pool, &owner, "upgrade two member mixed work")
        .await
        .unwrap();
    assert_eq!(view.unresolved_attempts, 2, "{view:?}");
    assert_eq!(view.pending_undelivered_starts, 1, "{view:?}");
    let pending = view
        .attempts
        .iter()
        .find(|attempt| attempt.job_id == pending_job)
        .expect("pending attempt captured")
        .clone();
    let start = maintenance::MaintenanceStart {
        job_id: pending.job_id,
        attempt: pending.attempt,
        machine_id: pending.machine_id,
        command_id: pending.command_id.expect("pending command"),
        dispatch_attempt: pending
            .command_dispatch_attempt
            .expect("pending dispatch attempt"),
    };
    record_lease_wait(&pool, runner.machine_id, claimed_job).await;
    let process_a = Uuid::now_v7();
    let lease_a = Uuid::now_v7();
    let process_b = Uuid::now_v7();
    let lease_b = Uuid::now_v7();
    let peer_a = QuietPeer::connect(
        &hub,
        &carrier,
        peer_spec(carrier_journal, process_a, lease_a, 4),
    )
    .await;
    let peer_b = QuietPeer::connect(
        &hub,
        &runner,
        peer_spec(runner_journal, process_b, lease_b, 4),
    )
    .await;

    let blocked = maintenance_quiet::begin_worker_quiet(&pool, &hub.registry, &owner)
        .await
        .unwrap();
    assert!(!blocked.ready);
    assert!(blocked.token.is_none());
    assert_eq!(
        blocked.blockers,
        vec![
            QuietBlocker::UnresolvedAttempts { count: 2 },
            QuietBlocker::PendingStarts { count: 1 },
        ]
    );
    assert_bound_begin(&peer_a, carrier.machine_id, &view, process_a, lease_a);
    assert_bound_begin(&peer_b, runner.machine_id, &view, process_b, lease_b);

    let parked = maintenance::park_undelivered_start(&pool, &owner, &start, "never sent")
        .await
        .unwrap();
    assert_eq!(parked.pending_undelivered_starts, 0, "{parked:?}");
    finish_claimed_job(&pool, runner.machine_id, claimed_job).await;
    let claimed_row: (Uuid, String, i32) =
        sqlx::query_as("select machine_id, state, attempt from jobs where id=$1")
            .bind(claimed_job)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(claimed_row, (runner.machine_id, "succeeded".into(), 1));
    let claimed_command_state: String =
        sqlx::query_scalar("select delivery_state from commands where id=$1")
            .bind(claimed_command)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(claimed_command_state, "completed");
    let ready = maintenance::inspect(&pool).await.unwrap().unwrap();
    assert_eq!(ready.unresolved_attempts, 0, "{ready:?}");
    assert_eq!(ready.pending_undelivered_starts, 0, "{ready:?}");

    let token = ready_zero_token(&pool, &hub.registry, &owner).await;
    for peer in [&peer_a, &peer_b] {
        let requests = peer.requests();
        assert_eq!(requests.len(), 2, "{requests:?}");
        assert_eq!(
            JobQuietAction::try_from(requests[0].action).ok(),
            Some(JobQuietAction::Begin)
        );
        assert_eq!(
            JobQuietAction::try_from(requests[1].action).ok(),
            Some(JobQuietAction::Status)
        );
    }
    let jobs_before: Vec<(Uuid, String, i32, Option<Uuid>)> =
        sqlx::query_as("select id, state, attempt, machine_id from jobs order by id")
            .fetch_all(&pool)
            .await
            .unwrap();
    let commands_before = command_snapshots(&pool).await;

    let decision =
        maintenance_quiet::consume_handoff_decision(&pool, &hub.registry, &owner, &token)
            .await
            .unwrap();
    assert_eq!(decision.owner(), &owner);
    assert_eq!(
        decision.restore_generation(),
        hub.installation.restore_generation
    );
    assert_eq!(decision.scope_digest(), ready.scope_digest.as_slice());
    let jobs_after: Vec<(Uuid, String, i32, Option<Uuid>)> =
        sqlx::query_as("select id, state, attempt, machine_id from jobs order by id")
            .fetch_all(&pool)
            .await
            .unwrap();
    let commands_after = command_snapshots(&pool).await;
    assert_eq!(jobs_after, jobs_before);
    assert_eq!(commands_after, commands_before);
    assert_eq!(peer_a.requests().len(), 2);
    assert_eq!(peer_b.requests().len(), 2);
    sync_heartbeat_without_start(&peer_a, 1).await;
    sync_heartbeat_without_start(&peer_b, 1).await;
    let view_after = maintenance::inspect(&pool).await.unwrap().unwrap();
    assert_eq!(view_after.state, maintenance::MaintenanceState::Held);
    assert_eq!(view_after.handoff, maintenance::HandoffState::Unknown);
    assert!(view_after.handoff_unknown_at.is_some());
    peer_a.close(&hub, carrier.machine_id).await;
    peer_b.close(&hub, runner.machine_id).await;
    finish_hub(hub).await;
}

use canterlot_hub::maintenance_external::{
    DeploymentTarget, ExternalError, ExternalPhase, ExternalStore, PbsSnapshotReceipt,
    SnapshotAttempt, SnapshotIdentity,
};

const EXTERNAL_BUILD_A: &str = "0123456789ab1111111111111111111111111111";
const EXTERNAL_BUILD_B: &str = "abcdef0123452222222222222222222222222222";
const EXTERNAL_BUILD_SAME_PREFIX: &str = "0123456789ab2222222222222222222222222222";

fn external_target(build_identity: &str) -> DeploymentTarget {
    DeploymentTarget {
        version: env!("CARGO_PKG_VERSION").into(),
        build_identity: build_identity.into(),
    }
}

fn external_receipt(attempt: &SnapshotAttempt, target: &DeploymentTarget) -> PbsSnapshotReceipt {
    let sha12 = &target.build_identity[..12];
    PbsSnapshotReceipt {
        attempt_id: attempt.attempt_id,
        snapshot_record_sha256: "a".repeat(64),
        identity: SnapshotIdentity {
            volid: "backup/ct/101/2026-12-30T12:00:00Z".into(),
            notes: format!("pre-{sha12}-{}", attempt.attempt_id),
            started_unix: attempt.issued_unix,
            verified_unix: attempt.issued_unix + 5,
        },
    }
}

fn external_record_path(dir: &tempfile::TempDir) -> std::path::PathBuf {
    dir.path().join("maintenance-external-operation.json")
}

fn external_read_record(dir: &tempfile::TempDir) -> serde_json::Value {
    serde_json::from_slice(&std::fs::read(external_record_path(dir)).unwrap()).unwrap()
}

fn external_write_record(dir: &tempfile::TempDir, record: &serde_json::Value) {
    std::fs::write(
        external_record_path(dir),
        serde_json::to_vec(record).unwrap(),
    )
    .unwrap();
}

#[tokio::test]
async fn external_handoff_success_binds_prepares_receipt_and_consumes() {
    let pool = testkit::db().await;
    let (hub, machine, journal) = setup(&pool).await;
    let owner = owner_for(&hub, machine.machine_id, 1).await;
    maintenance::begin(&pool, &owner, "upgrade").await.unwrap();
    let process = Uuid::now_v7();
    let lease = Uuid::now_v7();
    let peer = QuietPeer::connect(&hub, &machine, peer_spec(journal, process, lease, 4)).await;
    let token = ready_zero_token(&pool, &hub.registry, &owner).await;
    let dir = tempfile::tempdir().unwrap();
    let store = ExternalStore::open(dir.path()).await.unwrap();
    let reopened = ExternalStore::open(dir.path()).await.unwrap();
    let target = external_target(EXTERNAL_BUILD_A);

    let binding = store.bind_operation(&pool, &owner, &target).await.unwrap();
    assert!(binding.matches_owner(&owner));
    assert_eq!(
        binding.restore_generation,
        hub.installation.restore_generation
    );
    assert_eq!(binding.target, target);
    assert_eq!(binding.members.len(), 1);
    assert_eq!(binding.members[0].machine_id, machine.machine_id);
    let view = reopened.inspect().await.unwrap().unwrap();
    assert_eq!(view.phase, Some(ExternalPhase::Bound));
    assert_eq!(view.binding.as_ref(), Some(&binding));
    assert!(view.attempt_id.is_none());
    assert!(view.receipt.is_none());
    assert!(view.last_aborted.is_none());

    let attempt = reopened
        .prepare_pbs_snapshot(&pool, &hub.registry, &owner, &target, &token)
        .await
        .unwrap();
    assert!(!attempt.attempt_id.is_nil());
    assert!(attempt.issued_unix > 0);
    assert_eq!(attempt.binding, binding);
    let view = store.inspect().await.unwrap().unwrap();
    assert_eq!(view.phase, Some(ExternalPhase::PbsPending));
    assert_eq!(view.attempt_id, Some(attempt.attempt_id));

    let receipt = external_receipt(&attempt, &target);
    let pinned = reopened
        .record_pbs_receipt(&pool, &hub.registry, &owner, &attempt, &receipt, &token)
        .await
        .unwrap();
    assert_eq!(pinned.binding, binding);
    assert_eq!(pinned.attempt_id, attempt.attempt_id);
    assert_eq!(pinned.receipt, receipt);
    let view = store.inspect().await.unwrap().unwrap();
    assert_eq!(view.phase, Some(ExternalPhase::PbsVerified));
    assert_eq!(view.receipt.as_ref(), Some(&receipt));

    let decision = store
        .consume_handoff(&pool, &hub.registry, &owner, &pinned, &token)
        .await
        .unwrap();
    assert_eq!(decision.owner(), &owner);
    let view = reopened.inspect().await.unwrap().unwrap();
    assert_eq!(view.phase, Some(ExternalPhase::HandoffIntent));
    let fence = maintenance::inspect(&pool).await.unwrap().unwrap();
    assert_eq!(fence.state, maintenance::MaintenanceState::Held);
    assert_eq!(fence.handoff, maintenance::HandoffState::Unknown);
    peer.close(&hub, machine.machine_id).await;
    finish_hub(hub).await;
}

#[tokio::test]
async fn external_handoff_competing_attempts_and_consumption_have_single_winner() {
    let pool = testkit::db().await;
    let (hub, machine, journal) = setup(&pool).await;
    let owner = owner_for(&hub, machine.machine_id, 1).await;
    maintenance::begin(&pool, &owner, "upgrade").await.unwrap();
    let process = Uuid::now_v7();
    let lease = Uuid::now_v7();
    let peer = QuietPeer::connect(&hub, &machine, peer_spec(journal, process, lease, 4)).await;
    let token = ready_zero_token(&pool, &hub.registry, &owner).await;
    let dir = tempfile::tempdir().unwrap();
    let store_a = ExternalStore::open(dir.path()).await.unwrap();
    let store_b = ExternalStore::open(dir.path()).await.unwrap();
    let target = external_target(EXTERNAL_BUILD_A);
    let binding = store_a
        .bind_operation(&pool, &owner, &target)
        .await
        .unwrap();

    let prepare_a = tokio::spawn({
        let store = store_a.clone();
        let pool = pool.clone();
        let registry = hub.registry.clone();
        let owner = owner.clone();
        let target = target.clone();
        let token = token.clone();
        async move {
            store
                .prepare_pbs_snapshot(&pool, &registry, &owner, &target, &token)
                .await
        }
    });
    let prepare_b = tokio::spawn({
        let store = store_b.clone();
        let pool = pool.clone();
        let registry = hub.registry.clone();
        let owner = owner.clone();
        let target = target.clone();
        let token = token.clone();
        async move {
            store
                .prepare_pbs_snapshot(&pool, &registry, &owner, &target, &token)
                .await
        }
    });
    let prepare_a = within("prepare a", prepare_a).await.unwrap();
    let prepare_b = within("prepare b", prepare_b).await.unwrap();
    let (attempt, _contender_busy) = match (prepare_a, prepare_b) {
        (Ok(attempt), Err(ExternalError::PendingAttempt(id)))
        | (Err(ExternalError::PendingAttempt(id)), Ok(attempt)) => {
            assert_eq!(attempt.attempt_id, id);
            (attempt, false)
        }
        (Ok(attempt), Err(ExternalError::Busy)) | (Err(ExternalError::Busy), Ok(attempt)) => {
            (attempt, true)
        }
        other => panic!("expected one prepare winner and a pending or busy contender: {other:?}"),
    };
    assert_eq!(attempt.binding, binding);
    let again = store_a
        .prepare_pbs_snapshot(&pool, &hub.registry, &owner, &target, &token)
        .await
        .expect_err("pending attempt must not authorize another backup");
    assert!(matches!(
        &again,
        ExternalError::PendingAttempt(id) if *id == attempt.attempt_id
    ));
    let view = store_b.inspect().await.unwrap().unwrap();
    assert_eq!(view.phase, Some(ExternalPhase::PbsPending));
    assert_eq!(view.attempt_id, Some(attempt.attempt_id));

    let receipt = external_receipt(&attempt, &target);
    let pinned = store_b
        .record_pbs_receipt(&pool, &hub.registry, &owner, &attempt, &receipt, &token)
        .await
        .unwrap();
    let consume_a = tokio::spawn({
        let store = store_a.clone();
        let pool = pool.clone();
        let registry = hub.registry.clone();
        let owner = owner.clone();
        let pinned = pinned.clone();
        let token = token.clone();
        async move {
            store
                .consume_handoff(&pool, &registry, &owner, &pinned, &token)
                .await
        }
    });
    let consume_b = tokio::spawn({
        let store = store_b.clone();
        let pool = pool.clone();
        let registry = hub.registry.clone();
        let owner = owner.clone();
        let pinned = pinned.clone();
        let token = token.clone();
        async move {
            store
                .consume_handoff(&pool, &registry, &owner, &pinned, &token)
                .await
        }
    });
    let consume_a = within("consume a", consume_a).await.unwrap();
    let consume_b = within("consume b", consume_b).await.unwrap();
    let mut winners = 0;
    let mut intents = 0;
    let mut busy = 0;
    for outcome in [consume_a, consume_b] {
        match outcome {
            Ok(decision) => {
                winners += 1;
                assert_eq!(decision.owner(), &owner);
            }
            Err(ExternalError::HandoffIntentRecorded) => intents += 1,
            Err(ExternalError::Busy) => busy += 1,
            Err(other) => panic!("unexpected consumption refusal: {other:?}"),
        }
    }
    assert_eq!(winners, 1);
    assert_eq!(intents + busy, 1);
    let view = store_a.inspect().await.unwrap().unwrap();
    assert_eq!(view.phase, Some(ExternalPhase::HandoffIntent));
    let refused = store_a
        .consume_handoff(&pool, &hub.registry, &owner, &pinned, &token)
        .await
        .expect_err("settled intent cannot be consumed again");
    assert!(matches!(refused, ExternalError::HandoffIntentRecorded));
    let fence = maintenance::inspect(&pool).await.unwrap().unwrap();
    assert_eq!(fence.handoff, maintenance::HandoffState::Unknown);
    peer.close(&hub, machine.machine_id).await;
    finish_hub(hub).await;
}

#[tokio::test]
async fn external_handoff_rejects_old_forged_receipts_and_stale_proof() {
    let pool = testkit::db().await;
    let (hub, machine, journal) = setup(&pool).await;
    let owner = owner_for(&hub, machine.machine_id, 1).await;
    maintenance::begin(&pool, &owner, "upgrade").await.unwrap();
    let process = Uuid::now_v7();
    let lease = Uuid::now_v7();
    let peer = QuietPeer::connect(&hub, &machine, peer_spec(journal, process, lease, 4)).await;
    let token = ready_zero_token(&pool, &hub.registry, &owner).await;
    let dir = tempfile::tempdir().unwrap();
    let store = ExternalStore::open(dir.path()).await.unwrap();
    let target = external_target(EXTERNAL_BUILD_A);
    let other_target = external_target(EXTERNAL_BUILD_B);
    store.bind_operation(&pool, &owner, &target).await.unwrap();
    let attempt = store
        .prepare_pbs_snapshot(&pool, &hub.registry, &owner, &target, &token)
        .await
        .unwrap();
    let good = external_receipt(&attempt, &target);

    for (label, forged) in [
        (
            "malformed digest",
            PbsSnapshotReceipt {
                snapshot_record_sha256: "not-a-sha".into(),
                ..good.clone()
            },
        ),
        (
            "wrong attempt",
            PbsSnapshotReceipt {
                attempt_id: Uuid::now_v7(),
                ..good.clone()
            },
        ),
        (
            "wrong build notes",
            PbsSnapshotReceipt {
                identity: SnapshotIdentity {
                    notes: format!("pre-{}-20261230T120000Z", other_target.build_identity),
                    ..good.identity.clone()
                },
                ..good.clone()
            },
        ),
    ] {
        let refused = store
            .record_pbs_receipt(&pool, &hub.registry, &owner, &attempt, &forged, &token)
            .await
            .expect_err(label);
        assert!(
            matches!(&refused, ExternalError::ReceiptRejected(_)),
            "{label}: {refused:?}"
        );
        let view = store.inspect().await.unwrap().unwrap();
        assert_eq!(view.phase, Some(ExternalPhase::PbsPending), "{label}");
        assert_eq!(view.attempt_id, Some(attempt.attempt_id), "{label}");
        assert!(view.receipt.is_none(), "{label}");
    }
    let refused = store
        .bind_operation(&pool, &owner, &other_target)
        .await
        .expect_err("different build target must conflict with existing binding");
    assert!(matches!(refused, ExternalError::Contradiction(_)));
    let view = store.inspect().await.unwrap().unwrap();
    assert_eq!(
        view.binding.as_ref().map(|binding| &binding.target),
        Some(&target)
    );
    assert_eq!(view.phase, Some(ExternalPhase::PbsPending));

    let pinned = store
        .record_pbs_receipt(&pool, &hub.registry, &owner, &attempt, &good, &token)
        .await
        .unwrap();
    let conflicting = PbsSnapshotReceipt {
        snapshot_record_sha256: "c".repeat(64),
        ..good.clone()
    };
    let refused = store
        .record_pbs_receipt(&pool, &hub.registry, &owner, &attempt, &conflicting, &token)
        .await
        .expect_err("conflicting receipt for same attempt must be rejected");
    assert!(matches!(refused, ExternalError::ReceiptRejected(_)));
    let view = store.inspect().await.unwrap().unwrap();
    assert_eq!(view.phase, Some(ExternalPhase::PbsVerified));
    assert_eq!(view.receipt.as_ref(), Some(&good));
    let newer = ready_zero_token(&pool, &hub.registry, &owner).await;
    let stale = store
        .consume_handoff(&pool, &hub.registry, &owner, &pinned, &token)
        .await
        .expect_err("older proof cannot consume after newer Status");
    assert!(matches!(stale, ExternalError::QuietBlocked(_)));
    let view = store.inspect().await.unwrap().unwrap();
    assert_eq!(view.phase, Some(ExternalPhase::PbsVerified));
    let fence = maintenance::inspect(&pool).await.unwrap().unwrap();
    assert_eq!(fence.handoff, maintenance::HandoffState::None);

    let decision = store
        .consume_handoff(&pool, &hub.registry, &owner, &pinned, &newer)
        .await
        .unwrap();
    assert_eq!(decision.owner(), &owner);
    peer.close(&hub, machine.machine_id).await;
    finish_hub(hub).await;
}

#[tokio::test]
async fn external_handoff_abort_after_pbs_then_new_round_needs_new_snapshot() {
    let pool = testkit::db().await;
    let (hub, machine, journal) = setup(&pool).await;
    let owner = owner_for(&hub, machine.machine_id, 1).await;
    maintenance::begin(&pool, &owner, "upgrade").await.unwrap();
    let process = Uuid::now_v7();
    let lease = Uuid::now_v7();
    let peer = QuietPeer::connect(&hub, &machine, peer_spec(journal, process, lease, 4)).await;
    let token = ready_zero_token(&pool, &hub.registry, &owner).await;
    let dir = tempfile::tempdir().unwrap();
    let store = ExternalStore::open(dir.path()).await.unwrap();
    let target = external_target(EXTERNAL_BUILD_A);
    let binding = store.bind_operation(&pool, &owner, &target).await.unwrap();
    let attempt1 = store
        .prepare_pbs_snapshot(&pool, &hub.registry, &owner, &target, &token)
        .await
        .unwrap();
    let receipt1 = external_receipt(&attempt1, &target);
    let pinned1 = store
        .record_pbs_receipt(&pool, &hub.registry, &owner, &attempt1, &receipt1, &token)
        .await
        .unwrap();

    let aborted = store
        .abort_operation(&pool, &owner, "cancel after PBS")
        .await
        .unwrap();
    assert_eq!(aborted, binding);
    let fence = maintenance::inspect(&pool).await.unwrap().unwrap();
    assert_eq!(fence.state, maintenance::MaintenanceState::Aborted);
    assert_eq!(fence.handoff, maintenance::HandoffState::None);
    let view = store.inspect().await.unwrap().unwrap();
    assert!(view.phase.is_none());
    assert!(view.binding.is_none());
    assert!(view.attempt_id.is_none());
    assert!(view.receipt.is_none());
    assert_eq!(view.last_aborted.as_ref(), Some(&binding));
    let released = maintenance_quiet::release_worker_after_abort(&pool, &hub.registry, &owner)
        .await
        .unwrap();
    assert!(released.released, "{:?}", released.blockers);

    let owner2 = owner_for(&hub, machine.machine_id, 2).await;
    maintenance::begin(&pool, &owner2, "round 2").await.unwrap();
    let token2 = ready_zero_token(&pool, &hub.registry, &owner2).await;
    let binding2 = store.bind_operation(&pool, &owner2, &target).await.unwrap();
    assert!(binding2.matches_owner(&owner2));
    let view = store.inspect().await.unwrap().unwrap();
    assert_eq!(view.phase, Some(ExternalPhase::Bound));
    assert_eq!(view.binding.as_ref(), Some(&binding2));
    assert!(view.attempt_id.is_none());
    assert!(view.receipt.is_none());
    assert_eq!(view.last_aborted.as_ref(), Some(&binding));

    let refused = store
        .record_pbs_receipt(&pool, &hub.registry, &owner2, &attempt1, &receipt1, &token2)
        .await
        .expect_err("new round cannot inherit old receipt before its own attempt");
    assert!(matches!(refused, ExternalError::Contradiction(_)));

    let attempt2 = store
        .prepare_pbs_snapshot(&pool, &hub.registry, &owner2, &target, &token2)
        .await
        .unwrap();
    assert_ne!(attempt2.attempt_id, attempt1.attempt_id);
    let refused = store
        .record_pbs_receipt(&pool, &hub.registry, &owner2, &attempt2, &receipt1, &token2)
        .await
        .expect_err("new round cannot use old attempt receipt");
    assert!(matches!(refused, ExternalError::ReceiptRejected(_)));
    let view = store.inspect().await.unwrap().unwrap();
    assert_eq!(view.phase, Some(ExternalPhase::PbsPending));
    assert_eq!(view.attempt_id, Some(attempt2.attempt_id));

    let mut receipt2 = external_receipt(&attempt2, &target);
    receipt2.snapshot_record_sha256 = "b".repeat(64);
    receipt2.identity.volid = "backup/ct/101/2026-12-30T12:05:00Z".into();
    let pinned2 = store
        .record_pbs_receipt(&pool, &hub.registry, &owner2, &attempt2, &receipt2, &token2)
        .await
        .unwrap();
    assert_eq!(pinned1.receipt, receipt1);
    let decision = store
        .consume_handoff(&pool, &hub.registry, &owner2, &pinned2, &token2)
        .await
        .unwrap();
    assert_eq!(decision.owner(), &owner2);
    let fence = maintenance::inspect(&pool).await.unwrap().unwrap();
    assert_eq!(fence.owner.round, 2);
    assert_eq!(fence.handoff, maintenance::HandoffState::Unknown);
    peer.close(&hub, machine.machine_id).await;
    finish_hub(hub).await;
}

#[tokio::test]
async fn external_handoff_rejects_corrupt_unsafe_and_missing_store_state() {
    let pool = testkit::db().await;
    let (hub, machine, journal) = setup(&pool).await;
    let owner = owner_for(&hub, machine.machine_id, 1).await;
    maintenance::begin(&pool, &owner, "upgrade").await.unwrap();
    let process = Uuid::now_v7();
    let lease = Uuid::now_v7();
    let peer = QuietPeer::connect(&hub, &machine, peer_spec(journal, process, lease, 4)).await;
    let token = ready_zero_token(&pool, &hub.registry, &owner).await;
    let target = external_target(EXTERNAL_BUILD_A);

    let absent_parent = tempfile::tempdir().unwrap();
    let absent = absent_parent.path().join("absent-store");
    let refused = ExternalStore::open(&absent)
        .await
        .expect_err("store directory must pre-exist");
    assert!(matches!(refused, ExternalError::UnsafeStore(_)));

    let missing_dir = tempfile::tempdir().unwrap();
    let missing = ExternalStore::open(missing_dir.path()).await.unwrap();
    assert!(missing.inspect().await.unwrap().is_none());
    let refused = missing
        .prepare_pbs_snapshot(&pool, &hub.registry, &owner, &target, &token)
        .await
        .expect_err("missing record");
    assert!(matches!(refused, ExternalError::MissingRecord));
    let refused = missing
        .abort_operation(&pool, &owner, "no record")
        .await
        .expect_err("missing record cannot abort");
    assert!(matches!(refused, ExternalError::MissingRecord));

    let corrupt_dir = tempfile::tempdir().unwrap();
    let record_path = corrupt_dir
        .path()
        .join("maintenance-external-operation.json");
    std::fs::write(&record_path, b"{not json").unwrap();
    let corrupt = ExternalStore::open(corrupt_dir.path()).await.unwrap();
    let refused = corrupt.inspect().await.expect_err("malformed record");
    assert!(matches!(refused, ExternalError::Corrupt(_)));
    let refused = corrupt
        .bind_operation(&pool, &owner, &target)
        .await
        .expect_err("malformed record must not be overwritten");
    assert!(matches!(refused, ExternalError::Corrupt(_)));
    assert_eq!(std::fs::read(&record_path).unwrap(), b"{not json");

    let contradictory_dir = tempfile::tempdir().unwrap();
    let contradictory_path = contradictory_dir
        .path()
        .join("maintenance-external-operation.json");
    let empty = format!(
        r#"{{"format":1,"installation_id":"{}","current":null,"last_aborted":null}}"#,
        hub.installation.installation_id
    );
    std::fs::write(&contradictory_path, empty).unwrap();
    let contradictory = ExternalStore::open(contradictory_dir.path()).await.unwrap();
    let refused = contradictory
        .inspect()
        .await
        .expect_err("empty contradictory record");
    assert!(matches!(refused, ExternalError::Corrupt(_)));

    let unsafe_dir = tempfile::tempdir().unwrap();
    let real = unsafe_dir.path().join("real.json");
    std::fs::write(&real, b"{}").unwrap();
    std::os::unix::fs::symlink(
        &real,
        unsafe_dir
            .path()
            .join("maintenance-external-operation.json"),
    )
    .unwrap();
    let unsafe_store = ExternalStore::open(unsafe_dir.path()).await.unwrap();
    let refused = unsafe_store
        .inspect()
        .await
        .expect_err("symlink record must not be read");
    assert!(matches!(refused, ExternalError::UnsafeStore(_)));
    let refused = unsafe_store
        .bind_operation(&pool, &owner, &target)
        .await
        .expect_err("symlink record must not be replaced");
    assert!(matches!(refused, ExternalError::UnsafeStore(_)));
    assert_eq!(std::fs::read(&real).unwrap(), b"{}");

    let directory_record_dir = tempfile::tempdir().unwrap();
    std::fs::create_dir(
        directory_record_dir
            .path()
            .join("maintenance-external-operation.json"),
    )
    .unwrap();
    let directory_record = ExternalStore::open(directory_record_dir.path())
        .await
        .unwrap();
    let refused = directory_record
        .inspect()
        .await
        .expect_err("directory record must not be read");
    assert!(matches!(refused, ExternalError::UnsafeStore(_)));

    let symlink_root = tempfile::tempdir().unwrap();
    let link = symlink_root.path().join("store-link");
    std::os::unix::fs::symlink(missing_dir.path(), &link).unwrap();
    let refused = ExternalStore::open(&link)
        .await
        .expect_err("symlink store directory must be refused");
    assert!(matches!(refused, ExternalError::UnsafeStore(_)));

    let oversized_dir = tempfile::tempdir().unwrap();
    std::fs::write(external_record_path(&oversized_dir), vec![b'x'; 70 * 1024]).unwrap();
    let oversized = ExternalStore::open(oversized_dir.path()).await.unwrap();
    let refused = oversized
        .inspect()
        .await
        .expect_err("oversized record must not be read");
    assert!(matches!(refused, ExternalError::Corrupt(_)));
    peer.close(&hub, machine.machine_id).await;
    finish_hub(hub).await;
}

#[tokio::test]
async fn external_handoff_write_failure_does_not_consume_and_intent_closes_old_dump() {
    let pool = testkit::db().await;
    let (hub, machine, journal) = setup(&pool).await;
    let owner = owner_for(&hub, machine.machine_id, 1).await;
    maintenance::begin(&pool, &owner, "upgrade").await.unwrap();
    let process = Uuid::now_v7();
    let lease = Uuid::now_v7();
    let peer = QuietPeer::connect(&hub, &machine, peer_spec(journal, process, lease, 4)).await;
    let token = ready_zero_token(&pool, &hub.registry, &owner).await;
    let dir = tempfile::tempdir().unwrap();
    let store = ExternalStore::open(dir.path()).await.unwrap();
    let target = external_target(EXTERNAL_BUILD_A);
    store.bind_operation(&pool, &owner, &target).await.unwrap();
    let attempt = store
        .prepare_pbs_snapshot(&pool, &hub.registry, &owner, &target, &token)
        .await
        .unwrap();
    let receipt = external_receipt(&attempt, &target);
    let pinned = store
        .record_pbs_receipt(&pool, &hub.registry, &owner, &attempt, &receipt, &token)
        .await
        .unwrap();

    store.fail_next_write();
    let refused = store
        .consume_handoff(&pool, &hub.registry, &owner, &pinned, &token)
        .await
        .expect_err("failed intent write must not consume");
    assert!(matches!(&refused, ExternalError::Io(_)), "{refused:?}");
    let view = store.inspect().await.unwrap().unwrap();
    assert_eq!(view.phase, Some(ExternalPhase::PbsVerified));
    let fence = maintenance::inspect(&pool).await.unwrap().unwrap();
    assert_eq!(fence.state, maintenance::MaintenanceState::Held);
    assert_eq!(fence.handoff, maintenance::HandoffState::None);

    let decision = store
        .consume_handoff(&pool, &hub.registry, &owner, &pinned, &token)
        .await
        .unwrap();
    assert_eq!(decision.owner(), &owner);
    let fence = maintenance::inspect(&pool).await.unwrap().unwrap();
    assert_eq!(fence.handoff, maintenance::HandoffState::Unknown);

    // Старый дамп с удерживаемым запретом не открывает передачу при записи намерения.
    sqlx::query(
        "update maintenance_fences
            set handoff='none', handoff_unknown_at=null, updated_at=clock_timestamp()
          where installation_id=$1 and round=$2",
    )
    .bind(owner.installation_id)
    .bind(owner.round)
    .execute(&pool)
    .await
    .unwrap();
    let fence = maintenance::inspect(&pool).await.unwrap().unwrap();
    assert_eq!(fence.state, maintenance::MaintenanceState::Held);
    assert_eq!(fence.handoff, maintenance::HandoffState::None);
    let view = store.inspect().await.unwrap().unwrap();
    assert_eq!(view.phase, Some(ExternalPhase::HandoffIntent));
    let refused = store
        .consume_handoff(&pool, &hub.registry, &owner, &pinned, &token)
        .await
        .expect_err("recorded intent stays closed even with held/none database");
    assert!(matches!(refused, ExternalError::HandoffIntentRecorded));
    let refused = store
        .abort_operation(&pool, &owner, "old dump")
        .await
        .expect_err("recorded intent forbids coordinator abort");
    assert!(matches!(refused, ExternalError::HandoffIntentRecorded));
    let fence = maintenance::inspect(&pool).await.unwrap().unwrap();
    assert_eq!(fence.state, maintenance::MaintenanceState::Held);
    assert_eq!(fence.handoff, maintenance::HandoffState::None);
    let refused = store
        .prepare_pbs_snapshot(&pool, &hub.registry, &owner, &target, &token)
        .await
        .expect_err("recorded intent forbids another PBS attempt");
    assert!(matches!(refused, ExternalError::HandoffIntentRecorded));
    let refused = store
        .bind_operation(&pool, &owner, &target)
        .await
        .expect_err("recorded intent is not overwritten by bind");
    assert!(matches!(refused, ExternalError::Contradiction(_)));
    peer.close(&hub, machine.machine_id).await;
    finish_hub(hub).await;
}

#[tokio::test]
async fn external_handoff_cancelled_after_intent_keeps_uncertainty_closed() {
    let pool = testkit::db().await;
    let (hub, machine, journal) = setup(&pool).await;
    let owner = owner_for(&hub, machine.machine_id, 1).await;
    maintenance::begin(&pool, &owner, "upgrade").await.unwrap();
    let process = Uuid::now_v7();
    let lease = Uuid::now_v7();
    let peer = QuietPeer::connect(&hub, &machine, peer_spec(journal, process, lease, 4)).await;
    let token = ready_zero_token(&pool, &hub.registry, &owner).await;
    let dir = tempfile::tempdir().unwrap();
    let store = ExternalStore::open(dir.path()).await.unwrap();
    let target = external_target(EXTERNAL_BUILD_A);
    store.bind_operation(&pool, &owner, &target).await.unwrap();
    let attempt = store
        .prepare_pbs_snapshot(&pool, &hub.registry, &owner, &target, &token)
        .await
        .unwrap();
    let receipt = external_receipt(&attempt, &target);
    let pinned = store
        .record_pbs_receipt(&pool, &hub.registry, &owner, &attempt, &receipt, &token)
        .await
        .unwrap();

    let (barrier, pid) = barrier_lock(&pool, "canterlot:job-maintenance:fence").await;
    let task = tokio::spawn({
        let store = store.clone();
        let pool = pool.clone();
        let registry = hub.registry.clone();
        let owner = owner.clone();
        let pinned = pinned.clone();
        let token = token.clone();
        async move {
            store
                .consume_handoff(&pool, &registry, &owner, &pinned, &token)
                .await
        }
    });
    wait_for_advisory_query(&pool, pid, "%job-maintenance:fence%", 1).await;
    let view = store.inspect().await.unwrap().unwrap();
    assert_eq!(view.phase, Some(ExternalPhase::HandoffIntent));
    task.abort();
    let _ = task.await;
    barrier.commit().await.unwrap();

    let fence = maintenance::inspect(&pool).await.unwrap().unwrap();
    assert_eq!(fence.state, maintenance::MaintenanceState::Held);
    assert_eq!(fence.handoff, maintenance::HandoffState::None);
    let refused = store
        .consume_handoff(&pool, &hub.registry, &owner, &pinned, &token)
        .await
        .expect_err("cancelled intent cannot be replayed");
    assert!(matches!(refused, ExternalError::HandoffIntentRecorded));
    let refused = store
        .abort_operation(&pool, &owner, "cancelled")
        .await
        .expect_err("cancelled intent forbids coordinator abort");
    assert!(matches!(refused, ExternalError::HandoffIntentRecorded));
    let fence = maintenance::inspect(&pool).await.unwrap().unwrap();
    assert_eq!(fence.state, maintenance::MaintenanceState::Held);
    assert_eq!(fence.handoff, maintenance::HandoffState::None);
    peer.close(&hub, machine.machine_id).await;
    finish_hub(hub).await;
}

#[tokio::test]
async fn external_handoff_requires_new_proof_after_disconnect() {
    let pool = testkit::db().await;
    let (hub, machine, journal) = setup(&pool).await;
    let owner = owner_for(&hub, machine.machine_id, 1).await;
    maintenance::begin(&pool, &owner, "upgrade").await.unwrap();
    let process = Uuid::now_v7();
    let lease = Uuid::now_v7();
    let peer1 = QuietPeer::connect(&hub, &machine, peer_spec(journal, process, lease, 4)).await;
    let token1 = ready_zero_token(&pool, &hub.registry, &owner).await;
    let dir = tempfile::tempdir().unwrap();
    let store = ExternalStore::open(dir.path()).await.unwrap();
    let target = external_target(EXTERNAL_BUILD_A);
    store.bind_operation(&pool, &owner, &target).await.unwrap();
    peer1.close(&hub, machine.machine_id).await;
    let refused = store
        .prepare_pbs_snapshot(&pool, &hub.registry, &owner, &target, &token1)
        .await
        .expect_err("disconnect invalidates proof before PBS preparation");
    assert!(matches!(refused, ExternalError::QuietBlocked(_)));
    let view = store.inspect().await.unwrap().unwrap();
    assert_eq!(view.phase, Some(ExternalPhase::Bound));
    assert!(view.attempt_id.is_none());

    let peer2 = QuietPeer::connect(&hub, &machine, peer_spec(journal, process, lease, 4)).await;
    let token2 = ready_zero_token(&pool, &hub.registry, &owner).await;
    let attempt = store
        .prepare_pbs_snapshot(&pool, &hub.registry, &owner, &target, &token2)
        .await
        .unwrap();
    let receipt = external_receipt(&attempt, &target);
    let pinned = store
        .record_pbs_receipt(&pool, &hub.registry, &owner, &attempt, &receipt, &token2)
        .await
        .unwrap();
    peer2.close(&hub, machine.machine_id).await;
    let refused = store
        .consume_handoff(&pool, &hub.registry, &owner, &pinned, &token2)
        .await
        .expect_err("disconnect invalidates proof before consumption");
    assert!(matches!(refused, ExternalError::QuietBlocked(_)));
    let view = store.inspect().await.unwrap().unwrap();
    assert_eq!(view.phase, Some(ExternalPhase::PbsVerified));
    let fence = maintenance::inspect(&pool).await.unwrap().unwrap();
    assert_eq!(fence.handoff, maintenance::HandoffState::None);

    let peer3 = QuietPeer::connect(&hub, &machine, peer_spec(journal, process, lease, 4)).await;
    let token3 = ready_zero_token(&pool, &hub.registry, &owner).await;
    let decision = store
        .consume_handoff(&pool, &hub.registry, &owner, &pinned, &token3)
        .await
        .unwrap();
    assert_eq!(decision.owner(), &owner);
    let fence = maintenance::inspect(&pool).await.unwrap().unwrap();
    assert_eq!(fence.handoff, maintenance::HandoffState::Unknown);
    peer3.close(&hub, machine.machine_id).await;
    finish_hub(hub).await;
}

#[tokio::test]
async fn external_handoff_detects_changed_owner_target_restore_and_membership() {
    let pool = testkit::db().await;
    let (hub, machine, journal) = setup(&pool).await;
    let owner = owner_for(&hub, machine.machine_id, 1).await;
    maintenance::begin(&pool, &owner, "upgrade").await.unwrap();
    let process = Uuid::now_v7();
    let lease = Uuid::now_v7();
    let peer = QuietPeer::connect(&hub, &machine, peer_spec(journal, process, lease, 4)).await;
    let token = ready_zero_token(&pool, &hub.registry, &owner).await;
    let dir = tempfile::tempdir().unwrap();
    let store = ExternalStore::open(dir.path()).await.unwrap();
    let target = external_target(EXTERNAL_BUILD_A);
    let other_target = external_target(EXTERNAL_BUILD_B);
    let binding = store.bind_operation(&pool, &owner, &target).await.unwrap();

    let wrong_owner = MaintenanceOwner {
        coordinator_generation: Uuid::now_v7(),
        ..owner.clone()
    };
    let refused = store
        .bind_operation(&pool, &wrong_owner, &target)
        .await
        .expect_err("wrong owner cannot bind");
    assert!(matches!(refused, ExternalError::NotOwner));
    let refused = store
        .bind_operation(&pool, &owner, &other_target)
        .await
        .expect_err("changed target cannot replace binding");
    assert!(matches!(refused, ExternalError::Contradiction(_)));
    let view = store.inspect().await.unwrap().unwrap();
    assert_eq!(view.binding.as_ref(), Some(&binding));

    let attempt = store
        .prepare_pbs_snapshot(&pool, &hub.registry, &owner, &target, &token)
        .await
        .unwrap();
    let receipt = external_receipt(&attempt, &target);
    let pinned = store
        .record_pbs_receipt(&pool, &hub.registry, &owner, &attempt, &receipt, &token)
        .await
        .unwrap();
    let refused = store
        .consume_handoff(&pool, &hub.registry, &wrong_owner, &pinned, &token)
        .await
        .expect_err("wrong owner cannot consume");
    assert!(matches!(refused, ExternalError::NotOwner));

    let old_generation: i64 =
        sqlx::query_scalar("select remote_admission_generation from machines where id=$1")
            .bind(machine.machine_id)
            .fetch_one(&pool)
            .await
            .unwrap();
    sqlx::query(
        "update machines
            set remote_admission_generation = remote_admission_generation + 1
          where id=$1",
    )
    .bind(machine.machine_id)
    .execute(&pool)
    .await
    .unwrap();
    let refused = store
        .consume_handoff(&pool, &hub.registry, &owner, &pinned, &token)
        .await
        .expect_err("membership change invalidates binding");
    assert!(matches!(refused, ExternalError::BindingMismatch));
    let view = store.inspect().await.unwrap().unwrap();
    assert_eq!(view.phase, Some(ExternalPhase::PbsVerified));
    assert_eq!(
        maintenance::inspect(&pool).await.unwrap().unwrap().handoff,
        maintenance::HandoffState::None
    );
    sqlx::query("update machines set remote_admission_generation=$2 where id=$1")
        .bind(machine.machine_id)
        .bind(old_generation)
        .execute(&pool)
        .await
        .unwrap();

    sqlx::query("update installation set restore_generation=$1")
        .bind(Uuid::now_v7())
        .execute(&pool)
        .await
        .unwrap();
    let refused = store
        .consume_handoff(&pool, &hub.registry, &owner, &pinned, &token)
        .await
        .expect_err("restore generation change invalidates binding");
    assert!(matches!(refused, ExternalError::BindingMismatch));
    let view = store.inspect().await.unwrap().unwrap();
    assert_eq!(view.phase, Some(ExternalPhase::PbsVerified));
    let fence = maintenance::inspect(&pool).await.unwrap().unwrap();
    assert_eq!(fence.state, maintenance::MaintenanceState::Held);
    assert_eq!(fence.handoff, maintenance::HandoffState::None);
    peer.close(&hub, machine.machine_id).await;
    finish_hub(hub).await;
}

#[tokio::test]
async fn external_handoff_writer_lock_survives_cancellation_and_blocks_busy_handle() {
    let pool = testkit::db().await;
    let (hub, machine, journal) = setup(&pool).await;
    let owner = owner_for(&hub, machine.machine_id, 1).await;
    maintenance::begin(&pool, &owner, "upgrade").await.unwrap();
    let process = Uuid::now_v7();
    let lease = Uuid::now_v7();
    let peer = QuietPeer::connect(&hub, &machine, peer_spec(journal, process, lease, 4)).await;
    let token = ready_zero_token(&pool, &hub.registry, &owner).await;
    let dir = tempfile::tempdir().unwrap();
    let store_a = ExternalStore::open(dir.path()).await.unwrap();
    let store_b = ExternalStore::open(dir.path()).await.unwrap();
    let target = external_target(EXTERNAL_BUILD_A);
    store_a
        .bind_operation(&pool, &owner, &target)
        .await
        .unwrap();
    let attempt = store_a
        .prepare_pbs_snapshot(&pool, &hub.registry, &owner, &target, &token)
        .await
        .unwrap();
    let receipt = external_receipt(&attempt, &target);
    let pinned = store_a
        .record_pbs_receipt(&pool, &hub.registry, &owner, &attempt, &receipt, &token)
        .await
        .unwrap();

    let (paused, release) = store_a.pause_next_write_before_publish();
    let task = tokio::spawn({
        let store = store_a.clone();
        let pool = pool.clone();
        let registry = hub.registry.clone();
        let owner = owner.clone();
        let pinned = pinned.clone();
        let token = token.clone();
        async move {
            store
                .consume_handoff(&pool, &registry, &owner, &pinned, &token)
                .await
        }
    });
    within("writer paused before publication", paused)
        .await
        .unwrap();
    task.abort();
    let _ = task.await;

    let busy = store_b
        .inspect()
        .await
        .expect_err("independent handle must observe Busy while writer lock lives");
    assert!(matches!(&busy, ExternalError::Busy), "{busy:?}");
    let busy_consume = store_b
        .consume_handoff(&pool, &hub.registry, &owner, &pinned, &token)
        .await
        .expect_err("independent consume must observe Busy while writer lock lives");
    assert!(
        matches!(&busy_consume, ExternalError::Busy),
        "{busy_consume:?}"
    );
    release.send(()).unwrap();
    let view = within("writer settles after publication", async {
        loop {
            match store_b.inspect().await {
                Err(ExternalError::Busy) => tokio::task::yield_now().await,
                other => break other,
            }
        }
    })
    .await
    .unwrap()
    .unwrap();
    assert_eq!(view.phase, Some(ExternalPhase::HandoffIntent));
    let fence = maintenance::inspect(&pool).await.unwrap().unwrap();
    assert_eq!(fence.state, maintenance::MaintenanceState::Held);
    assert_eq!(fence.handoff, maintenance::HandoffState::None);
    let refused = store_b
        .consume_handoff(&pool, &hub.registry, &owner, &pinned, &token)
        .await
        .expect_err("settled intent cannot be reissued");
    assert!(matches!(refused, ExternalError::HandoffIntentRecorded));
    let refused = store_b
        .abort_operation(&pool, &owner, "cancelled writer")
        .await
        .expect_err("settled intent forbids coordinator abort");
    assert!(matches!(refused, ExternalError::HandoffIntentRecorded));
    peer.close(&hub, machine.machine_id).await;
    finish_hub(hub).await;
}

#[tokio::test]
async fn external_handoff_paused_publication_revalidates_proof_after_write() {
    let pool = testkit::db().await;
    let (hub, machine, journal) = setup(&pool).await;
    let owner = owner_for(&hub, machine.machine_id, 1).await;
    maintenance::begin(&pool, &owner, "upgrade").await.unwrap();
    let process = Uuid::now_v7();
    let lease = Uuid::now_v7();
    let peer1 = QuietPeer::connect(&hub, &machine, peer_spec(journal, process, lease, 4)).await;
    let token1 = ready_zero_token(&pool, &hub.registry, &owner).await;
    let dir = tempfile::tempdir().unwrap();
    let store = ExternalStore::open(dir.path()).await.unwrap();
    let target = external_target(EXTERNAL_BUILD_A);
    store.bind_operation(&pool, &owner, &target).await.unwrap();

    let (paused1, release1) = store.pause_next_write_before_publish();
    let prepare_task = tokio::spawn({
        let store = store.clone();
        let pool = pool.clone();
        let registry = hub.registry.clone();
        let owner = owner.clone();
        let target = target.clone();
        let token = token1.clone();
        async move {
            store
                .prepare_pbs_snapshot(&pool, &registry, &owner, &target, &token)
                .await
        }
    });
    within("prepare writer paused", paused1).await.unwrap();
    peer1.close(&hub, machine.machine_id).await;
    release1.send(()).unwrap();
    let refused = within("prepare publication settles", prepare_task)
        .await
        .unwrap();
    assert!(
        matches!(&refused, Err(ExternalError::QuietBlocked(_))),
        "{refused:?}"
    );
    let view = store.inspect().await.unwrap().unwrap();
    assert_eq!(view.phase, Some(ExternalPhase::PbsPending));
    let pending_id = view.attempt_id.expect("durable pending attempt");
    assert!(view.attempt_issued_unix.is_some());

    let peer2 = QuietPeer::connect(&hub, &machine, peer_spec(journal, process, lease, 4)).await;
    let token2 = ready_zero_token(&pool, &hub.registry, &owner).await;
    let refused = store
        .prepare_pbs_snapshot(&pool, &hub.registry, &owner, &target, &token2)
        .await
        .expect_err("durable pending attempt requires reconciliation");
    assert!(matches!(
        refused,
        ExternalError::PendingAttempt(id) if id == pending_id
    ));
    let attempt = SnapshotAttempt {
        attempt_id: pending_id,
        binding: view.binding.clone().unwrap(),
        issued_unix: view.attempt_issued_unix.unwrap(),
    };
    let receipt = external_receipt(&attempt, &target);
    let (paused2, release2) = store.pause_next_write_before_publish();
    let receipt_task = tokio::spawn({
        let store = store.clone();
        let pool = pool.clone();
        let registry = hub.registry.clone();
        let owner = owner.clone();
        let attempt = attempt.clone();
        let receipt = receipt.clone();
        let token = token2.clone();
        async move {
            store
                .record_pbs_receipt(&pool, &registry, &owner, &attempt, &receipt, &token)
                .await
        }
    });
    within("receipt writer paused", paused2).await.unwrap();
    peer2.close(&hub, machine.machine_id).await;
    release2.send(()).unwrap();
    let refused = within("receipt publication settles", receipt_task)
        .await
        .unwrap();
    assert!(
        matches!(&refused, Err(ExternalError::QuietBlocked(_))),
        "{refused:?}"
    );
    let view = store.inspect().await.unwrap().unwrap();
    assert_eq!(view.phase, Some(ExternalPhase::PbsVerified));
    assert_eq!(view.attempt_id, Some(pending_id));
    assert_eq!(view.receipt.as_ref(), Some(&receipt));

    let peer3 = QuietPeer::connect(&hub, &machine, peer_spec(journal, process, lease, 4)).await;
    let token3 = ready_zero_token(&pool, &hub.registry, &owner).await;
    let pinned = store
        .record_pbs_receipt(&pool, &hub.registry, &owner, &attempt, &receipt, &token3)
        .await
        .unwrap();
    assert_eq!(pinned.receipt, receipt);
    peer3.close(&hub, machine.machine_id).await;
    finish_hub(hub).await;
}

#[tokio::test]
async fn external_handoff_rejects_changed_expected_pin_and_disk_evidence() {
    let pool = testkit::db().await;
    let (hub, machine, journal) = setup(&pool).await;
    let owner = owner_for(&hub, machine.machine_id, 1).await;
    maintenance::begin(&pool, &owner, "upgrade").await.unwrap();
    let process = Uuid::now_v7();
    let lease = Uuid::now_v7();
    let peer = QuietPeer::connect(&hub, &machine, peer_spec(journal, process, lease, 4)).await;
    let token = ready_zero_token(&pool, &hub.registry, &owner).await;
    let dir = tempfile::tempdir().unwrap();
    let store = ExternalStore::open(dir.path()).await.unwrap();
    let target = external_target(EXTERNAL_BUILD_A);
    store.bind_operation(&pool, &owner, &target).await.unwrap();
    let attempt = store
        .prepare_pbs_snapshot(&pool, &hub.registry, &owner, &target, &token)
        .await
        .unwrap();
    let receipt = external_receipt(&attempt, &target);
    let pinned = store
        .record_pbs_receipt(&pool, &hub.registry, &owner, &attempt, &receipt, &token)
        .await
        .unwrap();
    let original = external_read_record(&dir);

    let mut changed_pin = pinned.clone();
    changed_pin.receipt.snapshot_record_sha256 = "d".repeat(64);
    let refused = store
        .consume_handoff(&pool, &hub.registry, &owner, &changed_pin, &token)
        .await
        .expect_err("changed expected receipt pin must be rejected");
    assert!(matches!(refused, ExternalError::Contradiction(_)));
    let mut changed_binding = pinned.clone();
    changed_binding.binding.target.version = "1.2.4".into();
    let refused = store
        .consume_handoff(&pool, &hub.registry, &owner, &changed_binding, &token)
        .await
        .expect_err("changed expected target version must be rejected");
    assert!(matches!(refused, ExternalError::Contradiction(_)));
    let fence = maintenance::inspect(&pool).await.unwrap().unwrap();
    assert_eq!(fence.handoff, maintenance::HandoffState::None);

    let mut tampered = original.clone();
    tampered["current"]["binding"]["target"]["version"] = serde_json::json!("1.2.4");
    external_write_record(&dir, &tampered);
    let refused = store
        .consume_handoff(&pool, &hub.registry, &owner, &pinned, &token)
        .await
        .expect_err("changed well-formed target on disk must be rejected");
    assert!(matches!(refused, ExternalError::Contradiction(_)));
    external_write_record(&dir, &original);

    let mut tampered = original.clone();
    tampered["current"]["receipt"]["snapshot_record_sha256"] = serde_json::json!("e".repeat(64));
    external_write_record(&dir, &tampered);
    let refused = store
        .consume_handoff(&pool, &hub.registry, &owner, &pinned, &token)
        .await
        .expect_err("changed well-formed receipt digest on disk must be rejected");
    assert!(matches!(refused, ExternalError::Contradiction(_)));
    let fence = maintenance::inspect(&pool).await.unwrap().unwrap();
    assert_eq!(fence.handoff, maintenance::HandoffState::None);
    external_write_record(&dir, &original);

    let decision = store
        .consume_handoff(&pool, &hub.registry, &owner, &pinned, &token)
        .await
        .unwrap();
    assert_eq!(decision.owner(), &owner);
    peer.close(&hub, machine.machine_id).await;
    finish_hub(hub).await;
}

#[tokio::test]
async fn external_handoff_binds_original_attempt_and_full_build_identity() {
    let pool = testkit::db().await;
    let (hub, machine, journal) = setup(&pool).await;
    let owner = owner_for(&hub, machine.machine_id, 1).await;
    maintenance::begin(&pool, &owner, "upgrade").await.unwrap();
    let process = Uuid::now_v7();
    let lease = Uuid::now_v7();
    let peer = QuietPeer::connect(&hub, &machine, peer_spec(journal, process, lease, 4)).await;
    let token = ready_zero_token(&pool, &hub.registry, &owner).await;
    let dir = tempfile::tempdir().unwrap();
    let store = ExternalStore::open(dir.path()).await.unwrap();
    let target = external_target(EXTERNAL_BUILD_A);
    let same_prefix = external_target(EXTERNAL_BUILD_SAME_PREFIX);

    let short = external_target("0123456789ab");
    let refused = store
        .bind_operation(&pool, &owner, &short)
        .await
        .expect_err("12-char display prefix is not full build identity");
    assert!(matches!(refused, ExternalError::InvalidInput(_)));
    assert!(store.inspect().await.unwrap().is_none());

    let binding = store.bind_operation(&pool, &owner, &target).await.unwrap();
    let bound_record = external_read_record(&dir);
    let mut tampered = bound_record.clone();
    tampered["current"]["binding"]["target"] = serde_json::to_value(&same_prefix).unwrap();
    external_write_record(&dir, &tampered);
    let refused = store
        .prepare_pbs_snapshot(&pool, &hub.registry, &owner, &target, &token)
        .await
        .expect_err("switched same-prefix build on disk must not prepare");
    assert!(matches!(refused, ExternalError::Contradiction(_)));
    external_write_record(&dir, &bound_record);

    let attempt = store
        .prepare_pbs_snapshot(&pool, &hub.registry, &owner, &target, &token)
        .await
        .unwrap();
    assert_eq!(attempt.binding, binding);
    let pending_record = external_read_record(&dir);
    let mut tampered = pending_record.clone();
    tampered["current"]["binding"]["target"] = serde_json::to_value(&same_prefix).unwrap();
    external_write_record(&dir, &tampered);
    let receipt = external_receipt(&attempt, &target);
    let refused = store
        .record_pbs_receipt(&pool, &hub.registry, &owner, &attempt, &receipt, &token)
        .await
        .expect_err("switched pending target must not accept original attempt receipt");
    assert!(matches!(refused, ExternalError::Contradiction(_)));
    external_write_record(&dir, &pending_record);

    let mut tampered = pending_record.clone();
    tampered["current"]["attempt_issued_unix"] =
        serde_json::json!(attempt.issued_unix.saturating_sub(1).max(1));
    external_write_record(&dir, &tampered);
    let refused = store
        .record_pbs_receipt(&pool, &hub.registry, &owner, &attempt, &receipt, &token)
        .await
        .expect_err("changed pending issued time must not bind original attempt");
    assert!(matches!(refused, ExternalError::Contradiction(_)));
    external_write_record(&dir, &pending_record);

    let old_attempt = Uuid::now_v7();
    let mut relabelled = receipt.clone();
    relabelled.identity.notes = format!("pre-{}-{}", &target.build_identity[..12], old_attempt);
    let refused = store
        .record_pbs_receipt(&pool, &hub.registry, &owner, &attempt, &relabelled, &token)
        .await
        .expect_err("old snapshot identity relabelled with new attempt must be rejected");
    assert!(matches!(refused, ExternalError::ReceiptRejected(_)));
    let view = store.inspect().await.unwrap().unwrap();
    assert_eq!(view.phase, Some(ExternalPhase::PbsPending));
    assert_eq!(view.attempt_id, Some(attempt.attempt_id));

    let pinned = store
        .record_pbs_receipt(&pool, &hub.registry, &owner, &attempt, &receipt, &token)
        .await
        .unwrap();
    assert_eq!(pinned.issued_unix, attempt.issued_unix);
    assert_eq!(pinned.binding, binding);
    peer.close(&hub, machine.machine_id).await;
    finish_hub(hub).await;
}

use canterlot_hub::{
    config::{DeploymentKind, HubConfig},
    maintenance_startup::{
        StartupReconcileError, installer_record_store_dir, reconcile_installer_startup,
    },
};

fn startup_installer_config(dir: &tempfile::TempDir) -> HubConfig {
    let blob = dir.path().join("attachments");
    std::fs::create_dir_all(&blob).unwrap();
    startup_config_with_blob(dir, &blob, "installer")
}

fn startup_config_with_blob(
    dir: &tempfile::TempDir,
    blob: &std::path::Path,
    kind: &str,
) -> HubConfig {
    let root = dir.path();
    let q = |path: &std::path::Path| {
        toml::Value::String(path.to_string_lossy().into_owned()).to_string()
    };
    let path = root.join("hub.toml");
    let text = format!(
        "database_url_file = {}\ngrpc_listen = \"127.0.0.1:0\"\ntls_cert = {}\ntls_key = {}\nmanifest = {}\n\n[attachments]\nblob_dir = {}\n\n[deployment]\nkind = \"{}\"\n",
        q(&root.join("database-url")),
        q(&root.join("cert.pem")),
        q(&root.join("key.pem")),
        q(&root.join("manifest.toml")),
        q(blob),
        kind,
    );
    std::fs::write(&path, text).unwrap();
    HubConfig::load(&path).unwrap()
}

fn startup_record_bytes(dir: &tempfile::TempDir) -> Vec<u8> {
    std::fs::read(external_record_path(dir)).unwrap()
}

#[tokio::test]
async fn startup_reconcile_admits_clean_preintent_and_handoff_intent() {
    let pool = testkit::db().await;
    let (hub, machine, journal) = setup(&pool).await;
    let dir = tempfile::tempdir().unwrap();
    let config = startup_installer_config(&dir);
    assert_eq!(
        installer_record_store_dir(&config).unwrap(),
        dir.path().to_path_buf()
    );
    let store = ExternalStore::open(dir.path()).await.unwrap();

    reconcile_installer_startup(&pool, &config, &hub.installation)
        .await
        .unwrap();
    assert!(store.inspect().await.unwrap().is_none());

    let owner = owner_for(&hub, machine.machine_id, 1).await;
    maintenance::begin(&pool, &owner, "upgrade").await.unwrap();
    let target = external_target(EXTERNAL_BUILD_A);
    store.bind_operation(&pool, &owner, &target).await.unwrap();
    let record = startup_record_bytes(&dir);
    let before = maintenance::inspect(&pool).await.unwrap().unwrap();
    reconcile_installer_startup(&pool, &config, &hub.installation)
        .await
        .unwrap();
    let after = maintenance::inspect(&pool).await.unwrap().unwrap();
    assert_eq!(startup_record_bytes(&dir), record);
    assert_eq!(before, after);

    let process = Uuid::now_v7();
    let lease = Uuid::now_v7();
    let peer = QuietPeer::connect(&hub, &machine, peer_spec(journal, process, lease, 4)).await;
    let token = ready_zero_token(&pool, &hub.registry, &owner).await;
    let attempt = store
        .prepare_pbs_snapshot(&pool, &hub.registry, &owner, &target, &token)
        .await
        .unwrap();
    let record = startup_record_bytes(&dir);
    let before = maintenance::inspect(&pool).await.unwrap().unwrap();
    reconcile_installer_startup(&pool, &config, &hub.installation)
        .await
        .unwrap();
    assert_eq!(startup_record_bytes(&dir), record);
    assert_eq!(maintenance::inspect(&pool).await.unwrap().unwrap(), before);

    let receipt = external_receipt(&attempt, &target);
    let pinned = store
        .record_pbs_receipt(&pool, &hub.registry, &owner, &attempt, &receipt, &token)
        .await
        .unwrap();
    let record = startup_record_bytes(&dir);
    reconcile_installer_startup(&pool, &config, &hub.installation)
        .await
        .unwrap();
    assert_eq!(startup_record_bytes(&dir), record);

    let decision = store
        .consume_handoff(&pool, &hub.registry, &owner, &pinned, &token)
        .await
        .unwrap();
    assert_eq!(decision.owner(), &owner);
    let record = startup_record_bytes(&dir);
    let fence = maintenance::inspect(&pool).await.unwrap().unwrap();
    assert_eq!(fence.state, maintenance::MaintenanceState::Held);
    assert_eq!(fence.handoff, maintenance::HandoffState::Unknown);
    reconcile_installer_startup(&pool, &config, &hub.installation)
        .await
        .unwrap();
    assert_eq!(startup_record_bytes(&dir), record);
    assert_eq!(maintenance::inspect(&pool).await.unwrap().unwrap(), fence);

    // Старый дамп с удерживаемым none при записанном намерении не открывает запуск.
    sqlx::query(
        "update maintenance_fences
            set handoff='none', handoff_unknown_at=null, updated_at=clock_timestamp()
          where installation_id=$1 and round=$2",
    )
    .bind(owner.installation_id)
    .bind(owner.round)
    .execute(&pool)
    .await
    .unwrap();
    let refused = reconcile_installer_startup(&pool, &config, &hub.installation)
        .await
        .expect_err("intent with held/none must fail closed");
    assert_eq!(refused, StartupReconcileError::HandoffIntentHeldNone);
    assert_eq!(refused.code(), "maintenance_startup_intent_held_none");
    assert_eq!(startup_record_bytes(&dir), record);
    peer.close(&hub, machine.machine_id).await;
    finish_hub(hub).await;
}

#[tokio::test]
async fn startup_reconcile_admits_terminal_abort_after_membership_change() {
    let pool = testkit::db().await;
    let (hub, machine, _journal) = setup(&pool).await;
    let dir = tempfile::tempdir().unwrap();
    let config = startup_installer_config(&dir);
    let store = ExternalStore::open(dir.path()).await.unwrap();
    let owner = owner_for(&hub, machine.machine_id, 1).await;
    maintenance::begin(&pool, &owner, "upgrade").await.unwrap();
    let target = external_target(EXTERNAL_BUILD_A);
    let binding = store.bind_operation(&pool, &owner, &target).await.unwrap();
    store
        .abort_operation(&pool, &owner, "cancel before pbs")
        .await
        .unwrap();
    sqlx::query(
        "update machines
            set remote_admission_generation = remote_admission_generation + 1
          where id=$1",
    )
    .bind(machine.machine_id)
    .execute(&pool)
    .await
    .unwrap();
    let record = startup_record_bytes(&dir);
    let fence = maintenance::inspect(&pool).await.unwrap().unwrap();
    assert_eq!(fence.state, maintenance::MaintenanceState::Aborted);
    assert_eq!(fence.handoff, maintenance::HandoffState::None);
    assert!(fence.scope_changed);

    reconcile_installer_startup(&pool, &config, &hub.installation)
        .await
        .unwrap();
    assert_eq!(startup_record_bytes(&dir), record);
    assert_eq!(maintenance::inspect(&pool).await.unwrap().unwrap(), fence);
    let view = store.inspect().await.unwrap().unwrap();
    assert!(view.phase.is_none());
    assert_eq!(view.last_aborted.as_ref(), Some(&binding));
    finish_hub(hub).await;
}

#[tokio::test]
async fn startup_reconcile_rejects_missing_record_and_record_without_fence() {
    let pool = testkit::db().await;
    let (hub, machine, _journal) = setup(&pool).await;
    let dir = tempfile::tempdir().unwrap();
    let config = startup_installer_config(&dir);
    let store = ExternalStore::open(dir.path()).await.unwrap();
    let owner = owner_for(&hub, machine.machine_id, 1).await;
    maintenance::begin(&pool, &owner, "upgrade").await.unwrap();

    let refused = reconcile_installer_startup(&pool, &config, &hub.installation)
        .await
        .expect_err("active fence without record must fail closed");
    assert_eq!(refused, StartupReconcileError::RecordMissing);
    assert_eq!(refused.code(), "maintenance_startup_record_missing");

    let target = external_target(EXTERNAL_BUILD_A);
    store.bind_operation(&pool, &owner, &target).await.unwrap();
    sqlx::query("delete from maintenance_fences where installation_id=$1 and round=$2")
        .bind(owner.installation_id)
        .bind(owner.round)
        .execute(&pool)
        .await
        .unwrap();
    let record = startup_record_bytes(&dir);
    let refused = reconcile_installer_startup(&pool, &config, &hub.installation)
        .await
        .expect_err("record without fence must fail closed");
    assert_eq!(refused, StartupReconcileError::RecordOrphan);
    assert_eq!(startup_record_bytes(&dir), record);
    finish_hub(hub).await;
}

#[tokio::test]
async fn startup_reconcile_rejects_corrupt_unsafe_bad_layout_and_skips_other_kinds() {
    let pool = testkit::db().await;
    let (hub, _machine, _journal) = setup(&pool).await;
    let dir = tempfile::tempdir().unwrap();
    let config = startup_installer_config(&dir);

    std::fs::write(external_record_path(&dir), b"{corrupt").unwrap();
    let refused = reconcile_installer_startup(&pool, &config, &hub.installation)
        .await
        .expect_err("corrupt record must fail closed");
    assert_eq!(refused, StartupReconcileError::RecordCorrupt);
    assert_eq!(refused.code(), "maintenance_startup_record_corrupt");

    std::fs::remove_file(external_record_path(&dir)).unwrap();
    let real = dir.path().join("real.json");
    std::fs::write(&real, b"{}").unwrap();
    std::os::unix::fs::symlink(&real, external_record_path(&dir)).unwrap();
    let refused = reconcile_installer_startup(&pool, &config, &hub.installation)
        .await
        .expect_err("symlink record must fail closed");
    assert_eq!(refused, StartupReconcileError::StoreUnsafe);
    std::fs::remove_file(external_record_path(&dir)).unwrap();
    std::fs::create_dir(external_record_path(&dir)).unwrap();
    let refused = reconcile_installer_startup(&pool, &config, &hub.installation)
        .await
        .expect_err("directory record must fail closed");
    assert_eq!(refused, StartupReconcileError::StoreUnsafe);

    let absent = tempfile::tempdir().unwrap();
    let absent_config = startup_config_with_blob(
        &absent,
        &absent.path().join("missing/attachments"),
        "installer",
    );
    let refused = reconcile_installer_startup(&pool, &absent_config, &hub.installation)
        .await
        .expect_err("missing store directory must fail closed");
    assert_eq!(refused, StartupReconcileError::StoreUnsafe);

    let layout = tempfile::tempdir().unwrap();
    let bad_blob = layout.path().join("blobs");
    std::fs::create_dir_all(&bad_blob).unwrap();
    let bad_config = startup_config_with_blob(&layout, &bad_blob, "installer");
    assert_eq!(
        installer_record_store_dir(&bad_config),
        Err(StartupReconcileError::LayoutInvalid)
    );
    let refused = reconcile_installer_startup(&pool, &bad_config, &hub.installation)
        .await
        .expect_err("invalid installer layout must fail closed");
    assert_eq!(refused, StartupReconcileError::LayoutInvalid);

    for kind in ["compose", "manual"] {
        let other = tempfile::tempdir().unwrap();
        let config = startup_config_with_blob(&other, &bad_blob, kind);
        assert_eq!(
            config.deployment.kind,
            if kind == "compose" {
                DeploymentKind::Compose
            } else {
                DeploymentKind::Manual
            }
        );
        reconcile_installer_startup(&pool, &config, &hub.installation)
            .await
            .unwrap();
    }
    finish_hub(hub).await;
}

#[tokio::test]
async fn startup_reconcile_rejects_busy_store() {
    let pool = testkit::db().await;
    let (hub, machine, _journal) = setup(&pool).await;
    let dir = tempfile::tempdir().unwrap();
    let config = startup_installer_config(&dir);
    let store = ExternalStore::open(dir.path()).await.unwrap();
    let owner = owner_for(&hub, machine.machine_id, 1).await;
    maintenance::begin(&pool, &owner, "upgrade").await.unwrap();
    let target = external_target(EXTERNAL_BUILD_A);
    let (paused, release) = store.pause_next_write_before_publish();
    let task = tokio::spawn({
        let store = store.clone();
        let pool = pool.clone();
        let owner = owner.clone();
        let target = target.clone();
        async move { store.bind_operation(&pool, &owner, &target).await }
    });
    within("installer writer paused", paused).await.unwrap();
    let refused = reconcile_installer_startup(&pool, &config, &hub.installation)
        .await
        .expect_err("busy store must fail closed");
    assert_eq!(refused, StartupReconcileError::RecordBusy);
    assert_eq!(refused.code(), "maintenance_startup_record_busy");
    release.send(()).unwrap();
    task.await.unwrap().unwrap();
    reconcile_installer_startup(&pool, &config, &hub.installation)
        .await
        .unwrap();
    finish_hub(hub).await;
}

#[tokio::test]
async fn startup_reconcile_rejects_mismatched_identity_and_evidence() {
    let pool = testkit::db().await;
    let (hub, machine, _journal) = setup(&pool).await;
    let dir = tempfile::tempdir().unwrap();
    let config = startup_installer_config(&dir);
    let store = ExternalStore::open(dir.path()).await.unwrap();
    let owner = owner_for(&hub, machine.machine_id, 1).await;
    maintenance::begin(&pool, &owner, "upgrade").await.unwrap();
    let target = external_target(EXTERNAL_BUILD_A);
    store.bind_operation(&pool, &owner, &target).await.unwrap();
    let record = startup_record_bytes(&dir);
    reconcile_installer_startup(&pool, &config, &hub.installation)
        .await
        .unwrap();

    let mut tampered = external_read_record(&dir);
    tampered["current"]["binding"]["coordinator_id"] =
        serde_json::json!(Uuid::now_v7().to_string());
    external_write_record(&dir, &tampered);
    let refused = reconcile_installer_startup(&pool, &config, &hub.installation)
        .await
        .expect_err("wrong owner must fail closed");
    assert_eq!(refused, StartupReconcileError::OwnerMismatch);
    std::fs::write(external_record_path(&dir), &record).unwrap();

    let mut tampered = external_read_record(&dir);
    let other_installation = Uuid::now_v7().to_string();
    tampered["installation_id"] = serde_json::json!(other_installation);
    tampered["current"]["binding"]["installation_id"] = serde_json::json!(other_installation);
    external_write_record(&dir, &tampered);
    let refused = reconcile_installer_startup(&pool, &config, &hub.installation)
        .await
        .expect_err("wrong installation must fail closed");
    assert_eq!(refused, StartupReconcileError::InstallationMismatch);
    std::fs::write(external_record_path(&dir), &record).unwrap();

    let new_restore = Uuid::now_v7();
    sqlx::query("update installation set restore_generation=$1")
        .bind(new_restore)
        .execute(&pool)
        .await
        .unwrap();
    let caller_matches_db = canterlot_hub::installation::Installation {
        restore_generation: new_restore,
        ..hub.installation
    };
    let refused = reconcile_installer_startup(&pool, &config, &caller_matches_db)
        .await
        .expect_err("file and fence drift from current restore generation must fail closed");
    assert_eq!(refused, StartupReconcileError::RestoreGenerationMismatch);
    sqlx::query("update installation set restore_generation=$1")
        .bind(hub.installation.restore_generation)
        .execute(&pool)
        .await
        .unwrap();

    let old_generation: i64 =
        sqlx::query_scalar("select remote_admission_generation from machines where id=$1")
            .bind(machine.machine_id)
            .fetch_one(&pool)
            .await
            .unwrap();
    sqlx::query(
        "update machines
            set remote_admission_generation = remote_admission_generation + 1
          where id=$1",
    )
    .bind(machine.machine_id)
    .execute(&pool)
    .await
    .unwrap();
    let refused = reconcile_installer_startup(&pool, &config, &hub.installation)
        .await
        .expect_err("membership change must fail closed");
    assert_eq!(refused, StartupReconcileError::MembershipMismatch);
    sqlx::query("update machines set remote_admission_generation=$2 where id=$1")
        .bind(machine.machine_id)
        .bind(old_generation)
        .execute(&pool)
        .await
        .unwrap();

    let original_scope: Vec<u8> = sqlx::query_scalar(
        "select scope_digest from maintenance_fences where installation_id=$1 and round=$2",
    )
    .bind(owner.installation_id)
    .bind(owner.round)
    .fetch_one(&pool)
    .await
    .unwrap();
    sqlx::query(
        "update maintenance_fences set scope_digest=$3 where installation_id=$1 and round=$2",
    )
    .bind(owner.installation_id)
    .bind(owner.round)
    .bind(vec![0u8; 32])
    .execute(&pool)
    .await
    .unwrap();
    let refused = reconcile_installer_startup(&pool, &config, &hub.installation)
        .await
        .expect_err("scope digest mismatch must fail closed");
    assert_eq!(refused, StartupReconcileError::ScopeMismatch);
    sqlx::query(
        "update maintenance_fences set scope_digest=$3 where installation_id=$1 and round=$2",
    )
    .bind(owner.installation_id)
    .bind(owner.round)
    .bind(original_scope)
    .execute(&pool)
    .await
    .unwrap();

    maintenance::mark_handoff_unknown(&pool, &owner)
        .await
        .unwrap();
    let refused = reconcile_installer_startup(&pool, &config, &hub.installation)
        .await
        .expect_err("pre-intent record with unknown handoff must fail closed");
    assert_eq!(refused, StartupReconcileError::StateMismatch);
    assert_eq!(startup_record_bytes(&dir), record);
    finish_hub(hub).await;
}

#[tokio::test]
async fn startup_reconcile_rejects_superseded_record_and_missing_history() {
    let pool = testkit::db().await;
    let (hub, machine, _journal) = setup(&pool).await;
    let dir = tempfile::tempdir().unwrap();
    let config = startup_installer_config(&dir);
    let store = ExternalStore::open(dir.path()).await.unwrap();
    let owner1 = owner_for(&hub, machine.machine_id, 1).await;
    maintenance::begin(&pool, &owner1, "upgrade").await.unwrap();
    let target = external_target(EXTERNAL_BUILD_A);
    store.bind_operation(&pool, &owner1, &target).await.unwrap();
    maintenance::abort_pre_handoff(&pool, &owner1, "database only")
        .await
        .unwrap();
    let owner2 = owner_for(&hub, machine.machine_id, 2).await;
    maintenance::begin(&pool, &owner2, "round 2").await.unwrap();
    let record = startup_record_bytes(&dir);
    let refused = reconcile_installer_startup(&pool, &config, &hub.installation)
        .await
        .expect_err("superseded record must fail closed");
    assert_eq!(refused, StartupReconcileError::RecordSuperseded);
    assert_eq!(startup_record_bytes(&dir), record);
    let fence = maintenance::inspect(&pool).await.unwrap().unwrap();
    assert_eq!(fence.owner.round, 2);
    assert_eq!(fence.state, maintenance::MaintenanceState::Held);
    finish_hub(hub).await;
}

#[tokio::test]
async fn startup_reconcile_rejects_missing_aborted_history() {
    let pool = testkit::db().await;
    let (hub, machine, _journal) = setup(&pool).await;
    let dir = tempfile::tempdir().unwrap();
    let config = startup_installer_config(&dir);
    let store = ExternalStore::open(dir.path()).await.unwrap();
    let owner1 = owner_for(&hub, machine.machine_id, 1).await;
    maintenance::begin(&pool, &owner1, "upgrade").await.unwrap();
    let target = external_target(EXTERNAL_BUILD_A);
    store.bind_operation(&pool, &owner1, &target).await.unwrap();
    store
        .abort_operation(&pool, &owner1, "cancel")
        .await
        .unwrap();
    let owner2 = owner_for(&hub, machine.machine_id, 2).await;
    maintenance::begin(&pool, &owner2, "round 2").await.unwrap();
    store.bind_operation(&pool, &owner2, &target).await.unwrap();
    let mut tampered = external_read_record(&dir);
    assert!(!tampered["last_aborted"].is_null());
    tampered["last_aborted"] = serde_json::Value::Null;
    external_write_record(&dir, &tampered);
    let refused = reconcile_installer_startup(&pool, &config, &hub.installation)
        .await
        .expect_err("missing aborted history must fail closed");
    assert_eq!(refused, StartupReconcileError::HistoryMismatch);
    finish_hub(hub).await;
}

#[tokio::test]
async fn startup_reconcile_binds_to_original_installation_identity() {
    let pool = testkit::db().await;
    let (hub, _machine, _journal) = setup(&pool).await;
    let dir = tempfile::tempdir().unwrap();
    let config = startup_installer_config(&dir);
    reconcile_installer_startup(&pool, &config, &hub.installation)
        .await
        .unwrap();

    let new_restore = Uuid::now_v7();
    sqlx::query("update installation set restore_generation=$1")
        .bind(new_restore)
        .execute(&pool)
        .await
        .unwrap();
    let refused = reconcile_installer_startup(&pool, &config, &hub.installation)
        .await
        .expect_err("changed restore generation with no history must fail closed");
    assert_eq!(refused, StartupReconcileError::RestoreGenerationMismatch);
    assert_eq!(
        refused.code(),
        "maintenance_startup_restore_generation_mismatch"
    );
    sqlx::query("update installation set restore_generation=$1")
        .bind(hub.installation.restore_generation)
        .execute(&pool)
        .await
        .unwrap();

    let new_installation = Uuid::now_v7();
    sqlx::query("update installation set installation_id=$1")
        .bind(new_installation)
        .execute(&pool)
        .await
        .unwrap();
    let refused = reconcile_installer_startup(&pool, &config, &hub.installation)
        .await
        .expect_err("changed installation with no history must fail closed");
    assert_eq!(refused, StartupReconcileError::InstallationMismatch);
    sqlx::query("update installation set installation_id=$1")
        .bind(hub.installation.installation_id)
        .execute(&pool)
        .await
        .unwrap();

    let other_owner = Uuid::now_v7();
    sqlx::query("insert into owners(id) values($1)")
        .bind(other_owner)
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("update installation set owner_id=$1")
        .bind(other_owner)
        .execute(&pool)
        .await
        .unwrap();
    let refused = reconcile_installer_startup(&pool, &config, &hub.installation)
        .await
        .expect_err("changed installation owner with no history must fail closed");
    assert_eq!(refused, StartupReconcileError::InstallationOwnerMismatch);
    assert_eq!(
        refused.code(),
        "maintenance_startup_installation_owner_mismatch"
    );
    sqlx::query("update installation set owner_id=$1")
        .bind(hub.installation.owner_id)
        .execute(&pool)
        .await
        .unwrap();
    reconcile_installer_startup(&pool, &config, &hub.installation)
        .await
        .unwrap();
    finish_hub(hub).await;
}

#[tokio::test]
async fn startup_reconcile_binds_original_installation_even_with_coherent_new_db_and_file() {
    let pool = testkit::db().await;
    let (hub, machine, _journal) = setup(&pool).await;
    let original = hub.installation;
    let dir = tempfile::tempdir().unwrap();
    let config = startup_installer_config(&dir);
    let store = ExternalStore::open(dir.path()).await.unwrap();

    let new_owner = Uuid::now_v7();
    sqlx::query("insert into owners(id) values($1)")
        .bind(new_owner)
        .execute(&pool)
        .await
        .unwrap();
    let new_installation = Uuid::now_v7();
    let new_restore = Uuid::now_v7();
    sqlx::query(
        "update installation
            set installation_id=$1, restore_generation=$2, owner_id=$3",
    )
    .bind(new_installation)
    .bind(new_restore)
    .bind(new_owner)
    .execute(&pool)
    .await
    .unwrap();
    let new_owner_tuple = MaintenanceOwner {
        installation_id: new_installation,
        operation_id: Uuid::from_u128(0x9600),
        round: 1,
        coordinator_id: Uuid::from_u128(0x9700),
        coordinator_generation: Uuid::from_u128(0x9701),
        carrier_id: machine.machine_id,
    };
    maintenance::begin(&pool, &new_owner_tuple, "new installation")
        .await
        .unwrap();
    let target = external_target(EXTERNAL_BUILD_A);
    store
        .bind_operation(&pool, &new_owner_tuple, &target)
        .await
        .unwrap();
    let record = startup_record_bytes(&dir);
    let fence = maintenance::inspect(&pool).await.unwrap().unwrap();

    let refused = reconcile_installer_startup(&pool, &config, &original)
        .await
        .expect_err("coherent new file and database still do not bind to original installation");
    assert_eq!(refused, StartupReconcileError::InstallationMismatch);
    assert_eq!(startup_record_bytes(&dir), record);
    assert_eq!(maintenance::inspect(&pool).await.unwrap().unwrap(), fence);

    let new_installation_identity = canterlot_hub::installation::Installation {
        installation_id: new_installation,
        restore_generation: new_restore,
        owner_id: new_owner,
    };
    reconcile_installer_startup(&pool, &config, &new_installation_identity)
        .await
        .unwrap();
    finish_hub(hub).await;
}

#[tokio::test]
async fn startup_reconcile_rejects_foreign_held_fence_even_on_clean_history() {
    let pool = testkit::db().await;
    let (hub, machine, _journal) = setup(&pool).await;
    let dir = tempfile::tempdir().unwrap();
    let config = startup_installer_config(&dir);
    reconcile_installer_startup(&pool, &config, &hub.installation)
        .await
        .unwrap();
    let foreign_installation = Uuid::now_v7();
    sqlx::query(
        "insert into maintenance_fences
           (installation_id, round, operation_id, coordinator_id,
            coordinator_generation, restore_generation, carrier_id, scope_digest,
            state, handoff, reason)
         values ($1, 1, $2, $3, $4, $5, $6, $7, 'held', 'none', 'foreign')",
    )
    .bind(foreign_installation)
    .bind(Uuid::now_v7())
    .bind(Uuid::now_v7())
    .bind(Uuid::now_v7())
    .bind(Uuid::now_v7())
    .bind(machine.machine_id)
    .bind(vec![0u8; 32])
    .execute(&pool)
    .await
    .unwrap();
    let refused = reconcile_installer_startup(&pool, &config, &hub.installation)
        .await
        .expect_err("foreign held fence must fail closed");
    assert_eq!(refused, StartupReconcileError::HeldFenceConflict);
    assert_eq!(refused.code(), "maintenance_startup_held_fence_conflict");
    assert!(!external_record_path(&dir).exists());
    let local_fences: i64 =
        sqlx::query_scalar("select count(*) from maintenance_fences where installation_id=$1")
            .bind(hub.installation.installation_id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(local_fences, 0);
    let foreign_fences: i64 = sqlx::query_scalar(
        "select count(*) from maintenance_fences where installation_id=$1 and state='held'",
    )
    .bind(foreign_installation)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(foreign_fences, 1);
    finish_hub(hub).await;
}

#[tokio::test]
async fn startup_reconcile_rejects_older_held_round_behind_terminal_abort() {
    let pool = testkit::db().await;
    let (hub, machine, _journal) = setup(&pool).await;
    let dir = tempfile::tempdir().unwrap();
    let config = startup_installer_config(&dir);
    let store = ExternalStore::open(dir.path()).await.unwrap();
    let target = external_target(EXTERNAL_BUILD_A);
    let owner1 = owner_for(&hub, machine.machine_id, 1).await;
    maintenance::begin(&pool, &owner1, "round 1").await.unwrap();
    store.bind_operation(&pool, &owner1, &target).await.unwrap();
    store
        .abort_operation(&pool, &owner1, "cancel round 1")
        .await
        .unwrap();
    let owner2 = owner_for(&hub, machine.machine_id, 2).await;
    maintenance::begin(&pool, &owner2, "round 2").await.unwrap();
    store.bind_operation(&pool, &owner2, &target).await.unwrap();
    let binding2 = store
        .abort_operation(&pool, &owner2, "cancel round 2")
        .await
        .unwrap();
    let record = startup_record_bytes(&dir);
    reconcile_installer_startup(&pool, &config, &hub.installation)
        .await
        .unwrap();
    let view = store.inspect().await.unwrap().unwrap();
    assert_eq!(view.last_aborted.as_ref(), Some(&binding2));

    sqlx::query(
        "update maintenance_fences
            set state='held', aborted_at=null, abort_reason=null
          where installation_id=$1 and round=1",
    )
    .bind(hub.installation.installation_id)
    .execute(&pool)
    .await
    .unwrap();
    let refused = reconcile_installer_startup(&pool, &config, &hub.installation)
        .await
        .expect_err("older held round behind terminal abort must fail closed");
    assert_eq!(refused, StartupReconcileError::HeldFenceConflict);
    assert_eq!(startup_record_bytes(&dir), record);
    let states: Vec<(i64, String)> = sqlx::query_as(
        "select round, state from maintenance_fences
          where installation_id=$1 order by round",
    )
    .bind(hub.installation.installation_id)
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(states, vec![(1, "held".into()), (2, "aborted".into())]);
    finish_hub(hub).await;
}

#[path = "maintenance_quiet/coordinator.rs"]
mod coordinator;

#[path = "maintenance_quiet/transport.rs"]
mod transport;

async fn record_lease_wait(pool: &PgPool, machine: Uuid, job: Uuid) {
    let fact = pb::JobWaitingLease {
        job_id: job.to_string(),
        attempt: 1,
        lease: pb::JobLease::Build as i32,
    };
    canterlot_hub::db::in_tx(pool, move |conn| {
        Box::pin(
            async move { facts::apply_waiting_lease(conn, machine, &fact, Uuid::now_v7()).await },
        )
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn begin_waits_for_admission_of_claimed_and_stored_starts() {
    let pool = testkit::db().await;
    let (hub, machine, journal) = setup(&pool).await;
    let id = machine.machine_id;
    let owner = owner_for(&hub, id, 1).await;
    let (job, command) = insert_unresolved_job(&pool, hub.installation.owner_id, id, true).await;
    let (stored, other) = insert_unresolved_job(&pool, hub.installation.owner_id, id, true).await;
    sqlx::query("update commands set delivery_state='stored_on_machine' where id=$1")
        .bind(other)
        .execute(&pool)
        .await
        .unwrap();
    let view = maintenance::begin(&pool, &owner, "upgrade").await.unwrap();
    assert!(
        view.attempts
            .iter()
            .any(|a| a.issue == AttemptKind::DeliveredStart)
    );
    let process = Uuid::now_v7();
    let lease = Uuid::now_v7();
    let peer = QuietPeer::connect(&hub, &machine, peer_spec(journal, process, lease, 4)).await;
    // Первый опрос опережает доставку. Затем пир принимает старт в очередь,
    // но исполнение удерживаем до явной записи факта ожидания аренды.
    for (seq, expected) in [(1, 2), (2, 2), (3, 1)] {
        let result = maintenance_quiet::begin_worker_quiet(&pool, &hub.registry, &owner)
            .await
            .unwrap();
        assert_eq!(
            result.blockers,
            vec![QuietBlocker::UnresolvedAttempts { count: expected }]
        );
        assert!(!result.ready && result.token.is_none());
        peer.sync_heartbeat(seq).await;
        assert!(peer.requests().is_empty());
        if peer.start_commands().is_empty() {
            hub.registry
                .command_sender(id)
                .unwrap()
                .send(pb::ControlDown {
                    msg: Some(Down::Command(pb::Command {
                        command_id: command.to_string(),
                        dispatch_attempt: 1,
                        kind: Some(pb::command::Kind::StartInPlaceJob(pb::StartInPlaceJob {
                            job_id: job.to_string(),
                            attempt: 1,
                            workdir: "/tmp/w".into(),
                            shell: "true".into(),
                            timeout_seconds: 60,
                            lease: pb::JobLease::Build as i32,
                            ..Default::default()
                        })),
                        ..Default::default()
                    })),
                })
                .await
                .unwrap();
            until("queued start", || !peer.start_commands().is_empty()).await;
        } else if expected == 2 {
            record_lease_wait(&pool, id, job).await;
            finish_claimed_job(&pool, id, job).await;
        }
    }
    record_lease_wait(&pool, id, stored).await;
    let waiting = maintenance_quiet::begin_worker_quiet(&pool, &hub.registry, &owner)
        .await
        .unwrap();
    assert!(!waiting.ready);
    assert_bound_begin(&peer, id, &view, process, lease);
    assert_eq!(peer.start_commands().len(), 1);
    finish_claimed_job(&pool, id, stored).await;
    assert!(
        maintenance_quiet::check_worker_quiet(&pool, &hub.registry, &owner)
            .await
            .unwrap()
            .ready
    );
    peer.close(&hub, id).await;
    finish_hub(hub).await;
}
