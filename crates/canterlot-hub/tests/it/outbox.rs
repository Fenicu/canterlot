use sha2::Digest as _;
use std::time::Duration;

use canterlot_hub::{
    config::HubTimers,
    delivery::{
        dispatch::{GateInputs, dispatch_next},
        submit::{ContentBlock, SubmitInput, SubmittedInput, submit_input},
    },
    executions,
    machines::{self, NewMachine},
    model::ExecutionState,
    outbox,
    session::Availability,
    testkit::{self, TestHub, spawn_test_hub},
};
use canterlot_proto::{limits::MAX_MESSAGE_BYTES, worker::v1::*};
use chrono::Utc;
use serde_json::{Value, json};
use sqlx::PgPool;
use tokio::{sync::mpsc, time::timeout};
use tokio_stream::wrappers::ReceiverStream;
use tonic::{
    Request, Streaming,
    transport::{Certificate, Channel, ClientTlsConfig, Endpoint},
};
use uuid::Uuid;

fn timers() -> HubTimers {
    HubTimers {
        command_stored_receipt: Duration::from_secs(30),
        dispatch_sweep: Duration::from_millis(25),
        ..HubTimers::default()
    }
}

struct Worker {
    control: mpsc::Sender<ControlUp>,
    down: Streaming<ControlDown>,
    data: mpsc::Sender<DataUp>,
    data_down: Streaming<DataDown>,
    journal: Uuid,
    seq: u64,
}

async fn channel(hub: &TestHub) -> Channel {
    Endpoint::from_shared(format!("https://{}", hub.addr))
        .unwrap()
        .tls_config(
            ClientTlsConfig::new()
                .ca_certificate(Certificate::from_pem(&hub.pki.ca_pem))
                .domain_name("localhost"),
        )
        .unwrap()
        .http2_keep_alive_interval(Duration::from_secs(30))
        .keep_alive_timeout(Duration::from_secs(10))
        .connect()
        .await
        .unwrap()
}

fn request<T>(value: T, machine: &NewMachine) -> Request<T> {
    let mut request = Request::new(value);
    let mut token = format!("Bearer {}", machine.token)
        .parse::<tonic::metadata::MetadataValue<_>>()
        .unwrap();
    token.set_sensitive(true);
    request.metadata_mut().insert("authorization", token);
    request
}

impl Worker {
    async fn connect(hub: &TestHub, machine: &NewMachine) -> Self {
        Self::connect_with_journal(hub, machine, Uuid::now_v7()).await
    }

    async fn connect_with_journal(hub: &TestHub, machine: &NewMachine, journal: Uuid) -> Self {
        Self::connect_with_capabilities(hub, machine, journal, &["instructions_v1"]).await
    }

    async fn connect_with_capabilities(
        hub: &TestHub,
        machine: &NewMachine,
        journal: Uuid,
        capabilities: &[&str],
    ) -> Self {
        let hello = Hello {
            installation_id: hub.installation.installation_id.to_string(),
            restore_generation: hub.installation.restore_generation.to_string(),
            machine_id: machine.machine_id.to_string(),
            connection_id: Uuid::now_v7().to_string(),
            cj_journal_id: journal.to_string(),
            boot_id: Uuid::now_v7().to_string(),
            protocol_version: canterlot_hub::grpc::PROTOCOL_VERSION,
            stream_kind: StreamKind::Control as i32,
            optional_capabilities: capabilities.iter().map(|c| (*c).to_owned()).collect(),
            ..Hello::default()
        };
        let (control, rx) = mpsc::channel(8);
        control
            .send(ControlUp {
                msg: Some(control_up::Msg::Hello(hello.clone())),
            })
            .await
            .unwrap();
        let mut client = worker_control_client::WorkerControlClient::new(channel(hub).await)
            .max_decoding_message_size(MAX_MESSAGE_BYTES)
            .max_encoding_message_size(MAX_MESSAGE_BYTES);
        let mut down = client
            .control(request(ReceiverStream::new(rx), machine))
            .await
            .unwrap()
            .into_inner();
        let reply = down.message().await.unwrap().unwrap();
        assert!(matches!(
            reply.msg,
            Some(control_down::Msg::HelloReply(HelloReply {
                result: Some(hello_reply::Result::Accepted(_))
            }))
        ));
        let (data, rx) = mpsc::channel(8);
        data.send(DataUp {
            msg: Some(data_up::Msg::Hello(Hello {
                stream_kind: StreamKind::Data as i32,
                ..hello
            })),
        })
        .await
        .unwrap();
        let mut client = worker_data_client::WorkerDataClient::new(channel(hub).await)
            .max_decoding_message_size(MAX_MESSAGE_BYTES)
            .max_encoding_message_size(MAX_MESSAGE_BYTES);
        let mut data_down = client
            .data(request(ReceiverStream::new(rx), machine))
            .await
            .unwrap()
            .into_inner();
        let reply = data_down.message().await.unwrap().unwrap();
        assert!(matches!(
            reply.msg,
            Some(data_down::Msg::HelloReply(HelloReply {
                result: Some(hello_reply::Result::Accepted(_))
            }))
        ));
        Self {
            control,
            down,
            data,
            data_down,
            journal,
            seq: 0,
        }
    }

    async fn command(&mut self) -> Command {
        let message = timeout(Duration::from_secs(3), self.down.message())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        let Some(control_down::Msg::Command(command)) = message.msg else {
            panic!("expected command")
        };
        command
    }

    /// Ближайший interrupt; переотправленные под нагрузкой команды ввода пропускаются.
    async fn interrupt_command(&mut self) -> Command {
        // Предел щедрый: под нагрузкой станка доставка занимает секунды, а не миллисекунды.
        timeout(Duration::from_secs(30), async {
            loop {
                let message = self.down.message().await.unwrap().unwrap();
                if let Some(control_down::Msg::Command(command)) = message.msg
                    && matches!(command.kind, Some(command::Kind::Interrupt(_)))
                {
                    return command;
                }
            }
        })
        .await
        .expect("the interrupt must reach the worker")
    }

    /// Ближайшая прикладная проба; переотправленные команды пропускаются.
    async fn probe(&mut self) -> ProbePath {
        timeout(Duration::from_secs(3), async {
            loop {
                let message = self
                    .down
                    .message()
                    .await
                    .expect("control stream")
                    .expect("control message");
                match message.msg {
                    Some(control_down::Msg::ProbePath(request)) => return request,
                    Some(control_down::Msg::Command(_)) => {}
                    other => panic!("unexpected message: {other:?}"),
                }
            }
        })
        .await
        .expect("application probe")
    }

    async fn answer_probe(&mut self, request: ProbePath) {
        self.control
            .send(ControlUp {
                msg: Some(control_up::Msg::PathProbe(PathProbe {
                    request_id: request.request_id,
                    outcome: Some(path_probe::Outcome::Missing(PathProbeMissing {})),
                    now_ms: 0,
                })),
            })
            .await
            .unwrap();
    }

    async fn stored(&mut self, command: &Command) {
        self.seq += 1;
        self.control
            .send(ControlUp {
                msg: Some(control_up::Msg::CjRecords(JournalRecords {
                    journal_id: self.journal.to_string(),
                    records: vec![JournalRecord {
                        seq: self.seq,
                        body: Some(RecordBody {
                            body: Some(record_body::Body::CommandStored(CommandStored {
                                machine_time_ms: 0,
                                command_id: command.command_id.clone(),
                                dispatch_attempt: command.dispatch_attempt,
                            })),
                        }),
                    }],
                })),
            })
            .await
            .unwrap();
        timeout(Duration::from_secs(3), async {
            loop {
                let message = self.down.message().await.unwrap().unwrap();
                match message.msg {
                    // Под нагрузкой хаб успевает переотправить команду раньше подтверждения записи.
                    Some(control_down::Msg::Command(resent))
                        if resent.command_id == command.command_id => {}
                    Some(control_down::Msg::CjAck(JournalRangeAck { up_to_seq, .. }))
                        if up_to_seq == self.seq =>
                    {
                        break;
                    }
                    other => panic!("unexpected message: {other:?}"),
                }
            }
        })
        .await
        .unwrap();
    }

    async fn finish(&mut self, command: &Command) {
        let bodies = [
            record_body::Body::InputAccepted(InputAccepted {
                machine_time_ms: 0,
                command_id: command.command_id.clone(),
                dispatch_attempt: command.dispatch_attempt,
                fork_cut: None,
            }),
            record_body::Body::RunFinished(RunFinished {
                execution_id: command.execution_id.clone(),
                input_command_id: command.command_id.clone(),
                ..Default::default()
            }),
        ];
        self.data
            .send(DataUp {
                msg: Some(data_up::Msg::SjRecords(JournalRecords {
                    journal_id: Uuid::now_v7().to_string(),
                    records: bodies
                        .into_iter()
                        .enumerate()
                        .map(|(index, body)| JournalRecord {
                            seq: index as u64 + 1,
                            body: Some(RecordBody { body: Some(body) }),
                        })
                        .collect(),
                })),
            })
            .await
            .unwrap();
        let ack = timeout(Duration::from_secs(3), self.data_down.message())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert!(matches!(
            ack.msg,
            Some(data_down::Msg::SjAck(JournalRangeAck { up_to_seq: 2, .. }))
        ));
    }

    /// Квитанция воркера на interrupt: записи журнала сессии с состояниями.
    async fn interrupt_receipt(&mut self, command: &Command, states: &[InterruptState]) {
        let records: Vec<JournalRecord> = states
            .iter()
            .enumerate()
            .map(|(index, state)| JournalRecord {
                seq: index as u64 + 1,
                body: Some(RecordBody {
                    body: Some(record_body::Body::InterruptStatus(InterruptStatus {
                        command_id: command.command_id.clone(),
                        dispatch_attempt: command.dispatch_attempt,
                        state: *state as i32,
                    })),
                }),
            })
            .collect();
        let last = records.len() as u64;
        self.data
            .send(DataUp {
                msg: Some(data_up::Msg::SjRecords(JournalRecords {
                    journal_id: Uuid::now_v7().to_string(),
                    records,
                })),
            })
            .await
            .unwrap();
        let ack = timeout(Duration::from_secs(3), self.data_down.message())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert!(matches!(
            ack.msg,
            Some(data_down::Msg::SjAck(JournalRangeAck { up_to_seq, .. })) if up_to_seq == last
        ));
    }
}

async fn setup(pool: &PgPool, hub: &TestHub) -> (NewMachine, Uuid) {
    let machine = machines::add(pool, hub.installation.owner_id, "synthetic")
        .await
        .unwrap();
    let conversation =
        testkit::seed_conversation(pool, hub.installation.owner_id, machine.machine_id).await;
    let execution = executions::start(
        pool,
        hub.installation.owner_id,
        conversation,
        Uuid::now_v7(),
    )
    .await
    .unwrap();
    for state in [ExecutionState::Starting, ExecutionState::Running] {
        executions::set_state(pool, execution.execution_id, state, None, Uuid::now_v7())
            .await
            .unwrap();
    }
    sqlx::query(
        "update commands set delivery_state = 'completed', completed_at = now() where id = $1",
    )
    .bind(execution.command_id)
    .execute(pool)
    .await
    .unwrap();
    (machine, conversation)
}

async fn input(pool: &PgPool, hub: &TestHub, conversation_id: Uuid) -> SubmittedInput {
    submit_input(
        pool,
        SubmitInput {
            owner_id: hub.installation.owner_id,
            conversation_id,
            idempotency_key: Uuid::now_v7().to_string(),
            content: vec![ContentBlock::Text {
                text: "synthetic input".into(),
            }],
            received_at: Utc::now(),
            correlation_id: Uuid::now_v7(),
            origin: None,
        },
    )
    .await
    .unwrap()
}

async fn state(pool: &PgPool, command: Uuid) -> (String, String, bool, bool) {
    sqlx::query_as("select c.delivery_state, i.state, c.stored_at is not null, c.completed_at is not null from commands c join inputs i on i.command_id = c.id where c.id = $1")
        .bind(command).fetch_one(pool).await.unwrap()
}

async fn stop(hub: TestHub) {
    hub.shutdown.send(()).unwrap();
    timeout(Duration::from_secs(3), hub.join)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn queued_input_reaches_live_worker_and_becomes_on_machine() {
    let pool = canterlot_hub::testkit::db().await;
    let hub = spawn_test_hub(pool.clone(), timers()).await;
    let (machine, conversation) = setup(&pool, &hub).await;
    let mut worker = Worker::connect(&hub, &machine).await;
    assert_eq!(
        hub.registry.availability(machine.machine_id),
        Availability::Available
    );
    let submitted = input(&pool, &hub, conversation).await;
    let command = worker.command().await;
    assert_eq!(command.command_id, submitted.command_id.to_string());
    assert_eq!(command.dispatch_attempt, 1);
    assert!(
        matches!(command.kind, Some(command::Kind::DeliverInput(ref value)) if value.input_id == submitted.input_id.to_string())
    );
    assert_eq!(
        state(&pool, submitted.command_id).await,
        ("pending".into(), "dispatched".into(), false, false)
    );
    for _ in 0..3 {
        sqlx::query("select pg_notify('canterlot_outbox', $1)")
            .bind(machine.machine_id.to_string())
            .execute(&pool)
            .await
            .unwrap();
    }
    worker.stored(&command).await;
    assert_eq!(
        state(&pool, submitted.command_id).await,
        ("stored_on_machine".into(), "on_machine".into(), true, false)
    );
    assert!(
        timeout(Duration::from_millis(600), worker.down.message())
            .await
            .is_err()
    );
    stop(hub).await;
    assert!(worker.down.message().await.unwrap().is_none());
    assert!(worker.data_down.message().await.unwrap().is_none());
}

#[tokio::test]
async fn nothing_is_sent_to_unavailable_machine() {
    let pool = canterlot_hub::testkit::db().await;
    let hub = spawn_test_hub(
        pool.clone(),
        HubTimers {
            dispatch_sweep: Duration::from_secs(60),
            ..timers()
        },
    )
    .await;
    let (machine, conversation) = setup(&pool, &hub).await;
    let submitted = input(&pool, &hub, conversation).await;
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert_eq!(
        hub.registry.availability(machine.machine_id),
        Availability::Unavailable
    );
    assert_eq!(
        state(&pool, submitted.command_id).await,
        ("held".into(), "queued".into(), false, false)
    );
    let mut worker = Worker::connect(&hub, &machine).await;
    let command = worker.command().await;
    assert_eq!(command.command_id, submitted.command_id.to_string());
    worker.stored(&command).await;
    stop(hub).await;
}

#[tokio::test]
async fn submit_and_committed_receipts_trigger_without_waiting_for_sweep() {
    let pool = canterlot_hub::testkit::db().await;
    let hub = spawn_test_hub(
        pool.clone(),
        HubTimers {
            dispatch_sweep: Duration::from_secs(60),
            ..timers()
        },
    )
    .await;
    let (machine, conversation) = setup(&pool, &hub).await;
    let mut worker = Worker::connect(&hub, &machine).await;
    let submit = || SubmitInput {
        owner_id: hub.installation.owner_id,
        conversation_id: conversation,
        idempotency_key: Uuid::now_v7().to_string(),
        content: vec![ContentBlock::Text {
            text: "synthetic input".into(),
        }],
        received_at: Utc::now(),
        correlation_id: Uuid::now_v7(),
        origin: None,
    };
    let first = hub.dispatcher.submit_input(&pool, submit()).await.unwrap();
    let command = worker.command().await;
    assert_eq!(command.command_id, first.command_id.to_string());
    worker.stored(&command).await;
    let second = hub.dispatcher.submit_input(&pool, submit()).await.unwrap();
    assert!(
        timeout(Duration::from_millis(50), worker.down.message())
            .await
            .is_err()
    );
    worker.finish(&command).await;
    let next = worker.command().await;
    assert_eq!(next.command_id, second.command_id.to_string());
    assert_eq!(state(&pool, first.command_id).await.1, "accepted");
    worker.stored(&next).await;
    stop(hub).await;
}

#[tokio::test]
async fn pending_commands_are_sent_in_created_at_order() {
    let pool = canterlot_hub::testkit::db().await;
    let hub = spawn_test_hub(
        pool.clone(),
        HubTimers {
            command_stored_receipt: Duration::from_secs(30),
            ..timers()
        },
    )
    .await;
    let (machine, conversation) = setup(&pool, &hub).await;
    let start: Uuid = sqlx::query_scalar("update commands set delivery_state = 'pending', completed_at = null, created_at = now() - interval '2 hours' where conversation_id = $1 returning id")
        .bind(conversation).fetch_one(&pool).await.unwrap();
    let interrupt = Uuid::now_v7();
    sqlx::query("insert into commands (id, machine_id, conversation_id, execution_id, execution_generation, kind, payload, delivery_state, created_at) select $1, machine_id, conversation_id, execution_id, execution_generation, 'interrupt', '{}', 'pending', now() - interval '1 hour' from commands where id = $2")
        .bind(interrupt).bind(start).execute(&pool).await.unwrap();
    let submitted = input(&pool, &hub, conversation).await;
    dispatch_next(
        &pool,
        conversation,
        GateInputs {
            machine_available: true,
            machine_reconciled: true,
            session_capabilities: vec!["pilot_v1".into()],
        },
        Uuid::now_v7(),
    )
    .await
    .unwrap();
    let mut worker = Worker::connect(&hub, &machine).await;
    let first = worker.command().await;
    let second = worker.command().await;
    let third = worker.command().await;
    assert_eq!(
        [
            first.command_id.as_str(),
            second.command_id.as_str(),
            third.command_id.as_str()
        ],
        [
            start.to_string(),
            interrupt.to_string(),
            submitted.command_id.to_string()
        ]
    );
    for command in [&first, &second, &third] {
        worker.stored(command).await;
    }
    stop(hub).await;
}

fn command_row(kind: &str, payload: Value) -> canterlot_hub::outbox::CommandRow {
    canterlot_hub::outbox::CommandRow {
        id: Uuid::now_v7(),
        machine_id: Uuid::now_v7(),
        conversation_id: Some(Uuid::now_v7()),
        execution_id: Some(Uuid::now_v7()),
        execution_generation: Some(1),
        kind: kind.into(),
        payload,
        dispatch_attempt: 1,
    }
}

#[test]
fn to_proto_maps_all_command_variants_and_rejects_unknown_kinds() {
    use canterlot_hub::outbox::{OutboxError, to_proto};
    let target = Uuid::now_v7();
    let cases = [
        (
            "deliver_input",
            json!({"input_id": Uuid::now_v7(), "conversation_id": Uuid::now_v7(), "content": [{"type":"text", "text":"synthetic"}]}),
        ),
        (
            "start_execution",
            json!({"harness":"synthetic", "workdir":"/tmp/w", "native_conversation_id":"native"}),
        ),
        (
            "cancel_input",
            json!({"target_command_id":target, "target_dispatch_attempt":7}),
        ),
        (
            "withdraw_input",
            json!({"target_command_id":target, "target_dispatch_attempt":7}),
        ),
        ("interrupt", json!({})),
        ("compact_session", json!({})),
        (
            "steer_input",
            json!({"input_id": Uuid::now_v7(), "conversation_id": Uuid::now_v7(), "content": [{"type":"text", "text":"steered"}], "expected_running_command_id": target}),
        ),
        ("stop_execution", json!({"force":true})),
        ("resolve_owner_lost", json!({})),
    ];
    for (kind, payload) in cases {
        let row = command_row(kind, payload);
        let command = to_proto(&row).unwrap();
        assert_eq!(command.command_id, row.id.to_string());
        assert_eq!(command.execution_id, row.execution_id.unwrap().to_string());
        assert_eq!(command.execution_generation, 1);
        assert_eq!(command.dispatch_attempt, 1);
        match command.kind.unwrap() {
            command::Kind::ResolveOwnerLost(_) => {}
            command::Kind::SteerInput(value) => {
                assert_eq!(value.content.len(), 1);
                assert_eq!(value.expected_running_command_id, target.to_string());
            }
            command::Kind::DeliverInput(value) => assert_eq!(value.content.len(), 1),
            command::Kind::StartExecution(value) => {
                assert_eq!(
                    value.conversation_id,
                    row.conversation_id.unwrap().to_string()
                );
                assert_eq!(value.native_conversation_id, "native");
                assert_eq!(value.harness, "synthetic");
                assert_eq!(value.workdir, "/tmp/w");
            }
            command::Kind::CancelInput(value) => {
                assert_eq!(value.target_command_id, target.to_string());
                assert_eq!(value.target_dispatch_attempt, 7);
            }
            command::Kind::WithdrawInput(value) => {
                assert_eq!(value.target_command_id, target.to_string());
                assert_eq!(value.target_dispatch_attempt, 7);
            }
            command::Kind::Interrupt(_) => assert_eq!(kind, "interrupt"),
            command::Kind::CompactSession(_) => assert_eq!(kind, "compact_session"),
            command::Kind::StopExecution(value) => assert!(value.force),
            command::Kind::DeliverDecision(_) => panic!("unexpected decision command"),
            command::Kind::RemoveWorktree(_) => panic!("unexpected worktree command"),
            command::Kind::RevokeSecret(_) => panic!("unexpected secret command"),
            command::Kind::ForgetConversation(_) => panic!("unexpected forget command"),
            command::Kind::GoalCommand(_) => assert_eq!(kind, "goal_command"),
            command::Kind::StartInPlaceJob(_) | command::Kind::CancelInPlaceJob(_) => {
                panic!("unexpected in-place job command")
            }
            command::Kind::StageSource(_)
            | command::Kind::CollectOutputs(_)
            | command::Kind::CleanupSource(_)
            | command::Kind::OwnerJobFinished(_)
            | command::Kind::AttachRunner(_) => panic!("unexpected carrier command"),
            command::Kind::GuardedStart(_) | command::Kind::GuardedInput(_) => {
                panic!("unexpected guarded command")
            }
            command::Kind::GoStart(_) | command::Kind::GoInput(_) | command::Kind::GoSteer(_) => {
                panic!("unexpected named go command")
            }
            command::Kind::GoNativeStart(_)
            | command::Kind::GoNativeInput(_)
            | command::Kind::GoNativeSteer(_)
            | command::Kind::GoNativeCompact(_) => panic!("unexpected native go command"),
        }
    }
    assert!(matches!(
        to_proto(&command_row("unknown", json!({}))),
        Err(OutboxError::InvalidCommand)
    ));
}

#[test]
fn to_proto_checks_utf8_metadata_and_control_envelope_limits() {
    use canterlot_hub::outbox::{OutboxError, to_proto};
    use prost::Message;
    let row = |content| {
        command_row(
            "deliver_input",
            json!({
                "input_id":Uuid::now_v7(), "conversation_id":Uuid::now_v7(), "content":content,
            }),
        )
    };
    assert!(to_proto(&row(json!([{"type":"text", "text":"я".repeat(131_072)}]))).is_ok());
    assert!(matches!(
        to_proto(&row(json!([{"type":"text", "text":"я".repeat(131_073)}]))),
        Err(OutboxError::ResourceLimit)
    ));
    assert!(matches!(
        to_proto(&row(json!(vec![json!({"type":"text", "text":""}); 20_000]))),
        Err(OutboxError::ResourceLimit)
    ));
    let mut start = command_row(
        "start_execution",
        json!({"harness":"synthetic", "workdir":"/tmp/w"}),
    );
    let mut command = to_proto(&start).unwrap();
    let Some(command::Kind::StartExecution(payload)) = command.kind.as_mut() else {
        unreachable!()
    };
    payload.native_conversation_id = "x".repeat(MAX_MESSAGE_BYTES - 256);
    let mut padding = MAX_MESSAGE_BYTES - command.encoded_len();
    if let Some(command::Kind::StartExecution(payload)) = command.kind.as_mut() {
        payload
            .native_conversation_id
            .push_str(&"x".repeat(padding));
    }
    padding = command.encoded_len();
    assert_eq!(padding, MAX_MESSAGE_BYTES);
    if let Some(command::Kind::StartExecution(payload)) = command.kind {
        start.payload["native_conversation_id"] = json!(payload.native_conversation_id);
    }
    assert!(matches!(to_proto(&start), Err(OutboxError::ResourceLimit)));
}

#[tokio::test]
async fn missing_receipt_resends_once_then_restarts_session() {
    let pool = canterlot_hub::testkit::db().await;
    let hub = spawn_test_hub(
        pool.clone(),
        HubTimers {
            command_stored_receipt: Duration::from_millis(250),
            ..timers()
        },
    )
    .await;
    let (machine, conversation) = setup(&pool, &hub).await;
    let mut worker = Worker::connect(&hub, &machine).await;
    let submitted = input(&pool, &hub, conversation).await;
    let first = worker.command().await;
    assert!(
        timeout(Duration::from_millis(75), worker.down.message())
            .await
            .is_err()
    );
    let second = worker.command().await;
    assert_eq!(first, second);
    assert!(
        timeout(Duration::from_millis(75), worker.down.message())
            .await
            .is_err()
    );
    let ended = timeout(Duration::from_secs(3), worker.down.message())
        .await
        .unwrap()
        .unwrap();
    assert!(ended.is_none(), "a third command must never be sent");
    assert!(
        timeout(Duration::from_secs(1), worker.data_down.message())
            .await
            .unwrap()
            .unwrap()
            .is_none()
    );
    assert_eq!(
        hub.registry.availability(machine.machine_id),
        Availability::Unavailable
    );
    assert_eq!(
        state(&pool, submitted.command_id).await,
        ("pending".into(), "dispatched".into(), false, false)
    );
    // Короткий срок квитанции нужен только до рестарта сеанса: подтверждение записи проверяем на обычном.
    stop(hub).await;
    let hub = spawn_test_hub(pool.clone(), timers()).await;
    let mut reconnected = Worker::connect_with_journal(&hub, &machine, worker.journal).await;
    let replay = reconnected.command().await;
    assert_eq!(replay, first);
    reconnected.stored(&replay).await;
    stop(hub).await;
}

#[tokio::test]
async fn oversize_command_is_rejected_not_sent() {
    let pool = canterlot_hub::testkit::db().await;
    let hub = spawn_test_hub(pool.clone(), timers()).await;
    let (machine, conversation) = setup(&pool, &hub).await;
    let submitted = input(&pool, &hub, conversation).await;
    // Выдача собирает команду из ввода, поэтому велик должен быть и он.
    for sql in [
        "update inputs set content = $2 where command_id = $1",
        "update commands set payload = jsonb_set(payload, '{content}', $2) where id = $1",
    ] {
        sqlx::query(sql)
            .bind(submitted.command_id)
            .bind(json!([{"type":"text", "text":"x".repeat(262_145)}]))
            .execute(&pool)
            .await
            .unwrap();
    }
    let mut worker = Worker::connect(&hub, &machine).await;
    timeout(Duration::from_secs(3), async {
        loop {
            if state(&pool, submitted.command_id).await.0 == "completed" {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(
        state(&pool, submitted.command_id).await,
        ("completed".into(), "rejected".into(), false, true)
    );
    let (result, reason, slot): (Value, String, String) = sqlx::query_as("select c.result, i.reject_reason, q.run_slot from commands c join inputs i on i.command_id = c.id join queue_state q on q.conversation_id = c.conversation_id where c.id = $1")
        .bind(submitted.command_id).fetch_one(&pool).await.unwrap();
    assert_eq!(result, json!({"rejected":"resource_limit"}));
    assert_eq!(reason, "resource_limit");
    assert_eq!(slot, "free");
    assert!(
        timeout(Duration::from_millis(100), worker.down.message())
            .await
            .is_err()
    );
    stop(hub).await;
}

#[tokio::test]
async fn restart_redelivers_pending_commands() {
    let pool = canterlot_hub::testkit::db().await;
    let hub = spawn_test_hub(pool.clone(), timers()).await;
    let (machine, conversation) = setup(&pool, &hub).await;
    let submitted = input(&pool, &hub, conversation).await;
    dispatch_next(
        &pool,
        conversation,
        GateInputs {
            machine_available: true,
            machine_reconciled: true,
            session_capabilities: vec!["pilot_v1".into()],
        },
        Uuid::now_v7(),
    )
    .await
    .unwrap();
    assert_eq!(state(&pool, submitted.command_id).await.0, "pending");
    let installation = hub.installation;
    stop(hub).await;
    let hub = spawn_test_hub(pool.clone(), timers()).await;
    assert_eq!(hub.installation, installation);
    let mut worker = Worker::connect(&hub, &machine).await;
    let command = worker.command().await;
    assert_eq!(command.command_id, submitted.command_id.to_string());
    worker.stored(&command).await;
    assert!(
        timeout(Duration::from_millis(600), worker.down.message())
            .await
            .is_err()
    );
    assert_eq!(state(&pool, submitted.command_id).await.1, "on_machine");
    stop(hub).await;
}

#[tokio::test]
async fn live_revocation_closes_both_streams_and_blocks_delivery_and_ingest() {
    let pool = canterlot_hub::testkit::db().await;
    use canterlot_hub::grpc::Ingest as _;
    let hub = spawn_test_hub(pool.clone(), timers()).await;
    let (machine, conversation) = setup(&pool, &hub).await;
    let mut worker = Worker::connect(&hub, &machine).await;
    assert!(machines::revoke(&pool, machine.machine_id).await.unwrap());
    let submitted = input(&pool, &hub, conversation).await;
    let batch = JournalRecords {
        journal_id: worker.journal.to_string(),
        records: vec![JournalRecord {
            seq: 1,
            body: Some(RecordBody {
                body: Some(record_body::Body::CommandStored(CommandStored {
                    machine_time_ms: 0,
                    command_id: submitted.command_id.to_string(),
                    dispatch_attempt: 1,
                })),
            }),
        }],
    };
    let ingest = canterlot_hub::ingest::Ingest::new(pool.clone());
    let error = ingest
        .cj_records(
            machine.machine_id,
            &sha2::Sha256::digest(machine.token.as_bytes()),
            batch.clone(),
        )
        .await
        .unwrap_err();
    assert_eq!(error.code(), tonic::Code::Unauthenticated);
    assert_eq!(error.message(), "credential_revoked");
    // Проверяем сетевой путь, даже если уведомление уже закрыло входную очередь.
    let _ = worker
        .control
        .send(ControlUp {
            msg: Some(control_up::Msg::CjRecords(batch)),
        })
        .await;
    let (control, data) = timeout(Duration::from_secs(2), async {
        tokio::join!(worker.down.message(), worker.data_down.message())
    })
    .await
    .unwrap();
    assert_eq!(control.unwrap_err().code(), tonic::Code::Unauthenticated);
    assert_eq!(data.unwrap_err().code(), tonic::Code::Unauthenticated);
    assert!(hub.registry.session_info(machine.machine_id).is_none());
    assert_eq!(
        hub.registry.availability(machine.machine_id),
        Availability::Unavailable
    );
    let stored: bool =
        sqlx::query_scalar("select stored_at is not null from commands where id = $1")
            .bind(submitted.command_id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert!(!stored);
    let cursors: i64 = sqlx::query_scalar("select count(*) from journal_cursors")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(cursors, 0);
    stop(hub).await;
}

#[tokio::test]
async fn degraded_outbox_resends_past_older_unsent_row_without_spinning() {
    let pool = canterlot_hub::testkit::db().await;
    use std::sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    };
    let queries = Arc::new(AtomicU64::new(0));
    let count = queries.clone();
    let measured = sqlx::postgres::PgPoolOptions::new()
        .max_connections(8)
        .before_acquire(move |_, _| {
            count.fetch_add(1, Ordering::Relaxed);
            Box::pin(async { Ok(true) })
        })
        .connect_with((*pool.connect_options()).clone())
        .await
        .unwrap();
    let hub = spawn_test_hub(
        measured,
        HubTimers {
            command_stored_receipt: Duration::from_millis(500),
            dispatch_sweep: Duration::from_millis(50),
            ..timers()
        },
    )
    .await;
    let (machine, conversation) = setup(&pool, &hub).await;
    let mut worker = Worker::connect(&hub, &machine).await;
    input(&pool, &hub, conversation).await;
    let command = worker.command().await;
    drop(worker.data_down);
    drop(worker.data);
    timeout(Duration::from_secs(2), async {
        while hub.registry.availability(machine.machine_id) != Availability::Degraded {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    let older = Uuid::now_v7();
    sqlx::query("insert into commands (id, machine_id, conversation_id, execution_id, execution_generation, kind, payload, delivery_state, created_at) select $1, machine_id, conversation_id, execution_id, execution_generation, 'interrupt', '{}', 'pending', created_at - interval '1 hour' from commands where id = $2")
        .bind(older).bind(Uuid::parse_str(&command.command_id).unwrap()).execute(&pool).await.unwrap();
    let before = queries.load(Ordering::Relaxed);
    // Повтор приходит после срока квитанции: ждём его по событию, а окно подсчёта обращений
    // к базе измеряем тем же отрезком. Фиксированные 650 мс и 100 мс под нагрузкой
    // расходились с моментом повтора.
    let message = timeout(Duration::from_secs(10), worker.down.message())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    let calls = queries.load(Ordering::Relaxed) - before;
    eprintln!("outbox_database_acquires={calls}");
    // Замер без пробуксовки: ~75 обращений за 650 мс; цикл без паузы между обращениями их на порядок больше.
    // Потолок с запасом на задержку повтора под нагрузкой: считаем до события, а не за окно.
    assert!(calls < 1000, "database acquire count: {calls}");
    assert!(matches!(message.msg, Some(control_down::Msg::Command(value)) if value == command));
    assert!(
        timeout(Duration::from_secs(2), worker.down.message())
            .await
            .unwrap()
            .unwrap()
            .is_none()
    );
    stop(hub).await;
}

#[tokio::test]
async fn app_probe_timeout_disconnects_a_worker_that_stops_answering() {
    let pool = canterlot_hub::testkit::db().await;
    let hub = spawn_test_hub(
        pool.clone(),
        HubTimers {
            command_stored_receipt: Duration::from_millis(100),
            dispatch_sweep: Duration::from_millis(25),
            app_probe_timeout: Duration::from_millis(300),
            app_probe_interval: Duration::from_secs(30),
            ..timers()
        },
    )
    .await;
    let (machine, conversation) = setup(&pool, &hub).await;
    let mut worker = Worker::connect_with_capabilities(
        &hub,
        &machine,
        Uuid::now_v7(),
        &["instructions_v1", "path_probe_v1"],
    )
    .await;
    let submitted = input(&pool, &hub, conversation).await;
    let command = worker.command().await;
    assert_eq!(command.command_id, submitted.command_id.to_string());
    // Квитанции нет, но и пробу воркер оставляет без ответа.
    let _probe = worker.probe().await;
    timeout(Duration::from_secs(3), async {
        while let Ok(Some(_)) = worker.down.message().await {}
    })
    .await
    .expect("the hub disconnects a silent control stream");
    assert_eq!(
        hub.registry.availability(machine.machine_id),
        Availability::Unavailable
    );
    // Обычная доставка не изменилась: команда всё ещё ждёт квитанции.
    assert_eq!(
        state(&pool, submitted.command_id).await,
        ("pending".into(), "dispatched".into(), false, false)
    );
    stop(hub).await;
}

#[tokio::test]
async fn a_live_probe_keeps_a_slow_worker_connected_and_is_rate_limited() {
    let pool = canterlot_hub::testkit::db().await;
    let hub = spawn_test_hub(
        pool.clone(),
        HubTimers {
            command_stored_receipt: Duration::from_millis(75),
            dispatch_sweep: Duration::from_millis(20),
            app_probe_timeout: Duration::from_millis(300),
            app_probe_interval: Duration::from_secs(30),
            ..timers()
        },
    )
    .await;
    let (machine, conversation) = setup(&pool, &hub).await;
    let mut worker = Worker::connect_with_capabilities(
        &hub,
        &machine,
        Uuid::now_v7(),
        &["instructions_v1", "path_probe_v1"],
    )
    .await;
    let submitted = input(&pool, &hub, conversation).await;
    let command = worker.command().await;
    assert_eq!(command.command_id, submitted.command_id.to_string());

    let deadline = tokio::time::Instant::now() + Duration::from_millis(700);
    let mut probes = 0;
    loop {
        tokio::select! {
            _ = tokio::time::sleep_until(deadline) => break,
            message = worker.down.message() => match message {
                Ok(Some(message)) => match message.msg {
                    Some(control_down::Msg::Command(_)) => {}
                    Some(control_down::Msg::ProbePath(request)) => {
                        probes += 1;
                        worker.answer_probe(request).await;
                    }
                    other => panic!("unexpected message: {other:?}"),
                },
                Ok(None) | Err(_) => panic!("a live probe must keep the control stream connected"),
            },
        }
    }
    assert_eq!(
        probes, 1,
        "at most one application probe per machine per interval"
    );
    assert_eq!(
        hub.registry.availability(machine.machine_id),
        Availability::Available
    );
    // Медленная команда остаётся в обычном повторе, без разрыва сеанса.
    assert_eq!(
        state(&pool, submitted.command_id).await,
        ("pending".into(), "dispatched".into(), false, false)
    );
    stop(hub).await;
}

#[derive(Clone)]
struct LogBuffer(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);

impl std::io::Write for LogBuffer {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for LogBuffer {
    type Writer = Self;
    fn make_writer(&'a self) -> Self {
        self.clone()
    }
}

#[tokio::test]
async fn diagnostics_cover_sessions_ingest_resend_and_restart_without_secrets() {
    let pool = canterlot_hub::testkit::db().await;
    let buffer = LogBuffer(Default::default());
    tracing::subscriber::set_global_default(
        tracing_subscriber::fmt()
            .with_ansi(false)
            .with_writer(buffer.clone())
            .finish(),
    )
    .unwrap();
    let hub = spawn_test_hub(
        pool.clone(),
        HubTimers {
            command_stored_receipt: Duration::from_millis(250),
            ..timers()
        },
    )
    .await;
    let (machine, conversation) = setup(&pool, &hub).await;
    let mut worker = Worker::connect(&hub, &machine).await;
    let submitted = input(&pool, &hub, conversation).await;
    let command = worker.command().await;
    assert_eq!(worker.command().await, command);
    assert!(
        timeout(Duration::from_secs(2), worker.down.message())
            .await
            .unwrap()
            .unwrap()
            .is_none()
    );
    // Первый обрыв квитанции — пережитый транзиент: восстановление уже
    // состоялось рестартом сеанса, поэтому это не WARN для стража выката.
    let first_restart = String::from_utf8(buffer.0.lock().unwrap().clone()).unwrap();
    let restart_line = first_restart
        .lines()
        .find(|line| {
            line.contains("command receipt timeout") && line.contains("kind=\"outbox_restart\"")
        })
        .expect("the first receipt timeout is logged");
    assert!(
        restart_line.contains(" INFO "),
        "the first receipt timeout must be logged at INFO: {restart_line}"
    );
    assert!(
        !restart_line.contains(" WARN "),
        "the first receipt timeout must not become a WARN: {restart_line}"
    );
    // Повтор того же обрыва уже не транзиент: рестарт сеанса не помог,
    // доставка той же команды застряла. Это остаётся WARN.
    let journal = worker.journal;
    drop(worker);
    let mut worker = Worker::connect_with_journal(&hub, &machine, journal).await;
    let replay = worker.command().await;
    assert_eq!(replay.command_id, command.command_id);
    assert_eq!(worker.command().await, replay);
    assert!(
        timeout(Duration::from_secs(2), worker.down.message())
            .await
            .unwrap()
            .unwrap()
            .is_none()
    );
    let repeated = String::from_utf8(buffer.0.lock().unwrap().clone()).unwrap();
    let repeated_line = repeated
        .lines()
        .find(|line| {
            line.contains("command receipt timeout repeats")
                && line.contains("kind=\"outbox_restart\"")
        })
        .expect("a repeated receipt timeout is logged");
    assert!(
        repeated_line.contains(" WARN "),
        "a repeated receipt timeout must be logged at WARN: {repeated_line}"
    );
    assert!(
        repeated_line.contains("restarts=2"),
        "the repeat counts restarts: {repeated_line}"
    );
    let ingest = canterlot_hub::ingest::Ingest::new(pool.clone());
    let journal = Uuid::now_v7();
    assert!(
        ingest
            .apply_batch(
                machine.machine_id,
                &sha2::Sha256::digest(machine.token.as_bytes()),
                canterlot_hub::ingest::JournalKind::Cj,
                &JournalRecords {
                    journal_id: journal.to_string(),
                    records: vec![JournalRecord { seq: 1, body: None }],
                }
            )
            .await
            .is_err()
    );
    // Другой data_dir с тем же credential должен дать диагностируемый отказ.
    let hello = Hello {
        installation_id: Uuid::now_v7().to_string(),
        restore_generation: hub.installation.restore_generation.to_string(),
        machine_id: machine.machine_id.to_string(),
        connection_id: Uuid::now_v7().to_string(),
        cj_journal_id: Uuid::now_v7().to_string(),
        boot_id: Uuid::now_v7().to_string(),
        protocol_version: canterlot_hub::grpc::PROTOCOL_VERSION,
        stream_kind: StreamKind::Control as i32,
        ..Default::default()
    };
    let (tx, rx) = mpsc::channel(1);
    tx.send(ControlUp {
        msg: Some(control_up::Msg::Hello(hello)),
    })
    .await
    .unwrap();
    let mut client = worker_control_client::WorkerControlClient::new(channel(&hub).await);
    let mut rejected = client
        .control(request(ReceiverStream::new(rx), &machine))
        .await
        .unwrap()
        .into_inner();
    assert!(matches!(
        rejected.message().await.unwrap().unwrap().msg,
        Some(control_down::Msg::HelloReply(HelloReply {
            result: Some(hello_reply::Result::Rejected(_))
        }))
    ));
    stop(hub).await;
    let logs = String::from_utf8(buffer.0.lock().unwrap().clone()).unwrap();
    for kind in [
        "session_accepted",
        "session_rejected",
        "session_closed",
        "unknown_record",
        "outbox_resend",
        "outbox_restart",
    ] {
        assert!(logs.contains(kind), "missing diagnostic: {kind}");
    }
    for field in [
        "machine_id=",
        "connection_id=",
        "journal_id=",
        "command_id=",
    ] {
        assert!(logs.contains(field));
    }
    assert!(logs.contains(&submitted.command_id.to_string()));
    assert!(logs.contains(&journal.to_string()));
    for secret in [
        &machine.token,
        "synthetic input",
        "postgres://",
        "postgresql://",
    ] {
        assert!(!logs.contains(secret));
    }
}

#[tokio::test]
async fn revoked_outbox_backstop_blocks_pending_command_before_notification() {
    let pool = canterlot_hub::testkit::db().await;
    let hub = spawn_test_hub(pool.clone(), timers()).await;
    let (machine, conversation) = setup(&pool, &hub).await;
    let mut worker = Worker::connect(&hub, &machine).await;
    sqlx::query(
        "update machine_credentials set revoked_at = clock_timestamp() where machine_id = $1",
    )
    .bind(machine.machine_id)
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query("insert into machine_credentials (machine_id, token_sha256) values ($1, $2)")
        .bind(machine.machine_id)
        .bind(vec![42_u8; 32])
        .execute(&pool)
        .await
        .unwrap();
    let submitted = input(&pool, &hub, conversation).await;
    dispatch_next(
        &pool,
        conversation,
        GateInputs {
            machine_available: true,
            machine_reconciled: true,
            session_capabilities: vec!["pilot_v1".into()],
        },
        Uuid::now_v7(),
    )
    .await
    .unwrap();
    if let Ok(result) = timeout(Duration::from_millis(300), worker.down.message()).await {
        assert_eq!(result.unwrap_err().code(), tonic::Code::Unauthenticated);
    }
    assert_eq!(state(&pool, submitted.command_id).await.0, "pending");
    stop(hub).await;
}

#[test]
fn settings_are_withheld_if_reconnected_session_lacks_pilot_v1() {
    let row = canterlot_hub::outbox::CommandRow {
        id: Uuid::now_v7(),
        machine_id: Uuid::now_v7(),
        conversation_id: Some(Uuid::now_v7()),
        execution_id: Some(Uuid::now_v7()),
        execution_generation: Some(1),
        kind: "deliver_input".into(),
        payload: json!({"input_id":Uuid::now_v7(),"conversation_id":Uuid::now_v7(),"content":[{"type":"text","text":"text"}],"settings":{"effort":"low"},"settings_rev":1}),
        dispatch_attempt: 1,
    };
    let registry = canterlot_hub::session::Registry::new(Default::default());
    assert!(matches!(
        canterlot_hub::outbox::to_proto_for_session(&row, &registry),
        Err(canterlot_hub::outbox::OutboxError::CapabilityMissing)
    ));
}

#[test]
fn deliver_input_carries_merge_branches_from_the_payload() {
    use canterlot_hub::outbox::to_proto;
    let row = command_row(
        "deliver_input",
        json!({"input_id":Uuid::now_v7(),"conversation_id":Uuid::now_v7(),
               "content":[{"type":"text","text":"text"}],"settings":null,"settings_rev":null,
               "merge_branches":["canterlot/00000001"]}),
    );
    let Some(command::Kind::DeliverInput(input)) = to_proto(&row).unwrap().kind else {
        panic!("not a deliver_input");
    };
    assert_eq!(input.merge_branches, ["canterlot/00000001"]);
}

#[test]
fn to_proto_builds_deliver_decision_from_command_payload() {
    use canterlot_hub::outbox::to_proto;
    use canterlot_proto::requests::{DecisionPayload, PermissionBehavior};
    let request = Uuid::now_v7();
    let decision = Uuid::now_v7();
    let payload = json!({"kind":"permission","behavior":"allow","message":null});
    let row = command_row(
        "deliver_decision",
        json!({
            "request_id": request.to_string(),
            "native_request_id": "toolu_01",
            "decision_id": decision.to_string(),
            "generation": 1,
            "kind": "permission",
            "decision_payload": payload,
        }),
    );
    let command = to_proto(&row).expect("deliver_decision maps to a proto command");
    assert_eq!(command.command_id, row.id.to_string());
    assert_eq!(command.execution_generation, 1);
    let Some(command::Kind::DeliverDecision(value)) = command.kind else {
        panic!("expected DeliverDecision");
    };
    // Сопровождение ищет запрос по нативному идентификатору из SJ.
    assert_eq!(value.request_id, "toolu_01");
    assert_eq!(value.decision_id, decision.to_string());
    assert_eq!(value.generation, 1);
    assert_eq!(value.kind, "permission");
    assert_eq!(
        serde_json::from_slice::<DecisionPayload>(&value.decision_payload_json).unwrap(),
        DecisionPayload::Permission {
            behavior: PermissionBehavior::Allow,
            message: None
        }
    );
}

async fn open_permission(
    pool: &PgPool,
    machine: &NewMachine,
    conversation: Uuid,
    native: &str,
) -> (Uuid, i64) {
    let (execution, generation): (Uuid, i64) =
        sqlx::query_as("select id, generation from executions where conversation_id = $1")
            .bind(conversation)
            .fetch_one(pool)
            .await
            .unwrap();
    let records = [
        record_body::Body::JournalOpened(JournalOpened {
            execution_id: execution.to_string(),
            generation: generation as u64,
            supervisor_protocol_version: 1,
        }),
        record_body::Body::RequestOpened(RequestOpened {
            request_id: native.into(),
            execution_id: execution.to_string(),
            generation: generation as u64,
            kind: "permission".into(),
            payload_json: br#"{"tool_name":"Bash","command":"cargo test"}"#.to_vec(),
        }),
    ];
    canterlot_hub::ingest::Ingest::new(pool.clone())
        .apply_batch(
            machine.machine_id,
            &sha2::Sha256::digest(machine.token.as_bytes()),
            canterlot_hub::ingest::JournalKind::Sj,
            &JournalRecords {
                journal_id: Uuid::now_v7().to_string(),
                records: records
                    .into_iter()
                    .enumerate()
                    .map(|(index, body)| JournalRecord {
                        seq: index as u64 + 1,
                        body: Some(RecordBody { body: Some(body) }),
                    })
                    .collect(),
            },
        )
        .await
        .unwrap();
    let request: Uuid = sqlx::query_scalar(
        "select id from requests where conversation_id = $1 and native_request_id = $2",
    )
    .bind(conversation)
    .bind(native)
    .fetch_one(pool)
    .await
    .unwrap();
    (request, generation)
}

async fn decide(pool: &PgPool, conversation: Uuid, request: Uuid, generation: i64) -> (Uuid, Uuid) {
    let mut tx = pool.begin().await.unwrap();
    let outcome = canterlot_hub::requests::save_decision_in_tx(
        &mut tx,
        conversation,
        request,
        generation,
        &canterlot_proto::requests::DecisionPayload::Permission {
            behavior: canterlot_proto::requests::PermissionBehavior::Allow,
            message: None,
        },
        &Uuid::now_v7().to_string(),
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();
    let canterlot_hub::requests::DecisionResult::Committed { row, command_id } = outcome else {
        panic!("decision must be committed");
    };
    (row.winner_decision_id.unwrap(), command_id)
}

#[tokio::test]
async fn saved_decision_reaches_worker_as_deliver_decision() {
    let pool = canterlot_hub::testkit::db().await;
    let hub = spawn_test_hub(pool.clone(), timers()).await;
    let (machine, conversation) = setup(&pool, &hub).await;
    let mut worker = Worker::connect(&hub, &machine).await;
    let (request, generation) = open_permission(&pool, &machine, conversation, "toolu_01").await;
    let (decision, command_id) = decide(&pool, conversation, request, generation).await;
    let message = timeout(Duration::from_secs(3), worker.down.message())
        .await
        .expect("the decision command must reach the worker")
        .unwrap()
        .unwrap();
    let Some(control_down::Msg::Command(command)) = message.msg else {
        panic!("expected command")
    };
    assert_eq!(command.command_id, command_id.to_string());
    assert_eq!(command.execution_generation, generation as u64);
    let Some(command::Kind::DeliverDecision(ref value)) = command.kind else {
        panic!("expected DeliverDecision, got {:?}", command.kind);
    };
    assert_eq!(value.request_id, "toolu_01");
    assert_eq!(value.decision_id, decision.to_string());
    assert_eq!(value.generation, generation as u64);
    assert_eq!(value.kind, "permission");
    assert_eq!(
        serde_json::from_slice::<Value>(&value.decision_payload_json).unwrap(),
        json!({"kind":"permission","behavior":"allow","message":null})
    );
    worker.stored(&command).await;
    let (delivery, result): (String, Option<Value>) =
        sqlx::query_as("select delivery_state, result from commands where id = $1")
            .bind(command_id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!((delivery.as_str(), result), ("stored_on_machine", None));
    stop(hub).await;
}

#[tokio::test]
async fn decision_wakes_outbox_without_waiting_for_sweep() {
    let pool = canterlot_hub::testkit::db().await;
    let hub = spawn_test_hub(
        pool.clone(),
        HubTimers {
            command_stored_receipt: Duration::from_secs(30),
            dispatch_sweep: Duration::from_secs(30),
            ..HubTimers::default()
        },
    )
    .await;
    let (machine, conversation) = setup(&pool, &hub).await;
    let mut worker = Worker::connect(&hub, &machine).await;
    let (request, generation) = open_permission(&pool, &machine, conversation, "toolu_02").await;
    // Выдача по пробуждению сеанса уже прошла: решение будит outbox только уведомлением.
    tokio::time::sleep(Duration::from_millis(300)).await;
    let (_, command_id) = decide(&pool, conversation, request, generation).await;
    let message = timeout(Duration::from_secs(2), worker.down.message())
        .await
        .expect("a decision must wake the outbox through canterlot_outbox")
        .unwrap()
        .unwrap();
    let Some(control_down::Msg::Command(command)) = message.msg else {
        panic!("expected command")
    };
    assert_eq!(command.command_id, command_id.to_string());
    stop(hub).await;
}

#[tokio::test]
async fn start_with_instructions_is_withheld_from_a_session_without_instructions_v1() {
    let machine = Uuid::now_v7();
    let registry = canterlot_hub::session::Registry::new(Default::default());
    let _lease = registry.connect_for_tests(machine, &["pilot_v1".to_owned()]);
    let row = |mode: &str| canterlot_hub::outbox::CommandRow {
        machine_id: machine,
        ..command_row(
            "start_execution",
            json!({"harness":"synthetic", "workdir":"/tmp/w", "instructions": {"mode": mode}}),
        )
    };
    assert!(matches!(
        canterlot_hub::outbox::to_proto_for_session(&row("clean"), &registry),
        Err(canterlot_hub::outbox::OutboxError::CapabilityMissing)
    ));
    assert!(canterlot_hub::outbox::to_proto_for_session(&row("owner"), &registry).is_ok());
}

#[tokio::test]
async fn decision_command_the_outbox_cannot_send_closes_the_request() {
    let pool = canterlot_hub::testkit::db().await;
    let hub = spawn_test_hub(pool.clone(), timers()).await;
    let (machine, conversation) = setup(&pool, &hub).await;
    let (request, generation) = open_permission(&pool, &machine, conversation, "toolu_03").await;
    let (_, command_id) = decide(&pool, conversation, request, generation).await;
    sqlx::query("update commands set payload = payload - 'kind' where id = $1")
        .bind(command_id)
        .execute(&pool)
        .await
        .unwrap();
    let _worker = Worker::connect(&hub, &machine).await;
    let state = async || {
        sqlx::query_scalar::<_, String>("select state from requests where id = $1")
            .bind(request)
            .fetch_one(&pool)
            .await
            .unwrap()
    };
    let closed = timeout(Duration::from_secs(3), async {
        while state().await != "decision_not_applied" {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await;
    assert!(
        closed.is_ok(),
        "request stuck in {} after the outbox rejected its command",
        state().await
    );
    stop(hub).await;
}

fn worktree_start() -> Value {
    json!({
        "harness": "synthetic",
        "workdir": "/tmp/w",
        "worktree": {"source_workdir": "/tmp/w", "branch": "canterlot/0190abcd", "base": "HEAD"},
    })
}

fn remove_worktree() -> Value {
    json!({"source_workdir": "/tmp/w", "path": "/data/worktrees/one", "branch": "canterlot/0190abcd", "force": false})
}

#[tokio::test]
async fn worktree_commands_need_the_capability() {
    use canterlot_hub::outbox::{OutboxError, to_proto_for_session};
    let machine = Uuid::now_v7();
    let registry = canterlot_hub::session::Registry::new(Default::default());
    let row = |kind: &str, payload: Value| canterlot_hub::outbox::CommandRow {
        machine_id: machine,
        ..command_row(kind, payload)
    };
    {
        let _old = registry.connect_for_tests(machine, &["pilot_v1".to_owned()]);
        assert!(matches!(
            to_proto_for_session(&row("start_execution", worktree_start()), &registry),
            Err(OutboxError::CapabilityMissing)
        ));
        assert!(matches!(
            to_proto_for_session(&row("remove_worktree", remove_worktree()), &registry),
            Err(OutboxError::CapabilityMissing)
        ));
        // Обычный запуск без рабочей копии старого воркера не затрагивается.
        let plain = row(
            "start_execution",
            json!({"harness": "synthetic", "workdir": "/tmp/w"}),
        );
        let command = to_proto_for_session(&plain, &registry).unwrap();
        let Some(command::Kind::StartExecution(start)) = command.kind else {
            panic!("start expected");
        };
        assert_eq!(start.worktree, None);
        assert!(!start.capabilities.iter().any(|c| c == "session_tools_v1"));
    }
    let _new = registry.connect_for_tests(
        machine,
        &["pilot_v1".to_owned(), "session_tools_v1".to_owned()],
    );
    let command =
        to_proto_for_session(&row("start_execution", worktree_start()), &registry).unwrap();
    let Some(command::Kind::StartExecution(start)) = command.kind else {
        panic!("start expected");
    };
    assert!(start.capabilities.iter().any(|c| c == "session_tools_v1"));
    let spec = start.worktree.unwrap();
    assert_eq!(
        (
            spec.source_workdir.as_str(),
            spec.branch.as_str(),
            spec.base.as_str()
        ),
        ("/tmp/w", "canterlot/0190abcd", "HEAD")
    );
    let command =
        to_proto_for_session(&row("remove_worktree", remove_worktree()), &registry).unwrap();
    let Some(command::Kind::RemoveWorktree(remove)) = command.kind else {
        panic!("remove_worktree expected");
    };
    assert_eq!(remove.path, "/data/worktrees/one");
    assert!(!remove.force);
    let broken = row("remove_worktree", json!({"path": "/data/worktrees/one"}));
    assert!(matches!(
        to_proto_for_session(&broken, &registry),
        Err(OutboxError::InvalidCommand)
    ));
}

/// Команда «забудь разговор» уходит только сеансу с `forget_conversation_v1` и не привязана к
/// исполнению.
#[tokio::test]
async fn forget_conversation_needs_the_capability_and_is_machine_level() {
    use canterlot_hub::outbox::{OutboxError, to_proto_for_session};
    let machine = Uuid::now_v7();
    let registry = canterlot_hub::session::Registry::new(Default::default());
    let row = canterlot_hub::outbox::CommandRow {
        machine_id: machine,
        conversation_id: None,
        execution_id: None,
        execution_generation: None,
        ..command_row(
            "forget_conversation",
            json!({"thread_ids": ["a", "b"], "execution_ids": ["e"]}),
        )
    };
    {
        let _old = registry.connect_for_tests(machine, &["pilot_v1".to_owned()]);
        assert!(matches!(
            to_proto_for_session(&row, &registry),
            Err(OutboxError::CapabilityMissing)
        ));
    }
    let _new = registry.connect_for_tests(
        machine,
        &["pilot_v1".to_owned(), "forget_conversation_v1".to_owned()],
    );
    let command = to_proto_for_session(&row, &registry).unwrap();
    assert_eq!(command.execution_id, "");
    assert_eq!(command.execution_generation, 0);
    let Some(command::Kind::ForgetConversation(forget)) = command.kind else {
        panic!("forget_conversation expected");
    };
    assert_eq!(forget.thread_ids, ["a", "b"]);
    assert_eq!(forget.execution_ids, ["e"]);
    let broken = canterlot_hub::outbox::CommandRow {
        payload: json!({"thread_ids": [1]}),
        ..row
    };
    assert!(matches!(
        to_proto_for_session(&broken, &registry),
        Err(OutboxError::InvalidCommand)
    ));
}

#[tokio::test]
async fn delegated_start_carries_the_isolation_flag_only_with_the_capability() {
    use canterlot_hub::outbox::{OutboxError, to_proto_for_session};
    let machine = Uuid::now_v7();
    let registry = canterlot_hub::session::Registry::new(Default::default());
    let row = |payload: Value| canterlot_hub::outbox::CommandRow {
        machine_id: machine,
        ..command_row("start_execution", payload)
    };
    let delegated = json!({"harness": "claude_code", "workdir": "/tmp/w", "isolate_mcp": true});
    {
        let _old = registry.connect_for_tests(machine, &["pilot_v1".to_owned()]);
        assert!(matches!(
            to_proto_for_session(&row(delegated.clone()), &registry),
            Err(OutboxError::CapabilityMissing)
        ));
    }
    let _new = registry.connect_for_tests(
        machine,
        &["pilot_v1".to_owned(), "session_tools_v1".to_owned()],
    );
    let start_of = |payload: Value| {
        let command = to_proto_for_session(&row(payload), &registry).unwrap();
        let Some(command::Kind::StartExecution(start)) = command.kind else {
            panic!("start expected");
        };
        start
    };
    assert!(start_of(delegated).isolate_mcp);
    assert!(!start_of(json!({"harness": "claude_code", "workdir": "/tmp/w"})).isolate_mcp);
    assert!(
        !start_of(json!({"harness": "claude_code", "workdir": "/tmp/w", "isolate_mcp": false}))
            .isolate_mcp
    );
}

#[tokio::test]
async fn steer_input_needs_the_capability() {
    use canterlot_hub::outbox::{OutboxError, to_proto_for_session};
    let machine = Uuid::now_v7();
    let registry = canterlot_hub::session::Registry::new(Default::default());
    let row = || canterlot_hub::outbox::CommandRow {
        machine_id: machine,
        ..command_row(
            "steer_input",
            json!({"input_id": Uuid::now_v7(), "conversation_id": Uuid::now_v7(), "content": [{"type":"text", "text":"steered"}]}),
        )
    };
    {
        let _old = registry.connect_for_tests(machine, &["pilot_v1".to_owned()]);
        assert!(matches!(
            to_proto_for_session(&row(), &registry),
            Err(OutboxError::CapabilityMissing)
        ));
    }
    // Старый воркер команду бы чисто отклонил, а ввод остался бы выданным без
    // исполнителя: хаб не выпускает её и держит ввод в очереди.
    let _new =
        registry.connect_for_tests(machine, &["pilot_v1".to_owned(), "send_now_v1".to_owned()]);
    let command = to_proto_for_session(&row(), &registry).unwrap();
    assert!(matches!(command.kind, Some(command::Kind::SteerInput(_))));
    // Возможность прокидывается исполнению, как остальные.
    let start = canterlot_hub::outbox::CommandRow {
        machine_id: machine,
        ..command_row(
            "start_execution",
            json!({"harness": "synthetic", "workdir": "/tmp/w"}),
        )
    };
    let Some(command::Kind::StartExecution(start)) =
        to_proto_for_session(&start, &registry).unwrap().kind
    else {
        panic!("start expected");
    };
    assert!(start.capabilities.iter().any(|c| c == "send_now_v1"));
}

/// Вливание ушло по первому соединению, после переподключения его повтор не
/// попадает в транспорт. Захват прошлого соединения снимать нельзя: воркер уже
/// мог влить текст, и отмена или правка разошлись бы с тем, что видит агент.
#[tokio::test]
async fn steer_sent_before_reconnect_keeps_its_claim() {
    let pool = canterlot_hub::testkit::db().await;
    use canterlot_hub::delivery::{
        control::{CancelOutcome, SendNowOutcome, cancel_input, request_send_now},
        receipts::{InputReceipt, apply_input_receipt},
    };
    let hub = spawn_test_hub(pool.clone(), timers()).await;
    let (machine, conversation) = setup(&pool, &hub).await;
    sqlx::query("update conversations set harness = 'codex' where id = $1")
        .bind(conversation)
        .execute(&pool)
        .await
        .unwrap();
    let journal = Uuid::now_v7();
    let mut worker = Worker::connect_with_capabilities(
        &hub,
        &machine,
        journal,
        &["instructions_v1", "pilot_v1", "send_now_v1"],
    )
    .await;
    let first = input(&pool, &hub, conversation).await;
    let deliver = worker.command().await;
    assert_eq!(deliver.command_id, first.command_id.to_string());
    for receipt in [
        InputReceipt::Stored,
        InputReceipt::TransmissionStarted,
        InputReceipt::Accepted,
    ] {
        apply_input_receipt(&pool, first.command_id, 1, receipt, Uuid::now_v7())
            .await
            .unwrap();
    }
    let second = input(&pool, &hub, conversation).await;
    let SendNowOutcome::Requested { steer_command_id } = request_send_now(
        &pool,
        hub.installation.owner_id,
        conversation,
        second.input_id,
        "send-now",
        Uuid::now_v7(),
        &["send_now_v1".to_owned()],
    )
    .await
    .unwrap() else {
        panic!("send now must create a steer");
    };
    let steer = worker.command().await;
    assert_eq!(steer.command_id, steer_command_id.to_string());
    drop(worker);
    // Новое соединение без send_now_v1: повтор вливания в транспорт не уходит.
    let _worker = Worker::connect_with_capabilities(
        &hub,
        &machine,
        journal,
        &["instructions_v1", "pilot_v1"],
    )
    .await;
    // Вливание могло дойти до агента: решает владелец, в очередь ввод не
    // возвращается и отменой не гасится.
    wait_completed(&pool, steer_command_id).await;
    let (claimed, input_state): (bool, String) = sqlx::query_as(
        "select c.dispatch_claimed_at is not null, i.state from commands c, inputs i
         where c.id = $1 and i.id = $2",
    )
    .bind(steer_command_id)
    .bind(second.input_id)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert!(claimed, "claim from the first connection must survive");
    assert_eq!(input_state, "acceptance_unconfirmed");
    assert!(matches!(
        cancel_input(
            &pool,
            hub.installation.owner_id,
            second.input_id,
            "cancel-after-reconnect",
            Uuid::now_v7(),
        )
        .await,
        Ok(CancelOutcome::TooLate { .. })
    ));
    stop(hub).await;
}

async fn wait_completed(pool: &PgPool, command_id: Uuid) {
    timeout(Duration::from_secs(3), async {
        loop {
            let delivery: String =
                sqlx::query_scalar("select delivery_state from commands where id = $1")
                    .bind(command_id)
                    .fetch_one(pool)
                    .await
                    .unwrap();
            if delivery == "completed" {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("command must be completed");
}

/// Сеанс машины не умеет «Отправить сейчас»: вливание не висит вечно, а
/// завершается отказом `capability_missing`, ввод остаётся в очереди, и
/// владелец видит причину.
#[tokio::test]
async fn steer_without_capability_is_refused_and_input_stays_queued() {
    let pool = canterlot_hub::testkit::db().await;
    use canterlot_hub::delivery::{
        control::{SendNowOutcome, request_send_now},
        receipts::{InputReceipt, apply_input_receipt},
    };
    let hub = spawn_test_hub(pool.clone(), timers()).await;
    let (machine, conversation) = setup(&pool, &hub).await;
    sqlx::query("update conversations set harness = 'codex' where id = $1")
        .bind(conversation)
        .execute(&pool)
        .await
        .unwrap();
    let mut worker = Worker::connect_with_capabilities(
        &hub,
        &machine,
        Uuid::now_v7(),
        &["instructions_v1", "pilot_v1"],
    )
    .await;
    let first = input(&pool, &hub, conversation).await;
    worker.command().await;
    for receipt in [
        InputReceipt::Stored,
        InputReceipt::TransmissionStarted,
        InputReceipt::Accepted,
    ] {
        apply_input_receipt(&pool, first.command_id, 1, receipt, Uuid::now_v7())
            .await
            .unwrap();
    }
    let second = input(&pool, &hub, conversation).await;
    // Возможности сеанса успели смениться между запросом и отправкой.
    let SendNowOutcome::Requested { steer_command_id } = request_send_now(
        &pool,
        hub.installation.owner_id,
        conversation,
        second.input_id,
        "send-now",
        Uuid::now_v7(),
        &["send_now_v1".to_owned()],
    )
    .await
    .unwrap() else {
        panic!("send now must create a steer");
    };
    wait_completed(&pool, steer_command_id).await;
    let input_state: String = sqlx::query_scalar("select state from inputs where id = $1")
        .bind(second.input_id)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(input_state, "queued");
    let payload: Value = sqlx::query_scalar(
        "select payload from events where kind = 'input_state_changed'
         and payload->>'input_id' = $1 order by scope_seq desc limit 1",
    )
    .bind(second.input_id.to_string())
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(payload["cause"], json!("steer_rejected"));
    assert_eq!(payload["reason"], json!("capability_missing"));
    assert!(
        timeout(Duration::from_millis(200), worker.down.message())
            .await
            .is_err(),
        "the steer never reaches the session"
    );
    stop(hub).await;
}

/// Служебная команда, которую сеанс не поймёт, тоже не висит: она
/// завершается отказом `capability_missing`.
#[tokio::test]
async fn command_without_capability_completes_as_capability_missing() {
    let pool = canterlot_hub::testkit::db().await;
    let hub = spawn_test_hub(pool.clone(), timers()).await;
    let (machine, conversation) = setup(&pool, &hub).await;
    let (execution_id, generation): (Uuid, i64) =
        sqlx::query_as("select id, generation from executions where conversation_id = $1")
            .bind(conversation)
            .fetch_one(&pool)
            .await
            .unwrap();
    let _worker = Worker::connect(&hub, &machine).await;
    let compact = Uuid::now_v7();
    sqlx::query(
        "insert into commands (id, machine_id, conversation_id, execution_id, execution_generation,
                               kind, payload, delivery_state, dispatch_attempt)
         values ($1, $2, $3, $4, $5, 'compact_session', '{}'::jsonb, 'pending', 1)",
    )
    .bind(compact)
    .bind(machine.machine_id)
    .bind(conversation)
    .bind(execution_id)
    .bind(generation)
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query("select pg_notify('canterlot_outbox', $1)")
        .bind(machine.machine_id.to_string())
        .execute(&pool)
        .await
        .unwrap();
    wait_completed(&pool, compact).await;
    let result: Value = sqlx::query_scalar("select result from commands where id = $1")
        .bind(compact)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(result, json!({"rejected": "capability_missing"}));
    stop(hub).await;
}

#[tokio::test]
async fn start_execution_waits_until_the_session_is_reconciled() {
    let pool = canterlot_hub::testkit::db().await;
    let hub = spawn_test_hub(pool.clone(), timers()).await;
    let machine = machines::add(&pool, hub.installation.owner_id, "synthetic")
        .await
        .unwrap();
    let conversation =
        testkit::seed_conversation(&pool, hub.installation.owner_id, machine.machine_id).await;
    let mut worker = Worker::connect_with_capabilities(
        &hub,
        &machine,
        Uuid::now_v7(),
        &["instructions_v1", "exec_v1"],
    )
    .await;
    assert!(!hub.registry.is_reconciled(machine.machine_id));
    let started = executions::start(
        &pool,
        hub.installation.owner_id,
        conversation,
        Uuid::now_v7(),
    )
    .await
    .unwrap();
    sqlx::query("select pg_notify('canterlot_outbox', $1)")
        .bind(machine.machine_id.to_string())
        .execute(&pool)
        .await
        .unwrap();
    // Отчёт сверки ещё не применён: запуск, отправленный сейчас, сверка сочла бы потерянным.
    assert!(
        timeout(Duration::from_millis(500), worker.down.message())
            .await
            .is_err(),
        "start_execution must wait for the reconcile report"
    );
    worker
        .control
        .send(ControlUp {
            msg: Some(control_up::Msg::ReconcileReport(Default::default())),
        })
        .await
        .unwrap();
    let command = worker.command().await;
    assert_eq!(command.command_id, started.command_id.to_string());
    assert!(matches!(
        command.kind,
        Some(command::Kind::StartExecution(_))
    ));
    let state: String = sqlx::query_scalar("select state from executions where id=$1")
        .bind(started.execution_id)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(state, "created");
    stop(hub).await;
}

/// Команда, уже уходившая прошлому сеансу, тоже не висит, если новый сеанс её не поймёт.
#[tokio::test]
async fn resent_command_without_capability_completes_as_capability_missing() {
    let pool = canterlot_hub::testkit::db().await;
    let hub = spawn_test_hub(pool.clone(), timers()).await;
    let (machine, conversation) = setup(&pool, &hub).await;
    let (execution_id, generation): (Uuid, i64) =
        sqlx::query_as("select id, generation from executions where conversation_id = $1")
            .bind(conversation)
            .fetch_one(&pool)
            .await
            .unwrap();
    let compact = Uuid::now_v7();
    // Прошлый сеанс получил команду и оборвался до квитанции хранения.
    sqlx::query(
        "insert into commands (id, machine_id, conversation_id, execution_id, execution_generation,
                               kind, payload, delivery_state, dispatch_attempt, dispatch_claimed_at)
         values ($1, $2, $3, $4, $5, 'compact_session', '{}'::jsonb, 'pending', 1, now())",
    )
    .bind(compact)
    .bind(machine.machine_id)
    .bind(conversation)
    .bind(execution_id)
    .bind(generation)
    .execute(&pool)
    .await
    .unwrap();
    let _worker = Worker::connect(&hub, &machine).await;
    sqlx::query("select pg_notify('canterlot_outbox', $1)")
        .bind(machine.machine_id.to_string())
        .execute(&pool)
        .await
        .unwrap();
    wait_completed(&pool, compact).await;
    let result: Value = sqlx::query_scalar("select result from commands where id = $1")
        .bind(compact)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(result, json!({"rejected": "capability_missing"}));
    stop(hub).await;
}

/// Выданный под сеанс с `pilot_v1` ввод встретил при отправке сеанс без неё: ввод
/// возвращается в очередь и ждёт подходящего сеанса, а не отвергается.
#[tokio::test]
async fn input_dispatched_for_pilot_waits_when_the_session_lacks_it() {
    let pool = canterlot_hub::testkit::db().await;
    use canterlot_hub::delivery::dispatch::DispatchOutcome;
    let hub = spawn_test_hub(pool.clone(), timers()).await;
    let (machine, conversation) = setup(&pool, &hub).await;
    let submitted = input(&pool, &hub, conversation).await;
    sqlx::query(
        "update commands set payload = payload || jsonb_build_object('attachment_ids', jsonb_build_array($2::text))
          where id = $1",
    )
    .bind(submitted.command_id)
    .bind(Uuid::now_v7().to_string())
    .execute(&pool)
    .await
    .unwrap();
    // Диспетчер видел сеанс с `pilot_v1`; к отправке машина переподключилась без неё.
    let outcome = dispatch_next(
        &pool,
        conversation,
        GateInputs {
            machine_available: true,
            machine_reconciled: true,
            session_capabilities: vec!["pilot_v1".into(), "instructions_v1".into()],
        },
        Uuid::now_v7(),
    )
    .await
    .unwrap();
    assert!(
        matches!(outcome, DispatchOutcome::Dispatched { .. }),
        "{outcome:?}"
    );
    let mut worker = Worker::connect(&hub, &machine).await;
    let settled = timeout(Duration::from_secs(5), async {
        loop {
            let (input_state, delivery): (String, String) = sqlx::query_as(
                "select i.state, c.delivery_state from inputs i join commands c on c.id = i.command_id
                  where c.id = $1",
            )
            .bind(submitted.command_id)
            .fetch_one(&pool)
            .await
            .unwrap();
            if input_state != "dispatched" {
                return (input_state, delivery);
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(settled, ("queued".into(), "held".into()));
    assert!(
        timeout(Duration::from_millis(300), worker.down.message())
            .await
            .is_err(),
        "the input never reaches a session without pilot_v1"
    );
    let holds: Value = sqlx::query_scalar(
        "select to_jsonb(hold_reasons) from queue_state where conversation_id = $1",
    )
    .bind(conversation)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(
        holds,
        json!([]),
        "capability_missing is computed, not stored"
    );
    stop(hub).await;
}

/// Воркер отказал: ход уже ушёл дальше. Отказ виден в ленте, а не выдаётся за спасение.
#[tokio::test]
async fn a_worker_refusal_of_a_stale_interrupt_is_surfaced() {
    let pool = canterlot_hub::testkit::db().await;
    let hub = spawn_test_hub(pool.clone(), timers()).await;
    let (machine, conversation) = setup(&pool, &hub).await;
    let owner = hub.installation.owner_id;
    let mut worker = Worker::connect_with_capabilities(
        &hub,
        &machine,
        Uuid::now_v7(),
        &["instructions_v1", "pilot_v1", "guarded_interrupt_v1"],
    )
    .await;
    let execution: Uuid = sqlx::query_scalar("select id from executions where conversation_id=$1")
        .bind(conversation)
        .fetch_one(&pool)
        .await
        .unwrap();
    let turn = Uuid::now_v7();
    let outcome = canterlot_hub::db::in_tx::<_, canterlot_hub::delivery::control::ControlError, _>(
        &pool,
        move |conn| {
            Box::pin(async move {
                canterlot_hub::delivery::control::request_stop_guarded_in_tx(
                    conn,
                    owner,
                    conversation,
                    "guarded-1",
                    Uuid::now_v7(),
                    Some(canterlot_hub::delivery::control::InterruptGuard {
                        turn_id: turn,
                        progress_checkpoint: 3,
                    }),
                )
                .await
            })
        },
    )
    .await
    .unwrap();
    let canterlot_hub::delivery::control::StopOutcome::Requested {
        interrupt_command_id: Some(command_id),
        ..
    } = outcome
    else {
        panic!("an interrupt must be requested");
    };
    hub.dispatcher.trigger(conversation);
    let interrupt = worker.interrupt_command().await;
    assert_eq!(interrupt.command_id, command_id.to_string());
    worker
        .interrupt_receipt(&interrupt, &[InterruptState::TurnMismatch])
        .await;
    let (status, state): (Option<String>, String) =
        sqlx::query_as("select last_status,delivery_state from commands where id=$1")
            .bind(command_id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(status.as_deref(), Some("turn_mismatch"));
    assert_eq!(state, "completed");
    let _ = execution;
    stop(hub).await;
}

/// Повтор той же фазы от воркера — сигнал жизни хода: он двигает молчание, но не отметку
/// фазы и не множит события.
#[tokio::test]
async fn a_repeated_phase_is_liveness_and_keeps_the_phase_mark() {
    let pool = canterlot_hub::testkit::db().await;
    let hub = spawn_test_hub(pool.clone(), timers()).await;
    let (machine, conversation) = setup(&pool, &hub).await;
    let mut worker = Worker::connect(&hub, &machine).await;
    let execution: Uuid = sqlx::query_scalar("select id from executions where conversation_id=$1")
        .bind(conversation)
        .fetch_one(&pool)
        .await
        .unwrap();
    let phase = |seq: u64| JournalRecord {
        seq,
        body: Some(RecordBody {
            body: Some(record_body::Body::PhaseChanged(PhaseChanged {
                execution_id: execution.to_string(),
                phase: "generating".into(),
                ..Default::default()
            })),
        }),
    };
    let journal_id = Uuid::now_v7();
    sqlx::query(
        "insert into journal_cursors(machine_id,journal_id,kind,committed_seq,execution_id)
         values($1,$2,'sj',0,$3)",
    )
    .bind(machine.machine_id)
    .bind(journal_id)
    .bind(execution)
    .execute(&pool)
    .await
    .unwrap();
    let journal = journal_id.to_string();
    let send = |records: Vec<JournalRecord>| {
        let data = worker.data.clone();
        let journal = journal.clone();
        async move {
            data.send(DataUp {
                msg: Some(data_up::Msg::SjRecords(JournalRecords {
                    journal_id: journal,
                    records,
                })),
            })
            .await
            .unwrap();
        }
    };
    send(vec![phase(1)]).await;
    let ack = worker.data_down.message().await.unwrap().unwrap();
    assert!(matches!(ack.msg, Some(data_down::Msg::SjAck(_))));
    let (phase_at, last_event): (chrono::DateTime<Utc>, chrono::DateTime<Utc>) =
        sqlx::query_as("select phase_at,last_event_at from executions where id=$1")
            .bind(execution)
            .fetch_one(&pool)
            .await
            .unwrap();
    send(vec![phase(2)]).await;
    let ack = worker.data_down.message().await.unwrap().unwrap();
    assert!(matches!(ack.msg, Some(data_down::Msg::SjAck(_))));
    let (phase_at_after, last_event_after): (chrono::DateTime<Utc>, chrono::DateTime<Utc>) =
        sqlx::query_as("select phase_at,last_event_at from executions where id=$1")
            .bind(execution)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(phase_at, phase_at_after, "the phase mark does not move");
    assert!(
        last_event_after > last_event,
        "but the stream progress does"
    );
    let changes: i64 = sqlx::query_scalar(
        "select count(*) from events where kind='phase_changed' and execution_id=$1",
    )
    .bind(execution)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(changes, 1, "a repeat is not a new phase event");
    stop(hub).await;
}

#[tokio::test]
async fn start_notifies_outbox_after_commit() -> Result<(), Box<dyn std::error::Error + Send + Sync>>
{
    let pool = canterlot_hub::testkit::db().await;
    let seed = testkit::seed(&pool).await;
    let mut listener = sqlx::postgres::PgListener::connect_with(&pool).await?;
    listener.listen("canterlot_outbox").await?;
    let started =
        executions::start(&pool, seed.owner_id, seed.conversation_id, Uuid::now_v7()).await?;
    let message = timeout(Duration::from_secs(2), listener.recv()).await??;
    assert_eq!(message.payload(), seed.machine_id.to_string());
    let exists: bool = sqlx::query_scalar(
        "select exists(select 1 from commands where id = $1 and delivery_state = 'pending')",
    )
    .bind(started.command_id)
    .fetch_one(&pool)
    .await?;
    assert!(exists);
    sqlx::query("alter table events add constraint reject_execution_events check (kind <> 'execution_state_changed') not valid").execute(&pool).await?;
    let other = testkit::seed(&pool).await;
    assert!(
        executions::start(&pool, other.owner_id, other.conversation_id, Uuid::now_v7())
            .await
            .is_err()
    );
    assert!(
        timeout(Duration::from_millis(100), listener.recv())
            .await
            .is_err()
    );
    Ok(())
}

/// Ожидающий запуск несёт ревизию согласия, но перед отправкой хаб перечитывает его:
/// выключение и повторное включение дают новую ревизию, а прежняя из команды снимается.
#[tokio::test]
async fn a_pending_inline_revision_is_rechecked_before_send()
-> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let pool = canterlot_hub::testkit::db().await;
    let seed = testkit::seed(&pool).await;
    sqlx::query("update conversations set harness='pi' where id=$1")
        .bind(seed.conversation_id)
        .execute(&pool)
        .await?;
    sqlx::query(
        "insert into suggestion_consent(owner_id,harness,enabled,revision,notice_version)
         values($1,'pi',true,1,2)",
    )
    .bind(seed.owner_id)
    .execute(&pool)
    .await?;
    let machine_id = seed.machine_id;
    let conversation_id = seed.conversation_id;
    let insert = |revision: i64| {
        let pool = pool.clone();
        async move {
            let id = Uuid::now_v7();
            sqlx::query(
                "insert into commands(id,machine_id,conversation_id,kind,payload,delivery_state)
                 values($1,$2,$3,'start_execution',$4,'pending')",
            )
            .bind(id)
            .bind(machine_id)
            .bind(conversation_id)
            .bind(json!({
                "conversation_id": conversation_id.to_string(),
                "harness": "pi",
                "workdir": "/tmp/w",
                "inline_suggestion_revision": revision,
            }))
            .execute(&pool)
            .await
            .unwrap();
            id
        }
    };
    let stale = insert(1).await;
    let current = insert(3).await;
    // A→B→A: старую ревизию не оживляет повторное включение.
    sqlx::query(
        "update suggestion_consent set enabled=false, revision=2
          where owner_id=$1 and harness='pi'",
    )
    .bind(seed.owner_id)
    .execute(&pool)
    .await?;
    sqlx::query(
        "update suggestion_consent set enabled=true, revision=3
          where owner_id=$1 and harness='pi'",
    )
    .bind(seed.owner_id)
    .execute(&pool)
    .await?;
    let row = |id: Uuid| {
        let pool = pool.clone();
        async move {
            sqlx::query_as::<_, outbox::CommandRow>(
                "select id,machine_id,conversation_id,execution_id,execution_generation,
                        kind,payload,dispatch_attempt
                   from commands where id=$1",
            )
            .bind(id)
            .fetch_one(&pool)
            .await
            .unwrap()
        }
    };
    let claimed = outbox::claim_for_send(&pool, &row(stale).await)
        .await?
        .expect("stale start claimed");
    assert!(
        claimed
            .row
            .payload
            .get("inline_suggestion_revision")
            .is_none(),
        "the old revision must be stripped from the command"
    );
    let claimed = outbox::claim_for_send(&pool, &row(current).await)
        .await?
        .expect("current start claimed");
    assert_eq!(
        claimed.row.payload["inline_suggestion_revision"], 3,
        "a current revision stays"
    );
    Ok(())
}

#[tokio::test]
async fn failed_claim_release_logs_site_and_sqlstate_without_details_or_payload() {
    let pool = canterlot_hub::testkit::db().await;
    sqlx::raw_sql("create function fail_release() returns trigger language plpgsql as $$
        begin raise exception using message='private-release', detail='private-db-detail', errcode='23514', constraint='private-constraint'; end $$;
        create trigger fail_release before update of dispatch_claimed_at on commands
        for each statement execute function fail_release();")
        .execute(&pool).await.unwrap();
    let row = outbox::CommandRow {
        id: Uuid::now_v7(),
        machine_id: Uuid::now_v7(),
        conversation_id: None,
        execution_id: None,
        execution_generation: None,
        kind: "stop_execution".into(),
        dispatch_attempt: 1,
        payload: json!({"note": "private-payload"}),
    };
    let buffer = LogBuffer(Default::default());
    let _guard = tracing::subscriber::set_default(
        tracing_subscriber::fmt()
            .with_ansi(false)
            .with_writer(buffer.clone())
            .finish(),
    );
    outbox::test_release_claim(&pool, &row).await;
    let log = String::from_utf8(buffer.0.lock().unwrap().clone()).unwrap();
    assert!(!log.contains("private-"));
    assert!(log.lines().any(|line| line.contains("outbox_release_claim")
        && line.contains(&row.id.to_string())
        && line.contains("23514")));
}
