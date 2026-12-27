use super::*;
use base64::{Engine as _, engine::general_purpose::STANDARD};
use canterlot_hub::{
    delivery::{
        control::{cancel_input, request_stop, request_stop_execution},
        submit::ContentBlock,
    },
    ingest::{Ingest, IngestOutcome, JournalKind},
    session::{ReadinessTarget, ReadyReadinessTicket},
    testkit::{self, NativeInputRequest, TestHubOptions},
};
use canterlot_proto::{
    go_native_execution::{CAPABILITY_DATA_INCARNATION_V1, CAPABILITY_GO_NATIVE_EXECUTION_V1},
    go_native_input_readiness::CAPABILITY_GO_NATIVE_INPUT_READY_V1,
    release::ReleaseGates,
};
use pb::record_body::Body;
use prost::Message;
use sha2::{Digest, Sha256};
use sqlx::PgPool;

const GRANT_OFFERS: [&str; 6] = [
    PILOT,
    V1,
    NATIVE,
    CAPABILITY_GO_NATIVE_EXECUTION_V1,
    CAPABILITY_DATA_INCARNATION_V1,
    CAPABILITY_GO_NATIVE_INPUT_READY_V1,
];

fn control(f: &Fixture) -> approval::ExecutionControl {
    approval::ExecutionControl::capture(&f.hub.registry, f.scope()).unwrap()
}

struct GrantFixture {
    f: Fixture,
    _data_tx: mpsc::Sender<pb::DataUp>,
    _data_down: Streaming<pb::DataDown>,
}

async fn open_grant_peer(
    hub: &TestHub,
    machine: &NewMachine,
) -> (Peer, mpsc::Sender<pb::DataUp>, Streaming<pb::DataDown>) {
    let channel = Endpoint::from_shared(format!("https://{}", hub.addr))
        .unwrap()
        .tls_config(
            ClientTlsConfig::new()
                .ca_certificate(Certificate::from_pem(&hub.pki.ca_pem))
                .domain_name("localhost"),
        )
        .unwrap()
        .connect()
        .await
        .unwrap();
    let connection = Uuid::now_v7();
    let journal = Uuid::now_v7().to_string();
    let hello = pb::Hello {
        installation_id: hub.installation.installation_id.to_string(),
        restore_generation: hub.installation.restore_generation.to_string(),
        machine_id: machine.machine_id.to_string(),
        connection_id: connection.to_string(),
        cj_journal_id: journal.clone(),
        boot_id: Uuid::now_v7().to_string(),
        protocol_version: canterlot_hub::grpc::PROTOCOL_VERSION,
        stream_kind: pb::StreamKind::Control as i32,
        optional_capabilities: GRANT_OFFERS.iter().map(|cap| (*cap).to_owned()).collect(),
        ..Default::default()
    };
    let (tx, rx) = mpsc::channel(16);
    tx.send(pb::ControlUp {
        msg: Some(Up::Hello(hello.clone())),
    })
    .await
    .unwrap();
    let mut request = Request::new(ReceiverStream::new(rx));
    let mut token: tonic::metadata::MetadataValue<_> =
        format!("Bearer {}", machine.token).parse().unwrap();
    token.set_sensitive(true);
    request.metadata_mut().insert("authorization", token);
    let mut down = pb::worker_control_client::WorkerControlClient::new(channel)
        .control(request)
        .await
        .unwrap()
        .into_inner();
    let Some(pb::control_down::Msg::HelloReply(reply)) = down.message().await.unwrap().unwrap().msg
    else {
        panic!("grant fixture Control hello reply missing");
    };
    let accepted = match reply.result {
        Some(pb::hello_reply::Result::Accepted(hello)) => hello,
        Some(pb::hello_reply::Result::Rejected(rejection)) => {
            panic!(
                "grant fixture Control hello rejected: {:?}",
                rejection.reason()
            )
        }
        None => panic!("grant fixture Control hello reply empty"),
    };
    for cap in [
        CAPABILITY_GO_NATIVE_EXECUTION_V1,
        CAPABILITY_GO_NATIVE_INPUT_READY_V1,
    ] {
        assert!(
            accepted.capabilities.iter().any(|known| known == cap),
            "grant fixture must negotiate {cap}: {:?}",
            accepted.capabilities
        );
    }
    let data_incarnation = accepted.data_incarnation.expect("data incarnation");
    let data_channel = Endpoint::from_shared(format!("https://{}", hub.addr))
        .unwrap()
        .tls_config(
            ClientTlsConfig::new()
                .ca_certificate(Certificate::from_pem(&hub.pki.ca_pem))
                .domain_name("localhost"),
        )
        .unwrap()
        .connect()
        .await
        .unwrap();
    let mut data_hello = hello;
    data_hello.stream_kind = pb::StreamKind::Data as i32;
    data_hello.data_incarnation = Some(data_incarnation.to_string());
    let (data_tx, data_rx) = mpsc::channel(16);
    data_tx
        .send(pb::DataUp {
            msg: Some(pb::data_up::Msg::Hello(data_hello)),
        })
        .await
        .unwrap();
    let mut data_request = Request::new(ReceiverStream::new(data_rx));
    let mut data_token: tonic::metadata::MetadataValue<_> =
        format!("Bearer {}", machine.token).parse().unwrap();
    data_token.set_sensitive(true);
    data_request
        .metadata_mut()
        .insert("authorization", data_token);
    let mut data_down = pb::worker_data_client::WorkerDataClient::new(data_channel)
        .data(data_request)
        .await
        .unwrap()
        .into_inner();
    let Some(pb::data_down::Msg::HelloReply(reply)) =
        data_down.message().await.unwrap().unwrap().msg
    else {
        panic!("grant fixture Data hello reply missing");
    };
    match reply.result {
        Some(pb::hello_reply::Result::Accepted(_)) => {}
        Some(pb::hello_reply::Result::Rejected(rejection)) => {
            panic!(
                "grant fixture Data hello rejected: {:?}",
                rejection.reason()
            )
        }
        None => panic!("grant fixture Data hello reply empty"),
    }
    (
        Peer {
            connection,
            journal,
            accepted: accepted.capabilities,
            tx,
            down,
        },
        data_tx,
        data_down,
    )
}

impl GrantFixture {
    async fn new(pool: PgPool) -> Self {
        let hub = testkit::spawn_test_hub_with(
            pool.clone(),
            TestHubOptions {
                test_go_native_execution: true,
                ..Default::default()
            },
        )
        .await;
        let machine = machines::add(&pool, hub.installation.owner_id, "synthetic")
            .await
            .unwrap();
        let (peer, data_tx, data_down) = open_grant_peer(&hub, &machine).await;
        let mut fixture = Self {
            f: Fixture {
                pool,
                hub,
                machine,
                peer,
            },
            _data_tx: data_tx,
            _data_down: data_down,
        };
        fixture
            .f
            .report("grant-ready", declarations(), catalog())
            .await;
        fixture
    }
}

struct GrantNative {
    g: GrantFixture,
    conversation: Uuid,
    execution: Uuid,
    binding: pb::GoNativeExecutionBinding,
    start: pb::Command,
    cj: Uuid,
    sj: Uuid,
}

async fn ingest(
    pool: &PgPool,
    machine: Uuid,
    token: &str,
    kind: JournalKind,
    journal: Uuid,
    first: u64,
    bodies: Vec<Body>,
) -> IngestOutcome {
    let records = pb::JournalRecords {
        journal_id: journal.to_string(),
        records: (first..)
            .zip(bodies)
            .map(|(seq, body)| pb::JournalRecord {
                seq,
                body: Some(pb::RecordBody { body: Some(body) }),
            })
            .collect(),
    };
    Ingest::new(pool.clone())
        .apply_batch(machine, &Sha256::digest(token.as_bytes()), kind, &records)
        .await
        .unwrap()
}

async fn commit_ingest(
    pool: &PgPool,
    machine: Uuid,
    token: &str,
    kind: JournalKind,
    journal: Uuid,
    first: u64,
    bodies: Vec<Body>,
) {
    let last = first + bodies.len() as u64 - 1;
    assert_eq!(
        ingest(pool, machine, token, kind, journal, first, bodies).await,
        IngestOutcome::Committed { up_to_seq: last }
    );
}

fn stored_body(id: &str, attempt: u32) -> Body {
    Body::CommandStored(pb::CommandStored {
        command_id: id.into(),
        dispatch_attempt: attempt,
        machine_time_ms: 123,
    })
}

fn launch_body(execution: Uuid) -> Vec<Body> {
    vec![
        Body::JournalOpened(pb::JournalOpened {
            execution_id: execution.to_string(),
            generation: 1,
            supervisor_protocol_version: canterlot_proto::limits::IPC_PROTOCOL_VERSION,
        }),
        Body::ExecutionState(pb::ExecutionState {
            execution_id: execution.to_string(),
            generation: 1,
            state: "starting".into(),
            ..Default::default()
        }),
        Body::ExecutionState(pb::ExecutionState {
            execution_id: execution.to_string(),
            generation: 1,
            state: "running".into(),
            ..Default::default()
        }),
    ]
}

impl GrantNative {
    async fn new(pool: PgPool) -> Self {
        let mut g = GrantFixture::new(pool).await;
        activate(&g.f).await;
        policy(&g.f, 100.0, 100.0, 5).await;
        let binding = bind_shared_source(&mut g.f, 0).await;
        let (conversation, execution) = target(&g.f, &binding).await;
        let start = start_command(conversation, execution, &binding, "");
        let start_operation = Uuid::now_v7();
        let mut tx = g.f.pool.begin().await.unwrap();
        assert!(
            reserve(&g.f, &mut tx, conversation, start_operation, &start)
                .await
                .expect("start reservation")
                .assignment
                .is_none()
        );
        tx.commit().await.unwrap();
        let cj = g.f.peer.journal.parse::<Uuid>().unwrap();
        let control = control(&g.f);
        let key = testkit::NativeOperationKey {
            conversation,
            operation_id: start_operation,
            command: &start,
        };
        let mut tx = g.f.pool.begin().await.unwrap();
        assert_eq!(
            testkit::record_native_transfer_intent_in_tx(
                &mut tx,
                &g.f.hub.registry,
                control,
                key,
                Uuid::now_v7(),
                &LimitsConfig::default(),
            )
            .await
            .unwrap(),
            Some(testkit::TransferIntentResult::Recorded)
        );
        tx.commit().await.unwrap();
        let token = g.f.machine.token.clone();
        commit_ingest(
            &g.f.pool,
            g.f.machine.machine_id,
            &token,
            JournalKind::Cj,
            cj,
            1,
            vec![stored_body(&start.command_id, 1)],
        )
        .await;
        let sj = Uuid::now_v7();
        commit_ingest(
            &g.f.pool,
            g.f.machine.machine_id,
            &token,
            JournalKind::Sj,
            sj,
            1,
            launch_body(execution),
        )
        .await;
        Self {
            g,
            conversation,
            execution,
            binding,
            start,
            cj,
            sj,
        }
    }

    fn owner(&self) -> Uuid {
        self.g.f.scope().owner
    }

    fn credential(&self) -> Vec<u8> {
        Sha256::digest(self.g.f.machine.token.as_bytes()).to_vec()
    }

    fn control(&self) -> approval::ExecutionControl {
        control(&self.g.f)
    }

    fn draft(&self, text: &str) -> GrantDraft {
        GrantDraft::new(text)
    }

    async fn submit(&self, draft: &GrantDraft) -> testkit::NativeInputOutcome {
        let request = draft.request(self);
        let mut tx = self.g.f.pool.begin().await.unwrap();
        let outcome = testkit::submit_native_input_in_tx(
            &mut tx,
            &self.g.f.hub.registry,
            self.control(),
            &request,
            &LimitsConfig::default(),
        )
        .await
        .unwrap();
        tx.commit().await.unwrap();
        outcome
    }

    async fn stored_command(&self, command_id: Uuid) -> pb::Command {
        let payload: String =
            sqlx::query_scalar("select payload->>'native_command' from commands where id=$1")
                .bind(command_id)
                .fetch_one(&self.g.f.pool)
                .await
                .unwrap();
        let bytes = STANDARD.decode(payload.as_bytes()).unwrap();
        pb::Command::decode(bytes.as_slice()).unwrap()
    }

    async fn key_command(&self, command_id: Uuid) -> pb::Command {
        self.stored_command(command_id).await
    }

    async fn ready_ticket(&mut self, draft: &GrantDraft) -> ReadyReadinessTicket {
        let command = self.key_command(draft.command).await;
        let registry = self.g.f.hub.registry.clone();
        let control = self.control();
        let key = testkit::NativeOperationKey {
            conversation: self.conversation,
            operation_id: draft.operation,
            command: &command,
        };
        let mut tx = self.g.f.pool.begin().await.unwrap();
        let scope = testkit::check_native_reserved_eligibility_in_tx(
            &mut tx,
            &registry,
            control,
            key,
            &LimitsConfig::default(),
        )
        .await
        .unwrap()
        .expect("eligible")
        .scope;
        tx.rollback().await.unwrap();
        let target = ReadinessTarget {
            scope,
            conversation: self.conversation,
            operation: draft.operation,
            execution: self.execution,
            generation: 1,
            command: draft.command,
            attempt: 1,
        };
        let pending = registry
            .start_test_input_probe(
                ReleaseGates::tests_with_native_input_and_catalog(),
                target,
                &self.credential(),
                &command,
            )
            .unwrap();
        let probe = loop {
            let frame = next_down(&mut self.g.f.peer).await;
            match frame.msg {
                Some(pb::control_down::Msg::GoNativeInputProbe(probe)) => break probe,
                Some(_) => {}
                None => panic!("Control closed before probe"),
            }
        };
        assert_eq!(probe.request_id, pending.request_id());
        let offer = Uuid::now_v7();
        self.g
            .f
            .peer
            .tx
            .send(pb::ControlUp {
                msg: Some(Up::GoNativeInputReadinessReply(
                    pb::GoNativeInputReadinessReply {
                        correlation: Some(probe),
                        status: pb::GoNativeInputReadinessStatus::ProbeReady as i32,
                        offer_id: offer.to_string(),
                    },
                )),
            })
            .await
            .unwrap();
        timeout(WAIT, pending.wait()).await.unwrap().unwrap()
    }

    async fn issue_low_level(&self, draft: &GrantDraft, issuance: Uuid) {
        let command = self.key_command(draft.command).await;
        let key = testkit::NativeOperationKey {
            conversation: self.conversation,
            operation_id: draft.operation,
            command: &command,
        };
        let mut tx = self.g.f.pool.begin().await.unwrap();
        assert_eq!(
            testkit::materialize_native_input_issue_in_tx(
                &mut tx,
                &self.g.f.hub.registry,
                self.control(),
                key,
                issuance,
                &LimitsConfig::default(),
            )
            .await
            .unwrap(),
            Some(testkit::NativeIssueOutcome::Issued)
        );
        tx.commit().await.unwrap();
    }
}

struct GrantDraft {
    operation: Uuid,
    command: Uuid,
    input: Uuid,
    key: String,
    content: Vec<ContentBlock>,
    received: DateTime<Utc>,
    correlation: Uuid,
}

impl GrantDraft {
    fn new(text: &str) -> Self {
        Self {
            operation: Uuid::now_v7(),
            command: Uuid::now_v7(),
            input: Uuid::now_v7(),
            key: Uuid::now_v7().to_string(),
            content: vec![ContentBlock::Text { text: text.into() }],
            received: Utc::now(),
            correlation: Uuid::now_v7(),
        }
    }

    fn request<'a>(&'a self, n: &'a GrantNative) -> NativeInputRequest<'a> {
        NativeInputRequest {
            owner: n.owner(),
            conversation: n.conversation,
            execution: n.execution,
            execution_generation: 1,
            binding: &n.binding,
            operation_id: self.operation,
            command_id: self.command,
            input_id: self.input,
            idempotency_key: &self.key,
            content: &self.content,
            received_at: self.received,
            correlation_id: self.correlation,
            origin: None,
            authority: testkit::OperationAuthority::DirectOwner { owner: n.owner() },
        }
    }
}

async fn next_down(peer: &mut Peer) -> pb::ControlDown {
    timeout(WAIT, peer.down.message())
        .await
        .expect("Control frame timeout")
        .expect("Control stream error")
        .expect("Control stream closed")
}

async fn heartbeat_until_ack(peer: &mut Peer, seq: u64) -> Vec<pb::ControlDown> {
    peer.tx
        .send(pb::ControlUp {
            msg: Some(Up::Heartbeat(pb::Heartbeat {
                seq,
                ..Default::default()
            })),
        })
        .await
        .unwrap();
    let mut seen = Vec::new();
    loop {
        let frame = next_down(peer).await;
        let ack = matches!(
            frame.msg.as_ref(),
            Some(pb::control_down::Msg::HeartbeatAck(ack)) if ack.seq == seq
        );
        seen.push(frame);
        if ack {
            break seen;
        }
    }
}

fn delivered_wrappers(frames: &[pb::ControlDown]) -> usize {
    frames
        .iter()
        .filter(|frame| {
            matches!(
                frame.msg.as_ref(),
                Some(pb::control_down::Msg::GoNativeInputDelivery(_))
            )
        })
        .count()
}

fn ordinary_marker(execution: Uuid) -> (Uuid, pb::ControlDown) {
    let id = Uuid::now_v7();
    (
        id,
        pb::ControlDown {
            msg: Some(pb::control_down::Msg::Command(pb::Command {
                command_id: id.to_string(),
                execution_id: execution.to_string(),
                execution_generation: 1,
                dispatch_attempt: 1,
                kind: Some(pb::command::Kind::StopExecution(pb::StopExecution {
                    force: false,
                })),
            })),
        },
    )
}

async fn send_marker(n: &GrantNative) -> Uuid {
    let (id, marker) = ordinary_marker(n.execution);
    n.g.f
        .hub
        .registry
        .command_sender(n.g.f.machine.machine_id)
        .unwrap()
        .try_send(marker)
        .unwrap();
    id
}

async fn drain_until_marker(peer: &mut Peer, marker_id: Uuid) -> Vec<pb::ControlDown> {
    let mut frames = Vec::new();
    loop {
        let frame = next_down(peer).await;
        let done = matches!(
            frame.msg.as_ref(),
            Some(pb::control_down::Msg::Command(pb::Command { command_id, .. }))
                if command_id.parse::<Uuid>().ok() == Some(marker_id)
        );
        frames.push(frame);
        if done {
            return frames;
        }
    }
}

async fn assert_control_alive(peer: &mut Peer, seq: u64) {
    let frames = heartbeat_until_ack(peer, seq).await;
    assert_eq!(
        delivered_wrappers(&frames),
        0,
        "heartbeat liveness must not carry a delayed wrapper"
    );
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum GrantMutation {
    None,
    Cancel,
    Stop,
    PauseStop,
}

async fn input_row(n: &GrantNative, input_id: Uuid) -> (String, bool, i64) {
    sqlx::query_as("select state,cancel_requested,input_seq from inputs where id=$1")
        .bind(input_id)
        .fetch_one(&n.g.f.pool)
        .await
        .unwrap()
}

async fn pending_target_controls(n: &GrantNative, command_id: Uuid) -> Vec<(String, Uuid, String)> {
    sqlx::query_as(
        "select kind,target_command_id,coalesce(payload->>'target_dispatch_attempt','')
           from commands
          where target_command_id=$1 and delivery_state<>'completed'
            and kind in ('cancel_input','withdraw_input')
          order by id",
    )
    .bind(command_id)
    .fetch_all(&n.g.f.pool)
    .await
    .unwrap()
}

async fn settle_mutation_postcondition(
    n: &GrantNative,
    draft: &GrantDraft,
    mutation: GrantMutation,
) {
    let input = input_row(n, draft.input).await;
    assert_eq!(input.0, "dispatched", "{mutation:?}");
    let slot: (String, Option<Uuid>, Option<i32>) = sqlx::query_as(
        "select run_slot,run_slot_input_id,run_slot_attempt from queue_state where conversation_id=$1",
    )
    .bind(n.conversation)
    .fetch_one(&n.g.f.pool)
    .await
    .unwrap();
    assert_eq!(
        slot,
        ("dispatching".into(), Some(draft.input), Some(1)),
        "{mutation:?}"
    );
    let intent_count: i64 =
        sqlx::query_scalar("select count(*) from go_native_transfer_intents where command_id=$1")
            .bind(draft.command)
            .fetch_one(&n.g.f.pool)
            .await
            .unwrap();
    assert_eq!(intent_count, 1, "{mutation:?}");
    let assignment: String =
        sqlx::query_scalar("select state from quota_turn_assignments where turn_id=$1")
            .bind(draft.command)
            .fetch_one(&n.g.f.pool)
            .await
            .unwrap();
    assert_eq!(assignment, "assigned", "{mutation:?}");
    match mutation {
        GrantMutation::None => {
            assert!(!input.1, "no cancellation");
            assert!(pending_target_controls(n, draft.command).await.is_empty());
        }
        GrantMutation::Cancel => {
            assert!(input.1, "cancel_requested must commit");
            let controls = pending_target_controls(n, draft.command).await;
            assert_eq!(controls.len(), 1, "exact cancel control: {controls:?}");
            assert_eq!(controls[0].0, "cancel_input");
            assert_eq!(controls[0].2, "1");
        }
        GrantMutation::Stop => {
            assert!(!input.1);
            let controls = pending_target_controls(n, draft.command).await;
            assert_eq!(controls.len(), 1, "exact withdraw control: {controls:?}");
            assert_eq!(controls[0].0, "withdraw_input");
            assert_eq!(controls[0].2, "1");
            let stop_seq: Option<i64> =
                sqlx::query_scalar("select owner_stop_input_seq from executions where id=$1")
                    .bind(n.execution)
                    .fetch_one(&n.g.f.pool)
                    .await
                    .unwrap();
            assert_eq!(stop_seq, Some(input.2));
        }
        GrantMutation::PauseStop => {
            assert!(!input.1);
            let pauses: serde_json::Value = sqlx::query_scalar(
                "select pause_reasons from queue_state where conversation_id=$1",
            )
            .bind(n.conversation)
            .fetch_one(&n.g.f.pool)
            .await
            .unwrap();
            assert!(
                pauses.to_string().contains("user_stop"),
                "pause must commit: {pauses}"
            );
            let controls = pending_target_controls(n, draft.command).await;
            assert_eq!(
                controls.len(),
                1,
                "pause stop withdraw target: {controls:?}"
            );
            assert_eq!(controls[0].0, "withdraw_input");
            let stopping: bool = sqlx::query_scalar(
                "select exists(select 1 from commands where execution_id=$1
                    and kind='stop_execution' and delivery_state<>'completed')",
            )
            .bind(n.execution)
            .fetch_one(&n.g.f.pool)
            .await
            .unwrap();
            assert!(stopping);
        }
    }
}

async fn mutate_after_issue(n: &GrantNative, draft: &GrantDraft, mutation: GrantMutation) {
    match mutation {
        GrantMutation::None => {}
        GrantMutation::Cancel => {
            let outcome = cancel_input(
                &n.g.f.pool,
                n.owner(),
                draft.input,
                "grant-cancel",
                Uuid::now_v7(),
            )
            .await
            .unwrap();
            assert!(matches!(
                outcome,
                canterlot_hub::delivery::control::CancelOutcome::CancelRequested { .. }
            ));
        }
        GrantMutation::Stop => {
            let outcome = request_stop(
                &n.g.f.pool,
                n.owner(),
                n.conversation,
                "grant-stop",
                Uuid::now_v7(),
            )
            .await
            .unwrap();
            let canterlot_hub::delivery::control::StopOutcome::Requested {
                withdraw_command_id: Some(_),
                ..
            } = outcome
            else {
                panic!("Stop must create exact withdraw target: {outcome:?}");
            };
        }
        GrantMutation::PauseStop => {
            let outcome = request_stop_execution(
                &n.g.f.pool,
                n.owner(),
                n.conversation,
                false,
                "grant-stop-execution",
                Uuid::now_v7(),
            )
            .await
            .unwrap();
            assert!(matches!(
                outcome,
                canterlot_hub::delivery::control::StopExecutionOutcome::Requested { .. }
                    | canterlot_hub::delivery::control::StopExecutionOutcome::AlreadyRequested { .. }
            ));
        }
    }
    settle_mutation_postcondition(n, draft, mutation).await;
}

async fn shutdown(n: GrantNative) {
    let GrantNative { g, .. } = n;
    let GrantFixture { f, .. } = g;
    let Fixture {
        hub,
        pool: _,
        machine: _,
        peer,
    } = f;
    drop(peer);
    hub.shutdown.send(()).unwrap();
    timeout(WAIT, hub.join).await.unwrap().unwrap().unwrap();
}

#[cfg(feature = "fault-injection")]
async fn run_dequeue_case(pool: PgPool, mutation: GrantMutation) {
    let mut n = GrantNative::new(pool).await;
    let draft = n.draft("synthetic grant dequeue");
    n.submit(&draft).await;
    let ticket = n.ready_ticket(&draft).await;
    assert!(ticket.is_current(), "{mutation:?}: ready ticket current");
    n.issue_low_level(&draft, Uuid::now_v7()).await;
    let resume =
        n.g.f
            .hub
            .faults
            .pause_next(canterlot_hub::fault_injection::Point::BeforeCommandSend);
    ticket
        .enqueue_test_input(
            draft.operation,
            &n.credential(),
            n.key_command(draft.command).await,
        )
        .unwrap();
    let resume = timeout(WAIT, resume).await.unwrap().unwrap();
    mutate_after_issue(&n, &draft, mutation).await;
    let marker = send_marker(&n).await;
    resume.send(()).unwrap();
    let frames = drain_until_marker(&mut n.g.f.peer, marker).await;
    let wrappers = delivered_wrappers(&frames);
    assert_control_alive(&mut n.g.f.peer, 100).await;
    if mutation == GrantMutation::None {
        assert_eq!(
            wrappers, 1,
            "positive control must deliver exactly one wrapper"
        );
    } else {
        assert_eq!(
            wrappers, 0,
            "{mutation:?} committed before dequeue must send no wrapper"
        );
    }
    shutdown(n).await;
}

#[cfg(feature = "fault-injection")]
async fn run_after_issue_case(pool: PgPool, mutation: GrantMutation) {
    let mut n = GrantNative::new(pool).await;
    let draft = n.draft("synthetic grant enqueue");
    n.submit(&draft).await;
    let ticket = n.ready_ticket(&draft).await;
    n.issue_low_level(&draft, Uuid::now_v7()).await;
    mutate_after_issue(&n, &draft, mutation).await;
    let command = n.key_command(draft.command).await;
    let enqueued = ticket.enqueue_test_input(draft.operation, &n.credential(), command);
    let marker = send_marker(&n).await;
    let frames = drain_until_marker(&mut n.g.f.peer, marker).await;
    let wrappers = delivered_wrappers(&frames);
    assert_control_alive(&mut n.g.f.peer, 200).await;
    if mutation == GrantMutation::None {
        assert!(enqueued.is_ok(), "positive control enqueue must succeed");
        assert_eq!(wrappers, 1);
    } else {
        assert!(
            enqueued.is_err(),
            "{mutation:?} committed after A must reject enqueue before wrapper: {enqueued:?}"
        );
        assert_eq!(
            wrappers, 0,
            "{mutation:?} committed after A must reject enqueue before wrapper"
        );
    }
    shutdown(n).await;
}

#[cfg(feature = "fault-injection")]
#[tokio::test]
async fn persisted_grant_dequeue_positive_control_delivers_one_wrapper() {
    let pool = testkit::db().await;
    run_dequeue_case(pool, GrantMutation::None).await;
}

#[cfg(feature = "fault-injection")]
#[tokio::test]
async fn persisted_grant_dequeue_cancel_prevents_wrapper() {
    let pool = testkit::db().await;
    run_dequeue_case(pool, GrantMutation::Cancel).await;
}

#[cfg(feature = "fault-injection")]
#[tokio::test]
async fn persisted_grant_dequeue_stop_prevents_wrapper() {
    let pool = testkit::db().await;
    run_dequeue_case(pool, GrantMutation::Stop).await;
}

#[cfg(feature = "fault-injection")]
#[tokio::test]
async fn persisted_grant_dequeue_pause_stop_prevents_wrapper() {
    let pool = testkit::db().await;
    run_dequeue_case(pool, GrantMutation::PauseStop).await;
}

#[cfg(feature = "fault-injection")]
#[tokio::test]
async fn persisted_grant_after_issue_positive_control_enqueues() {
    let pool = testkit::db().await;
    run_after_issue_case(pool, GrantMutation::None).await;
}

#[cfg(feature = "fault-injection")]
#[tokio::test]
async fn persisted_grant_after_issue_cancel_rejects_enqueue() {
    let pool = testkit::db().await;
    run_after_issue_case(pool, GrantMutation::Cancel).await;
}

#[cfg(feature = "fault-injection")]
#[tokio::test]
async fn persisted_grant_after_issue_stop_rejects_enqueue() {
    let pool = testkit::db().await;
    run_after_issue_case(pool, GrantMutation::Stop).await;
}

#[cfg(feature = "fault-injection")]
#[tokio::test]
async fn persisted_grant_after_issue_pause_stop_rejects_enqueue() {
    let pool = testkit::db().await;
    run_after_issue_case(pool, GrantMutation::PauseStop).await;
}
