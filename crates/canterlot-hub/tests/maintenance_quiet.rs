//! Сквозной путь `job_quiet_v1` с настоящим Control-потоком хаба: согласование,
//! подтверждение границы журнала, смена/обрыв соединения, отказ и точное снятие
//! только после доказанной отмены до передачи.

use std::{
    future::Future,
    sync::{Arc, Mutex},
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
    job_quiet::{CAPABILITY_JOB_QUIET_V1, release_proof},
    worker::v1::{
        self as pb, control_down::Msg as Down, control_up::Msg as Up, JobQuietAction,
        JobQuietDrainState, JobQuietFenceState, JobQuietReply, JobQuietRequest,
    },
};
use sqlx::PgPool;
use tokio::{
    sync::{mpsc, watch},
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
    within("hub shutdown", hub.join)
        .await
        .unwrap()
        .unwrap();
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Mode {
    Drained,
    PendingFactWrite,
    MalformedChallenge,
    RefuseRelease,
}

struct ReplyState {
    mode: Mutex<Mode>,
    journal: String,
    last_seq: Mutex<u64>,
}

struct QuietPeer {
    tx: mpsc::Sender<pb::ControlUp>,
    task: JoinHandle<()>,
    state: Arc<ReplyState>,
    pub connection: Uuid,
    pub hello: pb::Hello,
    pub process_generation: Uuid,
    pub lease_generation: Uuid,
}

impl QuietPeer {
    async fn connect(
        hub: &TestHub,
        machine: &NewMachine,
        journal: Uuid,
        last_seq: u64,
        process_generation: Uuid,
        lease_generation: Uuid,
    ) -> Self {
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
            optional_capabilities: vec![CAPABILITY_JOB_QUIET_V1.into()],
            job_quiet: Some(pb::JobQuietAnnouncement {
                process_generation: process_generation.to_string(),
                lease_generation: lease_generation.to_string(),
            }),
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
        let mut rx = quiet_request(
            worker_control_client::WorkerControlClient::new(channel)
                .control(authenticated(ReceiverStream::new(incoming), machine)),
        )
        .await
        .expect("open Control")
        .into_inner();
        let accepted = match within("hello", rx.message()).await.unwrap().unwrap().msg {
            Some(Down::HelloReply(pb::HelloReply {
                result: Some(pb::hello_reply::Result::Accepted(accepted)),
            })) => accepted,
            other => panic!("unexpected hello reply: {other:?}"),
        };
        assert!(accepted.capabilities.iter().any(|cap| cap == CAPABILITY_JOB_QUIET_V1));
        let state = Arc::new(ReplyState {
            mode: Mutex::new(Mode::Drained),
            journal: journal.to_string(),
            last_seq: Mutex::new(last_seq),
        });
        let reply_tx = tx.clone();
        let task_state = state.clone();
        let task = tokio::spawn(async move {
            while let Ok(Some(message)) = rx.message().await {
                let Some(Down::JobQuietRequest(request)) = message.msg else {
                    continue;
                };
                let mode = *task_state.mode.lock().unwrap();
                let reply = make_reply(&request, &task_state, mode);
                if reply_tx
                    .send(pb::ControlUp {
                        msg: Some(Up::JobQuietReply(reply)),
                    })
                    .await
                    .is_err()
                {
                    break;
                }
            }
        });
        let registry = &hub.registry;
        until("registered control connection", || {
            registry.connection_id(machine.machine_id) == Some(connection)
        })
        .await;
        Self {
            tx,
            task,
            state,
            connection,
            hello,
            process_generation,
            lease_generation,
        }
    }

    fn set_mode(&self, mode: Mode) {
        *self.state.mode.lock().unwrap() = mode;
    }

    fn set_sequence(&self, seq: u64) {
        *self.state.last_seq.lock().unwrap() = seq;
    }

    async fn close(self, hub: &TestHub, machine: Uuid) {
        self.task.abort();
        drop(self.tx);
        until("control stream closed", || {
            hub.registry.connection_id(machine).is_none()
        })
        .await;
    }
}

async fn quiet_request<T>(
    future: impl Future<Output = Result<tonic::Response<T>, tonic::Status>>,
) -> Result<tonic::Response<T>, tonic::Status> {
    future.await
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
        fence_process_generation: request.process_generation.clone(),
        fence_lease_generation: request.lease_generation.clone(),
        state: JobQuietFenceState::Closed as i32,
        drain: JobQuietDrainState::Drained as i32,
        cj_journal_id: state.journal.clone(),
        cj_last_seq: seq,
        cj_acknowledged_seq: seq,
        code: "ok".into(),
        ..Default::default()
    };
    if mode == Mode::PendingFactWrite {
        reply.pending_fact_writes = 1;
    }
    if JobQuietAction::try_from(request.action).ok() == Some(JobQuietAction::Release) {
        reply.state = if mode == Mode::RefuseRelease || request.release_proof.is_empty() {
            JobQuietFenceState::Closed as i32
        } else {
            JobQuietFenceState::Open as i32
        };
        if request.release_proof.is_empty() {
            reply.code = "proof_required".into();
        } else if mode == Mode::RefuseRelease {
            reply.code = "stale".into();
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
    maintenance::begin(&pool, &owner, "upgrade")
        .await
        .unwrap();

    let process = Uuid::now_v7();
    let lease = Uuid::now_v7();
    let peer = QuietPeer::connect(&hub, &machine, journal, 4, process, lease).await;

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
    let restarted = QuietPeer::connect(&hub, &machine, journal, 4, new_process, lease).await;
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
async fn release_requires_exact_abort_and_unknown_handoff_stays_closed() {
    let pool = testkit::db().await;
    let (hub, machine, journal) = setup(&pool).await;
    let process = Uuid::now_v7();
    let lease = Uuid::now_v7();
    let owner = owner_for(&hub, machine.machine_id, 1).await;
    maintenance::begin(&pool, &owner, "upgrade")
        .await
        .unwrap();
    let peer = QuietPeer::connect(&hub, &machine, journal, 4, process, lease).await;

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
    maintenance::begin(&pool, &next, "upgrade 2")
        .await
        .unwrap();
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
    assert!(release_proof(&[1; 32]).starts_with("pre_handoff_abort:"));
    let _ = &peer.hello;
    peer.close(&hub, machine.machine_id).await;
    finish_hub(hub).await;
}
