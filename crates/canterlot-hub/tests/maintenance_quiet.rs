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
    machines::{self, NewMachine},
    maintenance::{self, MaintenanceOwner},
    maintenance_quiet::{self, QuietBlocker},
    testkit::{self, TestHub},
};
use canterlot_proto::{
    job_quiet::CAPABILITY_JOB_QUIET_V1,
    worker::v1::{
        self as pb, JobQuietAction, JobQuietDrainState, JobQuietFenceState, JobQuietReply,
        JobQuietRequest, control_down::Msg as Down, control_up::Msg as Up,
    },
};
use sqlx::PgPool;
use tokio::{
    sync::{Notify, mpsc},
    task::JoinHandle,
    time::timeout,
};
use tokio_stream::wrappers::ReceiverStream;
use tonic::{
    Request,
    transport::{Certificate, Channel, ClientTlsConfig, Endpoint},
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
    Hold,
}

struct ReplyState {
    mode: Mutex<Mode>,
    journal: String,
    last_seq: Mutex<u64>,
    fence_process_generation: String,
    fence_lease_generation: String,
    seen: AtomicUsize,
    replied: AtomicUsize,
    held: Mutex<Option<JobQuietRequest>>,
    release_held: Notify,
    last_ack: Mutex<Option<u64>>,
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
        let mut rx = worker_control_client::WorkerControlClient::new(channel)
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
            seen: AtomicUsize::new(0),
            replied: AtomicUsize::new(0),
            held: Mutex::new(None),
            release_held: Notify::new(),
            last_ack: Mutex::new(None),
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
                        task_state.seen.fetch_add(1, Ordering::SeqCst);
                        let mode = *task_state.mode.lock().unwrap();
                        if mode == Mode::Silent {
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
        ..Default::default()
    };
    if mode == Mode::PendingFactWrite {
        reply.pending_fact_writes = 1;
    }
    if JobQuietAction::try_from(request.action).ok() == Some(JobQuietAction::Release) {
        reply.state = if request.release_proof.is_empty() {
            JobQuietFenceState::Closed as i32
        } else {
            JobQuietFenceState::Open as i32
        };
        if request.release_proof.is_empty() {
            reply.code = "proof_required".into();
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
