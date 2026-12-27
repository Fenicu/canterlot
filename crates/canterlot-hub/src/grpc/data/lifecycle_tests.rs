use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};
use std::time::Duration;

use canterlot_proto::worker::v1::{
    self as wire, worker_control_client::WorkerControlClient,
    worker_control_server::WorkerControlServer, worker_data_client::WorkerDataClient,
    worker_data_server::WorkerDataServer,
};
use sha2::{Digest, Sha256};
use sqlx::{PgPool, postgres::PgPoolOptions};
use tokio::{net::TcpListener, task::JoinHandle};
use tokio_stream::wrappers::{ReceiverStream, TcpListenerStream};
use tonic::{
    Request, Streaming,
    transport::{Channel, Endpoint, Server},
};

use super::*;
use crate::{
    grpc::{HubGrpc, PROTOCOL_VERSION},
    installation, machines,
};

#[derive(Default)]
struct CursorBarrier {
    acquisitions: AtomicUsize,
    entered: Notify,
    resume: Notify,
}

struct Fixture {
    #[cfg(feature = "fault-injection")]
    faults: crate::fault_injection::Faults,
    registry: Registry,
    installation: installation::Installation,
    machine: machines::NewMachine,
    credential: Vec<u8>,
    channel: Channel,
    server: JoinHandle<Result<(), tonic::transport::Error>>,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        self.server.abort();
    }
}

impl Fixture {
    async fn start(
        pool: PgPool,
        barrier: Option<Arc<CursorBarrier>>,
        native_execution: bool,
    ) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let installation = installation::init(&pool, &dir.path().join("manifest"))
            .await
            .unwrap();
        let machine = machines::add(&pool, installation.owner_id, "synthetic")
            .await
            .unwrap();
        let credential = Sha256::digest(machine.token.as_bytes()).to_vec();
        let rpc_pool = if let Some(barrier) = barrier {
            PgPoolOptions::new()
                .max_connections(1)
                .before_acquire(move |_, _| {
                    let barrier = barrier.clone();
                    Box::pin(async move {
                        // Два запроса аутентификации предшествуют чтению курсоров
                        // после проверки Hello и до привязки Data.
                        if barrier.acquisitions.fetch_add(1, Ordering::SeqCst) == 2 {
                            barrier.entered.notify_one();
                            barrier.resume.notified().await;
                        }
                        Ok(true)
                    })
                })
                .connect_with((*pool.connect_options()).clone())
                .await
                .unwrap()
        } else {
            pool.clone()
        };
        let timers = HubTimers {
            degraded_after: Duration::from_secs(3600),
            unavailable_after: Duration::from_secs(3600),
            ..HubTimers::default()
        };
        let registry = Registry::new(timers.clone());
        let control = HubGrpc::new(pool, registry.clone(), installation, timers.clone())
            .with_test_go_native_execution(native_execution);
        #[cfg(feature = "fault-injection")]
        let faults = control.faults.clone();
        let data = HubGrpc::new(rpc_pool, registry.clone(), installation, timers)
            .with_test_go_native_execution(native_execution);
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(
            Server::builder()
                .add_service(WorkerControlServer::new(control))
                .add_service(WorkerDataServer::new(data))
                .serve_with_incoming_shutdown(
                    TcpListenerStream::new(listener),
                    std::future::pending(),
                ),
        );
        let channel = Endpoint::from_shared(format!("http://{address}"))
            .unwrap()
            .connect()
            .await
            .unwrap();
        Self {
            #[cfg(feature = "fault-injection")]
            faults,
            registry,
            installation,
            machine,
            credential,
            channel,
            server,
        }
    }

    fn hello(&self) -> wire::Hello {
        wire::Hello {
            installation_id: self.installation.installation_id.to_string(),
            machine_id: self.machine.machine_id.to_string(),
            restore_generation: self.installation.restore_generation.to_string(),
            protocol_version: PROTOCOL_VERSION,
            connection_id: Uuid::now_v7().to_string(),
            cj_journal_id: Uuid::now_v7().to_string(),
            boot_id: Uuid::now_v7().to_string(),
            stream_kind: wire::StreamKind::Control as i32,
            optional_capabilities: [
                CAPABILITY_GO_DECLARATIONS_V1,
                CAPABILITY_GO_NATIVE_CATALOG_V1,
                CAPABILITY_GO_NATIVE_EXECUTION_V1,
                go_native_execution::CAPABILITY_DATA_INCARNATION_V1,
            ]
            .map(str::to_owned)
            .into(),
            ..Default::default()
        }
    }

    async fn data(
        &self,
        control_hello: &wire::Hello,
    ) -> (mpsc::Sender<wire::DataUp>, Streaming<wire::DataDown>) {
        let mut hello = control_hello.clone();
        hello.stream_kind = wire::StreamKind::Data as i32;
        let (tx, rx) = mpsc::channel(1);
        tx.try_send(wire::DataUp {
            msg: Some(wire::data_up::Msg::Hello(hello)),
        })
        .unwrap();
        let response = WorkerDataClient::new(self.channel.clone())
            .data(self.auth(ReceiverStream::new(rx)))
            .await
            .unwrap();
        (tx, response.into_inner())
    }

    fn auth<T>(&self, stream: T) -> Request<T> {
        let mut request = Request::new(stream);
        let mut metadata = format!("Bearer {}", self.machine.token)
            .parse::<tonic::metadata::MetadataValue<_>>()
            .unwrap();
        metadata.set_sensitive(true);
        request.metadata_mut().insert("authorization", metadata);
        request
    }

    async fn begin_control(
        &self,
        hello: &wire::Hello,
    ) -> (mpsc::Sender<wire::ControlUp>, Streaming<ControlDown>) {
        let (tx, rx) = mpsc::channel(1);
        tx.try_send(wire::ControlUp {
            msg: Some(wire::control_up::Msg::Hello(hello.clone())),
        })
        .unwrap();
        let stream = WorkerControlClient::new(self.channel.clone())
            .control(self.auth(ReceiverStream::new(rx)))
            .await
            .unwrap()
            .into_inner();
        (tx, stream)
    }

    async fn control(
        &self,
        hello: &wire::Hello,
    ) -> (
        mpsc::Sender<wire::ControlUp>,
        Streaming<ControlDown>,
        wire::Accepted,
    ) {
        let (tx, mut stream) = self.begin_control(hello).await;
        let Some(control_down::Msg::HelloReply(wire::HelloReply {
            result: Some(wire::hello_reply::Result::Accepted(accepted)),
        })) = stream.message().await.unwrap().unwrap().msg
        else {
            panic!("expected Control Accepted");
        };
        (tx, stream, accepted)
    }

    async fn native_scope(&self, hello: &wire::Hello) -> NativeCommandScope {
        let machine = self.machine.machine_id;
        let connection = hello.connection_id.parse().unwrap();
        let incarnation = self.registry.entries.lock().unwrap()[&machine].key;
        let owner = self.installation.owner_id;
        let restore = self.installation.restore_generation;
        let token = self
            .registry
            .begin_report_apply(machine, connection)
            .unwrap();
        let generation =
            self.registry
                .set_report_scope(
                    machine,
                    connection,
                    Some(token),
                    Vec::new(),
                    ReportScopePublication {
                        owner_id: owner,
                        restore_generation: Some(restore),
                        native_catalog: Some(
                            canterlot_proto::go_native_catalog::empty_native_catalog(),
                        ),
                        effective_sources: Vec::new(),
                    },
                )
                .await
                .unwrap();
        assert!(matches!(
            self.registry
                .finish_report_scope_update_and_send(
                    machine,
                    connection,
                    generation,
                    &[],
                    Vec::new()
                )
                .await,
            SnapshotFinish::Sent(0)
        ));
        NativeCommandScope {
            owner,
            machine,
            connection,
            restore,
            incarnation,
            report_generation: generation,
        }
    }

    fn native_frames(scope: NativeCommandScope) -> [ControlDown; 2] {
        let binding = wire::GoNativeExecutionBinding {
            profile_name: "synthetic".into(),
            harness: "opencode".into(),
            native_profile_id: Uuid::now_v7().to_string(),
            native_revision: Uuid::now_v7().to_string(),
            usage_source: "synthetic".into(),
            source_profile_id: Uuid::now_v7().to_string(),
            source_binding_revision: Uuid::now_v7().to_string(),
            account_revision: 1,
            pair_generation: 1,
            approval_request_id: Uuid::now_v7().to_string(),
            restore_generation: scope.restore.to_string(),
            target_machine_id: scope.machine.to_string(),
            model: "opencode-go/demo".into(),
            pricing: wire::GoPricing::Paid as i32,
        };
        let execution_id = Uuid::now_v7().to_string();
        [
            wire::command::Kind::GoNativeCompact(wire::GoNativeCompact {
                binding: Some(binding.clone()),
                compact: Some(Default::default()),
            }),
            wire::command::Kind::GoNativeSteer(wire::GoNativeSteer {
                binding: Some(binding),
                steer: Some(wire::SteerInput {
                    input_id: Uuid::now_v7().to_string(),
                    conversation_id: Uuid::now_v7().to_string(),
                    expected_running_command_id: Uuid::now_v7().to_string(),
                    ..Default::default()
                }),
            }),
        ]
        .map(|kind| ControlDown {
            msg: Some(control_down::Msg::Command(wire::Command {
                command_id: Uuid::now_v7().to_string(),
                dispatch_attempt: 1,
                execution_id: execution_id.clone(),
                execution_generation: 1,
                kind: Some(kind),
            })),
        })
    }

    fn enqueue(
        &self,
        scope: NativeCommandScope,
        frame: ControlDown,
    ) -> Result<(), NativeCommandEnqueueError> {
        self.registry.try_enqueue_native_command_with_gates(
            ReleaseGates::tests_with_go_native_execution(),
            scope,
            &self.credential,
            frame,
        )
    }

    fn assert_stale_scope(&self, scope: NativeCommandScope) {
        for frame in Self::native_frames(scope) {
            assert_eq!(
                self.enqueue(scope, frame),
                Err(NativeCommandEnqueueError::StaleScope)
            );
        }
    }

    fn availability(&self) -> Availability {
        self.registry.availability(self.machine.machine_id)
    }
}

async fn hello_result(stream: &mut Streaming<wire::DataDown>) -> wire::hello_reply::Result {
    let Some(wire::data_down::Msg::HelloReply(reply)) =
        stream.message().await.unwrap().unwrap().msg
    else {
        panic!("expected Data HelloReply");
    };
    reply.result.unwrap()
}

fn data_hello(control: &wire::Hello, accepted: wire::Accepted) -> wire::Hello {
    assert!(go_native_execution::offers_data_incarnation(
        &accepted.capabilities
    ));
    assert!(accepted.data_incarnation.is_some());
    wire::Hello {
        data_incarnation: accepted.data_incarnation,
        ..control.clone()
    }
}

async fn assert_binding_rejected(stream: &mut Streaming<wire::DataDown>) {
    let wire::hello_reply::Result::Rejected(rejection) = hello_result(stream).await else {
        panic!("expected Data rejection");
    };
    assert_eq!(
        rejection.reason,
        wire::RejectReason::ConnectionBindingMismatch as i32
    );
}

async fn assert_data_accepted(stream: &mut Streaming<wire::DataDown>) {
    let wire::hello_reply::Result::Accepted(accepted) = hello_result(stream).await else {
        panic!("expected Data Accepted");
    };
    assert!(accepted.data_incarnation.is_none());
}

async fn assert_genuine_enables_enqueue(
    fx: &Fixture,
    scope: NativeCommandScope,
    commands: &mut Streaming<ControlDown>,
) {
    assert_eq!(fx.availability(), Availability::Available);
    // Обе команды идут через одну очередь. Без отдельного допуска сжатия
    // первой командой на проводе должно быть следующее за ним вливание.
    let [compact, steer] = Fixture::native_frames(scope);
    assert_eq!(fx.enqueue(scope, compact), Ok(()));
    assert_eq!(fx.enqueue(scope, steer.clone()), Ok(()));
    let received = tokio::time::timeout(Duration::from_secs(10), commands.message())
        .await
        .expect("timed out waiting for GoNativeSteer after Data acceptance")
        .expect("Control failed while waiting for GoNativeSteer");
    assert_eq!(received, Some(steer));
}

async fn reproduce(pool: PgPool, barrier: Option<Arc<CursorBarrier>>) {
    let fx = Fixture::start(pool, barrier.clone(), true).await;
    let hello_a = fx.hello();
    let hello_b = hello_a.clone();
    let (_a_tx, mut a_control, accepted_a) = fx.control(&hello_a).await;
    let stale = fx.native_scope(&hello_a).await;
    let data_a = data_hello(&hello_a, accepted_a);
    assert_eq!(fx.availability(), Availability::Degraded);

    let old_data = barrier.is_none().then(|| {
        fx.registry
            .attach_data_to_control(stale.machine, stale.incarnation, 0)
            .unwrap()
    });
    let pending = if let Some(barrier) = &barrier {
        let mut rpc = Box::pin(fx.data(&data_a));
        let result = tokio::select! {
            result = &mut rpc => {
                barrier.entered.notified().await;
                Some(result)
            }
            () = barrier.entered.notified() => None,
        };
        Some((rpc, result))
    } else {
        None
    };

    fx.registry.expire_control_for_tests(fx.machine.machine_id);
    let (_b_tx, mut b_control, accepted_b) = fx.control(&hello_b).await;
    let fresh = fx.native_scope(&hello_b).await;
    let data_b = data_hello(&hello_b, accepted_b);
    assert_ne!(stale.incarnation, fresh.incarnation);
    assert_eq!(stale.connection, fresh.connection);
    assert!(data_a.data_incarnation != data_b.data_incarnation);
    assert!(a_control.message().await.unwrap().is_none());
    assert_eq!(fx.availability(), Availability::Degraded);
    fx.assert_stale_scope(fresh);

    if let Some(barrier) = barrier {
        barrier.resume.notify_one();
    }
    let (_tx, mut data) = match pending {
        Some((_, Some(stream))) => stream,
        Some((rpc, None)) => rpc.await,
        None => fx.data(&data_a).await,
    };
    assert_binding_rejected(&mut data).await;
    assert_eq!(fx.availability(), Availability::Degraded);
    for scope in [stale, fresh] {
        fx.assert_stale_scope(scope);
    }

    let (_genuine_tx, mut genuine) = fx.data(&data_b).await;
    assert_data_accepted(&mut genuine).await;
    let (_tx, mut late_a) = fx.data(&data_a).await;
    assert_binding_rejected(&mut late_a).await;
    fx.registry
        .revoke_control_serialized(stale.machine, stale.connection, stale.incarnation)
        .await;
    if let Some(old_data) = old_data {
        assert!(old_data.cancel.is_cancelled());
        drop(old_data);
    }
    assert_genuine_enables_enqueue(&fx, fresh, &mut b_control).await;
}

#[tokio::test]
async fn delayed_data_validated_before_same_hello_replacement() {
    let pool = crate::testkit::db().await;
    reproduce(pool, Some(Arc::new(CursorBarrier::default()))).await;
}

#[tokio::test]
async fn delayed_data_arrives_after_same_hello_replacement() {
    let pool = crate::testkit::db().await;
    reproduce(pool, None).await;
}

#[tokio::test]
async fn distinct_hello_rejects_old_data_and_genuine_data_enables_native_enqueue() {
    let pool = crate::testkit::db().await;
    let fx = Fixture::start(pool, None, true).await;
    let hello_a = fx.hello();
    let (_a_tx, _a_control, accepted_a) = fx.control(&hello_a).await;
    let scope_a = fx.native_scope(&hello_a).await;
    let data_a = data_hello(&hello_a, accepted_a);
    let old_data = fx
        .registry
        .attach_data_to_control(scope_a.machine, scope_a.incarnation, 0)
        .unwrap();
    fx.registry.expire_control_for_tests(fx.machine.machine_id);

    let hello_b = wire::Hello {
        connection_id: Uuid::now_v7().to_string(),
        ..hello_a.clone()
    };
    let (_b_tx, mut b_control, accepted_b) = fx.control(&hello_b).await;
    let fresh = fx.native_scope(&hello_b).await;
    let data_b = data_hello(&hello_b, accepted_b);
    let (_tx, mut stale_stream) = fx.data(&data_a).await;
    assert_binding_rejected(&mut stale_stream).await;
    assert_eq!(fx.availability(), Availability::Degraded);
    fx.assert_stale_scope(fresh);

    let (data_tx, mut genuine) = fx.data(&data_b).await;
    assert_data_accepted(&mut genuine).await;
    assert!(old_data.cancel.is_cancelled());
    drop(old_data);
    assert_genuine_enables_enqueue(&fx, fresh, &mut b_control).await;

    drop(data_tx);
    assert!(genuine.message().await.unwrap().is_none());
    assert_eq!(fx.availability(), Availability::Degraded);
    fx.assert_stale_scope(fresh);
}

#[tokio::test]
async fn negotiated_data_requires_proof_and_matching_offers() {
    let pool = crate::testkit::db().await;
    let fx = Fixture::start(pool, None, true).await;
    let hello = fx.hello();
    let (_ct, mut commands, accepted) = fx.control(&hello).await;
    let scope = fx.native_scope(&hello).await;
    let data = data_hello(&hello, accepted);
    let (_genuine_tx, mut genuine) = fx.data(&data).await;
    assert_data_accepted(&mut genuine).await;
    for invalid in [
        wire::Hello {
            data_incarnation: None,
            ..data.clone()
        },
        wire::Hello {
            data_incarnation: Some("invalid".to_owned()),
            ..data.clone()
        },
        wire::Hello {
            optional_capabilities: vec![CAPABILITY_GO_NATIVE_EXECUTION_V1.into()],
            ..data
        },
    ] {
        let (_tx, mut rejected) = fx.data(&invalid).await;
        assert_binding_rejected(&mut rejected).await;
        assert_genuine_enables_enqueue(&fx, scope, &mut commands).await;
    }
}

#[tokio::test]
async fn unnegotiated_data_requires_control_acceptance_and_no_proof() {
    let pool = crate::testkit::db().await;
    let fx = Fixture::start(pool, None, true).await;
    let mut hello = fx.hello();
    hello
        .optional_capabilities
        .retain(|cap| cap != go_native_execution::CAPABILITY_DATA_INCARNATION_V1);
    hello
        .optional_capabilities
        .push(CAPABILITY_GO_EXECUTION_V1.into());
    let mut proof = hello.clone();
    proof.data_incarnation = Some(Uuid::now_v7().to_string());
    let machine = fx.machine.machine_id;
    let connection = hello.connection_id.parse().unwrap();
    let (pending, _) = fx
        .registry
        .register(machine, connection, fx.credential.clone())
        .unwrap();
    let (_tx, mut rejected) = fx.data(&hello).await;
    assert_binding_rejected(&mut rejected).await;
    assert_eq!(fx.availability(), Availability::Degraded);
    drop(pending);
    let (_control_tx, _control, accepted) = fx.control(&hello).await;
    assert!(accepted.data_incarnation.is_none());
    assert!(
        accepted
            .capabilities
            .iter()
            .any(|cap| cap == CAPABILITY_GO_EXECUTION_V1)
    );
    assert!(
        !accepted
            .capabilities
            .iter()
            .any(|cap| cap == CAPABILITY_GO_NATIVE_EXECUTION_V1)
    );
    let (_tx, mut rejected) = fx.data(&proof).await;
    assert_binding_rejected(&mut rejected).await;
    assert_eq!(fx.availability(), Availability::Degraded);
    let (_tx, mut genuine) = fx.data(&hello).await;
    assert_data_accepted(&mut genuine).await;
    assert_eq!(fx.availability(), Availability::Available);
    let scope = fx.native_scope(&hello).await;
    fx.assert_stale_scope(scope);
}

fn legacy_truncation_hello(fx: &Fixture) -> wire::Hello {
    let mut hello = fx.hello();
    hello.optional_capabilities = vec![CAPABILITY_JOURNAL_SEAL_V1.into()];
    hello.truncated.push(wire::JournalTruncation {
        journal_id: hello.cj_journal_id.clone(),
        last_intact_seq: 0,
    });
    hello
}

fn first_record(journal_id: &str) -> wire::JournalRecords {
    wire::JournalRecords {
        journal_id: journal_id.into(),
        records: vec![wire::JournalRecord {
            seq: 1,
            body: Some(wire::RecordBody {
                body: Some(wire::record_body::Body::CommandStored(
                    wire::CommandStored {
                        command_id: Uuid::now_v7().to_string(),
                        dispatch_attempt: 0,
                        machine_time_ms: 0,
                    },
                )),
            }),
        }],
    }
}

async fn advance_cj(
    tx: &mpsc::Sender<wire::ControlUp>,
    rx: &mut Streaming<wire::ControlDown>,
    journal_id: &str,
) {
    tx.send(wire::ControlUp {
        msg: Some(wire::control_up::Msg::CjRecords(first_record(journal_id))),
    })
    .await
    .unwrap();
    let Some(control_down::Msg::CjAck(ack)) = rx.message().await.unwrap().unwrap().msg else {
        panic!("expected CJ ACK after committing record");
    };
    assert_eq!(ack.journal_id, journal_id);
    assert_eq!(ack.up_to_seq, 1);
}

#[derive(Debug, PartialEq, Eq)]
struct JournalLoss {
    report: Option<(i64, i64)>,
    stop: Option<(String, i64, String)>,
}

async fn journal_loss(pool: &PgPool, journal_id: &str) -> JournalLoss {
    let id: Uuid = journal_id.parse().unwrap();
    let report = sqlx::query_as(
        "select last_intact_seq, committed_seq from journal_losses where journal_id = $1",
    )
    .bind(id)
    .fetch_optional(pool)
    .await
    .unwrap();
    let stop = sqlx::query_as("select kind, seq, reason from journal_stops where journal_id = $1")
        .bind(id)
        .fetch_optional(pool)
        .await
        .unwrap();
    JournalLoss { report, stop }
}

#[tokio::test]
async fn stale_unnegotiated_data_does_not_record_initial_cj_truncation_after_replacement() {
    let pool = crate::testkit::db().await;
    let barrier = Arc::new(CursorBarrier::default());
    let fx = Fixture::start(pool.clone(), Some(barrier.clone()), false).await;
    let hello_a = legacy_truncation_hello(&fx);
    let (_a_tx, _a_control, accepted) = fx.control(&hello_a).await;
    assert_eq!(accepted.capabilities, [CAPABILITY_JOURNAL_SEAL_V1]);
    let before = journal_loss(&pool, &hello_a.cj_journal_id).await;
    assert_eq!(
        before,
        JournalLoss {
            report: Some((0, 0)),
            stop: None
        }
    );

    let mut rpc = Box::pin(fx.data(&hello_a));
    let pending = tokio::select! {
        result = &mut rpc => {
            barrier.entered.notified().await;
            Some(result)
        }
        () = barrier.entered.notified() => None,
    };
    fx.registry.expire_control_for_tests(fx.machine.machine_id);
    let hello_b = wire::Hello {
        truncated: Vec::new(),
        ..hello_a.clone()
    };
    let (b_tx, mut b_control, _) = fx.control(&hello_b).await;
    advance_cj(&b_tx, &mut b_control, &hello_b.cj_journal_id).await;
    barrier.resume.notify_one();

    let (_stale_tx, mut stale) = match pending {
        Some(stream) => stream,
        None => rpc.await,
    };
    assert_binding_rejected(&mut stale).await;
    let (_genuine_tx, mut genuine) = fx.data(&hello_b).await;
    assert_data_accepted(&mut genuine).await;
    assert_eq!(fx.availability(), Availability::Available);
    assert_eq!(
        journal_loss(&pool, &hello_b.cj_journal_id).await,
        before,
        "stale Data must not record a CJ loss or stop"
    );
}

#[tokio::test]
async fn unnegotiated_data_only_reconnect_does_not_record_initial_cj_truncation() {
    let pool = crate::testkit::db().await;
    let fx = Fixture::start(pool.clone(), None, false).await;
    let hello = legacy_truncation_hello(&fx);
    let (control_tx, mut control, _) = fx.control(&hello).await;
    let (data_tx, mut data) = fx.data(&hello).await;
    assert_data_accepted(&mut data).await;
    let before = journal_loss(&pool, &hello.cj_journal_id).await;
    assert_eq!(
        before,
        JournalLoss {
            report: Some((0, 0)),
            stop: None
        }
    );
    advance_cj(&control_tx, &mut control, &hello.cj_journal_id).await;
    drop(data_tx);
    assert!(data.message().await.unwrap().is_none());

    let (_data_tx, mut reattached) = fx.data(&hello).await;
    let wire::hello_reply::Result::Accepted(accepted) = hello_result(&mut reattached).await else {
        panic!("expected reattached Data Accepted");
    };
    assert_eq!(
        accepted.committed,
        [wire::JournalCommitted {
            journal_id: hello.cj_journal_id.clone(),
            committed_seq: 1,
        }]
    );
    assert_eq!(fx.availability(), Availability::Available);
    assert_eq!(
        journal_loss(&pool, &hello.cj_journal_id).await,
        before,
        "Data reattachment must not record a CJ loss or stop"
    );
}

#[tokio::test]
async fn control_only_truncation_records_lost_cj_and_resumable_sj() {
    let pool = crate::testkit::db().await;
    let fx = Fixture::start(pool.clone(), None, false).await;
    let mut hello = legacy_truncation_hello(&fx);
    hello.truncated.clear();
    let (tx, mut control, _) = fx.control(&hello).await;
    advance_cj(&tx, &mut control, &hello.cj_journal_id).await;
    let (data_tx, mut data) = fx.data(&hello).await;
    assert_data_accepted(&mut data).await;

    let sj = Uuid::now_v7().to_string();
    data_tx
        .send(wire::DataUp {
            msg: Some(wire::data_up::Msg::SjRecords(first_record(&sj))),
        })
        .await
        .unwrap();
    let Some(wire::data_down::Msg::SjAck(ack)) = data.message().await.unwrap().unwrap().msg else {
        panic!("expected SJ ACK after committing record");
    };
    assert_eq!(ack.journal_id, sj);
    assert_eq!(ack.up_to_seq, 1);
    fx.registry.expire_control_for_tests(fx.machine.machine_id);

    let recovery = wire::Hello {
        connection_id: Uuid::now_v7().to_string(),
        cursors: vec![wire::JournalCursor {
            journal_id: sj.clone(),
            ..Default::default()
        }],
        truncated: vec![
            wire::JournalTruncation {
                journal_id: hello.cj_journal_id.clone(),
                last_intact_seq: 0,
            },
            wire::JournalTruncation {
                journal_id: sj.clone(),
                last_intact_seq: 1,
            },
        ],
        ..hello
    };
    let (_recovery_tx, _recovery_control, accepted) = fx.control(&recovery).await;
    assert_eq!(fx.availability(), Availability::Degraded);
    assert_eq!(accepted.committed.len(), 2);
    assert!(
        accepted
            .committed
            .iter()
            .all(|cursor| cursor.committed_seq == 1)
    );
    assert_eq!(
        journal_loss(&pool, &recovery.cj_journal_id).await,
        JournalLoss {
            report: Some((0, 1)),
            stop: Some(("cj".into(), 2, crate::ingest::STORAGE_LOST_DATA.into())),
        }
    );
    assert_eq!(
        journal_loss(&pool, &sj).await,
        JournalLoss {
            report: Some((1, 1)),
            stop: None,
        }
    );
}

#[tokio::test]
async fn sealed_cj_late_control_ack_keeps_machine_warning() {
    let pool = crate::testkit::db().await;
    let fx = Fixture::start(pool.clone(), None, false).await;
    let machine = fx.machine.machine_id;
    let mut hello = legacy_truncation_hello(&fx);
    let (tx, mut stream, _) = fx.control(&hello).await;
    advance_cj(&tx, &mut stream, &hello.cj_journal_id).await;
    fx.registry.expire_control_for_tests(machine);
    hello.connection_id = Uuid::now_v7().to_string();
    let (tx, mut stream, accepted) = fx.control(&hello).await;
    assert_eq!(accepted.committed[0].committed_seq, 1);
    let mut late = first_record(&hello.cj_journal_id);
    late.records[0].seq = 2;
    tx.send(wire::ControlUp {
        msg: Some(wire::control_up::Msg::CjRecords(late)),
    })
    .await
    .unwrap();
    let Some(control_down::Msg::CjAck(ack)) = stream.message().await.unwrap().unwrap().msg else {
        panic!("expected late CJ ACK");
    };
    assert_eq!(ack.up_to_seq, 2);
    let mut conn = pool.acquire().await.unwrap();
    assert_eq!(
        crate::ingest::sealed_journals(&mut conn, machine)
            .await
            .unwrap(),
        ["cj"]
    );
    assert_eq!(
        crate::ingest::stopped_journals(&mut conn, machine)
            .await
            .unwrap(),
        ["cj"]
    );
}

#[tokio::test]
async fn sealed_cj_report_is_scoped_to_the_cursor_machine() {
    let pool = crate::testkit::db().await;
    let mut fx = Fixture::start(pool.clone(), None, false).await;
    let mut hello = legacy_truncation_hello(&fx);
    let (tx, mut stream, _) = fx.control(&hello).await;
    advance_cj(&tx, &mut stream, &hello.cj_journal_id).await;
    fx.registry.expire_control_for_tests(fx.machine.machine_id);
    hello.connection_id = Uuid::now_v7().to_string();
    let (_tx, _stream, _) = fx.control(&hello).await;
    let loss = journal_loss(&pool, &hello.cj_journal_id).await;
    assert_eq!(loss.report, Some((0, 1)));

    fx.machine = machines::add(&pool, fx.installation.owner_id, "synthetic-other")
        .await
        .unwrap();
    hello.machine_id = fx.machine.machine_id.to_string();
    hello.connection_id = Uuid::now_v7().to_string();
    hello.truncated[0].last_intact_seq = 9;
    let (_other_tx, _other_stream, accepted) = fx.control(&hello).await;
    assert_eq!(accepted.committed[0].committed_seq, 0);
    assert_eq!(journal_loss(&pool, &hello.cj_journal_id).await, loss);
}

#[tokio::test]
async fn sealed_cj_reset_accepts_fresh_lineage_without_a_stop() {
    let pool = crate::testkit::db().await;
    let mut fx = Fixture::start(pool.clone(), None, false).await;
    let machine = fx.machine.machine_id;
    let mut hello = legacy_truncation_hello(&fx);
    let (tx, mut stream, _) = fx.control(&hello).await;
    advance_cj(&tx, &mut stream, &hello.cj_journal_id).await;
    fx.registry.expire_control_for_tests(machine);
    hello.connection_id = Uuid::now_v7().to_string();
    let (_tx, _stream, _) = fx.control(&hello).await;
    assert_eq!(
        journal_loss(&pool, &hello.cj_journal_id).await.stop,
        Some(("cj".into(), 2, crate::ingest::STORAGE_LOST_DATA.into()))
    );
    fx.registry.expire_control_for_tests(machine);
    fx.machine.token = machines::rotate_token(&pool, machine, true, true)
        .await
        .unwrap()
        .unwrap();
    let fresh = legacy_truncation_hello(&fx);
    assert_ne!(hello.cj_journal_id, fresh.cj_journal_id);
    let (tx, mut stream, accepted) = fx.control(&fresh).await;
    assert_eq!(accepted.committed[0].committed_seq, 0);
    advance_cj(&tx, &mut stream, &fresh.cj_journal_id).await;
    assert_eq!(
        journal_loss(&pool, &hello.cj_journal_id).await,
        JournalLoss {
            report: None,
            stop: None
        }
    );
    assert_eq!(
        journal_loss(&pool, &fresh.cj_journal_id).await,
        JournalLoss {
            report: Some((0, 0)),
            stop: None
        }
    );
}

#[cfg(feature = "fault-injection")]
#[tokio::test]
async fn superseded_control_cannot_overwrite_replacement_truncation() {
    use crate::fault_injection::Point;

    let pool = crate::testkit::db().await;
    let fx = Fixture::start(pool.clone(), None, false).await;
    let mut initial = legacy_truncation_hello(&fx);
    initial.truncated.clear();
    let (tx, mut stream, _) = fx.control(&initial).await;
    advance_cj(&tx, &mut stream, &initial.cj_journal_id).await;

    let mut old = initial.clone();
    old.connection_id = Uuid::now_v7().to_string();
    old.truncated.push(wire::JournalTruncation {
        journal_id: old.cj_journal_id.clone(),
        last_intact_seq: 1,
    });
    let pause = fx.faults.pause_next(Point::BeforeControlTruncationWrite);
    fx.registry.expire_control_for_tests(fx.machine.machine_id);
    let (_old_tx, mut old_stream) = fx.begin_control(&old).await;
    let resume = pause.await.unwrap();
    assert_eq!(
        journal_loss(&pool, &old.cj_journal_id).await,
        JournalLoss {
            report: None,
            stop: None
        },
    );

    let mut replacement = old.clone();
    replacement.connection_id = Uuid::now_v7().to_string();
    replacement.truncated[0].last_intact_seq = 0;
    fx.registry.expire_control_for_tests(fx.machine.machine_id);
    let (_replacement_tx, _replacement_stream, accepted) = fx.control(&replacement).await;
    assert_eq!(accepted.committed[0].committed_seq, 1);
    assert_eq!(accepted.capabilities, vec![CAPABILITY_JOURNAL_SEAL_V1]);
    assert!(accepted.data_incarnation.is_none());
    let expected = JournalLoss {
        report: Some((0, 1)),
        stop: Some(("cj".into(), 2, crate::ingest::STORAGE_LOST_DATA.into())),
    };
    assert_eq!(journal_loss(&pool, &old.cj_journal_id).await, expected);
    let evidence = || {
        sqlx::query_as::<_, (chrono::DateTime<chrono::Utc>, i64)>(
            "select reported_at, (select count(*) from events
                        where kind = 'machine_journal_stops_changed'
                          and payload->>'machine_id' = $2)
             from journal_losses where journal_id = $1",
        )
        .bind(old.cj_journal_id.parse::<Uuid>().unwrap())
        .bind(fx.machine.machine_id.to_string())
        .fetch_one(&pool)
    };
    let recorded = evidence().await.unwrap();
    assert_eq!(recorded.1, 1);

    resume.send(()).unwrap();
    assert!(old_stream.message().await.unwrap().is_none());
    assert_eq!(
        journal_loss(&pool, &old.cj_journal_id).await,
        expected,
        "superseded Control changed the replacement's committed loss interval",
    );
    assert_eq!(evidence().await.unwrap(), recorded);
}

#[cfg(feature = "fault-injection")]
async fn truncation_event_counts(pool: &PgPool, machine: Uuid, execution: Uuid) -> (i64, i64) {
    sqlx::query_as(
        "select count(*) filter (where kind = 'machine_journal_stops_changed'
                     and payload->>'machine_id' = $1),
                count(*) filter (where kind = 'adapter_diagnostic'
                     and execution_id = $2 and payload->>'kind' = 'journal_stopped'
                     and payload->>'event_type' = 'storage_lost_data')
         from events",
    )
    .bind(machine.to_string())
    .bind(execution)
    .fetch_one(pool)
    .await
    .unwrap()
}

#[cfg(feature = "fault-injection")]
async fn control_truncation_transaction(rollback: bool) {
    use crate::fault_injection::Point;

    let pool = crate::testkit::db().await;
    let fx = Fixture::start(pool.clone(), None, false).await;
    let machine = fx.machine.machine_id;
    let owner = fx.installation.owner_id;
    let mut hello = legacy_truncation_hello(&fx);
    hello.truncated.clear();
    let (tx, mut stream, _) = fx.control(&hello).await;
    advance_cj(&tx, &mut stream, &hello.cj_journal_id).await;

    let conversation = crate::testkit::seed_conversation(&pool, owner, machine).await;
    let execution = crate::executions::start(&pool, owner, conversation, Uuid::now_v7())
        .await
        .unwrap()
        .execution_id;
    let sj = Uuid::now_v7();
    sqlx::query(
        "insert into journal_cursors (machine_id, journal_id, kind, committed_seq, execution_id)
         values ($1, $2, 'sj', 2, $3)",
    )
    .bind(machine)
    .bind(sj)
    .bind(execution)
    .execute(&pool)
    .await
    .unwrap();

    let mut recovery = hello.clone();
    recovery.connection_id = Uuid::now_v7().to_string();
    recovery.cursors.push(wire::JournalCursor {
        journal_id: sj.to_string(),
        ..Default::default()
    });
    recovery.truncated = vec![
        wire::JournalTruncation {
            journal_id: hello.cj_journal_id.clone(),
            last_intact_seq: 0,
        },
        wire::JournalTruncation {
            journal_id: sj.to_string(),
            last_intact_seq: 1,
        },
    ];

    let before_commit = fx.faults.pause_next(Point::BeforeControlTruncationCommit);
    let after_commit =
        (!rollback).then(|| fx.faults.pause_next(Point::AfterControlTruncationCommit));
    fx.registry.expire_control_for_tests(machine);
    let (recovery_tx, mut recovery_stream) = fx.begin_control(&recovery).await;
    let resume = before_commit.await.unwrap();
    let absent = JournalLoss {
        report: None,
        stop: None,
    };
    assert_eq!(journal_loss(&pool, &hello.cj_journal_id).await, absent);
    assert_eq!(journal_loss(&pool, &sj.to_string()).await, absent);
    assert_eq!(
        truncation_event_counts(&pool, machine, execution).await,
        (0, 0)
    );

    let mut replacement = recovery.clone();
    replacement.connection_id = Uuid::now_v7().to_string();
    replacement.truncated.clear();
    fx.registry.expire_control_for_tests(machine);
    let (replacement_tx, mut replacement_stream) = fx.begin_control(&replacement).await;
    // Тот же замок нужен допуску замены. NOWAIT даёт явный конфликт независимо
    // от того, дошёл ли обработчик второго RPC до запроса.
    let locked = sqlx::query("select id from machines where id=$1 for no key update nowait")
        .bind(machine)
        .fetch_one(&pool)
        .await
        .unwrap_err();
    assert_eq!(
        locked.as_database_error().unwrap().code().as_deref(),
        Some("55P03")
    );
    let old_id = recovery.connection_id.parse().unwrap();
    assert_eq!(
        fx.registry.entries.lock().unwrap()[&machine]
            .info
            .connection_id,
        old_id
    );

    if rollback {
        assert!(fx.registry.disconnect_control(machine, old_id));
        resume.send(()).unwrap();
        assert!(recovery_stream.message().await.unwrap().is_none());
    } else {
        resume.send(()).unwrap();
        let reply_gate = after_commit.unwrap().await.unwrap();
        // Запись уже зафиксирована, но ответ ещё не опубликован.
        drop(recovery_stream);
        drop(recovery_tx);
        drop(reply_gate);
    }

    let Some(control_down::Msg::HelloReply(wire::HelloReply {
        result: Some(wire::hello_reply::Result::Accepted(accepted)),
    })) = replacement_stream.message().await.unwrap().unwrap().msg
    else {
        panic!("expected replacement Control Accepted");
    };
    assert_eq!(accepted.capabilities, [CAPABILITY_JOURNAL_SEAL_V1]);
    assert!(accepted.data_incarnation.is_none());
    let committed: std::collections::BTreeMap<_, _> = accepted
        .committed
        .into_iter()
        .map(|cursor| (cursor.journal_id, cursor.committed_seq))
        .collect();
    assert_eq!(
        committed,
        [(hello.cj_journal_id.clone(), 1), (sj.to_string(), 2)].into()
    );
    if rollback {
        assert_eq!(journal_loss(&pool, &hello.cj_journal_id).await, absent);
        assert_eq!(journal_loss(&pool, &sj.to_string()).await, absent);
        assert_eq!(
            truncation_event_counts(&pool, machine, execution).await,
            (0, 0)
        );
        return;
    }

    let cj_sealed = JournalLoss {
        report: Some((0, 1)),
        stop: Some(("cj".into(), 2, crate::ingest::STORAGE_LOST_DATA.into())),
    };
    let mut sj_sealed = JournalLoss {
        report: Some((1, 2)),
        stop: Some(("sj".into(), 3, crate::ingest::STORAGE_LOST_DATA.into())),
    };
    assert_eq!(journal_loss(&pool, &hello.cj_journal_id).await, cj_sealed);
    assert_eq!(journal_loss(&pool, &sj.to_string()).await, sj_sealed);
    assert_eq!(
        truncation_event_counts(&pool, machine, execution).await,
        (1, 1)
    );

    drop(replacement_tx);
    for cut in [1, 0] {
        recovery.connection_id = Uuid::now_v7().to_string();
        recovery.truncated[1].last_intact_seq = cut;
        fx.registry.expire_control_for_tests(machine);
        let (_tx, _stream, accepted) = fx.control(&recovery).await;
        assert_eq!(accepted.committed.len(), 2);
        sj_sealed.report = Some((i64::try_from(cut).unwrap(), 2));
        assert_eq!(journal_loss(&pool, &hello.cj_journal_id).await, cj_sealed);
        assert_eq!(journal_loss(&pool, &sj.to_string()).await, sj_sealed);
        assert_eq!(
            truncation_event_counts(&pool, machine, execution).await,
            (1, 1)
        );
    }
}

#[cfg(feature = "fault-injection")]
#[tokio::test]
async fn control_truncation_rolls_back_before_replacement() {
    control_truncation_transaction(true).await;
}

#[cfg(feature = "fault-injection")]
#[tokio::test]
async fn control_truncation_survives_lost_reply_and_accepts_lower_cut() {
    control_truncation_transaction(false).await;
}
