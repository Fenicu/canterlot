use std::{net::SocketAddr, sync::Arc, time::Duration};

use canterlot_hub::{
    config::HubTimers,
    grpc::{self, HubGrpc, PROTOCOL_VERSION},
    installation::{self, Installation},
    machines::{self, NewMachine},
    session::{Availability, Registry},
    testkit::tls::{TestPki, test_pki},
};
use canterlot_proto::{
    go_native_execution::{CAPABILITY_DATA_INCARNATION_V1, CAPABILITY_GO_NATIVE_EXECUTION_V1},
    go_native_input_readiness::{CAPABILITY_GO_NATIVE_INPUT_READY_V1, valid_probe, valid_reply},
};
use canterlot_proto::{limits::MAX_MESSAGE_BYTES, worker::v1::*};
use prost::Message;
use sqlx::PgPool;
use tokio::{net::TcpListener, sync::mpsc, task::JoinHandle, time::timeout};
use tokio_stream::wrappers::ReceiverStream;
use tonic::{
    Code, Request, Streaming,
    transport::{Certificate, Channel, ClientTlsConfig, Endpoint},
};
use uuid::Uuid;

use crate::support::cases::{Snapshot, restore, run_cases};

const WAIT: Duration = Duration::from_secs(15);

type TestResult = Result<(), Box<dyn std::error::Error + Send + Sync>>;

struct Host {
    address: SocketAddr,
    pki: TestPki,
    registry: Registry,
    installation: Installation,
    machine: NewMachine,
    journal: Uuid,
    #[cfg(feature = "fault-injection")]
    faults: canterlot_hub::fault_injection::Faults,
    task: JoinHandle<Result<(), tonic::transport::Error>>,
}

fn timers() -> HubTimers {
    HubTimers {
        handshake: Duration::from_millis(100),
        degraded_after: Duration::from_secs(5),
        unavailable_after: Duration::from_secs(10),
        ..HubTimers::default()
    }
}

impl Host {
    async fn start(pool: PgPool, timers: HubTimers) -> Self {
        Self::start_with(pool, timers, None).await
    }

    async fn start_with(
        pool: PgPool,
        timers: HubTimers,
        ingest: Option<Arc<dyn grpc::Ingest>>,
    ) -> Self {
        Self::start_configured(pool, timers, |mut state| {
            if let Some(ingest) = ingest {
                state.ingest = ingest;
            }
            state
        })
        .await
    }

    async fn start_configured(
        pool: PgPool,
        timers: HubTimers,
        configure: impl FnOnce(HubGrpc) -> HubGrpc,
    ) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let installation = installation::init(&pool, &dir.path().join("manifest"))
            .await
            .unwrap();
        let machine = machines::add(&pool, installation.owner_id, "synthetic")
            .await
            .unwrap();
        let registry = Registry::new(timers.clone());
        let state = configure(HubGrpc::new(pool, registry.clone(), installation, timers));
        #[cfg(feature = "fault-injection")]
        let faults = state.faults.clone();
        let pki = test_pki();
        let cert = pki.server_cert_pem.clone();
        let key = pki.server_key_pem.clone();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let task = tokio::spawn(async move {
            grpc::serve_with_listener(state, listener, &cert, &key, std::future::pending()).await
        });
        Self {
            address,
            pki,
            registry,
            installation,
            machine,
            journal: Uuid::now_v7(),
            #[cfg(feature = "fault-injection")]
            faults,
            task,
        }
    }

    async fn channel(&self) -> Channel {
        self.endpoint(&self.pki.ca_pem, "localhost")
            .connect()
            .await
            .unwrap()
    }

    fn endpoint(&self, ca: &str, domain: &str) -> Endpoint {
        Endpoint::from_shared(format!("https://{}", self.address))
            .unwrap()
            .tls_config(
                ClientTlsConfig::new()
                    .ca_certificate(Certificate::from_pem(ca))
                    .domain_name(domain),
            )
            .unwrap()
            .connect_timeout(WAIT)
            .http2_keep_alive_interval(Duration::from_secs(30))
            .keep_alive_timeout(Duration::from_secs(10))
            .keep_alive_while_idle(true)
    }

    fn hello(&self, machine: Uuid, connection: Uuid, kind: StreamKind) -> Hello {
        Hello {
            installation_id: self.installation.installation_id.to_string(),
            machine_id: machine.to_string(),
            restore_generation: self.installation.restore_generation.to_string(),
            protocol_version: PROTOCOL_VERSION,
            connection_id: connection.to_string(),
            cj_journal_id: self.journal.to_string(),
            boot_id: Uuid::now_v7().to_string(),
            stream_kind: kind as i32,
            ..Hello::default()
        }
    }

    async fn control(&self, hello: Hello) -> (mpsc::Sender<ControlUp>, Streaming<ControlDown>) {
        let (tx, rx) = mpsc::channel(8);
        send(
            &tx,
            ControlUp {
                msg: Some(control_up::Msg::Hello(hello)),
            },
        )
        .await;
        let mut client = worker_control_client::WorkerControlClient::new(self.channel().await)
            .max_decoding_message_size(MAX_MESSAGE_BYTES)
            .max_encoding_message_size(MAX_MESSAGE_BYTES);
        let response = client
            .control(request(ReceiverStream::new(rx), Some(&self.machine.token)))
            .await
            .unwrap();
        (tx, response.into_inner())
    }

    async fn data(&self, hello: Hello, token: &str) -> (mpsc::Sender<DataUp>, Streaming<DataDown>) {
        let (tx, rx) = mpsc::channel(8);
        send(
            &tx,
            DataUp {
                msg: Some(data_up::Msg::Hello(hello)),
            },
        )
        .await;
        let mut client = worker_data_client::WorkerDataClient::new(self.channel().await)
            .max_decoding_message_size(MAX_MESSAGE_BYTES)
            .max_encoding_message_size(MAX_MESSAGE_BYTES);
        let response = client
            .data(request(ReceiverStream::new(rx), Some(token)))
            .await
            .unwrap();
        (tx, response.into_inner())
    }
}

impl Drop for Host {
    fn drop(&mut self) {
        self.task.abort();
    }
}

fn request<T>(body: T, token: Option<&str>) -> Request<T> {
    let mut request = Request::new(body);
    if let Some(token) = token {
        let mut credential = format!("Bearer {token}")
            .parse::<tonic::metadata::MetadataValue<_>>()
            .unwrap();
        credential.set_sensitive(true);
        request.metadata_mut().insert("authorization", credential);
    }
    request
}

async fn send<T: Message>(tx: &mpsc::Sender<T>, message: T) {
    assert!(message.encoded_len() <= MAX_MESSAGE_BYTES);
    assert!(tx.send(message).await.is_ok());
}

async fn next<T: Message + Default>(stream: &mut Streaming<T>) -> T {
    timeout(WAIT, stream.message())
        .await
        .unwrap()
        .unwrap()
        .unwrap()
}

async fn accepted(stream: &mut Streaming<ControlDown>) -> Accepted {
    let Some(control_down::Msg::HelloReply(HelloReply {
        result: Some(hello_reply::Result::Accepted(value)),
    })) = next(stream).await.msg
    else {
        panic!("expected accepted control handshake")
    };
    value
}

async fn data_accepted(stream: &mut Streaming<DataDown>) -> Accepted {
    let Some(data_down::Msg::HelloReply(HelloReply {
        result: Some(hello_reply::Result::Accepted(value)),
    })) = next(stream).await.msg
    else {
        panic!("expected accepted data handshake")
    };
    value
}

#[tokio::test]
async fn cj_ack_waits_for_record_commit() -> TestResult {
    let pool = canterlot_hub::testkit::db().await;
    let host = Host::start(pool.clone(), timers()).await;
    let conversation = canterlot_hub::testkit::seed_conversation(
        &pool,
        host.installation.owner_id,
        host.machine.machine_id,
    )
    .await;
    let execution = canterlot_hub::executions::start(
        &pool,
        host.installation.owner_id,
        conversation,
        Uuid::now_v7(),
    )
    .await?;
    let hello = host.hello(host.machine.machine_id, Uuid::now_v7(), StreamKind::Control);
    let journal = Uuid::parse_str(&hello.cj_journal_id)?;
    let (tx, mut stream) = host.control(hello).await;
    accepted(&mut stream).await;
    sqlx::query("insert into journal_cursors (machine_id, journal_id, kind) values ($1, $2, 'cj')")
        .bind(host.machine.machine_id)
        .bind(journal)
        .execute(&pool)
        .await?;
    sqlx::query("create function block_journal_commit() returns trigger language plpgsql as $$ begin perform pg_advisory_xact_lock(741234); return new; end $$")
        .execute(&pool).await?;
    sqlx::query("create constraint trigger block_journal_commit after update on journal_cursors deferrable initially deferred for each row execute function block_journal_commit()")
        .execute(&pool).await?;
    let mut blocker = pool.begin().await?;
    sqlx::query("select pg_advisory_xact_lock(741234)")
        .execute(&mut *blocker)
        .await?;
    send(
        &tx,
        ControlUp {
            msg: Some(control_up::Msg::CjRecords(JournalRecords {
                journal_id: journal.to_string(),
                records: vec![JournalRecord {
                    seq: 1,
                    body: Some(RecordBody {
                        body: Some(record_body::Body::CommandStored(CommandStored {
                            machine_time_ms: 0,
                            command_id: execution.command_id.to_string(),
                            dispatch_attempt: 0,
                        })),
                    }),
                }],
            })),
        },
    )
    .await;
    timeout(Duration::from_secs(2), async {
        loop {
            let committing: bool = sqlx::query_scalar("select exists(select 1 from pg_stat_activity where datname = current_database() and query = 'COMMIT' and wait_event = 'advisory')")
                .fetch_one(&pool).await.unwrap();
            if committing { break; }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }).await?;
    assert!(
        timeout(Duration::from_millis(100), stream.message())
            .await
            .is_err()
    );
    let committed: i64 =
        sqlx::query_scalar("select committed_seq from journal_cursors where journal_id = $1")
            .bind(journal)
            .fetch_one(&pool)
            .await?;
    assert_eq!(committed, 0);
    let state: String = sqlx::query_scalar("select delivery_state from commands where id = $1")
        .bind(execution.command_id)
        .fetch_one(&pool)
        .await?;
    assert_eq!(state, "pending");
    blocker.commit().await?;
    let Some(control_down::Msg::CjAck(ack)) = next(&mut stream).await.msg else {
        panic!("expected journal range ACK");
    };
    assert_eq!(ack.journal_id, journal.to_string());
    assert_eq!(ack.up_to_seq, 1);
    let committed: i64 =
        sqlx::query_scalar("select committed_seq from journal_cursors where journal_id = $1")
            .bind(journal)
            .fetch_one(&pool)
            .await?;
    assert_eq!(committed, 1);
    let state: (String, bool) =
        sqlx::query_as("select delivery_state, stored_at is not null from commands where id = $1")
            .bind(execution.command_id)
            .fetch_one(&pool)
            .await?;
    assert_eq!(state, ("stored_on_machine".into(), true));
    Ok(())
}

#[tokio::test]
async fn heartbeats_are_acked_while_a_large_batch_is_ingested() -> TestResult {
    let pool = canterlot_hub::testkit::db().await;
    let host = Host::start(pool.clone(), timers()).await;
    let hello = host.hello(host.machine.machine_id, Uuid::now_v7(), StreamKind::Control);
    let journal = hello.cj_journal_id.clone();
    let (tx, mut stream) = host.control(hello).await;
    accepted(&mut stream).await;
    sqlx::query("create function block_journal_commit() returns trigger language plpgsql as $$ begin perform pg_advisory_xact_lock(741235); return new; end $$")
        .execute(&pool).await?;
    sqlx::query("create constraint trigger block_journal_commit after insert or update on journal_cursors deferrable initially deferred for each row execute function block_journal_commit()")
        .execute(&pool).await?;
    let mut blocker = pool.begin().await?;
    sqlx::query("select pg_advisory_xact_lock(741235)")
        .execute(&mut *blocker)
        .await?;
    let records = (1..=2000)
        .map(|seq| JournalRecord {
            seq,
            body: Some(RecordBody {
                body: Some(record_body::Body::CommandStored(CommandStored {
                    command_id: Uuid::now_v7().to_string(),
                    dispatch_attempt: 0,
                    machine_time_ms: 0,
                })),
            }),
        })
        .collect();
    send(
        &tx,
        ControlUp {
            msg: Some(control_up::Msg::CjRecords(JournalRecords {
                journal_id: journal.clone(),
                records,
            })),
        },
    )
    .await;
    timeout(Duration::from_secs(10), async {
        loop {
            let committing: bool = sqlx::query_scalar("select exists(select 1 from pg_stat_activity where datname = current_database() and query = 'COMMIT' and wait_event = 'advisory')")
                .fetch_one(&pool).await.unwrap();
            if committing { break; }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await?;
    for seq in 1..=3 {
        send(
            &tx,
            ControlUp {
                msg: Some(control_up::Msg::Heartbeat(Heartbeat {
                    seq,
                    ..Default::default()
                })),
            },
        )
        .await;
        let Some(control_down::Msg::HeartbeatAck(ack)) =
            timeout(Duration::from_secs(5), stream.message())
                .await??
                .unwrap()
                .msg
        else {
            panic!("expected heartbeat ACK while the batch is blocked");
        };
        assert_eq!(ack.seq, seq);
    }
    blocker.commit().await?;
    let Some(control_down::Msg::CjAck(ack)) = timeout(Duration::from_secs(60), stream.message())
        .await??
        .unwrap()
        .msg
    else {
        panic!("expected CJ ACK");
    };
    assert_eq!(ack.up_to_seq, 2000);
    Ok(())
}

async fn cj_batch_for_another_journal_ends_the_stream(pool: PgPool) -> TestResult {
    let host = Host::start(pool.clone(), timers()).await;
    let (tx, mut stream) = host
        .control(host.hello(host.machine.machine_id, Uuid::now_v7(), StreamKind::Control))
        .await;
    accepted(&mut stream).await;
    let foreign = Uuid::now_v7();
    send(
        &tx,
        ControlUp {
            msg: Some(control_up::Msg::CjRecords(JournalRecords {
                journal_id: foreign.to_string(),
                records: vec![JournalRecord {
                    seq: 1,
                    body: Some(RecordBody {
                        body: Some(record_body::Body::CommandStored(CommandStored {
                            command_id: Uuid::now_v7().to_string(),
                            dispatch_attempt: 0,
                            machine_time_ms: 0,
                        })),
                    }),
                }],
            })),
        },
    )
    .await;
    let error = timeout(Duration::from_secs(2), stream.message())
        .await?
        .unwrap_err();
    assert_eq!(error.code(), Code::InvalidArgument);
    assert_eq!(error.message(), "invalid_record");
    let cursors: i64 = sqlx::query_scalar("select count(*) from journal_cursors")
        .fetch_one(&pool)
        .await?;
    assert_eq!(cursors, 0);
    Ok(())
}

async fn journal_gap_reconnect_resumes_from_committed_cursor(pool: PgPool) -> TestResult {
    let host = Host::start(pool, timers()).await;
    let mut hello = host.hello(host.machine.machine_id, Uuid::now_v7(), StreamKind::Control);
    let journal_id = hello.cj_journal_id.clone();
    let (tx, mut control) = host.control(hello.clone()).await;
    accepted(&mut control).await;
    let unknown_stored = |seq| JournalRecord {
        seq,
        body: Some(RecordBody {
            body: Some(record_body::Body::CommandStored(CommandStored {
                command_id: Uuid::now_v7().to_string(),
                dispatch_attempt: 0,
                machine_time_ms: 0,
            })),
        }),
    };
    send(
        &tx,
        ControlUp {
            msg: Some(control_up::Msg::CjRecords(JournalRecords {
                journal_id: journal_id.clone(),
                records: vec![unknown_stored(1), unknown_stored(3)],
            })),
        },
    )
    .await;
    let error = timeout(Duration::from_secs(2), control.message())
        .await?
        .unwrap_err();
    assert_eq!(error.code(), Code::FailedPrecondition);
    assert_eq!(error.message(), "journal_gap");
    timeout(Duration::from_secs(2), async {
        while host
            .registry
            .session_info(host.machine.machine_id)
            .is_some()
        {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await?;
    hello.connection_id = Uuid::now_v7().to_string();
    let (tx, mut control) = host.control(hello).await;
    assert_eq!(
        accepted(&mut control).await.committed,
        vec![JournalCommitted {
            journal_id: journal_id.clone(),
            committed_seq: 1,
        }]
    );
    send(
        &tx,
        ControlUp {
            msg: Some(control_up::Msg::CjRecords(JournalRecords {
                journal_id: journal_id.clone(),
                records: vec![
                    JournalRecord { seq: 1, body: None },
                    unknown_stored(2),
                    unknown_stored(3),
                ],
            })),
        },
    )
    .await;
    let Some(control_down::Msg::CjAck(ack)) = next(&mut control).await.msg else {
        panic!("expected CJ ACK");
    };
    assert_eq!(
        ack,
        JournalRangeAck {
            journal_id: journal_id.clone(),
            up_to_seq: 3
        }
    );
    send(
        &tx,
        ControlUp {
            msg: Some(control_up::Msg::CjRecords(JournalRecords {
                journal_id,
                records: vec![JournalRecord {
                    seq: 4,
                    body: Some(RecordBody::default()),
                }],
            })),
        },
    )
    .await;
    let error = timeout(Duration::from_secs(2), control.message())
        .await?
        .unwrap_err();
    assert_eq!(error.code(), Code::InvalidArgument);
    assert_eq!(error.message(), "unknown_record");
    Ok(())
}

async fn rejected(stream: &mut Streaming<ControlDown>, reason: RejectReason, retryable: bool) {
    let Some(control_down::Msg::HelloReply(HelloReply {
        result: Some(hello_reply::Result::Rejected(value)),
    })) = next(stream).await.msg
    else {
        panic!("expected rejected control handshake")
    };
    assert_eq!(value.reason, reason as i32);
    assert_eq!(value.retryable, retryable);
    assert!(
        timeout(WAIT, stream.message())
            .await
            .unwrap()
            .unwrap()
            .is_none()
    );
}

async fn data_rejected(stream: &mut Streaming<DataDown>, reason: RejectReason, retryable: bool) {
    let Some(data_down::Msg::HelloReply(HelloReply {
        result: Some(hello_reply::Result::Rejected(value)),
    })) = next(stream).await.msg
    else {
        panic!("expected rejected data handshake")
    };
    assert_eq!(value.reason, reason as i32);
    assert_eq!(value.retryable, retryable);
    assert!(
        timeout(WAIT, stream.message())
            .await
            .unwrap()
            .unwrap()
            .is_none()
    );
}

async fn heartbeat(tx: &mpsc::Sender<ControlUp>, stream: &mut Streaming<ControlDown>, seq: u64) {
    send(
        tx,
        ControlUp {
            msg: Some(control_up::Msg::Heartbeat(Heartbeat {
                seq,
                ..Default::default()
            })),
        },
    )
    .await;
    assert!(
        matches!(next(stream).await.msg, Some(control_down::Msg::HeartbeatAck(HeartbeatAck { seq: actual })) if seq == actual)
    );
}

async fn changed(
    changes: &mut tokio::sync::broadcast::Receiver<(Uuid, Availability)>,
    machine: Uuid,
    expected: Availability,
) {
    timeout(WAIT, async {
        loop {
            if changes.recv().await.unwrap() == (machine, expected) {
                break;
            }
        }
    })
    .await
    .unwrap();
}

const READINESS_OFFER: [&str; 3] = [
    CAPABILITY_GO_NATIVE_EXECUTION_V1,
    CAPABILITY_DATA_INCARNATION_V1,
    CAPABILITY_GO_NATIVE_INPUT_READY_V1,
];

fn readiness_hello(host: &Host, capabilities: &[&str]) -> Hello {
    Hello {
        optional_capabilities: capabilities.iter().map(|cap| (*cap).to_owned()).collect(),
        ..host.hello(host.machine.machine_id, Uuid::now_v7(), StreamKind::Control)
    }
}

fn readiness_probe() -> GoNativeInputProbe {
    let probe = GoNativeInputProbe {
        request_id: Uuid::now_v7().to_string(),
        command_id: Uuid::now_v7().to_string(),
        execution_id: Uuid::now_v7().to_string(),
        execution_generation: 1,
        dispatch_attempt: 1,
    };
    assert!(valid_probe(&probe));
    probe
}

async fn assert_unsolicited_ready_is_inert(
    pool: PgPool,
    enabled: bool,
    offered: &[&str],
    expected: &[&str],
) {
    let host = Host::start_configured(pool, timers(), |state| {
        state.with_test_go_native_execution(enabled)
    })
    .await;
    let (tx, mut control) = host.control(readiness_hello(&host, offered)).await;
    let accepted = accepted(&mut control).await;
    assert_eq!(accepted.capabilities.len(), expected.len());
    for capability in expected {
        assert!(accepted.capabilities.iter().any(|cap| cap == *capability));
    }
    assert!(host.registry.is_reconciled(host.machine.machine_id));

    let reply = GoNativeInputReadinessReply {
        go_native_input_reconcile_v1: None,
        correlation: Some(readiness_probe()),
        status: GoNativeInputReadinessStatus::ProbeReady as i32,
        offer_id: Uuid::now_v7().to_string(),
    };
    assert!(valid_reply(&reply));
    send(
        &tx,
        ControlUp {
            msg: Some(control_up::Msg::GoNativeInputReadinessReply(reply)),
        },
    )
    .await;
    // ACK доказывает, что Control обработал предыдущий ответ и продолжил чтение.
    heartbeat(&tx, &mut control, 1).await;
}

#[tokio::test]
async fn readiness_untracked_reply_keeps_negotiated_control_healthy() {
    let pool = canterlot_hub::testkit::db().await;
    assert_unsolicited_ready_is_inert(pool, true, &READINESS_OFFER, &READINESS_OFFER).await;
}

#[tokio::test]
async fn readiness_unnegotiated_reply_keeps_control_healthy() {
    let pool = canterlot_hub::testkit::db().await;
    assert_unsolicited_ready_is_inert(pool, true, &READINESS_OFFER[..2], &READINESS_OFFER[..2])
        .await;
}

#[tokio::test]
async fn readiness_reply_with_disabled_gate_keeps_control_healthy() {
    let pool = canterlot_hub::testkit::db().await;
    assert_unsolicited_ready_is_inert(pool, false, &READINESS_OFFER, &[]).await;
}

#[cfg(feature = "fault-injection")]
#[tokio::test]
async fn readiness_untracked_probe_is_dropped_before_control_yield() {
    use canterlot_hub::fault_injection::Point;

    let pool = canterlot_hub::testkit::db().await;
    let host = Host::start_configured(
        pool,
        HubTimers {
            degraded_after: WAIT * 4,
            unavailable_after: WAIT * 8,
            ..timers()
        },
        |state| state.with_test_go_native_execution(true),
    )
    .await;
    let machine = host.machine.machine_id;
    let hello = readiness_hello(&host, &READINESS_OFFER);
    let (tx, mut control) = host.control(hello.clone()).await;
    let reply = accepted(&mut control).await;
    for capability in READINESS_OFFER {
        assert!(reply.capabilities.iter().any(|cap| cap == capability));
    }
    let (data_tx, mut data) = host
        .data(
            Hello {
                stream_kind: StreamKind::Data as i32,
                data_incarnation: Some(reply.data_incarnation.expect("negotiated incarnation")),
                ..hello
            },
            &host.machine.token,
        )
        .await;
    data_accepted(&mut data).await;
    assert!(host.registry.is_reconciled(machine));
    assert_eq!(host.registry.availability(machine), Availability::Available);

    let commands = host.registry.command_sender(machine).unwrap();
    let probe = readiness_probe();
    let release = host.faults.pause_next(Point::BeforeCommandSend);
    // Внедряем кадр в очередь напрямую, без регистрации запроса.
    commands
        .try_send(ControlDown {
            msg: Some(control_down::Msg::GoNativeInputProbe(probe.clone())),
        })
        .unwrap();
    let release = timeout(WAIT, release).await.unwrap().unwrap();
    let mut changes = host.registry.subscribe_changes();
    drop(data_tx);
    assert!(
        timeout(WAIT, data.message())
            .await
            .unwrap()
            .unwrap()
            .is_none()
    );
    changed(&mut changes, machine, Availability::Degraded).await;

    let stop = Command {
        command_id: Uuid::now_v7().to_string(),
        execution_id: probe.execution_id.clone(),
        execution_generation: probe.execution_generation,
        dispatch_attempt: probe.dispatch_attempt,
        kind: Some(command::Kind::StopExecution(StopExecution { force: false })),
    };
    commands
        .try_send(ControlDown {
            msg: Some(control_down::Msg::Command(stop.clone())),
        })
        .unwrap();
    release.send(()).unwrap();
    let first = next(&mut control).await;
    let leaked = matches!(
        first.msg.as_ref(),
        Some(control_down::Msg::GoNativeInputProbe(_))
    );
    let stop_frame = if leaked {
        assert_eq!(
            first.msg,
            Some(control_down::Msg::GoNativeInputProbe(probe))
        );
        next(&mut control).await
    } else {
        first
    };
    assert_eq!(stop_frame.msg, Some(control_down::Msg::Command(stop)));
    heartbeat(&tx, &mut control, 2).await;
    assert!(
        !leaked,
        "untracked readiness probe reached Control after Data detached"
    );
}

#[cfg(feature = "fault-injection")]
#[tokio::test]
async fn readiness_tracked_probe_supersedes_dequeued_probe() {
    use canterlot_hub::{
        fault_injection::Point,
        session::{
            CAPABILITY_GO_DECLARATIONS_V1, CAPABILITY_GO_NATIVE_CATALOG_V1, ProbeEnded,
            ReadinessTarget,
        },
    };
    use canterlot_proto::release::ReleaseGates;
    use sha2::{Digest, Sha256};

    let pool = canterlot_hub::testkit::db().await;
    let host = Host::start_configured(pool, timers(), |state| {
        state.with_test_go_native_execution(true)
    })
    .await;
    let machine = host.machine.machine_id;
    let mut capabilities = READINESS_OFFER.to_vec();
    capabilities.extend([
        CAPABILITY_GO_DECLARATIONS_V1,
        CAPABILITY_GO_NATIVE_CATALOG_V1,
    ]);
    let hello = readiness_hello(&host, &capabilities);
    let connection = Uuid::parse_str(&hello.connection_id).unwrap();
    let (tx, mut control) = host.control(hello.clone()).await;
    let accepted = accepted(&mut control).await;
    let (_data_tx, mut data) = host
        .data(
            Hello {
                stream_kind: StreamKind::Data as i32,
                data_incarnation: accepted.data_incarnation,
                ..hello
            },
            &host.machine.token,
        )
        .await;
    data_accepted(&mut data).await;
    let scope = host
        .registry
        .publish_test_readiness_scope(
            host.installation.owner_id,
            machine,
            connection,
            host.installation.restore_generation,
        )
        .await
        .unwrap();
    let target = ReadinessTarget {
        scope,
        conversation: Uuid::now_v7(),
        operation: Uuid::now_v7(),
        execution: Uuid::now_v7(),
        generation: 1,
        command: Uuid::now_v7(),
        attempt: 1,
    };
    let credential = Sha256::digest(host.machine.token.as_bytes());
    let start = || {
        host.registry
            .start_test_readiness_probe(
                ReleaseGates::tests_with_go_native_execution(),
                target,
                &credential,
            )
            .unwrap()
    };

    let release = host.faults.pause_next(Point::BeforeCommandSend);
    let a = start();
    let release = timeout(WAIT, release).await.unwrap().unwrap();
    let b = start();
    let a_id = a.request_id().to_owned();
    assert_ne!(a_id, b.request_id());
    assert!(matches!(a.wait().await, Err(ProbeEnded::Invalidated)));
    release.send(()).unwrap();
    let Some(control_down::Msg::GoNativeInputProbe(probe)) = next(&mut control).await.msg else {
        panic!("expected successor readiness probe");
    };
    assert_eq!(probe.request_id, b.request_id());

    let ready = |correlation| ControlUp {
        msg: Some(control_up::Msg::GoNativeInputReadinessReply(
            GoNativeInputReadinessReply {
                go_native_input_reconcile_v1: None,
                correlation: Some(correlation),
                status: GoNativeInputReadinessStatus::ProbeReady as i32,
                offer_id: Uuid::now_v7().to_string(),
            },
        )),
    };
    send(
        &tx,
        ready(GoNativeInputProbe {
            request_id: a_id,
            ..probe.clone()
        }),
    )
    .await;
    send(&tx, ready(probe.clone())).await;
    heartbeat(&tx, &mut control, 31).await;

    let stop = Command {
        command_id: Uuid::now_v7().to_string(),
        execution_id: probe.execution_id,
        execution_generation: probe.execution_generation,
        dispatch_attempt: 1,
        kind: Some(command::Kind::StopExecution(StopExecution { force: false })),
    };
    host.registry
        .command_sender(machine)
        .unwrap()
        .try_send(ControlDown {
            msg: Some(control_down::Msg::Command(stop.clone())),
        })
        .unwrap();
    assert_eq!(
        next(&mut control).await.msg,
        Some(control_down::Msg::Command(stop))
    );
    heartbeat(&tx, &mut control, 32).await;

    let ticket = b.wait().await.unwrap();
    assert!(ticket.is_current());
    let successor = start();
    assert!(!ticket.is_current());
    drop(ticket);
    let Some(control_down::Msg::GoNativeInputProbe(probe)) = next(&mut control).await.msg else {
        panic!("expected fresh readiness probe");
    };
    assert_eq!(probe.request_id, successor.request_id());
    send(&tx, ready(probe)).await;
    assert!(successor.wait().await.unwrap().is_current());
}

async fn handshake_accepts_and_reports_cursors(pool: PgPool) -> TestResult {
    let host = Host::start(pool.clone(), timers()).await;
    let other = machines::add(&pool, host.installation.owner_id, "other").await?;
    let journals = [Uuid::now_v7(), Uuid::now_v7(), Uuid::now_v7()];
    for (machine, journal, kind, seq) in [
        (host.machine.machine_id, journals[0], "cj", 17_i64),
        (host.machine.machine_id, journals[1], "sj", 29),
        (other.machine_id, journals[2], "sj", 55),
    ] {
        sqlx::query("insert into journal_cursors (machine_id, journal_id, kind, committed_seq) values ($1,$2,$3,$4)").bind(machine).bind(journal).bind(kind).bind(seq).execute(&pool).await?;
    }
    let connection = Uuid::now_v7();
    let mut hello = host.hello(host.machine.machine_id, connection, StreamKind::Control);
    hello.optional_capabilities = vec!["future_optional".into()];
    hello.cj_journal_id = journals[0].to_string();
    hello.cursors = vec![JournalCursor {
        journal_id: journals[1].to_string(),
        ..Default::default()
    }];
    let (tx, mut control) = host.control(hello.clone()).await;
    let reply = accepted(&mut control).await;
    assert_eq!(
        reply.restore_generation,
        host.installation.restore_generation.to_string()
    );
    assert_eq!(reply.committed.len(), 2);
    for (id, seq) in [(journals[0], 17), (journals[1], 29)] {
        assert!(
            reply
                .committed
                .iter()
                .any(|cursor| cursor.journal_id == id.to_string() && cursor.committed_seq == seq)
        );
    }
    assert_eq!(
        host.registry
            .command_sender(host.machine.machine_id)
            .unwrap()
            .max_capacity(),
        64
    );
    let (_data_tx, mut data) = host
        .data(
            Hello {
                stream_kind: StreamKind::Data as i32,
                ..hello
            },
            &host.machine.token,
        )
        .await;
    assert_eq!(data_accepted(&mut data).await, reply);
    assert_eq!(
        host.registry.availability(host.machine.machine_id),
        Availability::Available
    );
    heartbeat(&tx, &mut control, 77).await;
    Ok(())
}

async fn denied(host: &Host, token: Option<&str>) {
    let (_tx, rx) = mpsc::channel::<ControlUp>(1);
    let mut client = worker_control_client::WorkerControlClient::new(host.channel().await)
        .max_decoding_message_size(MAX_MESSAGE_BYTES)
        .max_encoding_message_size(MAX_MESSAGE_BYTES);
    let error = client
        .control(request(ReceiverStream::new(rx), token))
        .await
        .unwrap_err();
    assert_eq!(error.code(), Code::Unauthenticated);
    let (_tx, rx) = mpsc::channel::<DataUp>(1);
    let mut client = worker_data_client::WorkerDataClient::new(host.channel().await)
        .max_decoding_message_size(MAX_MESSAGE_BYTES)
        .max_encoding_message_size(MAX_MESSAGE_BYTES);
    let error = client
        .data(request(ReceiverStream::new(rx), token))
        .await
        .unwrap_err();
    assert_eq!(error.code(), Code::Unauthenticated);
}

async fn missing_or_wrong_token_is_unauthenticated(pool: PgPool) {
    let host = Host::start(pool, timers()).await;
    denied(&host, None).await;
    denied(&host, Some("unknown-synthetic-token")).await;
    assert!(
        host.registry
            .command_sender(host.machine.machine_id)
            .is_none()
    );
}

async fn revoked_credential_is_rejected(pool: PgPool) {
    let host = Host::start(pool.clone(), timers()).await;
    assert!(
        machines::revoke(&pool, host.machine.machine_id)
            .await
            .unwrap()
    );
    denied(&host, Some(&host.machine.token)).await;
    assert_eq!(
        host.registry.availability(host.machine.machine_id),
        Availability::Unavailable
    );
}

async fn installation_mismatch_is_rejected(pool: PgPool) {
    let host = Host::start(pool, timers()).await;
    let mut hello = host.hello(host.machine.machine_id, Uuid::now_v7(), StreamKind::Control);
    hello.installation_id = Uuid::now_v7().to_string();
    let (_tx, mut stream) = host.control(hello).await;
    rejected(&mut stream, RejectReason::InstallationMismatch, false).await;
    assert!(
        host.registry
            .command_sender(host.machine.machine_id)
            .is_none()
    );
}

async fn restore_generation_mismatch_is_not_operational(pool: PgPool) {
    let host = Host::start(pool, timers()).await;
    let mut hello = host.hello(host.machine.machine_id, Uuid::now_v7(), StreamKind::Control);
    hello.restore_generation = Uuid::now_v7().to_string();
    let (_tx, mut stream) = host.control(hello).await;
    rejected(&mut stream, RejectReason::HubNotOperational, true).await;
    assert!(
        host.registry
            .command_sender(host.machine.machine_id)
            .is_none()
    );
}

async fn unknown_required_capability_is_rejected(pool: PgPool) {
    let host = Host::start(pool, timers()).await;
    let mut hello = host.hello(host.machine.machine_id, Uuid::now_v7(), StreamKind::Control);
    hello.required_capabilities = vec!["unknown_required".into()];
    let (_tx, mut stream) = host.control(hello).await;
    rejected(&mut stream, RejectReason::UnknownRequiredCapability, false).await;
}

async fn silent_stream_times_out(pool: PgPool) {
    let host = Host::start(pool, timers()).await;
    let (_tx, rx) = mpsc::channel::<ControlUp>(1);
    let mut client = worker_control_client::WorkerControlClient::new(host.channel().await)
        .max_decoding_message_size(MAX_MESSAGE_BYTES)
        .max_encoding_message_size(MAX_MESSAGE_BYTES);
    let mut stream = client
        .control(request(ReceiverStream::new(rx), Some(&host.machine.token)))
        .await
        .unwrap()
        .into_inner();
    let error = timeout(Duration::from_secs(2), stream.message())
        .await
        .unwrap()
        .unwrap_err();
    assert_eq!(error.code(), Code::DeadlineExceeded);
    let (_tx, rx) = mpsc::channel::<DataUp>(1);
    let mut client = worker_data_client::WorkerDataClient::new(host.channel().await)
        .max_decoding_message_size(MAX_MESSAGE_BYTES)
        .max_encoding_message_size(MAX_MESSAGE_BYTES);
    let mut stream = client
        .data(request(ReceiverStream::new(rx), Some(&host.machine.token)))
        .await
        .unwrap()
        .into_inner();
    let error = timeout(Duration::from_secs(2), stream.message())
        .await
        .unwrap()
        .unwrap_err();
    assert_eq!(error.code(), Code::DeadlineExceeded);
}

async fn second_live_identity_is_rejected(pool: PgPool) {
    let host = Host::start(pool, timers()).await;
    let connection = Uuid::now_v7();
    let (tx, mut first) = host
        .control(host.hello(host.machine.machine_id, connection, StreamKind::Control))
        .await;
    accepted(&mut first).await;
    let (_tx0, mut control_only_collision) = host
        .control(host.hello(host.machine.machine_id, Uuid::now_v7(), StreamKind::Control))
        .await;
    rejected(
        &mut control_only_collision,
        RejectReason::IdentityInUse,
        true,
    )
    .await;
    let (_data_tx, mut data) = host
        .data(
            host.hello(host.machine.machine_id, connection, StreamKind::Data),
            &host.machine.token,
        )
        .await;
    data_accepted(&mut data).await;
    let sender = host
        .registry
        .command_sender(host.machine.machine_id)
        .unwrap();
    let (_tx2, mut second) = host
        .control(host.hello(host.machine.machine_id, Uuid::now_v7(), StreamKind::Control))
        .await;
    rejected(&mut second, RejectReason::IdentityInUse, true).await;
    assert!(
        sender.same_channel(
            &host
                .registry
                .command_sender(host.machine.machine_id)
                .unwrap()
        )
    );
    assert_eq!(
        host.registry.availability(host.machine.machine_id),
        Availability::Available
    );
    heartbeat(&tx, &mut first, 1).await;
}

async fn stale_session_is_replaced(pool: PgPool) {
    let host = Host::start(
        pool,
        HubTimers {
            handshake: Duration::from_secs(5),
            degraded_after: Duration::from_secs(1),
            unavailable_after: Duration::from_secs(3),
            ..timers()
        },
    )
    .await;
    let mut changes = host.registry.subscribe_changes();
    let connection = Uuid::now_v7();
    let (_tx, mut old) = host
        .control(host.hello(host.machine.machine_id, connection, StreamKind::Control))
        .await;
    accepted(&mut old).await;
    let old_sender = host
        .registry
        .command_sender(host.machine.machine_id)
        .unwrap();
    let (_data_tx, mut old_data) = host
        .data(
            host.hello(host.machine.machine_id, connection, StreamKind::Data),
            &host.machine.token,
        )
        .await;
    data_accepted(&mut old_data).await;
    changed(
        &mut changes,
        host.machine.machine_id,
        Availability::Unavailable,
    )
    .await;
    let (new_tx, mut new) = host
        .control(host.hello(host.machine.machine_id, connection, StreamKind::Control))
        .await;
    accepted(&mut new).await;
    for result in [
        timeout(WAIT, old.message())
            .await
            .unwrap()
            .map(|v| v.is_none()),
        timeout(WAIT, old_data.message())
            .await
            .unwrap()
            .map(|v| v.is_none()),
    ] {
        assert!(result.unwrap_or(true));
    }
    assert!(old_sender.is_closed());
    heartbeat(&new_tx, &mut new, 81).await;
    assert!(
        host.registry
            .command_sender(host.machine.machine_id)
            .is_some()
    );
    changed(
        &mut changes,
        host.machine.machine_id,
        Availability::Degraded,
    )
    .await;
}

async fn data_stream_connection_binding_requires_same_machine(pool: PgPool) {
    let host = Host::start(pool.clone(), timers()).await;
    let other = machines::add(&pool, host.installation.owner_id, "other")
        .await
        .unwrap();
    let connection = Uuid::now_v7();
    let (tx, mut control) = host
        .control(host.hello(host.machine.machine_id, connection, StreamKind::Control))
        .await;
    accepted(&mut control).await;
    for (machine, id, token) in [
        (other.machine_id, connection, other.token.as_str()),
        (
            host.machine.machine_id,
            Uuid::now_v7(),
            host.machine.token.as_str(),
        ),
        (host.machine.machine_id, connection, other.token.as_str()),
    ] {
        let (_tx, mut data) = host
            .data(host.hello(machine, id, StreamKind::Data), token)
            .await;
        data_rejected(&mut data, RejectReason::ConnectionBindingMismatch, true).await;
    }
    let (data_tx, mut data) = host
        .data(
            host.hello(host.machine.machine_id, connection, StreamKind::Data),
            &host.machine.token,
        )
        .await;
    data_accepted(&mut data).await;
    let mut changes = host.registry.subscribe_changes();
    drop(data_tx);
    assert!(data.message().await.unwrap().is_none());
    changed(
        &mut changes,
        host.machine.machine_id,
        Availability::Degraded,
    )
    .await;
    let (_tx2, mut data2) = host
        .data(
            host.hello(host.machine.machine_id, connection, StreamKind::Data),
            &host.machine.token,
        )
        .await;
    data_accepted(&mut data2).await;
    assert_eq!(
        host.registry.availability(host.machine.machine_id),
        Availability::Available
    );
    heartbeat(&tx, &mut control, 19).await;
}

async fn heartbeat_drives_availability(pool: PgPool) {
    let host = Host::start(
        pool,
        HubTimers {
            handshake: Duration::from_secs(5),
            degraded_after: Duration::from_secs(1),
            unavailable_after: Duration::from_secs(3),
            ..timers()
        },
    )
    .await;
    let machine = host.machine.machine_id;
    assert_eq!(
        host.registry.availability(machine),
        Availability::Unavailable
    );
    let mut changes = host.registry.subscribe_changes();
    let connection = Uuid::now_v7();
    let (tx, mut control) = host
        .control(host.hello(machine, connection, StreamKind::Control))
        .await;
    accepted(&mut control).await;
    changed(&mut changes, machine, Availability::Degraded).await;
    let (_data_tx, mut data) = host
        .data(
            host.hello(machine, connection, StreamKind::Data),
            &host.machine.token,
        )
        .await;
    data_accepted(&mut data).await;
    for expected in [
        Availability::Available,
        Availability::Degraded,
        Availability::Unavailable,
    ] {
        assert_eq!(
            timeout(WAIT, changes.recv()).await.unwrap().unwrap(),
            (machine, expected)
        );
    }
    heartbeat(&tx, &mut control, 6).await;
    assert_eq!(
        timeout(WAIT, changes.recv()).await.unwrap().unwrap(),
        (machine, Availability::Available)
    );
    drop(tx);
    assert!(control.message().await.unwrap().is_none());
    assert!(
        timeout(WAIT, data.message())
            .await
            .unwrap()
            .map(|v| v.is_none())
            .unwrap_or(true)
    );
    changed(&mut changes, machine, Availability::Unavailable).await;
    assert!(host.registry.session_info(machine).is_none());
}

async fn incompatible_protocol_and_wrong_stream_kind_are_rejected(pool: PgPool) {
    let host = Host::start(pool, timers()).await;
    let base = host.hello(host.machine.machine_id, Uuid::now_v7(), StreamKind::Control);
    for hello in [
        Hello {
            protocol_version: PROTOCOL_VERSION + 1,
            ..base.clone()
        },
        Hello {
            stream_kind: StreamKind::Data as i32,
            ..base.clone()
        },
    ] {
        let (_tx, mut control) = host.control(hello).await;
        rejected(&mut control, RejectReason::ProtocolIncompatible, false).await;
    }
    let (_tx, mut data) = host.data(base, &host.machine.token).await;
    data_rejected(&mut data, RejectReason::ConnectionBindingMismatch, true).await;
}

async fn journal_ingestion_acks_both_streams(pool: PgPool) {
    let host = Host::start(pool.clone(), timers()).await;
    let connection = Uuid::now_v7();
    let hello = host.hello(host.machine.machine_id, connection, StreamKind::Control);
    let cj_journal = hello.cj_journal_id.clone();
    let sj_journal = Uuid::now_v7().to_string();
    let records = |journal_id| JournalRecords {
        journal_id,
        records: vec![JournalRecord {
            seq: 1,
            body: Some(RecordBody {
                body: Some(record_body::Body::CommandStored(CommandStored {
                    command_id: Uuid::now_v7().to_string(),
                    dispatch_attempt: 0,
                    machine_time_ms: 0,
                })),
            }),
        }],
    };
    let (tx, mut control) = host.control(hello).await;
    accepted(&mut control).await;
    let (data_tx, mut data) = host
        .data(
            host.hello(host.machine.machine_id, connection, StreamKind::Data),
            &host.machine.token,
        )
        .await;
    data_accepted(&mut data).await;
    send(
        &data_tx,
        DataUp {
            msg: Some(data_up::Msg::SjRecords(records(sj_journal.clone()))),
        },
    )
    .await;
    let Some(data_down::Msg::SjAck(ack)) = next(&mut data).await.msg else {
        panic!("expected SJ ACK");
    };
    assert_eq!(
        ack,
        JournalRangeAck {
            journal_id: sj_journal.clone(),
            up_to_seq: 1
        }
    );
    heartbeat(&tx, &mut control, 1).await;
    send(
        &tx,
        ControlUp {
            msg: Some(control_up::Msg::CjRecords(records(cj_journal.clone()))),
        },
    )
    .await;
    let Some(control_down::Msg::CjAck(ack)) = next(&mut control).await.msg else {
        panic!("expected CJ ACK");
    };
    assert_eq!(
        ack,
        JournalRangeAck {
            journal_id: cj_journal.clone(),
            up_to_seq: 1
        }
    );
    let cursors: Vec<(Uuid, String, i64)> = sqlx::query_as("select journal_id, kind, committed_seq from journal_cursors where machine_id = $1 order by kind")
        .bind(host.machine.machine_id).fetch_all(&pool).await.unwrap();
    assert_eq!(
        cursors,
        vec![
            (Uuid::parse_str(&cj_journal).unwrap(), "cj".into(), 1),
            (Uuid::parse_str(&sj_journal).unwrap(), "sj".into(), 1)
        ]
    );
}

/// Приём отказывает по отозванному ключу, хотя в базе ключ ещё действует: слушатель отзыва и
/// секундный обход не видят отзыва и не могут опередить отказ, сессию помечает отозванной только хаб.
struct RevokedIngest;

#[tonic::async_trait]
impl grpc::Ingest for RevokedIngest {
    async fn reconcile(&self, _: Uuid, _: ReconcileReport) -> Result<(), tonic::Status> {
        Ok(())
    }

    async fn cj_records(
        &self,
        _: Uuid,
        _: &[u8],
        _: JournalRecords,
    ) -> Result<JournalRangeAck, tonic::Status> {
        Err(tonic::Status::unauthenticated("credential_revoked"))
    }

    async fn sj_records(
        &self,
        _: Uuid,
        _: &[u8],
        _: JournalRecords,
    ) -> Result<JournalRangeAck, tonic::Status> {
        Err(tonic::Status::unauthenticated("credential_revoked"))
    }
}

async fn ingest_refusal_ends_both_streams_as_revoked(pool: PgPool, on_data: bool) {
    let host = Host::start_with(pool.clone(), timers(), Some(Arc::new(RevokedIngest))).await;
    let connection = Uuid::now_v7();
    let hello = host.hello(host.machine.machine_id, connection, StreamKind::Control);
    let batch = JournalRecords {
        journal_id: if on_data {
            Uuid::now_v7().to_string()
        } else {
            hello.cj_journal_id.clone()
        },
        records: vec![JournalRecord {
            seq: 1,
            body: Some(RecordBody {
                body: Some(record_body::Body::CommandStored(CommandStored {
                    command_id: Uuid::now_v7().to_string(),
                    dispatch_attempt: 0,
                    machine_time_ms: 0,
                })),
            }),
        }],
    };
    let (control_tx, mut control) = host.control(hello).await;
    accepted(&mut control).await;
    let (data_tx, mut data) = host
        .data(
            host.hello(host.machine.machine_id, connection, StreamKind::Data),
            &host.machine.token,
        )
        .await;
    data_accepted(&mut data).await;
    let active: i64 = sqlx::query_scalar(
        "select count(*) from machine_credentials where machine_id = $1 and revoked_at is null",
    )
    .bind(host.machine.machine_id)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(active, 1);
    if on_data {
        send(
            &data_tx,
            DataUp {
                msg: Some(data_up::Msg::SjRecords(batch)),
            },
        )
        .await;
    } else {
        send(
            &control_tx,
            ControlUp {
                msg: Some(control_up::Msg::CjRecords(batch)),
            },
        )
        .await;
    }
    let (control, data) = timeout(WAIT, async {
        tokio::join!(control.message(), data.message())
    })
    .await
    .unwrap();
    assert_eq!(control.unwrap_err().code(), Code::Unauthenticated);
    assert_eq!(data.unwrap_err().code(), Code::Unauthenticated);
    assert!(
        host.registry
            .session_info(host.machine.machine_id)
            .is_none()
    );
}

async fn control_ingest_refusal_for_revoked_credential_ends_both_streams_unauthenticated(
    pool: PgPool,
) {
    ingest_refusal_ends_both_streams_as_revoked(pool, false).await;
}

async fn data_ingest_refusal_for_revoked_credential_ends_both_streams_unauthenticated(
    pool: PgPool,
) {
    ingest_refusal_ends_both_streams_as_revoked(pool, true).await;
}

async fn tls_rejects_untrusted_ca_and_wrong_name(pool: PgPool) {
    let host = Host::start(pool, timers()).await;
    let _verified_channel = host.channel().await;
    assert!(
        host.endpoint(&test_pki().ca_pem, "localhost")
            .connect()
            .await
            .is_err()
    );
    assert!(
        host.endpoint(&host.pki.ca_pem, "wrong.invalid")
            .connect()
            .await
            .is_err()
    );
}

async fn data_reattach_and_control_cancellation_preserve_session_ownership(pool: PgPool) {
    let host = Host::start(pool, timers()).await;
    let machine = host.machine.machine_id;
    let connection = Uuid::now_v7();
    let (tx, mut control) = host
        .control(host.hello(machine, connection, StreamKind::Control))
        .await;
    accepted(&mut control).await;
    let (_old_tx, mut old) = host
        .data(
            host.hello(machine, connection, StreamKind::Data),
            &host.machine.token,
        )
        .await;
    data_accepted(&mut old).await;
    let (_new_tx, mut new) = host
        .data(
            host.hello(machine, connection, StreamKind::Data),
            &host.machine.token,
        )
        .await;
    data_accepted(&mut new).await;
    assert!(
        timeout(Duration::from_secs(2), old.message())
            .await
            .unwrap()
            .map(|v| v.is_none())
            .unwrap_or(true)
    );
    let info = host.registry.session_info(machine).unwrap();
    assert_eq!(info.machine_id, machine);
    assert_eq!(info.connection_id, connection);
    assert!(info.data_attached);
    heartbeat(&tx, &mut control, 9).await;
    assert!(host.registry.session_info(machine).unwrap().last_heartbeat > info.last_heartbeat);
    assert_eq!(host.registry.availability(machine), Availability::Available);
    drop(tx);
    drop(control);
    assert!(
        timeout(Duration::from_secs(2), new.message())
            .await
            .unwrap()
            .map(|v| v.is_none())
            .unwrap_or(true)
    );
    assert!(host.registry.session_info(machine).is_none());
    assert_eq!(
        host.registry.availability(machine),
        Availability::Unavailable
    );
}

async fn transport_delivery_and_disconnect_do_not_complete_commands(pool: PgPool) -> TestResult {
    let host = Host::start(pool.clone(), timers()).await;
    let conversation = canterlot_hub::testkit::seed_conversation(
        &pool,
        host.installation.owner_id,
        host.machine.machine_id,
    )
    .await;
    let started = canterlot_hub::executions::start(
        &pool,
        host.installation.owner_id,
        conversation,
        Uuid::now_v7(),
    )
    .await?;
    let (tx, mut control) = host
        .control(host.hello(host.machine.machine_id, Uuid::now_v7(), StreamKind::Control))
        .await;
    accepted(&mut control).await;
    let sender = host
        .registry
        .command_sender(host.machine.machine_id)
        .unwrap();
    let command = Command {
        command_id: started.command_id.to_string(),
        execution_id: started.execution_id.to_string(),
        execution_generation: started.generation as u64,
        ..Command::default()
    };
    send(
        &sender,
        ControlDown {
            msg: Some(control_down::Msg::Command(command.clone())),
        },
    )
    .await;
    assert_eq!(
        next(&mut control).await.msg,
        Some(control_down::Msg::Command(command))
    );
    drop(tx);
    assert!(
        timeout(Duration::from_secs(2), control.message())
            .await?
            .unwrap()
            .is_none()
    );
    let (execution, delivery, stored): (String, String, bool) = sqlx::query_as("select e.state, c.delivery_state, c.stored_at is not null from executions e join commands c on c.execution_id = e.id where c.id = $1").bind(started.command_id).fetch_one(&pool).await?;
    assert_eq!(
        (execution.as_str(), delivery.as_str(), stored),
        ("created", "pending", false)
    );
    assert!(
        host.registry
            .session_info(host.machine.machine_id)
            .is_none()
    );
    assert!(sender.is_closed());
    Ok(())
}

async fn first_message_must_be_hello_on_both_streams(pool: PgPool) {
    let host = Host::start(pool, timers()).await;
    let mut client = worker_control_client::WorkerControlClient::new(host.channel().await)
        .max_decoding_message_size(MAX_MESSAGE_BYTES)
        .max_encoding_message_size(MAX_MESSAGE_BYTES);
    let (tx, rx) = mpsc::channel(1);
    send(
        &tx,
        ControlUp {
            msg: Some(control_up::Msg::Heartbeat(Heartbeat {
                seq: 1,
                ..Default::default()
            })),
        },
    )
    .await;
    let mut control = client
        .control(request(ReceiverStream::new(rx), Some(&host.machine.token)))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(
        control.message().await.unwrap_err().code(),
        Code::InvalidArgument
    );
    let mut client = worker_data_client::WorkerDataClient::new(host.channel().await)
        .max_decoding_message_size(MAX_MESSAGE_BYTES)
        .max_encoding_message_size(MAX_MESSAGE_BYTES);
    let (tx, rx) = mpsc::channel(1);
    send(
        &tx,
        DataUp {
            msg: Some(data_up::Msg::SjRecords(JournalRecords::default())),
        },
    )
    .await;
    let mut data = client
        .data(request(ReceiverStream::new(rx), Some(&host.machine.token)))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(
        data.message().await.unwrap_err().code(),
        Code::InvalidArgument
    );
    assert!(
        host.registry
            .session_info(host.machine.machine_id)
            .is_none()
    );
}

async fn changed_cj_is_terminal_local_state_reset(pool: PgPool) {
    let host = Host::start(pool.clone(), timers()).await;
    let hello = host.hello(host.machine.machine_id, Uuid::now_v7(), StreamKind::Control);
    let (tx, mut stream) = host.control(hello.clone()).await;
    accepted(&mut stream).await;
    drop(tx);
    assert!(next_end(&mut stream).await);
    let mut changed = hello.clone();
    changed.connection_id = Uuid::now_v7().to_string();
    changed.cj_journal_id = Uuid::now_v7().to_string();
    let (_tx, mut stream) = host.control(changed.clone()).await;
    let Some(control_down::Msg::HelloReply(HelloReply {
        result: Some(hello_reply::Result::Rejected(value)),
    })) = next(&mut stream).await.msg
    else {
        panic!("expected local_state_reset rejection");
    };
    assert_eq!(value.reason, 8);
    assert!(!value.retryable);
    let stored: Option<Uuid> =
        sqlx::query_scalar("select cj_journal_id from machines where id = $1")
            .bind(host.machine.machine_id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(stored, Some(Uuid::parse_str(&hello.cj_journal_id).unwrap()));
    let event: serde_json::Value =
        sqlx::query_scalar("select payload from events where kind = 'local_state_reset'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(event["machine_id"], host.machine.machine_id.to_string());
    assert_eq!(event["old_journal_id"], hello.cj_journal_id);
    assert_eq!(event["new_journal_id"], changed.cj_journal_id);
    let (_tx, mut original) = host
        .control(Hello {
            connection_id: Uuid::now_v7().to_string(),
            ..hello
        })
        .await;
    accepted(&mut original).await;
}

async fn next_end(stream: &mut Streaming<ControlDown>) -> bool {
    timeout(Duration::from_secs(2), stream.message())
        .await
        .unwrap()
        .unwrap()
        .is_none()
}

async fn accepted_echoes_known_optional_capabilities_only(pool: PgPool) -> TestResult {
    let host = Host::start(pool, timers()).await;
    let connection = Uuid::now_v7();
    let mut hello = host.hello(host.machine.machine_id, connection, StreamKind::Control);
    hello.optional_capabilities = vec![
        "unknown_optional".into(),
        "exec_v1".into(),
        "exec_v1".into(),
    ];
    let (_tx, mut control) = host.control(hello.clone()).await;
    assert_eq!(accepted(&mut control).await.capabilities, ["exec_v1"]);
    assert!(!host.registry.is_reconciled(host.machine.machine_id));
    hello.stream_kind = StreamKind::Data as i32;
    let (_data_tx, mut data) = host.data(hello, &host.machine.token).await;
    assert_eq!(data_accepted(&mut data).await.capabilities, ["exec_v1"]);
    assert!(!host.registry.is_reconciled(host.machine.machine_id));
    Ok(())
}

async fn session_without_exec_v1_is_reconciled_at_accepted(pool: PgPool) -> TestResult {
    let host = Host::start(pool, timers()).await;
    let mut hello = host.hello(host.machine.machine_id, Uuid::now_v7(), StreamKind::Control);
    hello.optional_capabilities = vec!["unknown_optional".into()];
    let (_tx, mut control) = host.control(hello.clone()).await;
    assert!(accepted(&mut control).await.capabilities.is_empty());
    assert!(host.registry.is_reconciled(host.machine.machine_id));
    hello.stream_kind = StreamKind::Data as i32;
    let (_data_tx, mut data) = host.data(hello, &host.machine.token).await;
    assert!(data_accepted(&mut data).await.capabilities.is_empty());
    assert_eq!(
        host.registry.availability(host.machine.machine_id),
        Availability::Available
    );
    assert!(host.registry.is_reconciled(host.machine.machine_id));
    Ok(())
}

async fn accepted_lists_only_journals_the_worker_names(pool: PgPool) -> TestResult {
    let host = Host::start(pool.clone(), timers()).await;
    let named = Uuid::now_v7();
    let missing = Uuid::now_v7();
    let historical = Uuid::now_v7();
    let foreign = Uuid::now_v7();
    let other = machines::add(&pool, host.installation.owner_id, "other").await?;
    for (machine, journal, kind, seq) in [
        (host.machine.machine_id, host.journal, "cj", 3_i64),
        (host.machine.machine_id, named, "sj", 7),
        (host.machine.machine_id, historical, "sj", 12),
        (other.machine_id, foreign, "sj", 99),
    ] {
        sqlx::query("insert into journal_cursors (machine_id, journal_id, kind, committed_seq) values ($1, $2, $3, $4)")
            .bind(machine).bind(journal).bind(kind).bind(seq).execute(&pool).await?;
    }
    let mut hello = host.hello(host.machine.machine_id, Uuid::now_v7(), StreamKind::Control);
    hello.cursors = [named, missing, named, host.journal, foreign]
        .into_iter()
        .map(|id| JournalCursor {
            journal_id: id.to_string(),
            ..Default::default()
        })
        .collect();
    let (_tx, mut control) = host.control(hello.clone()).await;
    let reply = accepted(&mut control).await;
    let mut actual: Vec<_> = reply
        .committed
        .into_iter()
        .map(|c| (Uuid::parse_str(&c.journal_id).unwrap(), c.committed_seq))
        .collect();
    actual.sort_unstable();
    let mut expected = vec![(host.journal, 3), (named, 7), (missing, 0), (foreign, 0)];
    expected.sort_unstable();
    assert_eq!(actual, expected);
    hello.stream_kind = StreamKind::Data as i32;
    let (_data_tx, mut data) = host.data(hello, &host.machine.token).await;
    let mut actual: Vec<_> = data_accepted(&mut data)
        .await
        .committed
        .into_iter()
        .map(|c| (Uuid::parse_str(&c.journal_id).unwrap(), c.committed_seq))
        .collect();
    actual.sort_unstable();
    assert_eq!(actual, expected);
    Ok(())
}

async fn reconcile_report_is_applied_after_earlier_cj_batches(pool: PgPool) -> TestResult {
    let host = Host::start(pool.clone(), timers()).await;
    let conversation = canterlot_hub::testkit::seed_conversation(
        &pool,
        host.installation.owner_id,
        host.machine.machine_id,
    )
    .await;
    let run = canterlot_hub::executions::start(
        &pool,
        host.installation.owner_id,
        conversation,
        Uuid::now_v7(),
    )
    .await?;
    let mut hello = host.hello(host.machine.machine_id, Uuid::now_v7(), StreamKind::Control);
    hello.optional_capabilities = vec!["exec_v1".into()];
    let (tx, mut control) = host.control(hello).await;
    assert_eq!(accepted(&mut control).await.capabilities, ["exec_v1"]);
    assert!(!host.registry.is_reconciled(host.machine.machine_id));
    let mut blocker = pool.begin().await?;
    sqlx::query("select conversation_id from queue_state where conversation_id = $1 for update")
        .bind(conversation)
        .execute(&mut *blocker)
        .await?;
    send(
        &tx,
        ControlUp {
            msg: Some(control_up::Msg::CjRecords(JournalRecords {
                journal_id: host.journal.to_string(),
                records: vec![JournalRecord {
                    seq: 1,
                    body: Some(RecordBody {
                        body: Some(record_body::Body::ExecutionState(ExecutionState {
                            execution_id: run.execution_id.to_string(),
                            generation: run.generation.try_into()?,
                            state: "starting".into(),
                            ..Default::default()
                        })),
                    }),
                }],
            })),
        },
    )
    .await;
    timeout(WAIT, async {
        loop {
            let waiting: bool = sqlx::query_scalar("select exists(select 1 from pg_stat_activity where datname = current_database() and wait_event_type = 'Lock' and query like 'select q.* from queue_state q join executions%')").fetch_one(&pool).await.unwrap();
            if waiting { break; }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }).await?;
    send(
        &tx,
        ControlUp {
            msg: Some(control_up::Msg::ReconcileReport(ReconcileReport::default())),
        },
    )
    .await;
    heartbeat(&tx, &mut control, 91).await;
    let state: String = sqlx::query_scalar("select state from executions where id = $1")
        .bind(run.execution_id)
        .fetch_one(&pool)
        .await?;
    assert_eq!(state, "created");
    blocker.commit().await?;
    assert!(matches!(
        next(&mut control).await.msg,
        Some(control_down::Msg::CjAck(JournalRangeAck {
            up_to_seq: 1,
            ..
        }))
    ));
    timeout(WAIT, async {
        loop {
            let state: String = sqlx::query_scalar("select state from executions where id = $1")
                .bind(run.execution_id)
                .fetch_one(&pool)
                .await
                .unwrap();
            if state == "owner_lost" {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await?;
    let reason: String = sqlx::query_scalar("select payload->>'reason' from events where execution_id = $1 and kind = 'state_divergence'").bind(run.execution_id).fetch_one(&pool).await?;
    assert_eq!(reason, "execution_unknown_to_worker");
    Ok(())
}

fn precheck_request() -> SchedulePrecheck {
    SchedulePrecheck {
        attempt_id: Uuid::now_v7().to_string(),
        workdir: "/tmp".to_owned(),
        command: "true".to_owned(),
        timeout_seconds: 5,
    }
}

fn precheck_reply(attempt_id: &str) -> PrecheckResult {
    PrecheckResult {
        attempt_id: attempt_id.to_owned(),
        outcome: Some(precheck_result::Outcome::Finished(PrecheckFinished {
            exit_code: 0,
            output_tail: String::new(),
            timed_out: false,
        })),
    }
}

/// Замена управляющего потока по gRPC: ожидание предпроверки старой аренды
/// просыпается сразу, чужой ответ со старого соединения нового ожидания не
/// закрывает, а ответ нового потока доходит.
async fn precheck_waiter_follows_the_lease_across_stream_replacement(pool: PgPool) {
    let host = Host::start(
        pool,
        HubTimers {
            handshake: Duration::from_secs(5),
            degraded_after: Duration::from_secs(1),
            unavailable_after: Duration::from_secs(3),
            ..timers()
        },
    )
    .await;
    let machine = host.machine.machine_id;
    let mut changes = host.registry.subscribe_changes();
    let capable = |connection: Uuid| Hello {
        optional_capabilities: vec!["schedule_precheck_v1".to_owned()],
        ..host.hello(machine, connection, StreamKind::Control)
    };
    let old_connection = Uuid::now_v7();
    let (old_tx, mut old) = host.control(capable(old_connection)).await;
    accepted(&mut old).await;
    let first_request = precheck_request();
    let waiting_old = tokio::spawn({
        let registry = host.registry.clone();
        let request = first_request.clone();
        async move {
            registry
                .ask_precheck(machine, request, Duration::from_secs(300))
                .await
        }
    });
    let Some(control_down::Msg::SchedulePrecheck(delivered)) = next(&mut old).await.msg else {
        panic!("the precheck command reaches the first stream");
    };
    assert_eq!(delivered.attempt_id, first_request.attempt_id);
    changed(&mut changes, machine, Availability::Unavailable).await;
    let new_connection = Uuid::now_v7();
    let (new_tx, mut new) = host.control(capable(new_connection)).await;
    accepted(&mut new).await;
    let outcome = timeout(WAIT, waiting_old)
        .await
        .expect("the old waiter wakes when its stream is replaced")
        .unwrap();
    assert_eq!(
        outcome,
        Err(canterlot_hub::session::PrecheckFailure::NoAnswer)
    );
    // Ожидание на новой аренде и «опоздавший» ответ со старого соединения.
    let second_request = precheck_request();
    let mut waiting_new = tokio::spawn({
        let registry = host.registry.clone();
        let request = second_request.clone();
        async move {
            registry
                .ask_precheck(machine, request, Duration::from_secs(300))
                .await
        }
    });
    let Some(control_down::Msg::SchedulePrecheck(delivered)) = next(&mut new).await.msg else {
        panic!("the precheck command reaches the replacement stream");
    };
    assert_eq!(delivered.attempt_id, second_request.attempt_id);
    let _ = old_tx
        .send(ControlUp {
            msg: Some(control_up::Msg::PrecheckResult(precheck_reply(
                &second_request.attempt_id,
            ))),
        })
        .await;
    assert!(
        timeout(Duration::from_millis(300), &mut waiting_new)
            .await
            .is_err(),
        "a reply from the replaced stream does not close the new waiter"
    );
    send(
        &new_tx,
        ControlUp {
            msg: Some(control_up::Msg::PrecheckResult(precheck_reply(
                &second_request.attempt_id,
            ))),
        },
    )
    .await;
    let reply = timeout(WAIT, waiting_new)
        .await
        .expect("the replacement stream answers its own waiter")
        .unwrap()
        .expect("reply delivered");
    assert_eq!(reply.attempt_id, second_request.attempt_id);
}

/// Рукопожатие и допуск: курсоры, токен, отозванный ключ, установка, способности,
/// молчащий поток, вторая личность, замена устаревшей сессии.
/// Перед каждым случаем база возвращается к снимку пустой базы, случай поднимает свой
/// сервер gRPC.
#[tokio::test]
async fn handshake_cases() {
    let pool = canterlot_hub::testkit::db().await;
    Snapshot::take(&pool).await;
    run_cases!(pool.clone(), before = restore;
        cj_batch_for_another_journal_ends_the_stream,
        journal_gap_reconnect_resumes_from_committed_cursor,
        handshake_accepts_and_reports_cursors,
        missing_or_wrong_token_is_unauthenticated,
        revoked_credential_is_rejected,
        installation_mismatch_is_rejected,
        restore_generation_mismatch_is_not_operational,
        unknown_required_capability_is_rejected,
        silent_stream_times_out,
        second_live_identity_is_rejected,
        stale_session_is_replaced,
    );
}

/// Потоки управления и данных: доступность по пульсу, протокол, приём журналов,
/// отказы приёма, TLS, переподключение данных.
/// Перед каждым случаем база возвращается к снимку пустой базы, случай поднимает свой
/// сервер gRPC.
#[tokio::test]
async fn stream_cases() {
    let pool = canterlot_hub::testkit::db().await;
    Snapshot::take(&pool).await;
    run_cases!(pool.clone(), before = restore;
        data_stream_connection_binding_requires_same_machine,
        heartbeat_drives_availability,
        incompatible_protocol_and_wrong_stream_kind_are_rejected,
        journal_ingestion_acks_both_streams,
        control_ingest_refusal_for_revoked_credential_ends_both_streams_unauthenticated,
        data_ingest_refusal_for_revoked_credential_ends_both_streams_unauthenticated,
        tls_rejects_untrusted_ca_and_wrong_name,
        data_reattach_and_control_cancellation_preserve_session_ownership,
    );
}

/// Доставка и сверка: команды без завершения, первое сообщение, смена CJ,
/// способности в ответе, сверка без exec_v1, ожидание предпроверки.
/// Перед каждым случаем база возвращается к снимку пустой базы, случай поднимает свой
/// сервер gRPC.
#[tokio::test]
async fn reconcile_cases() {
    let pool = canterlot_hub::testkit::db().await;
    Snapshot::take(&pool).await;
    run_cases!(pool.clone(), before = restore;
        transport_delivery_and_disconnect_do_not_complete_commands,
        first_message_must_be_hello_on_both_streams,
        changed_cj_is_terminal_local_state_reset,
        accepted_echoes_known_optional_capabilities_only,
        session_without_exec_v1_is_reconciled_at_accepted,
        accepted_lists_only_journals_the_worker_names,
        reconcile_report_is_applied_after_earlier_cj_batches,
        precheck_waiter_follows_the_lease_across_stream_replacement,
    );
}

/// TLS хаба предлагает постквантовую гибридную группу X25519MLKEM768 и сохраняет
/// классический запасной путь X25519 для старых клиентов. Клиент здесь ограничен
/// одной группой: так видно, что сервер её действительно принимает.
#[tokio::test]
async fn tls_negotiates_x25519_mlkem768_and_falls_back_to_x25519() {
    use rustls::{
        NamedGroup,
        crypto::{SupportedKxGroup, aws_lc_rs::kx_group},
        pki_types::{CertificateDer, ServerName, pem::PemObject},
    };

    async fn negotiated(host: &Host, group: &'static dyn SupportedKxGroup) -> NamedGroup {
        let mut provider = rustls::crypto::aws_lc_rs::default_provider();
        provider.kx_groups = vec![group];
        let ca = CertificateDer::pem_slice_iter(host.pki.ca_pem.as_bytes())
            .next()
            .expect("CA PEM")
            .expect("CA DER");
        let mut roots = rustls::RootCertStore::empty();
        roots.add(ca).expect("CA root");
        let mut config = rustls::ClientConfig::builder_with_provider(Arc::new(provider))
            .with_safe_default_protocol_versions()
            .expect("TLS versions")
            .with_root_certificates(roots)
            .with_no_client_auth();
        config.alpn_protocols = vec![b"h2".to_vec()];
        let tcp = tokio::net::TcpStream::connect(host.address).await.unwrap();
        let stream = tokio_rustls::TlsConnector::from(Arc::new(config))
            .connect(ServerName::try_from("localhost".to_owned()).unwrap(), tcp)
            .await
            .expect("TLS handshake");
        stream
            .get_ref()
            .1
            .negotiated_key_exchange_group()
            .expect("negotiated group")
            .name()
    }

    let pool = canterlot_hub::testkit::db().await;
    let host = Host::start(pool, timers()).await;
    assert_eq!(
        negotiated(&host, kx_group::X25519MLKEM768).await,
        NamedGroup::X25519MLKEM768
    );
    assert_eq!(
        negotiated(&host, kx_group::X25519).await,
        NamedGroup::X25519
    );
}

/// Ручная проверка тем же клиентом, что и аудит: `openssl s_client` с постквантовой
/// группой первой должен получить её в ответ. Запуск: `cargo nextest run
/// -p canterlot-hub --test it_sessions --run-ignored ignored-only -E 'test(tls_openssl)'`.
#[tokio::test]
#[ignore = "нужен openssl 3.5+ и вывод s_client, см. doc-комментарий"]
async fn tls_openssl_s_client_reports_post_quantum_group() {
    let pool = canterlot_hub::testkit::db().await;
    let host = Host::start(pool, timers()).await;
    let dir = tempfile::tempdir().unwrap();
    let ca = dir.path().join("ca.pem");
    std::fs::write(&ca, &host.pki.ca_pem).unwrap();
    let output = tokio::process::Command::new("openssl")
        .args([
            "s_client",
            "-connect",
            &format!("127.0.0.1:{}", host.address.port()),
            "-servername",
            "localhost",
            "-CAfile",
            ca.to_str().unwrap(),
            "-groups",
            "X25519MLKEM768:X25519",
            "-tls1_3",
        ])
        .stdin(std::process::Stdio::null())
        .output()
        .await
        .expect("openssl s_client");
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let line = text
        .lines()
        .find(|line| line.contains("Negotiated TLS1.3 group:"))
        .unwrap_or_else(|| panic!("no negotiated group in:\n{text}"));
    assert!(line.contains("X25519MLKEM768"), "unexpected group: {line}");
    eprintln!("{line}");
}
fn readiness_input(
    probe: &GoNativeInputProbe,
    machine: Uuid,
    restore: Uuid,
    conversation: Uuid,
) -> Command {
    let id = || Uuid::now_v7().to_string();
    Command {
        command_id: probe.command_id.clone(),
        execution_id: probe.execution_id.clone(),
        execution_generation: probe.execution_generation,
        dispatch_attempt: probe.dispatch_attempt,
        kind: Some(command::Kind::GoNativeInput(GoNativeInput {
            binding: Some(GoNativeExecutionBinding {
                profile_name: "open-launch".into(),
                harness: "opencode".into(),
                native_profile_id: id(),
                native_revision: id(),
                usage_source: "reader-open".into(),
                source_profile_id: id(),
                source_binding_revision: id(),
                account_revision: 1,
                pair_generation: 1,
                approval_request_id: id(),
                restore_generation: restore.to_string(),
                target_machine_id: machine.to_string(),
                model: "opencode-go/mock-paid".into(),
                pricing: GoPricing::Paid as i32,
            }),
            input: Some(DeliverInput {
                input_id: id(),
                conversation_id: conversation.to_string(),
                content: vec![ContentBlock {
                    block: Some(content_block::Block::Text(TextBlock {
                        text: "Synthetic input".into(),
                    })),
                }],
                ..Default::default()
            }),
        })),
    }
}

#[tokio::test]
async fn readiness_untracked_delivery_never_reaches_control() {
    let pool = canterlot_hub::testkit::db().await;
    let host = Host::start_configured(pool, timers(), |state| {
        state.with_test_go_native_execution(false)
    })
    .await;
    let machine = host.machine.machine_id;
    let (tx, mut control) = host.control(readiness_hello(&host, &READINESS_OFFER)).await;
    assert!(accepted(&mut control).await.capabilities.is_empty());
    let probe = readiness_probe();
    let delivery = GoNativeInputDelivery {
        command: Some(readiness_input(
            &probe,
            machine,
            host.installation.restore_generation,
            Uuid::now_v7(),
        )),
        correlation: Some(probe.clone()),
        offer_id: Uuid::now_v7().to_string(),
    };
    assert!(canterlot_proto::go_native_input_readiness::valid_control_delivery(&delivery));
    let raw = ControlDown {
        msg: Some(control_down::Msg::GoNativeInputDelivery(delivery)),
    };
    let stop = ControlDown {
        msg: Some(control_down::Msg::Command(Command {
            command_id: Uuid::now_v7().to_string(),
            execution_id: probe.execution_id,
            execution_generation: 1,
            dispatch_attempt: 1,
            kind: Some(command::Kind::StopExecution(StopExecution { force: false })),
        })),
    };
    let commands = host.registry.command_sender(machine).unwrap();
    commands.try_send(raw.clone()).unwrap();
    commands.try_send(stop.clone()).unwrap();
    let first = next(&mut control).await;
    let leaked = first == raw;
    assert_eq!(
        if leaked {
            next(&mut control).await
        } else {
            first
        },
        stop
    );
    heartbeat(&tx, &mut control, 3).await;
    assert!(!leaked, "untracked wrapped Input reached Control");
}

#[cfg(feature = "fault-injection")]
#[tokio::test]
async fn readiness_delivery_orders_raw_copies_stop_renewal_and_cancellation() {
    use canterlot_hub::{
        fault_injection::Point,
        session::{
            CAPABILITY_GO_DECLARATIONS_V1, CAPABILITY_GO_NATIVE_CATALOG_V1, ReadinessTarget,
        },
    };
    use canterlot_proto::release::ReleaseGates;
    use sha2::{Digest, Sha256};

    let pool = canterlot_hub::testkit::db().await;
    let host = Host::start_configured(
        pool,
        HubTimers {
            degraded_after: WAIT * 4,
            unavailable_after: WAIT * 8,
            ..timers()
        },
        |state| state.with_test_go_native_execution(true),
    )
    .await;
    let machine = host.machine.machine_id;
    let mut capabilities = READINESS_OFFER.to_vec();
    capabilities.extend([
        CAPABILITY_GO_DECLARATIONS_V1,
        CAPABILITY_GO_NATIVE_CATALOG_V1,
    ]);
    let hello = readiness_hello(&host, &capabilities);
    let connection = Uuid::parse_str(&hello.connection_id).unwrap();
    let (tx, mut control) = host.control(hello.clone()).await;
    let accepted = accepted(&mut control).await;
    let (data_tx, mut data) = host
        .data(
            Hello {
                stream_kind: StreamKind::Data as i32,
                data_incarnation: accepted.data_incarnation,
                ..hello
            },
            &host.machine.token,
        )
        .await;
    data_accepted(&mut data).await;
    let scope = host
        .registry
        .publish_test_readiness_scope(
            host.installation.owner_id,
            machine,
            connection,
            host.installation.restore_generation,
        )
        .await
        .unwrap();
    let target = ReadinessTarget {
        scope,
        conversation: Uuid::now_v7(),
        operation: Uuid::now_v7(),
        execution: Uuid::now_v7(),
        generation: 1,
        command: Uuid::now_v7(),
        attempt: 1,
    };
    let credential = Sha256::digest(host.machine.token.as_bytes());
    use GoNativeInputReadinessStatus as Status;
    use canterlot_hub::session::NativeCommandEnqueueError::{
        InvalidFrame, ReleaseDisabled, StaleScope,
    };
    let mut original = readiness_input(
        &GoNativeInputProbe {
            command_id: target.command.to_string(),
            execution_id: target.execution.to_string(),
            execution_generation: 1,
            dispatch_attempt: 1,
            ..Default::default()
        },
        machine,
        scope.restore,
        target.conversation,
    );
    let Some(command::Kind::GoNativeInput(op)) = &mut original.kind else {
        unreachable!()
    };
    op.input.as_mut().unwrap().content.push(ContentBlock {
        block: Some(content_block::Block::Attachment(AttachmentRef {
            attachment_id: Uuid::now_v7().to_string(),
            name: "mock.txt".into(),
            mime: "text/plain".into(),
            size: 1,
            sha256: "a".repeat(64),
            image: false,
        })),
    });
    let start = |release, command: &Command| {
        host.registry
            .start_test_input_probe(release, target, &credential, command)
    };
    let enabled = ReleaseGates::tests_with_go_native_execution();
    assert!(matches!(
        start(ReleaseGates::tests_without_go_native_execution(), &original),
        Err(ReleaseDisabled)
    ));
    let mut wrong = original.clone();
    let Some(command::Kind::GoNativeInput(op)) = &mut wrong.kind else {
        unreachable!()
    };
    op.binding.as_mut().unwrap().target_machine_id = Uuid::now_v7().to_string();
    assert!(matches!(start(enabled, &wrong), Err(InvalidFrame)));
    let commands = host.registry.command_sender(machine).unwrap();
    let stop = ControlDown {
        msg: Some(control_down::Msg::Command(Command {
            command_id: Uuid::now_v7().to_string(),
            execution_id: original.execution_id.clone(),
            execution_generation: 1,
            dispatch_attempt: 1,
            kind: Some(command::Kind::StopExecution(StopExecution { force: false })),
        })),
    };
    let frame = |delivery| ControlDown {
        msg: Some(control_down::Msg::GoNativeInputDelivery(delivery)),
    };
    let feedback = |delivery: &GoNativeInputDelivery, status: Status| ControlUp {
        msg: Some(control_up::Msg::GoNativeInputReadinessReply(
            GoNativeInputReadinessReply {
                go_native_input_reconcile_v1: None,
                correlation: delivery.correlation.clone(),
                offer_id: delivery.offer_id.clone(),
                status: status as i32,
            },
        )),
    };
    let mut data_tx = Some(data_tx);
    let mut previous: Option<GoNativeInputDelivery> = None;
    let mut successor = None;
    for seq in 1..=4 {
        let pending = successor
            .take()
            .unwrap_or_else(|| start(enabled, &original).unwrap());
        let Some(control_down::Msg::GoNativeInputProbe(probe)) = next(&mut control).await.msg
        else {
            panic!("expected probe")
        };
        assert_eq!(probe.request_id, pending.request_id());
        let delivery = GoNativeInputDelivery {
            command: Some(original.clone()),
            correlation: Some(probe),
            offer_id: Uuid::now_v7().to_string(),
        };
        send(&tx, feedback(&delivery, Status::ProbeReady)).await;
        let ticket = timeout(WAIT, pending.wait()).await.unwrap().unwrap();
        let enqueue = || ticket.enqueue(target.operation, &credential, delivery.clone());
        if let Some(old) = &previous {
            assert_ne!(old.offer_id, delivery.offer_id);
            assert_eq!(old.command, delivery.command);
            send(&tx, feedback(old, Status::DeliveryBusy)).await;
            send(&tx, feedback(old, Status::DeliveryStale)).await;
            heartbeat(&tx, &mut control, seq * 10).await;
        }
        let release = host.faults.pause_next(Point::BeforeCommandSend);
        if seq == 1 {
            assert_eq!(
                ticket.enqueue(Uuid::now_v7(), &credential, delivery.clone()),
                Err(InvalidFrame)
            );
            assert_eq!(
                ticket.enqueue(target.operation, b"wrong", delivery.clone()),
                Err(StaleScope)
            );
            for kind in 0..5 {
                let mut changed = delivery.clone();
                let Some(command::Kind::GoNativeInput(op)) =
                    &mut changed.command.as_mut().unwrap().kind
                else {
                    unreachable!()
                };
                let input = op.input.as_mut().unwrap();
                match kind {
                    0 => {
                        input.content[0].block = Some(content_block::Block::Text(TextBlock {
                            text: "changed".into(),
                        }))
                    }
                    1 => {
                        input.content.pop();
                    }
                    2 => op.binding.as_mut().unwrap().native_revision = Uuid::now_v7().to_string(),
                    3 => input.input_id.clear(),
                    _ => {
                        input.content[0].block = Some(content_block::Block::Text(TextBlock {
                            text: "x".repeat(MAX_MESSAGE_BYTES),
                        }))
                    }
                }
                assert_eq!(
                    ticket.enqueue(target.operation, &credential, changed.clone()),
                    Err(InvalidFrame)
                );
                if kind < 3 {
                    assert!(
                        canterlot_proto::go_native_input_readiness::valid_control_delivery(
                            &changed
                        )
                    );
                    commands.try_send(frame(changed)).unwrap();
                }
            }
            commands.try_send(frame(delivery.clone())).unwrap();
            commands.try_send(stop.clone()).unwrap();
            let release = timeout(WAIT, release).await.unwrap().unwrap();
            enqueue().unwrap();
            assert_eq!(enqueue(), Err(StaleScope));
            commands.try_send(stop.clone()).unwrap();
            drop(ticket);
            release.send(()).unwrap();
            assert_eq!(next(&mut control).await, stop);
            assert_eq!(next(&mut control).await, frame(delivery.clone()));
            assert_eq!(next(&mut control).await, stop);
        } else {
            enqueue().unwrap();
            let release = timeout(WAIT, release).await.unwrap().unwrap();
            if seq == 2 {
                ticket.cancel();
            }
            commands.try_send(stop.clone()).unwrap();
            if seq == 3 {
                // Новая проба стоит после Stop и отзывает уже извлечённый ввод.
                successor = Some(start(enabled, &original).unwrap());
            }
            if seq == 4 {
                drop(data_tx.take());
                assert!(
                    timeout(WAIT, data.message())
                        .await
                        .unwrap()
                        .unwrap()
                        .is_none()
                );
            }
            release.send(()).unwrap();
            assert_eq!(next(&mut control).await, stop);
        }
        if successor.is_none() {
            heartbeat(&tx, &mut control, seq * 10 + 1).await;
        }
        previous = Some(delivery);
    }
}

#[tokio::test]
async fn control_for_180_worker_filters_unnegotiated_frames_before_handoff() {
    use control_down::Msg as Down;
    let pool = canterlot_hub::testkit::db().await;
    let host = Host::start(pool, timers()).await;
    // 1.80.x разрывает соединение на незнакомой просьбе. Имитируем
    // запоздавшие сообщения, минуя проверку у их отправителей.
    let (tx, mut control) = host
        .control(readiness_hello(&host, &["path_probe_v1"]))
        .await;
    assert_eq!(accepted(&mut control).await.capabilities, ["path_probe_v1"]);
    let sender = host
        .registry
        .command_sender(host.machine.machine_id)
        .unwrap();
    let probe = ProbePath {
        request_id: Uuid::now_v7().to_string(),
        path: "/srv/example".into(),
        ..Default::default()
    };
    let command = Command {
        command_id: Uuid::now_v7().to_string(),
        kind: Some(command::Kind::CancelInput(CancelInput::default())),
        ..Default::default()
    };
    for frame in [
        Down::RequestOpencodeCatalog(RequestOpenCodeCatalog {
            request_id: Uuid::now_v7().to_string(),
            ..Default::default()
        }),
        Down::OpencodeCatalogSetting(Default::default()),
        Down::PollLimits(Default::default()),
        Down::LimitsSnapshot(Default::default()),
        Down::SuggestWorkdirs(Default::default()),
        Down::ReadOwner(Default::default()),
        Down::ListClaudeHistories(Default::default()),
        Down::SecretDeliver(Default::default()),
        Down::SchedulePrecheck(Default::default()),
        Down::RunnersAssigned(Default::default()),
        Down::RunnerToken(Default::default()),
        Down::RunnerTokenRefused(Default::default()),
        Down::OwnerJobAccepted(Default::default()),
        Down::OwnerJobRefused(Default::default()),
        Down::WriteOwner(Default::default()),
        Down::ProjectInstructions(Default::default()),
        Down::RequestMcpServers(Default::default()),
        Down::McpConfig(Default::default()),
        Down::RequestOpencodeLogin(Default::default()),
        Down::CancelOpencodeLogin(Default::default()),
        Down::RequestSessionCatalog(Default::default()),
        Down::GoUsagePoll(Default::default()),
        Down::GoLegacySuppression(Default::default()),
        Down::GoLegacyDrain(Default::default()),
        Down::GoNativeInputProbe(Default::default()),
        Down::GoNativeInputDelivery(Default::default()),
        Down::GoNativeInputReconcileRequest(Default::default()),
        Down::ProbePath(probe.clone()),
        Down::Command(command.clone()),
    ] {
        send(&sender, ControlDown { msg: Some(frame) }).await;
    }
    assert!(matches!(next(&mut control).await.msg, Some(Down::ProbePath(seen)) if seen == probe));
    assert!(matches!(next(&mut control).await.msg, Some(Down::Command(seen)) if seen == command));
    heartbeat(&tx, &mut control, 1).await;
}

#[derive(Clone, Default)]
struct Capture(Arc<std::sync::Mutex<Vec<u8>>>);
impl std::io::Write for Capture {
    fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(data);
        Ok(data.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[tokio::test]
async fn control_admission_database_error_has_safe_correlation_site_and_sqlstate() {
    let pool = canterlot_hub::testkit::db().await;
    let host = Host::start(pool.clone(), timers()).await;
    sqlx::raw_sql("create function fail_control_bind() returns trigger language plpgsql as $$
        begin raise exception using message='private-db-value', detail='private-db-detail', errcode='23514', constraint='private-constraint'; end $$;
        create trigger fail_control_bind before update of cj_journal_id on machines
        for each row execute function fail_control_bind();")
        .execute(&pool).await.unwrap();
    let buffer = Capture::default();
    let writer = buffer.clone();
    let _guard = tracing::subscriber::set_default(
        tracing_subscriber::fmt()
            .with_ansi(false)
            .with_writer(move || writer.clone())
            .finish(),
    );
    let hello = readiness_hello(&host, &[]);
    let connection = hello.connection_id.clone();
    let (_tx, mut control) = host.control(hello).await;
    let status = timeout(WAIT, control.message()).await.unwrap().unwrap_err();
    assert_eq!(status.code(), Code::Internal);
    assert!(!format!("{status:?}").contains("private-"));
    let correlation = status
        .metadata()
        .get("x-correlation-id")
        .expect("correlation trailer")
        .to_str()
        .unwrap();
    assert!(!Uuid::parse_str(correlation).unwrap().is_nil());
    let log = String::from_utf8(buffer.0.lock().unwrap().clone()).unwrap();
    assert!(!log.contains("private-"));
    assert!(log.lines().any(|line| line.contains("control_bind_journal")
        && line.contains("23514")
        && line.contains(correlation)
        && line.contains(&connection)));
    assert!(!host.registry.is_reconciled(host.machine.machine_id));
}

async fn lane_error(pool: PgPool, site: &str) {
    let host = Host::start(pool.clone(), timers()).await;
    let buffer = Capture::default();
    let writer = buffer.clone();
    let _guard = tracing::subscriber::set_default(
        tracing_subscriber::fmt()
            .with_ansi(false)
            .with_writer(move || writer.clone())
            .finish(),
    );
    let hello = readiness_hello(&host, &["exec_v1", "pilot_v1"]);
    let connection = hello.connection_id.clone();
    let journal_id = hello.cj_journal_id.clone();
    let (tx, mut control) = host.control(hello).await;
    accepted(&mut control).await;
    let (ddl, msg, code) = match site {
        "control_machine_report_commit" => (
            "create trigger fault before update of reported_at on machines for each row execute function lane_failure()",
            control_up::Msg::MachineReport(MachineReport {
                worker_version: "private-version".into(),
                ..Default::default()
            }),
            "23514",
        ),
        "control_reconcile" => (
            "alter table queue_state rename to private_queue",
            control_up::Msg::ReconcileReport(ReconcileReport::default()),
            "42P01",
        ),
        "control_cj_ingest" => (
            "create trigger fault before insert on journal_cursors for each row execute function lane_failure()",
            control_up::Msg::CjRecords(JournalRecords {
                journal_id,
                records: vec![JournalRecord {
                    seq: 1,
                    body: Some(RecordBody {
                        body: Some(record_body::Body::CommandStored(CommandStored {
                            command_id: Uuid::now_v7().to_string(),
                            ..Default::default()
                        })),
                    }),
                }],
            }),
            "23514",
        ),
        _ => unreachable!(),
    };
    sqlx::raw_sql("create function lane_failure() returns trigger language plpgsql as $$
        begin raise exception using message='private-db-value', detail='private-db-detail', errcode='23514', constraint='private-constraint'; end $$;")
        .execute(&pool).await.unwrap();
    sqlx::raw_sql(ddl).execute(&pool).await.unwrap();
    send(&tx, ControlUp { msg: Some(msg) }).await;
    let status = timeout(WAIT, control.message()).await.unwrap().unwrap_err();
    assert_eq!(status.code(), Code::Internal);
    assert!(!format!("{status:?}").contains("private-"));
    let id = status
        .metadata()
        .get("x-correlation-id")
        .unwrap()
        .to_str()
        .unwrap();
    assert!(!Uuid::parse_str(id).unwrap().is_nil());
    let log = String::from_utf8(buffer.0.lock().unwrap().clone()).unwrap();
    assert!(!log.contains("private-"));
    let matched: Vec<_> = log
        .lines()
        .filter(|l| l.contains(id) && l.contains(&connection))
        .collect();
    assert!(
        matched.iter().any(|l| l.contains(site)),
        "wrong site for {site}"
    );
    assert!(
        matched.iter().any(|l| l.contains(site) && l.contains(code)),
        "missing SQLSTATE for {site}"
    );
    assert!(!host.registry.is_reconciled(host.machine.machine_id));
}

#[tokio::test]
async fn ingest_lane_machine_report_failure() {
    let pool = canterlot_hub::testkit::db().await;
    lane_error(pool, "control_machine_report_commit").await;
}

#[tokio::test]
async fn ingest_lane_reconciliation_failure() {
    let pool = canterlot_hub::testkit::db().await;
    lane_error(pool, "control_reconcile").await;
}

#[tokio::test]
async fn ingest_lane_journal_failure() {
    let pool = canterlot_hub::testkit::db().await;
    lane_error(pool, "control_cj_ingest").await;
}
