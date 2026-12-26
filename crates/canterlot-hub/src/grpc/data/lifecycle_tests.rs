use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};
use std::time::Duration;

use canterlot_proto::worker::v1::{
    self as wire, worker_data_client::WorkerDataClient, worker_data_server::WorkerDataServer,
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
    registry: Registry,
    installation: installation::Installation,
    machine: machines::NewMachine,
    credential: Vec<u8>,
    client: WorkerDataClient<Channel>,
    server: JoinHandle<Result<(), tonic::transport::Error>>,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        self.server.abort();
    }
}

impl Fixture {
    async fn start(pool: PgPool, barrier: Option<Arc<CursorBarrier>>) -> Self {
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
            pool
        };
        let timers = HubTimers {
            degraded_after: Duration::from_secs(3600),
            unavailable_after: Duration::from_secs(3600),
            ..HubTimers::default()
        };
        let registry = Registry::new(timers.clone());
        let state = HubGrpc::new(rpc_pool, registry.clone(), installation, timers);
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(
            Server::builder()
                .add_service(WorkerDataServer::new(state))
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
        let client = WorkerDataClient::new(channel);
        Self {
            registry,
            installation,
            machine,
            credential,
            client,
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
        let mut request = Request::new(ReceiverStream::new(rx));
        let mut metadata = format!("Bearer {}", self.machine.token)
            .parse::<tonic::metadata::MetadataValue<_>>()
            .unwrap();
        metadata.set_sensitive(true);
        request.metadata_mut().insert("authorization", metadata);
        let response = self.client.clone().data(request).await.unwrap();
        (tx, response.into_inner())
    }

    async fn control(
        &self,
        hello: &wire::Hello,
    ) -> (
        ControlLease,
        mpsc::Receiver<ControlDown>,
        NativeCommandScope,
    ) {
        let machine = self.machine.machine_id;
        let connection = hello.connection_id.parse().unwrap();
        let (lease, commands) = self
            .registry
            .register(machine, connection, self.credential.clone())
            .unwrap();
        let capabilities = [
            CAPABILITY_GO_DECLARATIONS_V1,
            CAPABILITY_GO_NATIVE_CATALOG_V1,
            CAPABILITY_GO_NATIVE_EXECUTION_V1,
        ]
        .map(str::to_owned);
        assert!(self.registry.accept_control(&lease, &capabilities));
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
        let scope = NativeCommandScope {
            owner,
            machine,
            connection,
            restore,
            incarnation: lease.key,
            report_generation: generation,
        };
        (lease, commands, scope)
    }

    fn enqueue(
        &self,
        scope: NativeCommandScope,
    ) -> (Result<(), NativeCommandEnqueueError>, ControlDown) {
        let frame = ControlDown {
            msg: Some(control_down::Msg::Command(wire::Command {
                command_id: Uuid::now_v7().to_string(),
                dispatch_attempt: 1,
                execution_id: Uuid::now_v7().to_string(),
                execution_generation: 1,
                kind: Some(wire::command::Kind::GoNativeCompact(
                    wire::GoNativeCompact {
                        binding: Some(wire::GoNativeExecutionBinding {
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
                        }),
                        compact: Some(Default::default()),
                    },
                )),
            })),
        };
        let result = self.registry.try_enqueue_native_command_with_gates(
            ReleaseGates::tests_with_go_native_execution(),
            scope,
            &self.credential,
            frame.clone(),
        );
        (result, frame)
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

async fn reproduce(pool: PgPool, barrier: Option<Arc<CursorBarrier>>) {
    let fx = Fixture::start(pool, barrier.clone()).await;
    let hello_a = fx.hello();
    let hello_b = hello_a.clone();
    let (a, mut a_commands, stale) = fx.control(&hello_a).await;
    assert_eq!(fx.availability(), Availability::Degraded);

    let pending = if let Some(barrier) = &barrier {
        let mut rpc = Box::pin(fx.data(&hello_a));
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

    drop(a);
    let (_b, mut b_commands, fresh) = fx.control(&hello_b).await;
    assert_ne!(stale.incarnation, fresh.incarnation);
    assert_eq!(stale.connection, fresh.connection);
    assert_eq!(fx.availability(), Availability::Degraded);
    assert_eq!(
        fx.enqueue(fresh).0,
        Err(NativeCommandEnqueueError::StaleScope)
    );

    if let Some(barrier) = barrier {
        barrier.resume.notify_one();
    }
    let (_tx, mut data) = match pending {
        Some((_, Some(stream))) => stream,
        Some((rpc, None)) => rpc.await,
        None => fx.data(&hello_a).await,
    };
    let reply = hello_result(&mut data).await;
    let accepted = matches!(reply, wire::hello_reply::Result::Accepted(_));
    let availability = fx.availability();
    let (enqueue, frame) = fx.enqueue(fresh);
    assert_eq!(
        fx.enqueue(stale).0,
        Err(NativeCommandEnqueueError::StaleScope)
    );
    assert_eq!(
        a_commands.try_recv(),
        Err(mpsc::error::TryRecvError::Disconnected)
    );

    let b_received_frame = match b_commands.try_recv() {
        Ok(received) => {
            assert_eq!(received, frame);
            true
        }
        Err(mpsc::error::TryRecvError::Empty) => false,
        Err(error) => panic!("B queue unexpectedly closed: {error}"),
    };
    assert_eq!(b_commands.try_recv(), Err(mpsc::error::TryRecvError::Empty));
    let observed = (accepted, availability, enqueue, b_received_frame);

    let (_genuine_tx, mut genuine) = fx.data(&hello_b).await;
    assert!(matches!(
        hello_result(&mut genuine).await,
        wire::hello_reply::Result::Accepted(_)
    ));
    if accepted {
        assert!(data.message().await.unwrap().is_none());
    }
    assert_eq!(fx.availability(), Availability::Available);
    let (result, frame) = fx.enqueue(fresh);
    assert_eq!(result, Ok(()));
    assert_eq!(b_commands.try_recv(), Ok(frame));

    if std::env::var_os("CANTERLOT_TEST_DATA_INCARNATION_RED").is_some() {
        assert_eq!(
            observed,
            (
                false,
                Availability::Degraded,
                Err(NativeCommandEnqueueError::StaleScope),
                false
            ),
            "A's delayed Data must not qualify B for native enqueue"
        );
    } else {
        assert_eq!(observed, (true, Availability::Available, Ok(()), true));
    }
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
    let fx = Fixture::start(pool, None).await;
    let hello_a = fx.hello();
    let (a, _, scope_a) = fx.control(&hello_a).await;
    let old_data = fx
        .registry
        .attach_data(scope_a.machine, scope_a.connection, &fx.credential)
        .unwrap();
    drop(a);

    let hello_b = wire::Hello {
        connection_id: Uuid::now_v7().to_string(),
        ..hello_a.clone()
    };
    let (_b, mut b_commands, fresh) = fx.control(&hello_b).await;
    let (_tx, mut stale_stream) = fx.data(&hello_a).await;
    let wire::hello_reply::Result::Rejected(rejection) = hello_result(&mut stale_stream).await
    else {
        panic!("expected stale Data rejection");
    };
    assert_eq!(
        rejection.reason,
        wire::RejectReason::ConnectionBindingMismatch as i32
    );
    assert_eq!(fx.availability(), Availability::Degraded);
    assert_eq!(
        fx.enqueue(fresh).0,
        Err(NativeCommandEnqueueError::StaleScope)
    );

    let (data_tx, mut genuine) = fx.data(&hello_b).await;
    assert!(matches!(
        hello_result(&mut genuine).await,
        wire::hello_reply::Result::Accepted(_)
    ));
    assert!(old_data.cancel.is_cancelled());
    drop(old_data);
    assert_eq!(fx.availability(), Availability::Available);
    let (result, frame) = fx.enqueue(fresh);
    assert_eq!(result, Ok(()));
    assert_eq!(b_commands.try_recv(), Ok(frame));
    assert_eq!(b_commands.try_recv(), Err(mpsc::error::TryRecvError::Empty));

    drop(data_tx);
    assert!(genuine.message().await.unwrap().is_none());
    assert_eq!(fx.availability(), Availability::Degraded);
    assert_eq!(
        fx.enqueue(fresh).0,
        Err(NativeCommandEnqueueError::StaleScope)
    );
}
