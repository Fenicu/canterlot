use super::*;
#[path = "grant/start_producer.rs"]
mod start_producer;
use base64::{Engine as _, engine::general_purpose::STANDARD};
use canterlot_hub::{
    delivery::{
        control::{cancel_input, request_stop, request_stop_execution},
        submit::ContentBlock,
    },
    ingest::{Ingest, IngestOutcome, JournalKind},
    session::PersistedInputReadinessTicket,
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
    data_tx: Option<mpsc::Sender<pb::DataUp>>,
    _data_down: Streaming<pb::DataDown>,
    data_hello: pb::Hello,
}

type HelloSetup = fn(&mut pb::Hello);

async fn open_grant_peer(
    hub: &TestHub,
    machine: &NewMachine,
    extra: &[&str],
    replay: Option<Uuid>,
    setup: HelloSetup,
) -> (
    Peer,
    mpsc::Sender<pb::DataUp>,
    Streaming<pb::DataDown>,
    pb::Hello,
) {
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
    let mut hello = pb::Hello {
        installation_id: hub.installation.installation_id.to_string(),
        restore_generation: hub.installation.restore_generation.to_string(),
        machine_id: machine.machine_id.to_string(),
        connection_id: connection.to_string(),
        cj_journal_id: journal.clone(),
        cursors: replay
            .map(|sj| {
                vec![
                    pb::JournalCursor {
                        journal_id: journal.clone(),
                        first_stored_seq: 1,
                        last_seq: 1,
                        acked_seq_known_to_worker: 0,
                    },
                    pb::JournalCursor {
                        journal_id: sj.to_string(),
                        first_stored_seq: 1,
                        last_seq: 3,
                        acked_seq_known_to_worker: 0,
                    },
                ]
            })
            .unwrap_or_default(),
        boot_id: Uuid::now_v7().to_string(),
        protocol_version: canterlot_hub::grpc::PROTOCOL_VERSION,
        stream_kind: pb::StreamKind::Control as i32,
        optional_capabilities: GRANT_OFFERS
            .iter()
            .chain(extra)
            .map(|cap| (*cap).to_owned())
            .collect(),
        ..Default::default()
    };
    setup(&mut hello);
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
    assert!(
        accepted
            .capabilities
            .iter()
            .any(|cap| cap == CAPABILITY_GO_NATIVE_EXECUTION_V1)
    );
    let ready = |caps: &[String]| {
        caps.iter()
            .any(|cap| cap == CAPABILITY_GO_NATIVE_INPUT_READY_V1)
    };
    assert_eq!(
        ready(&accepted.capabilities),
        ready(&hello.optional_capabilities)
    );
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
    setup(&mut data_hello);
    let (data_tx, data_rx) = mpsc::channel(16);
    data_tx
        .send(pb::DataUp {
            msg: Some(pb::data_up::Msg::Hello(data_hello.clone())),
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
        data_hello,
    )
}

impl Fixture {
    // Обзор с доступным запуском требует удерживать и настоящий поток Data.
    pub(crate) async fn with_start_data(
        pool: PgPool,
        catalog: pb::GoNativeCatalog,
    ) -> (Self, mpsc::Sender<pb::DataUp>, Streaming<pb::DataDown>) {
        Self::with_start_data_scheduler(
            pool,
            catalog,
            canterlot_hub::config::SchedulerConfig::default(),
        )
        .await
    }

    pub(crate) async fn with_start_data_session_tools(
        pool: PgPool,
        catalog: pb::GoNativeCatalog,
    ) -> (Self, mpsc::Sender<pb::DataUp>, Streaming<pb::DataDown>) {
        Self::with_start_data_scheduler_session_tools(
            pool,
            catalog,
            canterlot_hub::config::SchedulerConfig::default(),
        )
        .await
    }

    pub(crate) async fn with_start_data_scheduler(
        pool: PgPool,
        catalog: pb::GoNativeCatalog,
        scheduler: canterlot_hub::config::SchedulerConfig,
    ) -> (Self, mpsc::Sender<pb::DataUp>, Streaming<pb::DataDown>) {
        Self::with_start_data_scheduler_capabilities(
            pool,
            catalog,
            scheduler,
            &[canterlot_hub::session::CAPABILITY_INSTRUCTIONS_V1],
        )
        .await
    }

    pub(crate) async fn with_start_data_scheduler_session_tools(
        pool: PgPool,
        catalog: pb::GoNativeCatalog,
        scheduler: canterlot_hub::config::SchedulerConfig,
    ) -> (Self, mpsc::Sender<pb::DataUp>, Streaming<pb::DataDown>) {
        Self::with_start_data_scheduler_capabilities(
            pool,
            catalog,
            scheduler,
            &[
                canterlot_hub::session::CAPABILITY_INSTRUCTIONS_V1,
                canterlot_hub::session::CAPABILITY_SESSION_TOOLS_V1,
            ],
        )
        .await
    }

    async fn with_start_data_scheduler_capabilities(
        pool: PgPool,
        catalog: pb::GoNativeCatalog,
        scheduler: canterlot_hub::config::SchedulerConfig,
        extra: &[&str],
    ) -> (Self, mpsc::Sender<pb::DataUp>, Streaming<pb::DataDown>) {
        let mut g = GrantFixture::new_with_scheduler(pool, extra, None, |_| {}, scheduler).await;
        g.f.report("initial", declarations(), catalog).await;
        (g.f, g.data_tx.unwrap(), g._data_down)
    }
}

impl GrantFixture {
    async fn new(pool: PgPool, extra: &[&str], replay: Option<Uuid>, setup: HelloSetup) -> Self {
        Self::new_with_scheduler(
            pool,
            extra,
            replay,
            setup,
            canterlot_hub::config::SchedulerConfig::default(),
        )
        .await
    }

    async fn new_with_scheduler(
        pool: PgPool,
        extra: &[&str],
        replay: Option<Uuid>,
        setup: HelloSetup,
        scheduler: canterlot_hub::config::SchedulerConfig,
    ) -> Self {
        let hub = testkit::spawn_test_hub_with(
            pool.clone(),
            TestHubOptions {
                test_go_native_execution: true,
                http: Some(testkit::test_http_config()),
                scheduler,
                ..Default::default()
            },
        )
        .await;
        let machine = machines::add(&pool, hub.installation.owner_id, "synthetic")
            .await
            .unwrap();
        let (peer, data_tx, data_down, data_hello) =
            open_grant_peer(&hub, &machine, extra, replay, setup).await;
        let mut fixture = Self {
            f: Fixture {
                pool,
                hub,
                machine,
                peer,
            },
            data_tx: Some(data_tx),
            _data_down: data_down,
            data_hello,
        };
        fixture
            .f
            .report("grant-ready", declarations(), catalog())
            .await;
        fixture
    }

    async fn replace_report(&mut self, marker: &str) {
        let journal = self.f.peer.journal.clone();
        let report = report(marker, Some(declarations()), Some(catalog()));
        self.f
            .peer
            .tx
            .send(pb::ControlUp {
                msg: Some(Up::MachineReport(report)),
            })
            .await
            .unwrap();
        self.f
            .peer
            .tx
            .send(pb::ControlUp {
                msg: Some(Up::CjRecords(pb::JournalRecords {
                    journal_id: journal.clone(),
                    records: Vec::new(),
                })),
            })
            .await
            .unwrap();
        timeout(WAIT, async {
            loop {
                let frame = next_down(&mut self.f.peer).await;
                if let Some(pb::control_down::Msg::CjAck(ack)) = frame.msg
                    && ack.journal_id == journal
                {
                    break;
                }
            }
        })
        .await
        .expect("replacement report CjAck");
        let machine = self.f.machine.machine_id;
        timeout(WAIT, async {
            loop {
                if self
                    .f
                    .hub
                    .registry
                    .testkit_report_sync_state(machine, self.f.peer.connection)
                    .is_some_and(|(_, pending)| !pending)
                {
                    return;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("replacement report sync");
    }

    async fn attach_replacement_data(&mut self) {
        let channel = Endpoint::from_shared(format!("https://{}", self.f.hub.addr))
            .unwrap()
            .tls_config(
                ClientTlsConfig::new()
                    .ca_certificate(Certificate::from_pem(&self.f.hub.pki.ca_pem))
                    .domain_name("localhost"),
            )
            .unwrap()
            .connect()
            .await
            .unwrap();
        let (data_tx, data_rx) = mpsc::channel(16);
        data_tx
            .send(pb::DataUp {
                msg: Some(pb::data_up::Msg::Hello(self.data_hello.clone())),
            })
            .await
            .unwrap();
        let mut request = Request::new(ReceiverStream::new(data_rx));
        let mut token: tonic::metadata::MetadataValue<_> =
            format!("Bearer {}", self.f.machine.token).parse().unwrap();
        token.set_sensitive(true);
        request.metadata_mut().insert("authorization", token);
        let mut down = pb::worker_data_client::WorkerDataClient::new(channel)
            .data(request)
            .await
            .unwrap()
            .into_inner();
        let Some(pb::data_down::Msg::HelloReply(reply)) =
            down.message().await.unwrap().unwrap().msg
        else {
            panic!("replacement Data hello reply missing");
        };
        match reply.result {
            Some(pb::hello_reply::Result::Accepted(_)) => {}
            Some(pb::hello_reply::Result::Rejected(rejection)) => {
                panic!("replacement Data hello rejected: {:?}", rejection.reason())
            }
            None => panic!("replacement Data hello reply empty"),
        }
        self.data_tx = Some(data_tx);
        self._data_down = down;
        timeout(WAIT, async {
            loop {
                if self
                    .f
                    .hub
                    .registry
                    .session_info(self.f.machine.machine_id)
                    .is_some_and(|info| info.data_attached)
                {
                    return;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("replacement Data attached");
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
        Self::with_offers(pool, &[]).await
    }

    async fn with_offers(pool: PgPool, extra: &[&str]) -> Self {
        Self::with_history(pool, extra, None).await
    }

    // Воркер с уже открытыми журналами объявляет их до воспроизведения
    // сохранённого запуска. Хаб затем принимает обе последовательности.
    async fn with_history(pool: PgPool, extra: &[&str], replay: Option<Uuid>) -> Self {
        Self::with_hellos(pool, extra, replay, |_| {}).await
    }

    async fn with_hellos(
        pool: PgPool,
        extra: &[&str],
        replay: Option<Uuid>,
        setup: HelloSetup,
    ) -> Self {
        let mut g = GrantFixture::new(pool, extra, replay, setup).await;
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
        let sj = replay.unwrap_or_else(Uuid::now_v7);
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

    async fn ready_ticket(&mut self, draft: &GrantDraft) -> PersistedInputReadinessTicket {
        self.ready_ticket_with_offer(draft, None).await
    }

    async fn ready_ticket_with_offer(
        &mut self,
        draft: &GrantDraft,
        offer: Option<Uuid>,
    ) -> PersistedInputReadinessTicket {
        self.observed_ticket(draft, offer).await.0
    }

    async fn observed_ticket(
        &mut self,
        draft: &GrantDraft,
        offer: Option<Uuid>,
    ) -> (PersistedInputReadinessTicket, Uuid, Uuid) {
        self.indicated_ticket(draft, offer, None).await
    }

    async fn indicated_ticket(
        &mut self,
        draft: &GrantDraft,
        offer: Option<Uuid>,
        indication: Option<bool>,
    ) -> (PersistedInputReadinessTicket, Uuid, Uuid) {
        let command = self.key_command(draft.command).await;
        let registry = self.g.f.hub.registry.clone();
        let control = self.control();
        let key = testkit::NativeOperationKey {
            conversation: self.conversation,
            operation_id: draft.operation,
            command: &command,
        };
        let pending = testkit::start_persisted_native_input_probe(
            &self.g.f.pool,
            &registry,
            control,
            key,
            &self.credential(),
            ReleaseGates::tests_with_native_input_and_catalog(),
            &LimitsConfig::default(),
        )
        .await
        .expect("probe eligibility")
        .expect("eligible exact FIFO head");
        let probe = loop {
            let frame = next_down(&mut self.g.f.peer).await;
            match frame.msg {
                Some(pb::control_down::Msg::GoNativeInputProbe(probe)) => break probe,
                Some(_) => {}
                None => panic!("Control closed before probe"),
            }
        };
        assert_eq!(probe.request_id, pending.request_id());
        let request = probe.request_id.parse().unwrap();
        let offer = offer.unwrap_or_else(Uuid::now_v7);
        self.g
            .f
            .peer
            .tx
            .send(pb::ControlUp {
                msg: Some(Up::GoNativeInputReadinessReply(
                    pb::GoNativeInputReadinessReply {
                        go_native_input_reconcile_v1: indication,
                        correlation: Some(probe),
                        status: pb::GoNativeInputReadinessStatus::ProbeReady as i32,
                        offer_id: offer.to_string(),
                    },
                )),
            })
            .await
            .unwrap();
        let ticket = timeout(WAIT, pending.wait()).await.unwrap().unwrap();
        (ticket, request, offer)
    }

    async fn issue(
        &self,
        ticket: PersistedInputReadinessTicket,
    ) -> Result<testkit::PersistedInputGrant, testkit::NativeGrantError> {
        ticket
            .issue(&self.g.f.pool, self.control(), &LimitsConfig::default())
            .await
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
    RevokeApproval,
    ExpireQuota,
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
        GrantMutation::RevokeApproval => {
            assert!(!input.1);
            let active: i64 = sqlx::query_scalar(
                "select count(*) from go_native_owner_approvals
                  where owner_id=$1 and state='active'",
            )
            .bind(n.owner())
            .fetch_one(&n.g.f.pool)
            .await
            .unwrap();
            assert_eq!(active, 0, "approval must be revoked");
        }
        GrantMutation::ExpireQuota => {
            assert!(!input.1);
            let stale: bool = sqlx::query_scalar(
                "select exists(select 1 from go_usage_snapshots where owner_id=$1
                    and hub_started_at < clock_timestamp()-interval '5 minutes')",
            )
            .bind(n.owner())
            .fetch_one(&n.g.f.pool)
            .await
            .unwrap();
            assert!(stale, "quota snapshot must be expired");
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
        GrantMutation::RevokeApproval => {
            let changed = sqlx::query(
                "update go_native_owner_approvals
                    set state='revoked', revoked_at=clock_timestamp()
                  where owner_id=$1 and state='active'",
            )
            .bind(n.owner())
            .execute(&n.g.f.pool)
            .await
            .unwrap()
            .rows_affected();
            assert_eq!(changed, 1);
        }
        GrantMutation::ExpireQuota => {
            let changed = sqlx::query(
                "update go_usage_snapshots
                    set hub_started_at=clock_timestamp()-interval '6 minutes'
                  where owner_id=$1",
            )
            .bind(n.owner())
            .execute(&n.g.f.pool)
            .await
            .unwrap()
            .rows_affected();
            assert!(changed >= 1);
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
    let grant = n.issue(ticket).await.unwrap();
    let resume =
        n.g.f
            .hub
            .faults
            .pause_next(canterlot_hub::fault_injection::Point::BeforeCommandSend);
    grant
        .enqueue(&n.g.f.pool, n.control(), &LimitsConfig::default())
        .await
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
    assert_after_issue_charge(&n, &draft).await;
    shutdown(n).await;
}

#[cfg(feature = "fault-injection")]
async fn run_after_issue_case(pool: PgPool, mutation: GrantMutation) {
    let mut n = GrantNative::new(pool).await;
    let draft = n.draft("synthetic grant enqueue");
    n.submit(&draft).await;
    let ticket = n.ready_ticket(&draft).await;
    let grant = n.issue(ticket).await.unwrap();
    mutate_after_issue(&n, &draft, mutation).await;
    let enqueued = grant
        .enqueue(&n.g.f.pool, n.control(), &LimitsConfig::default())
        .await;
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

struct GrantCounts {
    commands: i64,
    reservations: i64,
    inputs: i64,
    assignments: i64,
    intents: i64,
    input_events: i64,
    next_seq: i64,
}

async fn grant_counts(n: &GrantNative) -> GrantCounts {
    sqlx::query_as::<_, (i64, i64, i64, i64, i64, i64, i64)>(
        "select
           (select count(*) from commands where conversation_id=$1),
           (select count(*) from go_native_reservations where conversation_id=$1),
           (select count(*) from inputs where conversation_id=$1),
           (select count(*) from quota_turn_assignments where conversation_id=$1),
           (select count(*) from go_native_transfer_intents i
              join go_native_reservations r using(command_id)
              join commands c on c.id=r.command_id
             where r.conversation_id=$1 and c.kind='go_native_input'),
           (select count(*) from events where conversation_id=$1
              and kind in ('input_queued','input_state_changed')),
           (select next_input_seq from queue_state where conversation_id=$1)",
    )
    .bind(n.conversation)
    .fetch_one(&n.g.f.pool)
    .await
    .map(|row| GrantCounts {
        commands: row.0,
        reservations: row.1,
        inputs: row.2,
        assignments: row.3,
        intents: row.4,
        input_events: row.5,
        next_seq: row.6,
    })
    .unwrap()
}

async fn wait_data_detached(n: &GrantNative) {
    timeout(WAIT, async {
        loop {
            if n.g
                .f
                .hub
                .registry
                .session_info(n.g.f.machine.machine_id)
                .is_none_or(|info| !info.data_attached)
            {
                return;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("data detach observed");
}

async fn cancel_queued_request(n: &GrantNative, draft: &GrantDraft) {
    let outcome = cancel_input(
        &n.g.f.pool,
        n.owner(),
        draft.input,
        "grant-before-cancel",
        Uuid::now_v7(),
    )
    .await
    .unwrap();
    assert_eq!(
        outcome,
        canterlot_hub::delivery::control::CancelOutcome::Cancelled
    );
    let (state, assignment): (String, String) = sqlx::query_as(
        "select i.state,a.state from inputs i
           join quota_turn_assignments a on a.turn_id=i.command_id where i.id=$1",
    )
    .bind(draft.input)
    .fetch_one(&n.g.f.pool)
    .await
    .unwrap();
    assert_eq!(state, "cancelled");
    assert_eq!(assignment, "cancelled");
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum BeforeIssueCase {
    Cancel,
    StopPause,
    RevokeApproval,
    ExpireQuota,
    ClosedQueue,
    StoppedExecution,
    NonHead,
    ReplacedScope,
}

async fn before_issue_case(pool: PgPool, case: BeforeIssueCase) {
    let mut n = GrantNative::new(pool).await;
    let draft = n.draft("synthetic grant before issue");
    n.submit(&draft).await;
    let ticket = n.ready_ticket(&draft).await;
    assert!(ticket.is_current());
    let before = grant_counts(&n).await;
    match case {
        BeforeIssueCase::Cancel => cancel_queued_request(&n, &draft).await,
        BeforeIssueCase::StopPause => {
            request_stop_execution(
                &n.g.f.pool,
                n.owner(),
                n.conversation,
                false,
                "grant-before-stop",
                Uuid::now_v7(),
            )
            .await
            .unwrap();
            let pauses: serde_json::Value = sqlx::query_scalar(
                "select pause_reasons from queue_state where conversation_id=$1",
            )
            .bind(n.conversation)
            .fetch_one(&n.g.f.pool)
            .await
            .unwrap();
            assert!(pauses.to_string().contains("user_stop"));
        }
        BeforeIssueCase::RevokeApproval => {
            let changed = sqlx::query(
                "update go_native_owner_approvals
                    set state='revoked', revoked_at=clock_timestamp()
                  where owner_id=$1 and state='active'",
            )
            .bind(n.owner())
            .execute(&n.g.f.pool)
            .await
            .unwrap()
            .rows_affected();
            assert_eq!(changed, 1);
        }
        BeforeIssueCase::ExpireQuota => {
            let changed = sqlx::query(
                "update go_usage_snapshots
                    set hub_started_at=clock_timestamp()-interval '6 minutes'
                  where owner_id=$1",
            )
            .bind(n.owner())
            .execute(&n.g.f.pool)
            .await
            .unwrap()
            .rows_affected();
            assert!(changed >= 1);
        }
        BeforeIssueCase::ClosedQueue => {
            sqlx::query("update queue_state set closed=true where conversation_id=$1")
                .bind(n.conversation)
                .execute(&n.g.f.pool)
                .await
                .unwrap();
        }
        BeforeIssueCase::StoppedExecution => {
            sqlx::query("update executions set state='stopped', outcome='user_stop' where id=$1")
                .bind(n.execution)
                .execute(&n.g.f.pool)
                .await
                .unwrap();
        }
        BeforeIssueCase::NonHead => {
            let mut tx = n.g.f.pool.begin().await.unwrap();
            sqlx::query("update inputs set input_seq=2 where id=$1")
                .bind(draft.input)
                .execute(&mut *tx)
                .await
                .unwrap();
            let command = Uuid::now_v7();
            let input = Uuid::now_v7();
            sqlx::query(
                "insert into commands(id,machine_id,conversation_id,kind,payload,delivery_state)
                 values($1,$2,$3,'deliver_input','{}'::jsonb,'held')",
            )
            .bind(command)
            .bind(n.g.f.machine.machine_id)
            .bind(n.conversation)
            .execute(&mut *tx)
            .await
            .unwrap();
            sqlx::query(
                "insert into inputs(id,conversation_id,owner_id,input_seq,idempotency_key,content,state,command_id,received_at)
                 values($1,$2,$3,1,$4,'[{\"type\":\"text\",\"text\":\"blocking\"}]'::jsonb,'queued',$5,clock_timestamp())",
            )
            .bind(input)
            .bind(n.conversation)
            .bind(n.owner())
            .bind(input.to_string())
            .bind(command)
            .execute(&mut *tx)
            .await
            .unwrap();
            tx.commit().await.unwrap();
        }
        BeforeIssueCase::ReplacedScope => {
            n.g.replace_report("grant-replaced-scope").await;
            assert!(!ticket.is_current());
        }
    }
    let error = ticket
        .issue(&n.g.f.pool, n.control(), &LimitsConfig::default())
        .await
        .unwrap_err();
    if case == BeforeIssueCase::ReplacedScope {
        assert!(matches!(error, testkit::NativeGrantError::StaleScope));
    } else {
        assert!(
            matches!(error, testkit::NativeGrantError::Refused),
            "{case:?}: unexpected {error:?}"
        );
    }
    assert!(association::rows(&n.g.f.pool).await.is_empty());
    let after = grant_counts(&n).await;
    assert_eq!(after.intents, 0, "{case:?}");
    assert_eq!(
        after.inputs,
        before.inputs + i64::from(case == BeforeIssueCase::NonHead)
    );
    assert_eq!(
        after.assignments, before.assignments,
        "{case:?}: assignment must not change"
    );
    let slot: (String, Option<Uuid>, Option<i32>) = sqlx::query_as(
        "select run_slot,run_slot_input_id,run_slot_attempt from queue_state where conversation_id=$1",
    )
    .bind(n.conversation)
    .fetch_one(&n.g.f.pool)
    .await
    .unwrap();
    assert_eq!(slot, ("free".into(), None, None), "{case:?}");
    let (state, assignment): (String, String) = sqlx::query_as(
        "select i.state,a.state from inputs i
           join quota_turn_assignments a on a.turn_id=i.command_id where i.id=$1",
    )
    .bind(draft.input)
    .fetch_one(&n.g.f.pool)
    .await
    .unwrap();
    match case {
        BeforeIssueCase::Cancel => {
            assert_eq!(state, "cancelled");
            assert_eq!(assignment, "cancelled");
        }
        _ => {
            assert_eq!(state, "queued");
            assert_eq!(assignment, "assigned");
        }
    }
    let marker = send_marker(&n).await;
    let frames = drain_until_marker(&mut n.g.f.peer, marker).await;
    assert_eq!(delivered_wrappers(&frames), 0, "{case:?}");
    assert_control_alive(&mut n.g.f.peer, 500).await;
    shutdown(n).await;
}

async fn before_issue_case_test(case: BeforeIssueCase) {
    let pool = testkit::db().await;
    before_issue_case(pool, case).await;
}

#[tokio::test]
async fn persisted_grant_before_issue_cancel_refuses() {
    before_issue_case_test(BeforeIssueCase::Cancel).await;
}

#[tokio::test]
async fn persisted_grant_before_issue_stop_pause_refuses() {
    before_issue_case_test(BeforeIssueCase::StopPause).await;
}

#[tokio::test]
async fn persisted_grant_before_issue_revoked_approval_refuses() {
    before_issue_case_test(BeforeIssueCase::RevokeApproval).await;
}

#[tokio::test]
async fn persisted_grant_before_issue_expired_quota_refuses() {
    before_issue_case_test(BeforeIssueCase::ExpireQuota).await;
}

#[tokio::test]
async fn persisted_grant_before_issue_closed_queue_refuses() {
    before_issue_case_test(BeforeIssueCase::ClosedQueue).await;
}

#[tokio::test]
async fn persisted_grant_before_issue_stopped_execution_refuses() {
    before_issue_case_test(BeforeIssueCase::StoppedExecution).await;
}

#[tokio::test]
async fn persisted_grant_before_issue_non_head_refuses() {
    before_issue_case_test(BeforeIssueCase::NonHead).await;
}

#[tokio::test]
async fn persisted_grant_before_issue_replaced_scope_refuses() {
    before_issue_case_test(BeforeIssueCase::ReplacedScope).await;
}

async fn assert_after_issue_charge(n: &GrantNative, draft: &GrantDraft) {
    let slot: (String, Option<Uuid>, Option<i32>) = sqlx::query_as(
        "select run_slot,run_slot_input_id,run_slot_attempt from queue_state where conversation_id=$1",
    )
    .bind(n.conversation)
    .fetch_one(&n.g.f.pool)
    .await
    .unwrap();
    assert_eq!(slot, ("dispatching".into(), Some(draft.input), Some(1)));
    let input = input_row(n, draft.input).await;
    assert_eq!(input.0, "dispatched");
    let assignment: String =
        sqlx::query_scalar("select state from quota_turn_assignments where turn_id=$1")
            .bind(draft.command)
            .fetch_one(&n.g.f.pool)
            .await
            .unwrap();
    assert_eq!(assignment, "assigned");
    let intents: i64 =
        sqlx::query_scalar("select count(*) from go_native_transfer_intents where command_id=$1")
            .bind(draft.command)
            .fetch_one(&n.g.f.pool)
            .await
            .unwrap();
    assert_eq!(intents, 1);
}

async fn after_issue_mutation_case(pool: PgPool, mutation: GrantMutation) {
    let mut n = GrantNative::new(pool).await;
    let draft = n.draft("synthetic grant after issue");
    n.submit(&draft).await;
    let ticket = n.ready_ticket(&draft).await;
    let grant = n.issue(ticket).await.unwrap();
    let before = grant_counts(&n).await;
    mutate_after_issue(&n, &draft, mutation).await;
    let error = grant
        .enqueue(&n.g.f.pool, n.control(), &LimitsConfig::default())
        .await
        .unwrap_err();
    assert!(
        matches!(error, testkit::NativeGrantError::Refused),
        "{mutation:?}: unexpected {error:?}"
    );
    assert_after_issue_charge(&n, &draft).await;
    let after = grant_counts(&n).await;
    assert_eq!(after.intents, 1);
    assert_eq!(after.inputs, before.inputs);
    let marker = send_marker(&n).await;
    let frames = drain_until_marker(&mut n.g.f.peer, marker).await;
    assert_eq!(delivered_wrappers(&frames), 0, "{mutation:?}");
    assert_control_alive(&mut n.g.f.peer, 600).await;
    shutdown(n).await;
}

async fn after_issue_mutation_test(mutation: GrantMutation) {
    let pool = testkit::db().await;
    after_issue_mutation_case(pool, mutation).await;
}

#[tokio::test]
async fn persisted_grant_after_issue_revoked_approval_refuses() {
    after_issue_mutation_test(GrantMutation::RevokeApproval).await;
}

#[tokio::test]
async fn persisted_grant_after_issue_expired_quota_refuses() {
    after_issue_mutation_test(GrantMutation::ExpireQuota).await;
}

#[cfg(feature = "fault-injection")]
async fn dequeue_mutation_case(pool: PgPool, mutation: GrantMutation) {
    let mut n = GrantNative::new(pool).await;
    let draft = n.draft("synthetic grant dequeue proof");
    n.submit(&draft).await;
    let ticket = n.ready_ticket(&draft).await;
    let grant = n.issue(ticket).await.unwrap();
    let resume =
        n.g.f
            .hub
            .faults
            .pause_next(canterlot_hub::fault_injection::Point::BeforeCommandSend);
    grant
        .enqueue(&n.g.f.pool, n.control(), &LimitsConfig::default())
        .await
        .unwrap();
    let resume = timeout(WAIT, resume).await.unwrap().unwrap();
    mutate_after_issue(&n, &draft, mutation).await;
    let marker = send_marker(&n).await;
    resume.send(()).unwrap();
    let frames = drain_until_marker(&mut n.g.f.peer, marker).await;
    assert_eq!(delivered_wrappers(&frames), 0, "{mutation:?}");
    assert_after_issue_charge(&n, &draft).await;
    assert_control_alive(&mut n.g.f.peer, 700).await;
    shutdown(n).await;
}

#[cfg(feature = "fault-injection")]
#[tokio::test]
async fn persisted_grant_dequeue_revoked_approval_prevents_wrapper() {
    let pool = testkit::db().await;
    dequeue_mutation_case(pool, GrantMutation::RevokeApproval).await;
}

#[cfg(feature = "fault-injection")]
#[tokio::test]
async fn persisted_grant_dequeue_expired_quota_prevents_wrapper() {
    let pool = testkit::db().await;
    dequeue_mutation_case(pool, GrantMutation::ExpireQuota).await;
}

#[tokio::test]
async fn persisted_grant_already_issued_ticket_cannot_enqueue() {
    let pool = testkit::db().await;
    let mut n = GrantNative::new(pool).await;
    let draft = n.draft("synthetic grant already issued");
    n.submit(&draft).await;
    let offer = Uuid::now_v7();
    let ticket = n.ready_ticket_with_offer(&draft, Some(offer)).await;
    n.issue_low_level(&draft, offer).await;
    let before = grant_counts(&n).await;
    let error = n.issue(ticket).await.unwrap_err();
    assert!(
        matches!(error, testkit::NativeGrantError::AlreadyIssued),
        "{error:?}"
    );
    assert_after_issue_charge(&n, &draft).await;
    let after = grant_counts(&n).await;
    assert_eq!(after.commands, before.commands);
    assert_eq!(after.reservations, before.reservations);
    assert_eq!(after.inputs, before.inputs);
    assert_eq!(after.assignments, before.assignments);
    assert_eq!(after.intents, 1);
    assert_eq!(after.next_seq, before.next_seq);
    let command = n.key_command(draft.command).await;
    let mut tx = n.g.f.pool.begin().await.unwrap();
    let replay = testkit::materialize_native_input_issue_in_tx(
        &mut tx,
        &n.g.f.hub.registry,
        n.control(),
        testkit::NativeOperationKey {
            conversation: n.conversation,
            operation_id: draft.operation,
            command: &command,
        },
        offer,
        &LimitsConfig::default(),
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();
    assert_eq!(replay, Some(testkit::NativeIssueOutcome::AlreadyIssued));
    assert!(association::rows(&n.g.f.pool).await.is_empty());
    let marker = send_marker(&n).await;
    let frames = drain_until_marker(&mut n.g.f.peer, marker).await;
    assert_eq!(delivered_wrappers(&frames), 0);
    assert_control_alive(&mut n.g.f.peer, 800).await;
    shutdown(n).await;
}

#[tokio::test]
async fn persisted_grant_competing_probes_allow_only_latest_ticket() {
    let pool = testkit::db().await;
    let mut n = GrantNative::new(pool).await;
    let draft = n.draft("synthetic grant competing probes");
    n.submit(&draft).await;
    let first = n.ready_ticket(&draft).await;
    assert!(first.is_current());
    let second = n.ready_ticket(&draft).await;
    assert!(!first.is_current());
    assert!(second.is_current());
    let before = grant_counts(&n).await;
    let error = n.issue(first).await.unwrap_err();
    assert!(matches!(error, testkit::NativeGrantError::StaleScope));
    assert_eq!(grant_counts(&n).await.intents, 0);
    assert_eq!(grant_counts(&n).await.inputs, before.inputs);
    let grant = n.issue(second).await.unwrap();
    assert!(grant.is_current());
    grant
        .enqueue(&n.g.f.pool, n.control(), &LimitsConfig::default())
        .await
        .unwrap();
    let marker = send_marker(&n).await;
    let frames = drain_until_marker(&mut n.g.f.peer, marker).await;
    assert_eq!(delivered_wrappers(&frames), 1);
    assert_control_alive(&mut n.g.f.peer, 850).await;
    shutdown(n).await;
}

#[tokio::test]
async fn persisted_grant_probe_wrong_operation_credential_and_release_refused() {
    let pool = testkit::db().await;
    let mut n = GrantNative::new(pool).await;
    let draft = n.draft("synthetic grant wrong probe");
    n.submit(&draft).await;
    let command = n.key_command(draft.command).await;
    let wrong = testkit::NativeOperationKey {
        conversation: n.conversation,
        operation_id: Uuid::now_v7(),
        command: &command,
    };
    let pending = testkit::start_persisted_native_input_probe(
        &n.g.f.pool,
        &n.g.f.hub.registry,
        n.control(),
        wrong,
        &n.credential(),
        ReleaseGates::tests_with_native_input_and_catalog(),
        &LimitsConfig::default(),
    )
    .await
    .unwrap();
    assert!(pending.is_none());
    let right = testkit::NativeOperationKey {
        conversation: n.conversation,
        operation_id: draft.operation,
        command: &command,
    };
    let error = testkit::start_persisted_native_input_probe(
        &n.g.f.pool,
        &n.g.f.hub.registry,
        n.control(),
        right,
        b"wrong-credential",
        ReleaseGates::tests_with_native_input_and_catalog(),
        &LimitsConfig::default(),
    )
    .await
    .unwrap_err();
    assert!(matches!(
        error,
        testkit::NativeGrantError::Enqueue(
            canterlot_hub::session::NativeCommandEnqueueError::StaleScope
        )
    ));
    let error = testkit::start_persisted_native_input_probe(
        &n.g.f.pool,
        &n.g.f.hub.registry,
        n.control(),
        right,
        &n.credential(),
        ReleaseGates::tests_without_go_native_execution(),
        &LimitsConfig::default(),
    )
    .await
    .unwrap_err();
    assert!(matches!(
        error,
        testkit::NativeGrantError::Enqueue(
            canterlot_hub::session::NativeCommandEnqueueError::ReleaseDisabled
        )
    ));
    let before = grant_counts(&n).await;
    assert_eq!(before.intents, 0);
    let marker = send_marker(&n).await;
    let frames = drain_until_marker(&mut n.g.f.peer, marker).await;
    assert_eq!(delivered_wrappers(&frames), 0);
    assert_eq!(grant_counts(&n).await.intents, 0);
    assert_control_alive(&mut n.g.f.peer, 900).await;
    shutdown(n).await;
}

#[tokio::test]
async fn persisted_grant_low_level_transport_cannot_deliver_saved_command() {
    let pool = testkit::db().await;
    let mut n = GrantNative::new(pool).await;
    let draft = n.draft("synthetic grant raw transport");
    n.submit(&draft).await;
    let command = n.key_command(draft.command).await;
    let registry = n.g.f.hub.registry.clone();
    let control = n.control();
    let key = testkit::NativeOperationKey {
        conversation: n.conversation,
        operation_id: draft.operation,
        command: &command,
    };
    let mut tx = n.g.f.pool.begin().await.unwrap();
    let scope = testkit::check_native_reserved_eligibility_in_tx(
        &mut tx,
        &registry,
        control,
        key,
        &LimitsConfig::default(),
    )
    .await
    .unwrap()
    .unwrap()
    .scope;
    tx.rollback().await.unwrap();
    let target = canterlot_hub::session::ReadinessTarget {
        scope,
        conversation: n.conversation,
        operation: draft.operation,
        execution: n.execution,
        generation: 1,
        command: draft.command,
        attempt: 1,
    };
    let pending = registry
        .start_test_input_probe(
            ReleaseGates::tests_with_native_input_and_catalog(),
            target,
            &n.credential(),
            &command,
        )
        .unwrap();
    let probe = loop {
        let frame = next_down(&mut n.g.f.peer).await;
        match frame.msg {
            Some(pb::control_down::Msg::GoNativeInputProbe(probe)) => break probe,
            Some(_) => {}
            None => panic!("Control closed before raw probe"),
        }
    };
    let offer = Uuid::now_v7();
    n.g.f
        .peer
        .tx
        .send(pb::ControlUp {
            msg: Some(Up::GoNativeInputReadinessReply(
                pb::GoNativeInputReadinessReply {
                    go_native_input_reconcile_v1: None,
                    correlation: Some(probe),
                    status: pb::GoNativeInputReadinessStatus::ProbeReady as i32,
                    offer_id: offer.to_string(),
                },
            )),
        })
        .await
        .unwrap();
    let ticket = timeout(WAIT, pending.wait()).await.unwrap().unwrap();
    ticket
        .enqueue_test_input(draft.operation, &n.credential(), command)
        .unwrap();
    let command_id = n.key_command(draft.command).await;
    assert_eq!(command_id.command_id, draft.command.to_string());
    let marker = send_marker(&n).await;
    let frames = drain_until_marker(&mut n.g.f.peer, marker).await;
    assert_eq!(delivered_wrappers(&frames), 0);
    assert_eq!(grant_counts(&n).await.intents, 0);
    let slot: (String, Option<Uuid>, Option<i32>) = sqlx::query_as(
        "select run_slot,run_slot_input_id,run_slot_attempt from queue_state where conversation_id=$1",
    )
    .bind(n.conversation)
    .fetch_one(&n.g.f.pool)
    .await
    .unwrap();
    assert_eq!(slot, ("free".into(), None, None));
    assert_control_alive(&mut n.g.f.peer, 950).await;
    shutdown(n).await;
}

#[tokio::test]
async fn persisted_grant_probe_requires_eligible_head_and_live_execution() {
    let pool = testkit::db().await;
    let mut n = GrantNative::new(pool).await;
    let draft = n.draft("synthetic grant probe refusals");
    n.submit(&draft).await;
    let before = grant_counts(&n).await;
    let command = n.key_command(draft.command).await;
    for (case, apply, revert) in [
        (
            "closed",
            "update queue_state set closed=true where conversation_id=$1",
            "update queue_state set closed=false where conversation_id=$1",
        ),
        (
            "pause",
            "update queue_state set pause_reasons='[{\"reason\":\"user_stop\"}]'::jsonb where conversation_id=$1",
            "update queue_state set pause_reasons='[]'::jsonb where conversation_id=$1",
        ),
        (
            "stopped-execution",
            "update executions set state='stopped', outcome='user_stop' where id=$1",
            "update executions set state='running', outcome=null where id=$1",
        ),
    ] {
        let target_id = if case == "stopped-execution" {
            n.execution
        } else {
            n.conversation
        };
        sqlx::query(apply)
            .bind(target_id)
            .execute(&n.g.f.pool)
            .await
            .unwrap();
        let key = testkit::NativeOperationKey {
            conversation: n.conversation,
            operation_id: draft.operation,
            command: &command,
        };
        let pending = testkit::start_persisted_native_input_probe(
            &n.g.f.pool,
            &n.g.f.hub.registry,
            n.control(),
            key,
            &n.credential(),
            ReleaseGates::tests_with_native_input_and_catalog(),
            &LimitsConfig::default(),
        )
        .await
        .unwrap();
        assert!(pending.is_none(), "{case}");
        let marker = send_marker(&n).await;
        let frames = drain_until_marker(&mut n.g.f.peer, marker).await;
        assert_eq!(delivered_wrappers(&frames), 0, "{case}");
        sqlx::query(revert)
            .bind(target_id)
            .execute(&n.g.f.pool)
            .await
            .unwrap();
        assert_eq!(grant_counts(&n).await.intents, before.intents, "{case}");
    }
    // non-head input under locks
    let mut tx = n.g.f.pool.begin().await.unwrap();
    sqlx::query("update inputs set input_seq=2 where id=$1")
        .bind(draft.input)
        .execute(&mut *tx)
        .await
        .unwrap();
    let blocking_command = Uuid::now_v7();
    let blocking_input = Uuid::now_v7();
    sqlx::query(
        "insert into commands(id,machine_id,conversation_id,kind,payload,delivery_state)
         values($1,$2,$3,'deliver_input','{}'::jsonb,'held')",
    )
    .bind(blocking_command)
    .bind(n.g.f.machine.machine_id)
    .bind(n.conversation)
    .execute(&mut *tx)
    .await
    .unwrap();
    sqlx::query(
        "insert into inputs(id,conversation_id,owner_id,input_seq,idempotency_key,content,state,command_id,received_at)
         values($1,$2,$3,1,$4,'[{\"type\":\"text\",\"text\":\"blocking\"}]'::jsonb,'queued',$5,clock_timestamp())",
    )
    .bind(blocking_input)
    .bind(n.conversation)
    .bind(n.owner())
    .bind(blocking_input.to_string())
    .bind(blocking_command)
    .execute(&mut *tx)
    .await
    .unwrap();
    tx.commit().await.unwrap();
    let key = testkit::NativeOperationKey {
        conversation: n.conversation,
        operation_id: draft.operation,
        command: &command,
    };
    let pending = testkit::start_persisted_native_input_probe(
        &n.g.f.pool,
        &n.g.f.hub.registry,
        n.control(),
        key,
        &n.credential(),
        ReleaseGates::tests_with_native_input_and_catalog(),
        &LimitsConfig::default(),
    )
    .await
    .unwrap();
    assert!(pending.is_none());
    assert_control_alive(&mut n.g.f.peer, 970).await;
    shutdown(n).await;
}

#[tokio::test]
async fn persisted_grant_a_rollback_leaves_no_issue_and_allows_fresh_probe() {
    let pool = testkit::db().await;
    let mut n = GrantNative::new(pool).await;
    let draft = n.draft("synthetic grant rollback issue");
    n.submit(&draft).await;
    let before = grant_counts(&n).await;
    let ticket = n.ready_ticket(&draft).await;
    let error = ticket
        .test_rollback_issue(&n.g.f.pool, n.control(), &LimitsConfig::default())
        .await
        .unwrap_err();
    assert!(matches!(error, testkit::NativeGrantError::Refused));
    let after = grant_counts(&n).await;
    assert_eq!(after.intents, 0);
    assert_eq!(after.commands, before.commands);
    assert_eq!(after.reservations, before.reservations);
    assert_eq!(after.inputs, before.inputs);
    assert_eq!(after.assignments, before.assignments);
    assert_eq!(after.input_events, before.input_events);
    assert_eq!(after.next_seq, before.next_seq);
    let input = input_row(&n, draft.input).await;
    assert_eq!(input.0, "queued");
    let slot: (String, Option<Uuid>, Option<i32>) = sqlx::query_as(
        "select run_slot,run_slot_input_id,run_slot_attempt from queue_state where conversation_id=$1",
    )
    .bind(n.conversation)
    .fetch_one(&n.g.f.pool)
    .await
    .unwrap();
    assert_eq!(slot, ("free".into(), None, None));
    let marker = send_marker(&n).await;
    let frames = drain_until_marker(&mut n.g.f.peer, marker).await;
    assert_eq!(delivered_wrappers(&frames), 0);
    assert!(association::rows(&n.g.f.pool).await.is_empty());
    let fresh = n.ready_ticket(&draft).await;
    let grant = n.issue(fresh).await.unwrap();
    grant
        .enqueue(&n.g.f.pool, n.control(), &LimitsConfig::default())
        .await
        .unwrap();
    let marker = send_marker(&n).await;
    let frames = drain_until_marker(&mut n.g.f.peer, marker).await;
    assert_eq!(delivered_wrappers(&frames), 1);
    assert_after_issue_charge(&n, &draft).await;
    assert_control_alive(&mut n.g.f.peer, 980).await;
    shutdown(n).await;
}

#[tokio::test]
async fn persisted_grant_a_lost_ack_keeps_charge_and_cannot_enqueue() {
    let pool = testkit::db().await;
    let mut n = GrantNative::new(pool).await;
    let draft = n.draft("synthetic grant lost ack issue");
    n.submit(&draft).await;
    let (ticket, request, offer) = n.observed_ticket(&draft, None).await;
    let error = ticket
        .test_lost_ack_issue(&n.g.f.pool, n.control(), &LimitsConfig::default())
        .await
        .unwrap_err();
    assert!(matches!(error, testkit::NativeGrantError::Ambiguous));
    assert_after_issue_charge(&n, &draft).await;
    let counts = grant_counts(&n).await;
    assert_eq!(counts.intents, 1);
    let command = n.key_command(draft.command).await;
    let key = testkit::NativeOperationKey {
        conversation: n.conversation,
        operation_id: draft.operation,
        command: &command,
    };
    let pending = testkit::start_persisted_native_input_probe(
        &n.g.f.pool,
        &n.g.f.hub.registry,
        n.control(),
        key,
        &n.credential(),
        ReleaseGates::tests_with_native_input_and_catalog(),
        &LimitsConfig::default(),
    )
    .await
    .unwrap();
    assert!(pending.is_none(), "lost ack must not authorize regrant");
    let marker = send_marker(&n).await;
    let frames = drain_until_marker(&mut n.g.f.peer, marker).await;
    assert_eq!(delivered_wrappers(&frames), 0);
    assert_control_alive(&mut n.g.f.peer, 990).await;
    assert_eq!(
        association::rows(&n.g.f.pool).await,
        [(offer, request, 1, None)]
    );
    shutdown(n).await;
}

#[tokio::test]
async fn persisted_grant_b_rollback_after_private_enqueue_attempts_once() {
    let pool = testkit::db().await;
    let mut n = GrantNative::new(pool).await;
    let draft = n.draft("synthetic grant rollback enqueue");
    n.submit(&draft).await;
    let ticket = n.ready_ticket(&draft).await;
    let grant = n.issue(ticket).await.unwrap();
    let error = grant
        .test_rollback_enqueue_after_private(
            &n.g.f.pool,
            n.control(),
            &LimitsConfig::default(),
            async {},
        )
        .await
        .unwrap_err();
    assert!(matches!(error, testkit::NativeGrantError::Refused));
    let delivered = timeout(WAIT, next_down(&mut n.g.f.peer))
        .await
        .expect("wake of private wrapper after rollback")
        .msg;
    assert!(matches!(
        delivered,
        Some(pb::control_down::Msg::GoNativeInputDelivery(_))
    ));
    assert_after_issue_charge(&n, &draft).await;
    let marker = send_marker(&n).await;
    let frames = drain_until_marker(&mut n.g.f.peer, marker).await;
    assert_eq!(delivered_wrappers(&frames), 0);
    let command = n.key_command(draft.command).await;
    let key = testkit::NativeOperationKey {
        conversation: n.conversation,
        operation_id: draft.operation,
        command: &command,
    };
    let pending = testkit::start_persisted_native_input_probe(
        &n.g.f.pool,
        &n.g.f.hub.registry,
        n.control(),
        key,
        &n.credential(),
        ReleaseGates::tests_with_native_input_and_catalog(),
        &LimitsConfig::default(),
    )
    .await
    .unwrap();
    assert!(
        pending.is_none(),
        "no automatic regrant after private yield"
    );
    assert_control_alive(&mut n.g.f.peer, 1010).await;
    shutdown(n).await;
}

#[cfg(feature = "fault-injection")]
#[tokio::test]
async fn persisted_grant_b_rollback_private_cancel_before_wake_prevents_wrapper() {
    let pool = testkit::db().await;
    let mut n = GrantNative::new(pool).await;
    let draft = n.draft("synthetic grant post-enqueue cancel");
    n.submit(&draft).await;
    let ticket = n.ready_ticket(&draft).await;
    let grant = n.issue(ticket).await.unwrap();
    let owner = n.owner();
    let input = draft.input;
    let cancel_pool = n.g.f.pool.clone();
    let pause =
        n.g.f
            .hub
            .faults
            .pause_next(canterlot_hub::fault_injection::Point::BeforeCommandSend);
    let error = grant
        .test_rollback_enqueue_after_private(
            &n.g.f.pool,
            n.control(),
            &LimitsConfig::default(),
            async {
                let outcome = cancel_input(
                    &cancel_pool,
                    owner,
                    input,
                    "grant-post-enqueue-cancel",
                    Uuid::now_v7(),
                )
                .await
                .unwrap();
                assert!(matches!(
                    outcome,
                    canterlot_hub::delivery::control::CancelOutcome::CancelRequested { .. }
                ));
            },
        )
        .await
        .unwrap_err();
    assert!(matches!(error, testkit::NativeGrantError::Refused));
    let resume = timeout(WAIT, pause)
        .await
        .expect("armed dequeue barrier observed before cancellation release")
        .unwrap();
    resume.send(()).unwrap();
    assert_after_issue_charge(&n, &draft).await;
    assert!(input_row(&n, draft.input).await.1);
    let marker = send_marker(&n).await;
    let frames = drain_until_marker(&mut n.g.f.peer, marker).await;
    assert_eq!(delivered_wrappers(&frames), 0);
    let command = n.key_command(draft.command).await;
    let key = testkit::NativeOperationKey {
        conversation: n.conversation,
        operation_id: draft.operation,
        command: &command,
    };
    let pending = testkit::start_persisted_native_input_probe(
        &n.g.f.pool,
        &n.g.f.hub.registry,
        n.control(),
        key,
        &n.credential(),
        ReleaseGates::tests_with_native_input_and_catalog(),
        &LimitsConfig::default(),
    )
    .await
    .unwrap();
    assert!(pending.is_none());
    assert_control_alive(&mut n.g.f.peer, 1020).await;
    shutdown(n).await;
}
#[tokio::test]
async fn persisted_grant_after_issue_replaced_scope_refuses() {
    let pool = testkit::db().await;
    let mut n = GrantNative::new(pool).await;
    let draft = n.draft("synthetic grant replaced scope after issue");
    n.submit(&draft).await;
    let ticket = n.ready_ticket(&draft).await;
    let grant = n.issue(ticket).await.unwrap();
    n.g.replace_report("grant-after-issue-replaced").await;
    assert!(!grant.is_current());
    let error = grant
        .enqueue(&n.g.f.pool, n.control(), &LimitsConfig::default())
        .await
        .unwrap_err();
    assert!(matches!(error, testkit::NativeGrantError::StaleScope));
    assert_after_issue_charge(&n, &draft).await;
    let marker = send_marker(&n).await;
    let frames = drain_until_marker(&mut n.g.f.peer, marker).await;
    assert_eq!(delivered_wrappers(&frames), 0);
    assert_control_alive(&mut n.g.f.peer, 1100).await;
    shutdown(n).await;
}

async fn after_issue_progressed_case(pool: PgPool, facts: bool) {
    let mut n = GrantNative::new(pool).await;
    let draft = n.draft("synthetic grant progressed");
    n.submit(&draft).await;
    let ticket = n.ready_ticket(&draft).await;
    let grant = n.issue(ticket).await.unwrap();
    if facts {
        let token = n.g.f.machine.token.clone();
        let cj = n.cj;
        commit_ingest(
            &n.g.f.pool,
            n.g.f.machine.machine_id,
            &token,
            JournalKind::Cj,
            cj,
            2,
            vec![stored_body(&draft.command.to_string(), 1)],
        )
        .await;
        let input = input_row(&n, draft.input).await;
        assert_eq!(input.0, "on_machine");
    } else {
        sqlx::query(
            "update queue_state set run_slot='running', run_slot_input_id=$2,
                    run_slot_attempt=null where conversation_id=$1",
        )
        .bind(n.conversation)
        .bind(draft.input)
        .execute(&n.g.f.pool)
        .await
        .unwrap();
    }
    let error = grant
        .enqueue(&n.g.f.pool, n.control(), &LimitsConfig::default())
        .await
        .unwrap_err();
    assert!(
        matches!(error, testkit::NativeGrantError::Refused),
        "{error:?}"
    );
    let intents: i64 =
        sqlx::query_scalar("select count(*) from go_native_transfer_intents where command_id=$1")
            .bind(draft.command)
            .fetch_one(&n.g.f.pool)
            .await
            .unwrap();
    assert_eq!(intents, 1);
    let assignment: String =
        sqlx::query_scalar("select state from quota_turn_assignments where turn_id=$1")
            .bind(draft.command)
            .fetch_one(&n.g.f.pool)
            .await
            .unwrap();
    assert_eq!(assignment, "assigned");
    let marker = send_marker(&n).await;
    let frames = drain_until_marker(&mut n.g.f.peer, marker).await;
    assert_eq!(delivered_wrappers(&frames), 0);
    assert_control_alive(&mut n.g.f.peer, 1200).await;
    shutdown(n).await;
}

#[tokio::test]
async fn persisted_grant_after_issue_progressed_facts_refuses() {
    let pool = testkit::db().await;
    after_issue_progressed_case(pool, true).await;
}

#[tokio::test]
async fn persisted_grant_after_issue_progressed_slot_refuses() {
    let pool = testkit::db().await;
    after_issue_progressed_case(pool, false).await;
}

#[tokio::test]
async fn persisted_grant_after_issue_closed_queue_refuses() {
    let pool = testkit::db().await;
    let mut n = GrantNative::new(pool).await;
    let draft = n.draft("synthetic grant closed queue");
    n.submit(&draft).await;
    let ticket = n.ready_ticket(&draft).await;
    let grant = n.issue(ticket).await.unwrap();
    sqlx::query("update queue_state set closed=true where conversation_id=$1")
        .bind(n.conversation)
        .execute(&n.g.f.pool)
        .await
        .unwrap();
    let error = grant
        .enqueue(&n.g.f.pool, n.control(), &LimitsConfig::default())
        .await
        .unwrap_err();
    assert!(matches!(error, testkit::NativeGrantError::Refused));
    assert_after_issue_charge(&n, &draft).await;
    let marker = send_marker(&n).await;
    let frames = drain_until_marker(&mut n.g.f.peer, marker).await;
    assert_eq!(delivered_wrappers(&frames), 0);
    assert_control_alive(&mut n.g.f.peer, 1300).await;
    shutdown(n).await;
}

#[cfg(feature = "fault-injection")]
#[tokio::test]
async fn persisted_grant_after_issue_full_queue_refuses_without_reissue() {
    let pool = testkit::db().await;
    let mut n = GrantNative::new(pool).await;
    let draft = n.draft("synthetic grant full queue");
    n.submit(&draft).await;
    let ticket = n.ready_ticket(&draft).await;
    let grant = n.issue(ticket).await.unwrap();
    let pause =
        n.g.f
            .hub
            .faults
            .pause_next(canterlot_hub::fault_injection::Point::BeforeCommandSend);
    let (first_id, first_marker) = ordinary_marker(n.execution);
    let sender =
        n.g.f
            .hub
            .registry
            .command_sender(n.g.f.machine.machine_id)
            .unwrap();
    sender.try_send(first_marker).unwrap();
    let resume = timeout(WAIT, pause).await.unwrap().unwrap();
    let mut last_id = first_id;
    let mut full = false;
    for _ in 0..130 {
        let (id, marker) = ordinary_marker(n.execution);
        match sender.try_send(marker) {
            Ok(()) => last_id = id,
            Err(mpsc::error::TrySendError::Full(_)) => {
                full = true;
                break;
            }
            Err(other) => panic!("unexpected queue error: {other:?}"),
        }
    }
    assert!(full, "control queue must fill");
    let error = grant
        .enqueue(&n.g.f.pool, n.control(), &LimitsConfig::default())
        .await
        .unwrap_err();
    assert!(
        matches!(
            error,
            testkit::NativeGrantError::Enqueue(
                canterlot_hub::session::NativeCommandEnqueueError::Full
            )
        ),
        "{error:?}"
    );
    assert_after_issue_charge(&n, &draft).await;
    let command = n.key_command(draft.command).await;
    let key = testkit::NativeOperationKey {
        conversation: n.conversation,
        operation_id: draft.operation,
        command: &command,
    };
    let pending = testkit::start_persisted_native_input_probe(
        &n.g.f.pool,
        &n.g.f.hub.registry,
        n.control(),
        key,
        &n.credential(),
        ReleaseGates::tests_with_native_input_and_catalog(),
        &LimitsConfig::default(),
    )
    .await
    .unwrap();
    assert!(pending.is_none(), "no automatic reissue on full queue");
    resume.send(()).unwrap();
    let frames = drain_until_marker(&mut n.g.f.peer, last_id).await;
    assert_eq!(delivered_wrappers(&frames), 0);
    assert_control_alive(&mut n.g.f.peer, 1400).await;
    shutdown(n).await;
}

#[cfg(feature = "fault-injection")]
#[tokio::test]
async fn persisted_grant_replaced_data_between_commit_and_yield_prevents_wrapper() {
    let pool = testkit::db().await;
    let mut n = GrantNative::new(pool).await;
    let draft = n.draft("synthetic grant replaced data");
    n.submit(&draft).await;
    let ticket = n.ready_ticket(&draft).await;
    let grant = n.issue(ticket).await.unwrap();
    let pause =
        n.g.f
            .hub
            .faults
            .pause_next(canterlot_hub::fault_injection::Point::BeforePrivateDeliveryYield);
    grant
        .enqueue(&n.g.f.pool, n.control(), &LimitsConfig::default())
        .await
        .unwrap();
    let resume = timeout(WAIT, pause).await.unwrap().unwrap();
    drop(n.g.data_tx.take());
    wait_data_detached(&n).await;
    n.g.attach_replacement_data().await;
    let marker = send_marker(&n).await;
    resume.send(()).unwrap();
    let frames = drain_until_marker(&mut n.g.f.peer, marker).await;
    assert_eq!(delivered_wrappers(&frames), 0);
    assert_after_issue_charge(&n, &draft).await;
    assert_control_alive(&mut n.g.f.peer, 1500).await;
    shutdown(n).await;
}

#[tokio::test]
async fn persisted_grant_positive_control_has_exact_accounting() {
    let pool = testkit::db().await;
    let mut n = GrantNative::new(pool).await;
    let draft = n.draft("synthetic grant exact positive");
    n.submit(&draft).await;
    let submitted = grant_counts(&n).await;
    let ticket = n.ready_ticket(&draft).await;
    let grant = n.issue(ticket).await.unwrap();
    let issuance = grant.issuance_id();
    let intent: (Uuid, i32) = sqlx::query_as(
        "select issuance_id,dispatch_attempt from go_native_transfer_intents where command_id=$1",
    )
    .bind(draft.command)
    .fetch_one(&n.g.f.pool)
    .await
    .unwrap();
    assert_eq!(intent, (issuance, 1));
    grant
        .enqueue(&n.g.f.pool, n.control(), &LimitsConfig::default())
        .await
        .unwrap();
    let after = grant_counts(&n).await;
    assert_eq!(after.commands, submitted.commands);
    assert_eq!(after.reservations, submitted.reservations);
    assert_eq!(after.inputs, submitted.inputs);
    assert_eq!(after.assignments, submitted.assignments);
    assert_eq!(after.intents, 1);
    assert_eq!(after.input_events, submitted.input_events + 1);
    assert_eq!(after.next_seq, submitted.next_seq);
    assert_after_issue_charge(&n, &draft).await;
    let marker = send_marker(&n).await;
    let frames = drain_until_marker(&mut n.g.f.peer, marker).await;
    assert_eq!(delivered_wrappers(&frames), 1);
    assert_eq!(grant_counts(&n).await.intents, 1);
    assert_control_alive(&mut n.g.f.peer, 1600).await;
    shutdown(n).await;
}

#[path = "grant/association.rs"]
mod association;

#[cfg(feature = "fault-injection")]
#[path = "grant/decision.rs"]
mod decision;

#[path = "grant/observation.rs"]
mod observation;
