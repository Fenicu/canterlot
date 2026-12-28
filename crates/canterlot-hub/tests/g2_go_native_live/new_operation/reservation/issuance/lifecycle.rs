#[path = "lifecycle/terminal.rs"]
mod terminal;

use super::*;
use base64::{Engine as _, engine::general_purpose::STANDARD};
use canterlot_hub::delivery::control::{
    CancelOutcome, ControlError, EditInput, StopExecutionOutcome, StopOutcome, cancel_input,
    request_edit_input, request_stop, request_stop_execution, request_stop_guarded_in_tx,
};
use canterlot_hub::delivery::submit::ContentBlock;
use canterlot_hub::delivery::{SubmitInput, submit_service_note_in_tx};
use canterlot_hub::ingest::{Ingest, IngestError, IngestOutcome, JournalKind};
use canterlot_hub::model::InputState;
use canterlot_hub::testkit::{
    NativeInputError, NativeInputOutcome, NativeInputRequest, NativeIssueOutcome,
};
use pb::record_body::Body;
use prost::Message;
use sha2::{Digest, Sha256};
use sqlx::PgConnection;
use std::future::Future;

const MATERIALIZE_QUEUE: &str = "select * from queue_state where conversation_id=$1 for update";
const STOP_QUEUE: &str = "select q.* from queue_state q join conversations c on c.id = q.conversation_id where q.conversation_id = $1 and c.owner_id = $2 for update of q";

async fn wait_queue_exact<F: Future>(
    observer: &mut PgConnection,
    waiter: i32,
    holder: i32,
    conversation: Uuid,
    stage: &'static str,
    expected_query: &'static str,
    operation: F,
) -> Result<(), F::Output> {
    tokio::select! {
        result = operation => {
            eprintln!("waiter {waiter} finished before {stage} queue lock held by {holder}");
            Err(result)
        },
        barrier = super::wait_for_issuance_lock(
            observer,
            waiter,
            holder,
            conversation,
            stage,
            expected_query,
        ) => {
            let _ = barrier;
            Ok(())
        }
    }
}

fn control(n: &Native) -> approval::ExecutionControl {
    approval::ExecutionControl::capture(&n.f.hub.registry, n.f.scope()).unwrap()
}

fn content(text: &str) -> Vec<ContentBlock> {
    vec![ContentBlock::Text { text: text.into() }]
}

async fn open_control_with_truncated(
    hub: &TestHub,
    machine: &NewMachine,
    offers: &[&str],
    journal: String,
    connection: Uuid,
    truncated: Vec<pb::JournalTruncation>,
) -> Peer {
    timeout(WAIT, async {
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
        let (tx, rx) = mpsc::channel(8);
        tx.send(pb::ControlUp {
            msg: Some(Up::Hello(pb::Hello {
                installation_id: hub.installation.installation_id.to_string(),
                restore_generation: hub.installation.restore_generation.to_string(),
                machine_id: machine.machine_id.to_string(),
                connection_id: connection.to_string(),
                cj_journal_id: journal.clone(),
                boot_id: Uuid::now_v7().to_string(),
                protocol_version: PROTOCOL_VERSION,
                stream_kind: pb::StreamKind::Control as i32,
                optional_capabilities: offers.iter().map(|cap| (*cap).into()).collect(),
                cursors: truncated
                    .iter()
                    .map(|entry| pb::JournalCursor {
                        journal_id: entry.journal_id.clone(),
                        first_stored_seq: 0,
                        last_seq: entry.last_intact_seq,
                        acked_seq_known_to_worker: 0,
                    })
                    .collect(),
                truncated: truncated.clone(),
                ..Default::default()
            })),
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
        let Some(pb::control_down::Msg::HelloReply(reply)) =
            down.message().await.unwrap().unwrap().msg
        else {
            panic!("fixture Control hello reply missing");
        };
        let hello = match reply.result {
            Some(pb::hello_reply::Result::Accepted(hello)) => hello,
            Some(pb::hello_reply::Result::Rejected(rejection)) => {
                panic!("fixture Control hello rejected: {:?}", rejection.reason())
            }
            None => panic!("fixture Control hello reply empty"),
        };
        Peer {
            connection,
            journal,
            accepted: hello.capabilities,
            tx,
            down,
        }
    })
    .await
    .expect("Control hello report receipt")
}

fn shared_source_report(marker: &str) -> pb::MachineReport {
    let mut single = catalog();
    let mut entry = single.entries.remove(0);
    entry.usage_source = MAIN.1.into();
    entry.models = vec![model(MODEL, &["low"], "low")];
    single.entries = vec![entry];
    report(marker, Some(declarations()), Some(single))
}

async fn commit_report(peer: &mut Peer, report: pb::MachineReport) {
    let journal = peer.journal.clone();
    peer.tx
        .send(pb::ControlUp {
            msg: Some(Up::MachineReport(report)),
        })
        .await
        .unwrap();
    peer.tx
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
            match peer
                .down
                .message()
                .await
                .unwrap()
                .expect("Control still open")
                .msg
                .unwrap()
            {
                pb::control_down::Msg::CjAck(ack) if ack.journal_id == journal => break,
                _ => {}
            }
        }
    })
    .await
    .expect("replacement report CjAck");
}

pub(super) async fn live_approval_proof(
    f: &Fixture,
    binding: &pb::GoNativeExecutionBinding,
) -> bool {
    let control = approval::ExecutionControl::capture(&f.hub.registry, f.scope()).unwrap();
    let mut tx = f.pool.begin().await.unwrap();
    let proof = approval::prove_execution_in_tx(
        &mut tx,
        &f.hub.registry,
        control,
        binding,
        &LimitsConfig::default(),
    )
    .await
    .unwrap();
    tx.rollback().await.unwrap();
    proof.is_some()
}

/// Настоящий `Hello.truncated` вместо прямой записи метаданных: хаб сам пишет
/// `journal_losses` и стоп по отчёту воркера. Замена Control обязана заново
/// получить обычный отчёт и живое доказательство согласия, иначе отказ будет
/// вызван протухшим профилем, а не журналом.
pub(super) async fn rehandshake_with_truncated(
    f: Fixture,
    truncated: Vec<pb::JournalTruncation>,
) -> Fixture {
    let Fixture {
        pool,
        hub,
        machine,
        peer: old,
    } = f;
    let Peer {
        connection,
        journal,
        accepted: _,
        tx,
        down,
    } = old;
    drop(tx);
    timeout(WAIT, async {
        let mut down = down;
        while down.message().await.unwrap().is_some() {}
    })
    .await
    .expect("retired Control stream ended");
    assert_eq!(hub.registry.connection_id(machine.machine_id), None);
    let mut peer = open_control_with_truncated(
        &hub,
        &machine,
        &[PILOT, V1, NATIVE],
        journal,
        connection,
        truncated,
    )
    .await;
    commit_report(&mut peer, shared_source_report("shared-source")).await;
    wait_synced(&hub, machine.machine_id, peer.connection).await;
    Fixture {
        pool,
        hub,
        machine,
        peer,
    }
}

async fn report_truncated(n: Native, truncated: Vec<pb::JournalTruncation>) -> Native {
    let Native {
        f,
        conversation,
        execution,
        binding,
        start,
        start_operation,
        cj,
        sj,
    } = n;
    let f = rehandshake_with_truncated(f, truncated).await;
    let replacement = Native {
        f,
        conversation,
        execution,
        binding,
        start,
        start_operation,
        cj,
        sj,
    };
    assert!(
        live_approval_proof(&replacement.f, &replacement.binding).await,
        "replacement Control must keep ordinary live approval eligibility"
    );
    replacement
}

async fn report_cj(n: Native, last_intact_seq: u64) -> Native {
    let cj = n.cj.to_string();
    report_truncated(
        n,
        vec![pb::JournalTruncation {
            journal_id: cj,
            last_intact_seq,
        }],
    )
    .await
}

async fn report_sj(n: Native, sj: Uuid, last_intact_seq: u64) -> Native {
    report_truncated(
        n,
        vec![pb::JournalTruncation {
            journal_id: sj.to_string(),
            last_intact_seq,
        }],
    )
    .await
}

async fn journal_report(n: &Native, journal: Uuid) -> Option<(i64, i64)> {
    sqlx::query_as("select last_intact_seq,committed_seq from journal_losses where journal_id=$1")
        .bind(journal)
        .fetch_optional(&n.f.pool)
        .await
        .unwrap()
}

async fn journal_stop(n: &Native, journal: Uuid) -> Option<(String, i64, String)> {
    sqlx::query_as("select kind,seq,reason from journal_stops where journal_id=$1")
        .bind(journal)
        .fetch_optional(&n.f.pool)
        .await
        .unwrap()
}

async fn journal_cursor(n: &Native, journal: Uuid) -> Option<i64> {
    sqlx::query_scalar(
        "select committed_seq from journal_cursors where journal_id=$1 and machine_id=$2",
    )
    .bind(journal)
    .bind(n.f.scope().machine)
    .fetch_optional(&n.f.pool)
    .await
    .unwrap()
}

async fn finished_events(n: &Native, command_id: Uuid) -> i64 {
    sqlx::query_scalar(
        "select count(*) from events where conversation_id=$1 and kind='run_finished'
           and payload->>'input_command_id'=$2",
    )
    .bind(n.conversation)
    .bind(command_id.to_string())
    .fetch_one(&n.f.pool)
    .await
    .unwrap()
}

#[derive(Clone)]
struct Draft {
    operation: Uuid,
    command: Uuid,
    input: Uuid,
    key: String,
    content: Vec<ContentBlock>,
    received: DateTime<Utc>,
    correlation: Uuid,
    origin: Option<serde_json::Value>,
}

impl Draft {
    fn new(text: &str) -> Self {
        Self {
            operation: Uuid::now_v7(),
            command: Uuid::now_v7(),
            input: Uuid::now_v7(),
            key: Uuid::now_v7().to_string(),
            content: content(text),
            received: Utc::now(),
            correlation: Uuid::now_v7(),
            origin: None,
        }
    }

    fn request<'a>(
        &'a self,
        n: &'a Native,
        binding: &'a pb::GoNativeExecutionBinding,
    ) -> NativeInputRequest<'a> {
        self.request_as(
            n,
            binding,
            testkit::OperationAuthority::DirectOwner { owner: n.owner() },
        )
    }

    fn request_as<'a>(
        &'a self,
        n: &'a Native,
        binding: &'a pb::GoNativeExecutionBinding,
        authority: testkit::OperationAuthority,
    ) -> NativeInputRequest<'a> {
        self.request_owned_with_authority(
            n.owner(),
            n.conversation,
            n.execution,
            binding,
            authority,
        )
    }

    fn request_owned<'a>(
        &'a self,
        owner: Uuid,
        conversation: Uuid,
        execution: Uuid,
        binding: &'a pb::GoNativeExecutionBinding,
    ) -> NativeInputRequest<'a> {
        self.request_owned_with_authority(
            owner,
            conversation,
            execution,
            binding,
            testkit::OperationAuthority::DirectOwner { owner },
        )
    }

    fn request_owned_with_authority<'a>(
        &'a self,
        owner: Uuid,
        conversation: Uuid,
        execution: Uuid,
        binding: &'a pb::GoNativeExecutionBinding,
        authority: testkit::OperationAuthority,
    ) -> NativeInputRequest<'a> {
        NativeInputRequest {
            owner,
            conversation,
            execution,
            execution_generation: 1,
            binding,
            operation_id: self.operation,
            command_id: self.command,
            input_id: self.input,
            idempotency_key: &self.key,
            content: &self.content,
            received_at: self.received,
            correlation_id: self.correlation,
            origin: self.origin.as_ref(),
            authority,
        }
    }
}

struct Native {
    f: Fixture,
    conversation: Uuid,
    execution: Uuid,
    binding: pb::GoNativeExecutionBinding,
    start: pb::Command,
    start_operation: Uuid,
    cj: Uuid,
    sj: Option<Uuid>,
}

impl Native {
    fn owner(&self) -> Uuid {
        self.f.scope().owner
    }

    async fn raw(pool: PgPool) -> Self {
        let mut f = Fixture::new(pool).await;
        activate(&f).await;
        policy(&f, 100.0, 100.0, 5).await;
        let binding = bind_shared_source(&mut f, 0).await;
        let (conversation, execution) = target(&f, &binding).await;
        let start = start_command(conversation, execution, &binding, "");
        let start_operation = Uuid::now_v7();
        let mut tx = f.pool.begin().await.unwrap();
        assert!(
            reserve(&f, &mut tx, conversation, start_operation, &start)
                .await
                .expect("start reservation")
                .assignment
                .is_none()
        );
        tx.commit().await.unwrap();
        let cj = f.peer.journal.parse().unwrap();
        Self {
            f,
            conversation,
            execution,
            binding,
            start,
            start_operation,
            cj,
            sj: None,
        }
    }

    async fn new(pool: PgPool) -> Self {
        let mut n = Self::raw(pool).await;
        n.issue_start_intent().await;
        n.store_start_cj().await;
        n.launch_start_sj().await;
        n
    }

    async fn reported(pool: PgPool, last_intact_seq: u64) -> Self {
        let n = Self::raw(pool).await;
        let mut n = report_cj(n, last_intact_seq).await;
        n.issue_start_intent().await;
        n.store_start_cj().await;
        n.launch_start_sj().await;
        n
    }

    async fn issue_start_intent(&self) {
        let control = control(self);
        let key = testkit::NativeOperationKey {
            conversation: self.conversation,
            operation_id: self.start_operation,
            command: &self.start,
        };
        let mut tx = self.f.pool.begin().await.unwrap();
        assert_eq!(
            record_intent(&self.f, &mut tx, control, key, Uuid::now_v7()).await,
            Some(testkit::TransferIntentResult::Recorded)
        );
        tx.commit().await.unwrap();
    }

    async fn store_start_cj(&self) {
        self.commit_ingest(
            JournalKind::Cj,
            self.cj,
            1,
            vec![stored(&self.start.command_id, 1)],
        )
        .await;
    }

    async fn launch_start_sj(&mut self) -> Uuid {
        let sj = Uuid::now_v7();
        self.commit_ingest(JournalKind::Sj, sj, 1, launch(self.execution))
            .await;
        self.sj = Some(sj);
        sj
    }

    async fn submit(&self, draft: &Draft) -> Result<NativeInputOutcome, NativeInputError> {
        let control = control(self);
        let binding = self.binding.clone();
        let request = draft.request(self, &binding);
        let mut tx = self.f.pool.begin().await.unwrap();
        let outcome = testkit::submit_native_input_in_tx(
            &mut tx,
            &self.f.hub.registry,
            control,
            &request,
            &LimitsConfig::default(),
        )
        .await?;
        tx.commit().await.unwrap();
        Ok(outcome)
    }

    async fn stored_command(&self, command_id: Uuid) -> pb::Command {
        let payload: String =
            sqlx::query_scalar("select payload->>'native_command' from commands where id=$1")
                .bind(command_id)
                .fetch_one(&self.f.pool)
                .await
                .unwrap();
        let bytes = STANDARD.decode(payload).unwrap();
        pb::Command::decode(bytes.as_slice()).unwrap()
    }

    async fn key_command(&self, command_id: Uuid) -> pb::Command {
        self.stored_command(command_id).await
    }

    async fn issue(
        &self,
        draft: &Draft,
        issuance: Uuid,
    ) -> Result<Option<NativeIssueOutcome>, NativeInputError> {
        let command = self.key_command(draft.command).await;
        let control = control(self);
        let key = testkit::NativeOperationKey {
            conversation: self.conversation,
            operation_id: draft.operation,
            command: &command,
        };
        let mut tx = self.f.pool.begin().await.unwrap();
        let outcome = testkit::materialize_native_input_issue_in_tx(
            &mut tx,
            &self.f.hub.registry,
            control,
            key,
            issuance,
            &LimitsConfig::default(),
        )
        .await?;
        tx.commit().await.unwrap();
        Ok(outcome)
    }

    async fn ingest(
        &self,
        kind: JournalKind,
        journal: Uuid,
        seq: u64,
        bodies: Vec<Body>,
    ) -> Result<IngestOutcome, IngestError> {
        Ingest::new(self.f.pool.clone())
            .apply_batch(
                self.f.scope().machine,
                &Sha256::digest(self.f.machine.token.as_bytes()),
                kind,
                &batch(journal, seq, bodies),
            )
            .await
    }

    async fn commit_ingest(&self, kind: JournalKind, journal: Uuid, seq: u64, bodies: Vec<Body>) {
        let last = seq + bodies.len() as u64 - 1;
        assert_eq!(
            self.ingest(kind, journal, seq, bodies).await.unwrap(),
            IngestOutcome::Committed { up_to_seq: last }
        );
    }

    async fn ship_records(
        &self,
        kind: JournalKind,
        records: pb::JournalRecords,
    ) -> Result<u64, tonic::Status> {
        let ingest = Ingest::new(self.f.pool.clone());
        let credential = Sha256::digest(self.f.machine.token.as_bytes());
        let ack = match kind {
            JournalKind::Cj => {
                canterlot_hub::grpc::Ingest::cj_records(
                    &ingest,
                    self.f.scope().machine,
                    &credential,
                    records,
                )
                .await?
            }
            JournalKind::Sj => {
                canterlot_hub::grpc::Ingest::sj_records(
                    &ingest,
                    self.f.scope().machine,
                    &credential,
                    records,
                )
                .await?
            }
        };
        Ok(ack.up_to_seq)
    }

    async fn ship(
        &self,
        kind: JournalKind,
        journal: Uuid,
        seq: u64,
        bodies: Vec<Body>,
    ) -> Result<u64, tonic::Status> {
        self.ship_records(kind, batch(journal, seq, bodies)).await
    }

    async fn ship_unknown(
        &self,
        kind: JournalKind,
        journal: Uuid,
        seq: u64,
    ) -> Result<u64, tonic::Status> {
        self.ship_records(
            kind,
            pb::JournalRecords {
                journal_id: journal.to_string(),
                records: vec![pb::JournalRecord {
                    seq,
                    body: Some(pb::RecordBody { body: None }),
                }],
            },
        )
        .await
    }

    async fn snapshot(&self) -> Snapshot {
        Snapshot {
            commands: sqlx::query_scalar("select count(*) from commands where conversation_id=$1")
                .bind(self.conversation)
                .fetch_one(&self.f.pool)
                .await
                .unwrap(),
            reservations: sqlx::query_scalar(
                "select count(*) from go_native_reservations where conversation_id=$1",
            )
            .bind(self.conversation)
            .fetch_one(&self.f.pool)
            .await
            .unwrap(),
            inputs: sqlx::query_scalar("select count(*) from inputs where conversation_id=$1")
                .bind(self.conversation)
                .fetch_one(&self.f.pool)
                .await
                .unwrap(),
            assignments: sqlx::query_scalar(
                "select count(*) from quota_turn_assignments where conversation_id=$1",
            )
            .bind(self.conversation)
            .fetch_one(&self.f.pool)
            .await
            .unwrap(),
            intents: sqlx::query_scalar(
                "select count(*) from go_native_transfer_intents i
                   join go_native_reservations r using(command_id)
                   join commands c on c.id=r.command_id
                  where r.conversation_id=$1 and c.kind='go_native_input'",
            )
            .bind(self.conversation)
            .fetch_one(&self.f.pool)
            .await
            .unwrap(),
            start_intents: sqlx::query_scalar(
                "select count(*) from go_native_transfer_intents i
                   join go_native_reservations r using(command_id)
                   join commands c on c.id=r.command_id
                  where r.conversation_id=$1 and c.kind='go_native_start'",
            )
            .bind(self.conversation)
            .fetch_one(&self.f.pool)
            .await
            .unwrap(),
            facts: sqlx::query_scalar(
                "select count(*) from go_native_input_facts f
                   join go_native_reservations r using(command_id)
                  where r.conversation_id=$1",
            )
            .bind(self.conversation)
            .fetch_one(&self.f.pool)
            .await
            .unwrap(),
            input_events: sqlx::query_scalar(
                "select count(*) from events where conversation_id=$1 and kind in ('input_queued','input_state_changed')",
            )
            .bind(self.conversation)
            .fetch_one(&self.f.pool)
            .await
            .unwrap(),
            next_seq: sqlx::query_scalar(
                "select next_input_seq from queue_state where conversation_id=$1",
            )
            .bind(self.conversation)
            .fetch_one(&self.f.pool)
            .await
            .unwrap(),
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
struct Snapshot {
    commands: i64,
    reservations: i64,
    inputs: i64,
    assignments: i64,
    intents: i64,
    start_intents: i64,
    facts: i64,
    input_events: i64,
    next_seq: i64,
}

fn batch(journal: Uuid, first: u64, bodies: Vec<Body>) -> pb::JournalRecords {
    pb::JournalRecords {
        journal_id: journal.to_string(),
        records: (first..)
            .zip(bodies)
            .map(|(seq, body)| pb::JournalRecord {
                seq,
                body: Some(pb::RecordBody { body: Some(body) }),
            })
            .collect(),
    }
}

fn stored(id: &str, attempt: u32) -> Body {
    Body::CommandStored(pb::CommandStored {
        command_id: id.into(),
        dispatch_attempt: attempt,
        machine_time_ms: 123,
    })
}

fn rejected(id: &str, attempt: u32) -> Body {
    Body::CommandRejected(pb::CommandRejected {
        command_id: id.into(),
        dispatch_attempt: attempt,
        reason: "synthetic private detail".into(),
    })
}

fn opened(execution: Uuid) -> Body {
    Body::JournalOpened(pb::JournalOpened {
        execution_id: execution.to_string(),
        generation: 1,
        supervisor_protocol_version: canterlot_proto::limits::IPC_PROTOCOL_VERSION,
    })
}

fn state(execution: Uuid, value: &str) -> Body {
    Body::ExecutionState(pb::ExecutionState {
        execution_id: execution.to_string(),
        generation: 1,
        state: value.into(),
        ..Default::default()
    })
}

fn launch(execution: Uuid) -> Vec<Body> {
    vec![
        opened(execution),
        state(execution, "starting"),
        state(execution, "running"),
    ]
}

fn transmission(id: &str, attempt: u32) -> Body {
    Body::TransmissionStarted(pb::InputTransmissionStarted {
        command_id: id.into(),
        dispatch_attempt: attempt,
        machine_time_ms: 0,
    })
}

fn accepted(id: &str, attempt: u32) -> Body {
    Body::InputAccepted(pb::InputAccepted {
        command_id: id.into(),
        dispatch_attempt: attempt,
        machine_time_ms: 0,
        fork_cut: None,
    })
}

fn input_rejected(id: &str, attempt: u32) -> Body {
    Body::InputRejected(pb::InputRejected {
        command_id: id.into(),
        dispatch_attempt: attempt,
        reason: "synthetic refusal".into(),
    })
}

fn input_withdrawn(id: &str, attempt: u32) -> Body {
    Body::InputWithdrawn(pb::InputWithdrawn {
        command_id: id.into(),
        dispatch_attempt: attempt,
    })
}

fn cancel_won(id: &str, attempt: u32) -> Body {
    Body::CancelWon(pb::InputCancelWon {
        command_id: id.into(),
        dispatch_attempt: attempt,
    })
}

fn cancel_lost(id: &str, attempt: u32, reason: &str) -> Body {
    Body::CancelLost(pb::InputCancelLost {
        command_id: id.into(),
        dispatch_attempt: attempt,
        reason: reason.into(),
    })
}

fn withdraw_refused(id: &str, attempt: u32, reason: &str) -> Body {
    Body::WithdrawRefused(pb::WithdrawRefused {
        command_id: id.into(),
        dispatch_attempt: attempt,
        reason: reason.into(),
    })
}

async fn control_state(n: &Native, command_id: Uuid) -> (String, serde_json::Value) {
    sqlx::query_as("select delivery_state,coalesce(result,'null'::jsonb) from commands where id=$1")
        .bind(command_id)
        .fetch_one(&n.f.pool)
        .await
        .unwrap()
}

async fn input_events(n: &Native, input_id: Uuid) -> i64 {
    sqlx::query_scalar(
        "select count(*) from events where conversation_id=$1 and kind='input_state_changed'
           and payload->>'input_id'=$2",
    )
    .bind(n.conversation)
    .bind(input_id.to_string())
    .fetch_one(&n.f.pool)
    .await
    .unwrap()
}

fn run_finished(execution: Uuid, command: Uuid, adopted: bool) -> Body {
    Body::RunFinished(pb::RunFinished {
        execution_id: execution.to_string(),
        input_command_id: command.to_string(),
        duration_ms: 1000,
        machine_time_ms: 0,
        adopted,
        end: pb::RunEnd::Completed as i32,
        ..Default::default()
    })
}

async fn slot(n: &Native) -> (String, Option<Uuid>, Option<i32>) {
    sqlx::query_as(
        "select run_slot,run_slot_input_id,run_slot_attempt from queue_state where conversation_id=$1",
    )
    .bind(n.conversation)
    .fetch_one(&n.f.pool)
    .await
    .unwrap()
}

async fn input_state(n: &Native, input_id: Uuid) -> (String, bool, Option<i64>, Option<i64>) {
    sqlx::query_as(
        "select state,cancel_requested,transmitted_machine_ms,agent_confirmed_machine_ms
           from inputs where id=$1",
    )
    .bind(input_id)
    .fetch_one(&n.f.pool)
    .await
    .unwrap()
}

async fn assignment(n: &Native, command_id: Uuid) -> (String, Option<DateTime<Utc>>, Option<i64>) {
    sqlx::query_as(
        "select state,transmission_started_at,completion_seq
           from quota_turn_assignments where turn_id=$1",
    )
    .bind(command_id)
    .fetch_one(&n.f.pool)
    .await
    .unwrap()
}

#[tokio::test]
async fn established_native_launch_admits_one_direct_paid_text_input() {
    let n = Native::new(testkit::db().await).await;
    let draft = Draft::new("synthetic native prompt");
    let before = n.snapshot().await;
    let outcome = n.submit(&draft).await.unwrap();
    assert!(!outcome.replayed);
    let submitted = &outcome.submitted;
    assert_eq!(submitted.input_id, draft.input);
    assert_eq!(submitted.command_id, draft.command);
    assert_eq!(submitted.input_seq, 1);
    assert_eq!(submitted.state, InputState::Queued);
    assert_eq!(submitted.go_account.as_deref(), Some(MAIN.1));
    assert!(submitted.go_confirmed);
    let after = n.snapshot().await;
    assert_eq!(after.commands, before.commands + 1);
    assert_eq!(after.reservations, before.reservations + 1);
    assert_eq!(after.inputs, before.inputs + 1);
    assert_eq!(after.assignments, before.assignments + 1);
    assert_eq!(after.intents, before.intents);
    assert_eq!(after.next_seq, 2);
    let command: (String, String, i32) =
        sqlx::query_as("select kind,delivery_state,dispatch_attempt from commands where id=$1")
            .bind(draft.command)
            .fetch_one(&n.f.pool)
            .await
            .unwrap();
    assert_eq!(
        command,
        ("go_native_input".into(), "native_reserved".into(), 1)
    );
    let row: (Option<Uuid>, bool, Option<Uuid>, Option<String>) = sqlx::query_as(
        "select input_id,start_anchor,target_command_id,authority_actor
           from go_native_reservations where command_id=$1",
    )
    .bind(draft.command)
    .fetch_one(&n.f.pool)
    .await
    .unwrap();
    assert_eq!(row, (Some(draft.input), false, None, Some("owner".into())));
    let input: (
        String,
        bool,
        bool,
        Option<serde_json::Value>,
        Option<Uuid>,
        bool,
    ) = sqlx::query_as(
        "select state,owner_authored,direct_owner_input,origin,retry_of,service_note
           from inputs where id=$1 and command_id=$2 and conversation_id=$3 and owner_id=$4",
    )
    .bind(draft.input)
    .bind(draft.command)
    .bind(n.conversation)
    .bind(n.owner())
    .fetch_one(&n.f.pool)
    .await
    .unwrap();
    assert_eq!(input, ("queued".into(), true, true, None, None, false));
    let events: i64 = sqlx::query_scalar(
        "select count(*) from events where conversation_id=$1 and kind='input_queued'
           and payload->>'input_id'=$2 and payload->>'state'='queued'",
    )
    .bind(n.conversation)
    .bind(draft.input.to_string())
    .fetch_one(&n.f.pool)
    .await
    .unwrap();
    assert_eq!(events, 1);
    let ordinary: i64 = sqlx::query_scalar(
        "select count(*) from commands where conversation_id=$1 and kind='deliver_input'",
    )
    .bind(n.conversation)
    .fetch_one(&n.f.pool)
    .await
    .unwrap();
    assert_eq!(
        ordinary, 0,
        "native path must not create an ordinary held input"
    );
    let managed: i64 = sqlx::query_scalar(
        "select (select count(*) from go_chat_bindings where conversation_id=$1)
              + (select count(*) from go_command_bindings where conversation_id=$1)",
    )
    .bind(n.conversation)
    .fetch_one(&n.f.pool)
    .await
    .unwrap();
    assert_eq!(managed, 0, "native path must not create managed Go");
    assert_eq!(workload(&n.f).await.active_paid, 1);
    let assigned = assignment(&n, draft.command).await;
    assert_eq!(assigned.0, "assigned");
    assert_eq!(assigned.1, None);
    let established = {
        let control = control(&n);
        let key = testkit::NativeOperationKey {
            conversation: n.conversation,
            operation_id: n.start_operation,
            command: &n.start,
        };
        let mut tx = n.f.pool.begin().await.unwrap();
        let ok = testkit::native_start_established_in_tx(
            &mut tx,
            &n.f.hub.registry,
            control,
            key,
            &LimitsConfig::default(),
        )
        .await
        .unwrap();
        tx.rollback().await.unwrap();
        ok
    };
    assert!(
        established,
        "positive control: Start launch evidence is exact"
    );
}

#[tokio::test]
async fn unestablished_manual_running_is_refused() {
    let raw = Native::raw(testkit::db().await).await;
    let draft = Draft::new("synthetic unestablished");
    assert!(matches!(
        raw.submit(&draft).await,
        Err(NativeInputError::Refused)
    ));
    let before = raw.snapshot().await;
    sqlx::query("update executions set state='running' where id=$1")
        .bind(raw.execution)
        .execute(&raw.f.pool)
        .await
        .unwrap();
    assert!(
        matches!(raw.submit(&draft).await, Err(NativeInputError::Refused)),
        "a manual state update is not surviving Start evidence"
    );
    assert_eq!(raw.snapshot().await, before);
}

#[tokio::test]
async fn mutated_established_launch_and_binding_are_refused() {
    let n = Native::new(testkit::db().await).await;
    let draft = Draft::new("synthetic mutated");
    for mutation in [
        "starting",
        "stopping",
        "stopped",
        "pending_settings",
        "model",
        "revoked",
        "closed",
        "busy",
        "invalid_generation",
    ] {
        let before = n.snapshot().await;
        let mut tx = n.f.pool.begin().await.unwrap();
        match mutation {
            "starting" => {
                sqlx::query("update executions set state='starting' where conversation_id=$1")
                    .bind(n.conversation)
                    .execute(&mut *tx)
                    .await
                    .unwrap();
            }
            "stopping" => {
                sqlx::query("update executions set state='stopping' where conversation_id=$1")
                    .bind(n.conversation)
                    .execute(&mut *tx)
                    .await
                    .unwrap();
            }
            "stopped" => {
                sqlx::query("update executions set state='stopped',outcome='user_stop' where conversation_id=$1")
                    .bind(n.conversation)
                    .execute(&mut *tx)
                    .await
                    .unwrap();
            }
            "pending_settings" => {
                // Как и проектор активности, берём очередь до изменения разговора.
                locks::hold_queue(&mut tx, n.conversation).await;
                sqlx::query("update conversations set pending_settings='{\"model\":\"opencode-go/other\"}'::jsonb where id=$1")
                    .bind(n.conversation)
                    .execute(&mut *tx)
                    .await
                    .unwrap();
            }
            "model" => {
                locks::hold_queue(&mut tx, n.conversation).await;
                sqlx::query("update conversations set model='opencode-go/other' where id=$1")
                    .bind(n.conversation)
                    .execute(&mut *tx)
                    .await
                    .unwrap();
            }
            "revoked" => {
                let changed = sqlx::query(
                    "update go_native_owner_approvals
                        set state='revoked',revoked_at=clock_timestamp()
                      where owner_id=$1 and state='active'",
                )
                .bind(n.owner())
                .execute(&mut *tx)
                .await
                .unwrap()
                .rows_affected();
                assert_eq!(changed, 1);
            }
            "closed" => {
                sqlx::query("update queue_state set closed=true where conversation_id=$1")
                    .bind(n.conversation)
                    .execute(&mut *tx)
                    .await
                    .unwrap();
            }
            "busy" => {
                sqlx::query("update queue_state set run_slot='dispatching',run_slot_input_id=gen_random_uuid(),run_slot_attempt=1 where conversation_id=$1")
                    .bind(n.conversation)
                    .execute(&mut *tx)
                    .await
                    .unwrap();
            }
            "invalid_generation" => {
                let changed = sqlx::query(
                    "update go_native_pair_generations set state='invalid'
                      where owner_id=$1 and machine_id=$2 and harness=$3
                        and native_profile_id=$4 and source_profile_id=$5
                        and generation=$6",
                )
                .bind(n.owner())
                .bind(n.f.scope().machine)
                .bind(&n.binding.harness)
                .bind(Uuid::parse_str(&n.binding.native_profile_id).unwrap())
                .bind(Uuid::parse_str(&n.binding.source_profile_id).unwrap())
                .bind(n.binding.pair_generation)
                .execute(&mut *tx)
                .await
                .unwrap()
                .rows_affected();
                assert_eq!(changed, 1);
            }
            _ => unreachable!(),
        }
        let binding = n.binding.clone();
        let request = draft.request(&n, &binding);
        let result = testkit::submit_native_input_in_tx(
            &mut tx,
            &n.f.hub.registry,
            control(&n),
            &request,
            &LimitsConfig::default(),
        )
        .await;
        assert!(
            matches!(result, Err(NativeInputError::Refused)),
            "{mutation}: {result:?}"
        );
        tx.rollback().await.unwrap();
        assert_eq!(n.snapshot().await, before, "{mutation}");
    }
    let mut switched = n.binding.clone();
    switched.model = MODEL_SECOND.into();
    let before = n.snapshot().await;
    assert!(matches!(
        n.submit_with_binding(&draft, &switched).await,
        Err(NativeInputError::Refused)
    ));
    let mut free = n.binding.clone();
    free.pricing = pb::GoPricing::Free as i32;
    assert!(matches!(
        n.submit_with_binding(&draft, &free).await,
        Err(NativeInputError::Invalid(_))
    ));
    assert_eq!(n.snapshot().await, before);
}

#[tokio::test]
async fn missing_start_intent_refuses_native_input() {
    // Без исходного намерения Start запуск не установлен даже при совпадающих
    // журналах и ручной отметке running.
    let mut missing = Native::raw(testkit::db().await).await;
    missing.store_start_cj().await;
    missing.launch_start_sj().await;
    sqlx::query("update executions set state='running' where id=$1")
        .bind(missing.execution)
        .execute(&missing.f.pool)
        .await
        .unwrap();
    let draft = Draft::new("synthetic missing intent");
    assert!(matches!(
        missing.submit(&draft).await,
        Err(NativeInputError::Refused)
    ));
    assert_eq!(missing.snapshot().await.inputs, 0);
}

impl Native {
    async fn submit_with_binding(
        &self,
        draft: &Draft,
        binding: &pb::GoNativeExecutionBinding,
    ) -> Result<NativeInputOutcome, NativeInputError> {
        let request = draft.request(self, binding);
        let mut tx = self.f.pool.begin().await.unwrap();
        let outcome = testkit::submit_native_input_in_tx(
            &mut tx,
            &self.f.hub.registry,
            control(self),
            &request,
            &LimitsConfig::default(),
        )
        .await?;
        tx.commit().await.unwrap();
        Ok(outcome)
    }
}

#[tokio::test]
async fn exact_native_replay_is_side_effect_free_and_changed_intent_conflicts() {
    let n = Native::new(testkit::db().await).await;
    let draft = Draft::new("synthetic replay");
    let first = n.submit(&draft).await.unwrap();
    let before = n.snapshot().await;
    let replay = n.submit(&draft).await.unwrap();
    assert!(replay.replayed);
    assert_eq!(replay.submitted, first.submitted);
    assert_eq!(n.snapshot().await, before);

    let mut changed = draft.clone();
    changed.content = content("synthetic changed");
    let request = changed.request(&n, &n.binding);
    let mut tx = n.f.pool.begin().await.unwrap();
    assert!(matches!(
        testkit::submit_native_input_in_tx(
            &mut tx,
            &n.f.hub.registry,
            control(&n),
            &request,
            &LimitsConfig::default()
        )
        .await,
        Err(NativeInputError::Conflict)
    ));
    tx.rollback().await.unwrap();
    assert_eq!(n.snapshot().await, before);

    let mut same_operation = Draft::new("synthetic replay");
    same_operation.operation = draft.operation;
    same_operation.key = Uuid::now_v7().to_string();
    let request = same_operation.request(&n, &n.binding);
    let mut tx = n.f.pool.begin().await.unwrap();
    assert!(matches!(
        testkit::submit_native_input_in_tx(
            &mut tx,
            &n.f.hub.registry,
            control(&n),
            &request,
            &LimitsConfig::default()
        )
        .await,
        Err(NativeInputError::Conflict)
    ));
    tx.rollback().await.unwrap();
    assert_eq!(n.snapshot().await, before);

    let mut switched = n.binding.clone();
    switched.restore_generation = Uuid::now_v7().to_string();
    let request = draft.request(&n, &switched);
    let mut tx = n.f.pool.begin().await.unwrap();
    assert!(matches!(
        testkit::submit_native_input_in_tx(
            &mut tx,
            &n.f.hub.registry,
            control(&n),
            &request,
            &LimitsConfig::default()
        )
        .await,
        Err(NativeInputError::Conflict)
    ));
    tx.rollback().await.unwrap();
    assert_eq!(n.snapshot().await, before);

    assert!(
        approval::disable(&n.f.pool, &n.f.hub.registry, n.f.scope(), MAIN.0)
            .await
            .unwrap()
    );
    let replay = n.submit(&draft).await.unwrap();
    assert!(replay.replayed);
    assert_eq!(replay.submitted, first.submitted);
    assert_eq!(n.snapshot().await, before);
}

#[tokio::test]
async fn unsupported_origins_content_delegation_and_edits_fail_closed() {
    let n = Native::new(testkit::db().await).await;
    let before = n.snapshot().await;
    let mut scheduled = Draft::new("synthetic scheduled");
    scheduled.origin = Some(serde_json::json!({"kind": "schedule"}));
    assert!(matches!(
        n.submit(&scheduled).await,
        Err(NativeInputError::Invalid(_))
    ));
    let mut attachment = Draft::new("synthetic attachment");
    attachment.content.push(ContentBlock::Attachment {
        attachment_id: Uuid::now_v7(),
        name: "synthetic.txt".into(),
        mime: "text/plain".into(),
        size: 1,
        sha256: "a".repeat(64),
        image: false,
    });
    assert!(matches!(
        n.submit(&attachment).await,
        Err(NativeInputError::Invalid(_))
    ));
    let empty = Draft::new("");
    assert!(matches!(
        n.submit(&empty).await,
        Err(NativeInputError::Invalid(_))
    ));
    let mut nul = Draft::new("synthetic");
    nul.content = vec![ContentBlock::Text {
        text: "a\0b".into(),
    }];
    assert!(matches!(
        n.submit(&nul).await,
        Err(NativeInputError::Invalid(_))
    ));
    let delegated = Draft::new("synthetic delegate");
    let request = delegated.request_as(
        &n,
        &n.binding,
        testkit::OperationAuthority::DirectDelegate {
            owner: n.owner(),
            sender: Uuid::now_v7(),
            grant_id: Uuid::now_v7(),
        },
    );
    let mut tx = n.f.pool.begin().await.unwrap();
    assert!(matches!(
        testkit::submit_native_input_in_tx(
            &mut tx,
            &n.f.hub.registry,
            control(&n),
            &request,
            &LimitsConfig::default()
        )
        .await,
        Err(NativeInputError::Invalid(_))
    ));
    tx.rollback().await.unwrap();
    let wrong_owner = Draft::new("synthetic owner");
    let request = wrong_owner.request_as(
        &n,
        &n.binding,
        testkit::OperationAuthority::DirectOwner {
            owner: Uuid::now_v7(),
        },
    );
    let mut tx = n.f.pool.begin().await.unwrap();
    assert!(matches!(
        testkit::submit_native_input_in_tx(
            &mut tx,
            &n.f.hub.registry,
            control(&n),
            &request,
            &LimitsConfig::default()
        )
        .await,
        Err(NativeInputError::Invalid(_))
    ));
    tx.rollback().await.unwrap();
    assert_eq!(n.snapshot().await, before);

    let draft = Draft::new("synthetic editable");
    n.submit(&draft).await.unwrap();
    let err = request_edit_input(
        &n.f.pool,
        EditInput {
            owner_id: n.owner(),
            conversation_id: n.conversation,
            input_id: draft.input,
            text: "synthetic edit".into(),
            attachment_ids: Vec::new(),
            expected_revision: 1,
            idempotency_key: Uuid::now_v7().to_string(),
            correlation_id: Uuid::now_v7(),
        },
    )
    .await
    .unwrap_err();
    assert!(matches!(
        err,
        ControlError::InvalidRequest {
            reason: "native_input_immutable"
        }
    ));
    let (text, revision): (serde_json::Value, i64) =
        sqlx::query_as("select content,revision from inputs where id=$1")
            .bind(draft.input)
            .fetch_one(&n.f.pool)
            .await
            .unwrap();
    assert_eq!(text, serde_json::to_value(&draft.content).unwrap());
    assert_eq!(revision, 1);
}

#[tokio::test]
async fn post_reservation_failure_rolls_back_sequence_workload_and_retry_succeeds() {
    let n = Native::new(testkit::db().await).await;
    let draft = Draft::new("synthetic rollback");
    let before = n.snapshot().await;
    sqlx::raw_sql(
        "create function test_fail_native_input() returns trigger language plpgsql as $$
         begin raise exception 'synthetic insert failure'; end $$;
         create trigger test_fail_native_input before insert on inputs
           for each row execute function test_fail_native_input();",
    )
    .execute(&n.f.pool)
    .await
    .unwrap();
    let err = n.submit(&draft).await.unwrap_err();
    assert!(matches!(err, NativeInputError::Db(_)));
    assert_eq!(n.snapshot().await, before);
    assert_eq!(workload(&n.f).await.active_paid, 0);
    let key_rows: i64 =
        sqlx::query_scalar("select count(*) from idempotency_keys where owner_id=$1 and key=$2")
            .bind(n.owner())
            .bind(&draft.key)
            .fetch_one(&n.f.pool)
            .await
            .unwrap();
    assert_eq!(key_rows, 0);
    sqlx::raw_sql(
        "drop trigger test_fail_native_input on inputs;
         drop function test_fail_native_input();",
    )
    .execute(&n.f.pool)
    .await
    .unwrap();
    let outcome = n.submit(&draft).await.unwrap();
    assert_eq!(outcome.submitted.input_id, draft.input);
    assert_eq!(outcome.submitted.command_id, draft.command);
    assert_eq!(outcome.submitted.input_seq, 1);
    let after = n.snapshot().await;
    assert_eq!(after.commands, before.commands + 1);
    assert_eq!(after.inputs, 1);
    assert_eq!(after.next_seq, 2);
    assert_eq!(workload(&n.f).await.active_paid, 1);
}

#[tokio::test]
async fn last_paid_slot_contention_rechecks_locked_eligibility_and_spends_once() {
    let n = Native::new(testkit::db().await).await;
    sqlx::query("update owners set routing_policy=$2 where id=$1")
        .bind(n.owner())
        .bind(serde_json::json!({"providers": {"opencode": {
            "max_weekly_percent": 100.0, "max_monthly_percent": 68.0
        }}}))
        .execute(&n.f.pool)
        .await
        .unwrap();
    let mut tx = n.f.pool.begin().await.unwrap();
    let now = n.f.now().await;
    let v1 = register(&n.f, &mut tx, &n.binding.harness, now).await;
    mark_v1_input(&mut tx, v1, &n.binding).await;
    quota_turns::mark_turn_transmission_started_in_tx(&mut tx, n.owner(), v1, now)
        .await
        .unwrap();
    tx.commit().await.unwrap();

    // Второй установленный запуск того же владельца: соперничество идёт по
    // общему платному лимиту, а не по занятой очереди одного разговора.
    let (other_conversation, other_execution) = target(&n.f, &n.binding).await;
    let other_start = start_command(other_conversation, other_execution, &n.binding, "");
    let other_operation = Uuid::now_v7();
    let control_n = control(&n);
    let mut tx = n.f.pool.begin().await.unwrap();
    assert!(
        reserve(
            &n.f,
            &mut tx,
            other_conversation,
            other_operation,
            &other_start
        )
        .await
        .expect("second start reservation")
        .assignment
        .is_none()
    );
    assert_eq!(
        record_intent(
            &n.f,
            &mut tx,
            control_n,
            testkit::NativeOperationKey {
                conversation: other_conversation,
                operation_id: other_operation,
                command: &other_start,
            },
            Uuid::now_v7(),
        )
        .await,
        Some(testkit::TransferIntentResult::Recorded)
    );
    tx.commit().await.unwrap();
    n.commit_ingest(
        JournalKind::Cj,
        n.cj,
        2,
        vec![stored(&other_start.command_id, 1)],
    )
    .await;
    let other_sj = Uuid::now_v7();
    n.commit_ingest(JournalKind::Sj, other_sj, 1, launch(other_execution))
        .await;

    let winner = Draft::new("synthetic winner");
    let loser = Draft::new("synthetic loser");
    let mut holding = n.f.pool.begin().await.unwrap();
    let holder = sqlx::query_scalar("select pg_backend_pid()")
        .fetch_one(&mut *holding)
        .await
        .unwrap();
    let winner_binding = n.binding.clone();
    let winner_request = winner.request(&n, &winner_binding);
    let submitted = testkit::submit_native_input_in_tx(
        &mut holding,
        &n.f.hub.registry,
        control(&n),
        &winner_request,
        &LimitsConfig::default(),
    )
    .await
    .unwrap();
    assert_eq!(submitted.submitted.input_id, winner.input);
    let loser_binding = n.binding.clone();
    let mut waiter_tx = n.f.pool.begin().await.unwrap();
    let waiter_pid = super::locks::pid(&mut waiter_tx).await;
    let observer_pool = super::locks::dedicated_pool(&n.f.pool, 1).await;
    let mut observer = observer_pool.acquire().await.unwrap();
    let waiter = async {
        let request = loser.request_owned_with_authority(
            n.owner(),
            other_conversation,
            other_execution,
            &loser_binding,
            testkit::OperationAuthority::DirectOwner { owner: n.owner() },
        );
        let result = testkit::submit_native_input_in_tx(
            &mut waiter_tx,
            &n.f.hub.registry,
            control(&n),
            &request,
            &LimitsConfig::default(),
        )
        .await;
        waiter_tx.commit().await.unwrap();
        result
    };
    tokio::pin!(waiter);
    super::locks::wait(&mut observer, waiter_pid, holder, "owner", &mut waiter)
        .await
        .expect("waiter blocked on owner");
    holding.commit().await.unwrap();
    let result = timeout(WAIT, waiter).await.unwrap();
    assert!(
        matches!(result, Err(NativeInputError::Refused)),
        "{result:?}"
    );
    let native_inputs: i64 =
        sqlx::query_scalar("select count(*) from inputs where conversation_id=$1")
            .bind(n.conversation)
            .fetch_one(&n.f.pool)
            .await
            .unwrap();
    assert_eq!(native_inputs, 1);
    let other_inputs: i64 =
        sqlx::query_scalar("select count(*) from inputs where conversation_id=$1")
            .bind(other_conversation)
            .fetch_one(&n.f.pool)
            .await
            .unwrap();
    assert_eq!(
        other_inputs, 0,
        "the refused contender leaves no queue entry"
    );
    let assignments: i64 =
        sqlx::query_scalar("select count(*) from quota_turn_assignments where owner_id=$1")
            .bind(n.owner())
            .fetch_one(&n.f.pool)
            .await
            .unwrap();
    assert_eq!(
        assignments, 2,
        "one v1 control plus exactly one native input"
    );
    assert_eq!(workload(&n.f).await.active_paid, 2);
}

#[tokio::test]
async fn issue_materializes_exact_slot_and_intent_without_worker_delivery() {
    let n = Native::new(testkit::db().await).await;
    let draft = Draft::new("synthetic issued");
    n.submit(&draft).await.unwrap();
    let command = n.key_command(draft.command).await;
    let control = control(&n);
    let scope_before = {
        let key = testkit::NativeOperationKey {
            conversation: n.conversation,
            operation_id: draft.operation,
            command: &command,
        };
        let mut tx = n.f.pool.begin().await.unwrap();
        let scope = testkit::check_native_reserved_eligibility_in_tx(
            &mut tx,
            &n.f.hub.registry,
            control,
            key,
            &LimitsConfig::default(),
        )
        .await
        .unwrap()
        .expect("exact assignment is eligible")
        .scope;
        tx.rollback().await.unwrap();
        scope
    };
    let payload_before: serde_json::Value =
        sqlx::query_scalar("select payload from commands where id=$1")
            .bind(draft.command)
            .fetch_one(&n.f.pool)
            .await
            .unwrap();
    let issuance = Uuid::now_v7();
    let before = n.snapshot().await;
    assert_eq!(
        n.issue(&draft, issuance).await.unwrap(),
        Some(NativeIssueOutcome::Issued)
    );
    let after = n.snapshot().await;
    assert_eq!(after.intents, before.intents + 1);
    assert_eq!(
        slot(&n).await,
        ("dispatching".into(), Some(draft.input), Some(1))
    );
    assert_eq!(input_state(&n, draft.input).await.0, "dispatched");
    let command_after: (String, i32, serde_json::Value) =
        sqlx::query_as("select delivery_state,dispatch_attempt,payload from commands where id=$1")
            .bind(draft.command)
            .fetch_one(&n.f.pool)
            .await
            .unwrap();
    assert_eq!(
        command_after,
        ("native_reserved".into(), 1, payload_before.clone())
    );
    let intent: (Uuid, i32, Uuid, Uuid, String, Uuid, Uuid) = sqlx::query_as(
        "select issuance_id,dispatch_attempt,connection_id,control_incarnation,
                report_generation::text,restore_generation,source_profile_id
           from go_native_transfer_intents where command_id=$1",
    )
    .bind(draft.command)
    .fetch_one(&n.f.pool)
    .await
    .unwrap();
    assert_eq!(
        intent,
        (
            issuance,
            1,
            scope_before.connection,
            control.incarnation(),
            scope_before.report_generation.to_string(),
            scope_before.restore,
            n.binding.source_profile_id.parse().unwrap(),
        )
    );
    let pending: i64 = sqlx::query_scalar(
        "select count(*) from commands where conversation_id=$1 and delivery_state='pending'",
    )
    .bind(n.conversation)
    .fetch_one(&n.f.pool)
    .await
    .unwrap();
    assert_eq!(pending, 0, "test boundary must not enqueue worker delivery");
    let assigned = assignment(&n, draft.command).await;
    assert_eq!(assigned, ("assigned".into(), None, None));
    assert_eq!(workload(&n.f).await.active_paid, 1);
    let issued_events: i64 = sqlx::query_scalar(
        "select count(*) from events where conversation_id=$1 and kind='input_state_changed'
           and payload->>'input_id'=$2 and payload->>'state'='dispatched'",
    )
    .bind(n.conversation)
    .bind(draft.input.to_string())
    .fetch_one(&n.f.pool)
    .await
    .unwrap();
    assert_eq!(issued_events, 1);
    assert_eq!(
        n.issue(&draft, issuance).await.unwrap(),
        Some(NativeIssueOutcome::AlreadyIssued)
    );
    assert_eq!(n.snapshot().await, after);
    assert_eq!(
        n.issue(&draft, Uuid::now_v7()).await.unwrap(),
        None,
        "a second issuance identity cannot replace the original"
    );
    assert_eq!(n.snapshot().await, after);
    let rejected =
        sqlx::query("update go_native_transfer_intents set issuance_id=$2 where command_id=$1")
            .bind(draft.command)
            .bind(Uuid::now_v7())
            .execute(&n.f.pool)
            .await
            .unwrap_err();
    assert!(
        rejected
            .to_string()
            .contains("native Go reservation is immutable")
    );
}

#[tokio::test]
async fn issue_rollback_and_lost_confirmation_keep_one_value() {
    let n = Native::new(testkit::db().await).await;
    let draft = Draft::new("synthetic rollback issue");
    n.submit(&draft).await.unwrap();
    let command = n.key_command(draft.command).await;
    let control = control(&n);
    let key = testkit::NativeOperationKey {
        conversation: n.conversation,
        operation_id: draft.operation,
        command: &command,
    };
    let issuance = Uuid::now_v7();
    let mut tx = n.f.pool.begin().await.unwrap();
    assert_eq!(
        testkit::materialize_native_input_issue_in_tx(
            &mut tx,
            &n.f.hub.registry,
            control,
            key,
            issuance,
            &LimitsConfig::default()
        )
        .await
        .unwrap(),
        Some(NativeIssueOutcome::Issued)
    );
    tx.rollback().await.unwrap();
    let before = n.snapshot().await;
    assert_eq!(before.intents, 0);
    assert_eq!(slot(&n).await, ("free".into(), None, None));
    assert_eq!(input_state(&n, draft.input).await.0, "queued");
    assert_eq!(
        n.issue(&draft, issuance).await.unwrap(),
        Some(NativeIssueOutcome::Issued)
    );
    let committed = n.snapshot().await;
    assert_eq!(
        n.issue(&draft, issuance).await.unwrap(),
        Some(NativeIssueOutcome::AlreadyIssued)
    );
    assert_eq!(n.snapshot().await, committed);
    assert_eq!(committed.intents, 1);
    assert_eq!(committed.next_seq, before.next_seq);
    assert_eq!(committed.inputs, before.inputs);
}

async fn insert_blocking_input(n: &Native, tx: &mut Transaction<'_, Postgres>, seq: i64) -> Uuid {
    let command = Uuid::now_v7();
    let input = Uuid::now_v7();
    sqlx::query(
        "insert into commands(id,machine_id,conversation_id,kind,payload,delivery_state)
         values($1,$2,$3,'deliver_input','{}'::jsonb,'held')",
    )
    .bind(command)
    .bind(n.f.scope().machine)
    .bind(n.conversation)
    .execute(&mut **tx)
    .await
    .unwrap();
    sqlx::query(
        "insert into inputs(id,conversation_id,owner_id,input_seq,idempotency_key,content,state,command_id,received_at)
         values($1,$2,$3,$4,$5,'[{\"type\":\"text\",\"text\":\"blocking\"}]'::jsonb,'queued',$6,clock_timestamp())",
    )
    .bind(input)
    .bind(n.conversation)
    .bind(n.owner())
    .bind(seq)
    .bind(input.to_string())
    .bind(command)
    .execute(&mut **tx)
    .await
    .unwrap();
    input
}

async fn insert_open_request(n: &Native, tx: &mut Transaction<'_, Postgres>) {
    sqlx::query(
        "insert into requests(id,conversation_id,execution_id,generation,kind,native_request_id,state,request_payload)
         values($1,$2,$3,1,'permission',$4,'open','{}'::jsonb)",
    )
    .bind(Uuid::now_v7())
    .bind(n.conversation)
    .bind(n.execution)
    .bind(Uuid::now_v7().to_string())
    .execute(&mut **tx)
    .await
    .unwrap();
}

async fn insert_pending_rewind(n: &Native, tx: &mut Transaction<'_, Postgres>, input_id: Uuid) {
    sqlx::query(
        "insert into conversation_rewinds
           (id,conversation_id,input_id,cut_input_id,from_seq,fence_generation,excerpt,restore_text,state,created_seq)
         values($1,$2,$3,$3,0,1,'','','pending',1)",
    )
    .bind(Uuid::now_v7())
    .bind(n.conversation)
    .bind(input_id)
    .execute(&mut **tx)
    .await
    .unwrap();
}

async fn insert_guarded_copy(n: &Native, tx: &mut Transaction<'_, Postgres>) {
    let hex = "a".repeat(64);
    let key = format!("c2:{}", "b".repeat(64));
    sqlx::query(
        "insert into guarded_copy_bindings
           (child_conversation_id,purpose,owner_id,machine_id,source_conversation_id,harness,
            expected_execution_id,expected_generation,accepting_execution_id,accepting_generation,
            boundary_input_id,boundary_command_id,boundary_dispatch_attempt,boundary_input_seq,
            boundary_feed_seq,worker_cut_key,visible_prefix_input_count,active_input_id,
            active_command_id,active_dispatch_attempt,active_input_seq,active_feed_seq,
            policy_model,policy_effort,policy_permission_mode,policy_instruction_profile,
            policy_instruction_revision,workdir_digest,policy_digest,recipe_digest,policy_settings_rev)
         values($1,'branch',$2,$3,$1,'opencode',$4,1,$4,1,$5,$6,1,1,1,$7,1,null,null,null,null,null,
                'opencode-go/deepseek-v4.1-flash','medium','default','owner',null,$8,$9,$10,0)",
    )
    .bind(n.conversation)
    .bind(n.owner())
    .bind(n.f.scope().machine)
    .bind(n.execution)
    .bind(Uuid::now_v7())
    .bind(Uuid::now_v7())
    .bind(&key)
    .bind(&hex)
    .bind(&hex)
    .bind(&hex)
    .execute(&mut **tx)
    .await
    .unwrap();
}

#[tokio::test]
async fn issue_honors_pause_hold_busy_fifo_rewind_guard_and_request_guards() {
    let n = Native::new(testkit::db().await).await;
    let draft = Draft::new("synthetic guarded");
    n.submit(&draft).await.unwrap();
    for check in [
        "closed", "pause", "hold", "slot", "fifo", "request", "awaiting", "rewind", "guard",
        "pending",
    ] {
        let mut tx = n.f.pool.begin().await.unwrap();
        match check {
            "closed" => {
                sqlx::query("update queue_state set closed=true where conversation_id=$1")
                    .bind(n.conversation)
                    .execute(&mut *tx)
                    .await
                    .unwrap();
            }
            "pause" => {
                sqlx::query(
                    "update queue_state set pause_reasons='[{\"reason\":\"user_stop\"}]'::jsonb
                      where conversation_id=$1",
                )
                .bind(n.conversation)
                .execute(&mut *tx)
                .await
                .unwrap();
            }
            "hold" => {
                sqlx::query(
                    "update queue_state set hold_reasons='[{\"reason\":\"run_in_progress\"}]'::jsonb
                      where conversation_id=$1",
                )
                .bind(n.conversation)
                .execute(&mut *tx)
                .await
                .unwrap();
            }
            "slot" => {
                sqlx::query(
                    "update queue_state set run_slot='dispatching',run_slot_input_id=$2,
                            run_slot_attempt=1 where conversation_id=$1",
                )
                .bind(n.conversation)
                .bind(Uuid::now_v7())
                .execute(&mut *tx)
                .await
                .unwrap();
            }
            "fifo" => {
                sqlx::query("update inputs set input_seq=2 where id=$1")
                    .bind(draft.input)
                    .execute(&mut *tx)
                    .await
                    .unwrap();
                insert_blocking_input(&n, &mut tx, 1).await;
            }
            "request" => insert_open_request(&n, &mut tx).await,
            "awaiting" => {
                sqlx::query("update executions set phase='awaiting_permission' where id=$1")
                    .bind(n.execution)
                    .execute(&mut *tx)
                    .await
                    .unwrap();
            }
            "rewind" => insert_pending_rewind(&n, &mut tx, draft.input).await,
            "guard" => insert_guarded_copy(&n, &mut tx).await,
            "pending" => {
                locks::hold_queue(&mut tx, n.conversation).await;
                sqlx::query(
                    "update conversations set pending_settings='{\"model\":\"other\"}'::jsonb where id=$1",
                )
                .bind(n.conversation)
                .execute(&mut *tx)
                .await
                .unwrap();
            }
            _ => unreachable!(),
        }
        let command = n.key_command(draft.command).await;
        let key = testkit::NativeOperationKey {
            conversation: n.conversation,
            operation_id: draft.operation,
            command: &command,
        };
        let result = testkit::materialize_native_input_issue_in_tx(
            &mut tx,
            &n.f.hub.registry,
            control(&n),
            key,
            Uuid::now_v7(),
            &LimitsConfig::default(),
        )
        .await
        .unwrap();
        assert!(result.is_none(), "{check} must not authorize issuance");
        tx.rollback().await.unwrap();
        assert_eq!(slot(&n).await, ("free".into(), None, None), "{check}");
        assert_eq!(n.snapshot().await.intents, 0, "{check}");
    }
    assert_eq!(
        n.issue(&draft, Uuid::now_v7()).await.unwrap(),
        Some(NativeIssueOutcome::Issued),
        "positive control after guards"
    );
}

#[tokio::test]
async fn queue_only_cancel_releases_assignment_once_and_replaced_by_control() {
    let n = Native::new(testkit::db().await).await;
    let draft = Draft::new("synthetic cancelled");
    n.submit(&draft).await.unwrap();
    let before = n.snapshot().await;
    let first = cancel_input(
        &n.f.pool,
        n.owner(),
        draft.input,
        "cancel-native-1",
        Uuid::now_v7(),
    )
    .await
    .unwrap();
    assert_eq!(first, CancelOutcome::Cancelled);
    assert_eq!(input_state(&n, draft.input).await.0, "cancelled");
    let assigned = assignment(&n, draft.command).await;
    assert_eq!(assigned.0, "cancelled");
    assert_eq!(assigned.1, None);
    assert_eq!(workload(&n.f).await.active_paid, 0);
    let after = n.snapshot().await;
    assert_eq!(after.intents, 0);
    assert_eq!(after.input_events, before.input_events + 1);
    assert_eq!(slot(&n).await, ("free".into(), None, None));
    let command: (String, i32) =
        sqlx::query_as("select delivery_state,dispatch_attempt from commands where id=$1")
            .bind(draft.command)
            .fetch_one(&n.f.pool)
            .await
            .unwrap();
    assert_eq!(command, ("native_reserved".into(), 1));
    let repeat = cancel_input(
        &n.f.pool,
        n.owner(),
        draft.input,
        "cancel-native-1",
        Uuid::now_v7(),
    )
    .await
    .unwrap();
    assert_eq!(repeat, CancelOutcome::Cancelled);
    assert_eq!(n.snapshot().await, after);
    let again = cancel_input(
        &n.f.pool,
        n.owner(),
        draft.input,
        "cancel-native-2",
        Uuid::now_v7(),
    )
    .await
    .unwrap();
    assert_eq!(again, CancelOutcome::Cancelled);
    assert_eq!(n.snapshot().await, after);
    assert_eq!(workload(&n.f).await.active_paid, 0);
}

#[tokio::test]
async fn stop_pause_and_cancel_with_native_slot_commit_and_keep_exact_target() {
    let n = Native::new(testkit::db().await).await;
    let draft = Draft::new("synthetic stopped");
    n.submit(&draft).await.unwrap();
    n.issue(&draft, Uuid::now_v7()).await.unwrap();
    let stop = request_stop(
        &n.f.pool,
        n.owner(),
        n.conversation,
        "native-stop-1",
        Uuid::now_v7(),
    )
    .await
    .unwrap();
    let StopOutcome::Requested {
        interrupt_command_id,
        withdraw_command_id: Some(withdraw),
    } = stop
    else {
        panic!("stop must commit with an exact withdraw target");
    };
    assert!(interrupt_command_id.is_some());
    let withdraw_row: (String, Uuid, serde_json::Value) =
        sqlx::query_as("select kind,target_command_id,payload from commands where id=$1")
            .bind(withdraw)
            .fetch_one(&n.f.pool)
            .await
            .unwrap();
    assert_eq!(withdraw_row.0, "withdraw_input");
    assert_eq!(withdraw_row.1, draft.command);
    assert_eq!(
        withdraw_row.2["target_command_id"],
        draft.command.to_string()
    );
    assert_eq!(withdraw_row.2["target_dispatch_attempt"], 1);
    let stop_input_seq: Option<i64> =
        sqlx::query_scalar("select owner_stop_input_seq from executions where id=$1")
            .bind(n.execution)
            .fetch_one(&n.f.pool)
            .await
            .unwrap();
    let input_seq: i64 = sqlx::query_scalar("select input_seq from inputs where id=$1")
        .bind(draft.input)
        .fetch_one(&n.f.pool)
        .await
        .unwrap();
    assert_eq!(
        stop_input_seq,
        Some(input_seq),
        "Stop fences the exact native input before worker ack"
    );
    assert_eq!(
        slot(&n).await,
        ("dispatching".into(), Some(draft.input), Some(1))
    );
    assert_eq!(assignment(&n, draft.command).await.0, "assigned");
    assert_eq!(workload(&n.f).await.active_paid, 1);

    let second = request_stop_execution(
        &n.f.pool,
        n.owner(),
        n.conversation,
        false,
        "native-stop-exec-1",
        Uuid::now_v7(),
    )
    .await
    .unwrap();
    match second {
        StopExecutionOutcome::Requested { command_id, .. }
        | StopExecutionOutcome::AlreadyRequested { command_id } => {
            let kind: String = sqlx::query_scalar("select kind from commands where id=$1")
                .bind(command_id)
                .fetch_one(&n.f.pool)
                .await
                .unwrap();
            assert_eq!(kind, "stop_execution");
        }
        other => panic!("stop execution must commit: {other:?}"),
    }
    let pause: serde_json::Value =
        sqlx::query_scalar("select pause_reasons from queue_state where conversation_id=$1")
            .bind(n.conversation)
            .fetch_one(&n.f.pool)
            .await
            .unwrap();
    assert!(pause.to_string().contains("user_stop"));

    let cancel = cancel_input(
        &n.f.pool,
        n.owner(),
        draft.input,
        "native-cancel-dispatched",
        Uuid::now_v7(),
    )
    .await
    .unwrap();
    let CancelOutcome::CancelRequested { cancel_command_id } = cancel else {
        panic!("dispatched native input cancellation must enqueue a control target");
    };
    let cancel_row: (String, Uuid, serde_json::Value) =
        sqlx::query_as("select kind,target_command_id,payload from commands where id=$1")
            .bind(cancel_command_id)
            .fetch_one(&n.f.pool)
            .await
            .unwrap();
    assert_eq!(cancel_row.0, "cancel_input");
    assert_eq!(cancel_row.1, draft.command);
    assert_eq!(cancel_row.2["target_dispatch_attempt"], 1);
    assert!(input_state(&n, draft.input).await.1);
    assert_eq!(
        slot(&n).await,
        ("dispatching".into(), Some(draft.input), Some(1))
    );
    assert_eq!(assignment(&n, draft.command).await.0, "assigned");
    assert_eq!(n.snapshot().await.intents, 1);
}

#[tokio::test]
async fn issue_waits_for_stop_and_sees_pause() {
    // Stop фиксируется, пока выдача ждёт очередь: она обязана увидеть паузу.
    let n = Native::new(testkit::db().await).await;
    let draft = Draft::new("synthetic wait stop");
    n.submit(&draft).await.unwrap();
    let command = n.key_command(draft.command).await;
    let mut writer = n.f.pool.begin().await.unwrap();
    let holder = sqlx::query_scalar("select pg_backend_pid()")
        .fetch_one(&mut *writer)
        .await
        .unwrap();
    sqlx::query(
        "update queue_state set pause_reasons='[{\"reason\":\"user_stop\"}]'::jsonb
          where conversation_id=$1",
    )
    .bind(n.conversation)
    .execute(&mut *writer)
    .await
    .unwrap();
    let mut waiter_tx = n.f.pool.begin().await.unwrap();
    let waiter_pid = super::locks::pid(&mut waiter_tx).await;
    let observer_pool = super::locks::dedicated_pool(&n.f.pool, 1).await;
    let mut observer = observer_pool.acquire().await.unwrap();
    let key = testkit::NativeOperationKey {
        conversation: n.conversation,
        operation_id: draft.operation,
        command: &command,
    };
    let waiter = async {
        let result = testkit::materialize_native_input_issue_in_tx(
            &mut waiter_tx,
            &n.f.hub.registry,
            control(&n),
            key,
            Uuid::now_v7(),
            &LimitsConfig::default(),
        )
        .await;
        waiter_tx.commit().await.unwrap();
        result
    };
    tokio::pin!(waiter);
    wait_queue_exact(
        &mut observer,
        waiter_pid,
        holder,
        n.conversation,
        "issue_queue",
        MATERIALIZE_QUEUE,
        &mut waiter,
    )
    .await
    .expect("issue blocked on queue");
    writer.commit().await.unwrap();
    let result = timeout(WAIT, waiter).await.unwrap().unwrap();
    assert_eq!(result, None);
    assert_eq!(slot(&n).await, ("free".into(), None, None));
    assert_eq!(n.snapshot().await.intents, 0);
}

#[tokio::test]
async fn real_interrupt_stop_winning_queue_wait_still_materializes_owned_input() {
    // Прерывание текущего хода не отменяет независимую очередь владельца:
    // Stop фиксирует owner_stop_input_seq, но выдача вправе материализовать ввод.
    let n = Native::new(testkit::db().await).await;
    let draft = Draft::new("synthetic interrupt wait");
    n.submit(&draft).await.unwrap();
    let command = n.key_command(draft.command).await;
    let mut stop_tx = n.f.pool.begin().await.unwrap();
    let holder = super::locks::pid(&mut stop_tx).await;
    let outcome = request_stop_guarded_in_tx(
        &mut stop_tx,
        n.owner(),
        n.conversation,
        "real-interrupt-race",
        Uuid::now_v7(),
        None,
    )
    .await
    .unwrap();
    assert!(matches!(outcome, StopOutcome::Requested { .. }));
    let stop_seq: Option<i64> =
        sqlx::query_scalar("select owner_stop_input_seq from executions where id=$1")
            .bind(n.execution)
            .fetch_one(&mut *stop_tx)
            .await
            .unwrap();
    let input_seq: i64 = sqlx::query_scalar("select input_seq from inputs where id=$1")
        .bind(draft.input)
        .fetch_one(&mut *stop_tx)
        .await
        .unwrap();
    assert_eq!(stop_seq, Some(input_seq));
    let mut waiter_tx = n.f.pool.begin().await.unwrap();
    let waiter_pid = super::locks::pid(&mut waiter_tx).await;
    let observer_pool = super::locks::dedicated_pool(&n.f.pool, 1).await;
    let mut observer = observer_pool.acquire().await.unwrap();
    let key = testkit::NativeOperationKey {
        conversation: n.conversation,
        operation_id: draft.operation,
        command: &command,
    };
    let waiter = async {
        let result = testkit::materialize_native_input_issue_in_tx(
            &mut waiter_tx,
            &n.f.hub.registry,
            control(&n),
            key,
            Uuid::now_v7(),
            &LimitsConfig::default(),
        )
        .await;
        waiter_tx.commit().await.unwrap();
        result
    };
    tokio::pin!(waiter);
    wait_queue_exact(
        &mut observer,
        waiter_pid,
        holder,
        n.conversation,
        "issue_queue",
        MATERIALIZE_QUEUE,
        &mut waiter,
    )
    .await
    .expect("issue blocked on queue");
    stop_tx.commit().await.unwrap();
    let result = timeout(WAIT, waiter).await.unwrap().unwrap();
    assert_eq!(result, Some(NativeIssueOutcome::Issued));
    assert_eq!(
        slot(&n).await,
        ("dispatching".into(), Some(draft.input), Some(1))
    );
    assert_eq!(input_state(&n, draft.input).await.0, "dispatched");
    assert_eq!(assignment(&n, draft.command).await.0, "assigned");
    assert_eq!(n.snapshot().await.intents, 1);
}

#[tokio::test]
async fn execution_stop_pauses_queue_and_refuses_queued_native_issue() {
    let n = Native::new(testkit::db().await).await;
    let draft = Draft::new("synthetic execution stop");
    n.submit(&draft).await.unwrap();
    let stopped = request_stop_execution(
        &n.f.pool,
        n.owner(),
        n.conversation,
        false,
        "execution-stop-before-issue",
        Uuid::now_v7(),
    )
    .await
    .unwrap();
    assert!(matches!(
        stopped,
        StopExecutionOutcome::Requested { .. } | StopExecutionOutcome::AlreadyRequested { .. }
    ));
    let pauses: serde_json::Value =
        sqlx::query_scalar("select pause_reasons from queue_state where conversation_id=$1")
            .bind(n.conversation)
            .fetch_one(&n.f.pool)
            .await
            .unwrap();
    assert!(pauses.to_string().contains("user_stop"));
    assert!(n.issue(&draft, Uuid::now_v7()).await.unwrap().is_none());
    assert_eq!(slot(&n).await, ("free".into(), None, None));
    assert_eq!(n.snapshot().await.intents, 0);
}

#[tokio::test]
async fn stop_waits_for_issue_and_keeps_occupied_slot() {
    // Выдача фиксируется, пока Stop ждёт: Stop обязан завершиться с занятым слотом.
    let n = Native::new(testkit::db().await).await;
    let draft = Draft::new("synthetic issue stop");
    n.submit(&draft).await.unwrap();
    let command = n.key_command(draft.command).await;
    let mut writer = n.f.pool.begin().await.unwrap();
    let holder = sqlx::query_scalar("select pg_backend_pid()")
        .fetch_one(&mut *writer)
        .await
        .unwrap();
    let key = testkit::NativeOperationKey {
        conversation: n.conversation,
        operation_id: draft.operation,
        command: &command,
    };
    let issued = testkit::materialize_native_input_issue_in_tx(
        &mut writer,
        &n.f.hub.registry,
        control(&n),
        key,
        Uuid::now_v7(),
        &LimitsConfig::default(),
    )
    .await
    .unwrap();
    assert_eq!(issued, Some(NativeIssueOutcome::Issued));
    let waiter_pool = super::locks::dedicated_pool(&n.f.pool, 1).await;
    let waiter_pid = {
        let mut probe = waiter_pool.acquire().await.unwrap();
        super::locks::pid(&mut probe).await
    };
    let observer_pool = super::locks::dedicated_pool(&n.f.pool, 1).await;
    let mut observer = observer_pool.acquire().await.unwrap();
    let owner = n.owner();
    let conversation = n.conversation;
    // Контролируемый первый ожидающий той же строки: Stop встаёт вторым и
    // обязан доказать одношаговое ожидание tuple/XID до держателя строки.
    let mut earlier_tx = n.f.pool.begin().await.unwrap();
    let earlier_pid = super::locks::pid(&mut earlier_tx).await;
    let earlier = async {
        let _row = sqlx::query(MATERIALIZE_QUEUE)
            .bind(conversation)
            .fetch_one(&mut *earlier_tx)
            .await
            .unwrap();
        earlier_tx.rollback().await.unwrap();
    };
    tokio::pin!(earlier);
    wait_queue_exact(
        &mut observer,
        earlier_pid,
        holder,
        conversation,
        "earlier_queue",
        MATERIALIZE_QUEUE,
        &mut earlier,
    )
    .await
    .expect("earlier contender blocked on queue");
    let stopper = request_stop(
        &waiter_pool,
        owner,
        conversation,
        "native-stop-race",
        Uuid::now_v7(),
    );
    tokio::pin!(stopper);
    wait_queue_exact(
        &mut observer,
        waiter_pid,
        holder,
        conversation,
        "stop_queue",
        STOP_QUEUE,
        &mut stopper,
    )
    .await
    .expect("stop blocked on queue");
    writer.commit().await.unwrap();
    timeout(WAIT, earlier)
        .await
        .expect("earlier contender release");
    let outcome = timeout(WAIT, stopper).await.unwrap().unwrap();
    let StopOutcome::Requested {
        withdraw_command_id: Some(withdraw),
        ..
    } = outcome
    else {
        panic!("stop must reach the occupied native dispatching slot");
    };
    let target: Uuid = sqlx::query_scalar("select target_command_id from commands where id=$1")
        .bind(withdraw)
        .fetch_one(&n.f.pool)
        .await
        .unwrap();
    assert_eq!(target, draft.command);
    assert_eq!(
        slot(&n).await,
        ("dispatching".into(), Some(draft.input), Some(1))
    );
    assert_eq!(assignment(&n, draft.command).await.0, "assigned");
}

#[tokio::test]
async fn native_journal_settles_storage_transmission_acceptance_completion_and_poll() {
    let n = Native::new(testkit::db().await).await;
    let sj = n.sj.unwrap();
    let draft = Draft::new("synthetic lifecycle");
    n.submit(&draft).await.unwrap();
    n.issue(&draft, Uuid::now_v7()).await.unwrap();
    let id = draft.command.to_string();
    // Долговечное хранение у воркера — ещё не передача и не приём.
    n.commit_ingest(JournalKind::Cj, n.cj, 2, vec![stored(&id, 1)])
        .await;
    assert_eq!(input_state(&n, draft.input).await.0, "on_machine");
    assert_eq!(
        assignment(&n, draft.command).await,
        ("assigned".into(), None, None)
    );
    assert_eq!(
        slot(&n).await,
        ("dispatching".into(), Some(draft.input), Some(1))
    );
    let sample = reading_now(&n.f).await;
    assert!(sample.attempt > 0);
    // Начало передачи доказывает возможную отправку и активирует платный ход.
    n.commit_ingest(JournalKind::Sj, sj, 4, vec![transmission(&id, 1)])
        .await;
    assert_eq!(input_state(&n, draft.input).await.0, "transmitting");
    assert!(assignment(&n, draft.command).await.1.is_some());
    assert_eq!(assignment(&n, draft.command).await.0, "active");
    assert_eq!(
        sqlx::query_scalar::<_, String>(
            "select fact from go_native_input_facts where command_id=$1"
        )
        .bind(draft.command)
        .fetch_one(&n.f.pool)
        .await
        .unwrap(),
        "transmission"
    );
    // Приём начинает ровно один запуск и занимает слот running.
    n.commit_ingest(JournalKind::Sj, sj, 5, vec![accepted(&id, 1)])
        .await;
    assert_eq!(input_state(&n, draft.input).await.0, "accepted");
    assert_eq!(slot(&n).await, ("running".into(), Some(draft.input), None));
    let runs: (i64, Option<DateTime<Utc>>) =
        sqlx::query_as("select count(*),max(finished_at) from runs where input_command_id=$1")
            .bind(draft.command)
            .fetch_one(&n.f.pool)
            .await
            .unwrap();
    assert_eq!(runs, (1, None));
    assert_eq!(workload(&n.f).await.active_paid, 1);
    // Последующий RunFinished завершает запуск и учитывает ход один раз.
    n.commit_ingest(
        JournalKind::Sj,
        sj,
        6,
        vec![run_finished(n.execution, draft.command, false)],
    )
    .await;
    assert_eq!(slot(&n).await, ("free".into(), None, None));
    let assigned = assignment(&n, draft.command).await;
    assert_eq!(assigned.0, "completed");
    assert_eq!(assigned.2, Some(1));
    let run: (String, Option<String>) = sqlx::query_as(
        "select coalesce(outcome,''),null::text from runs where input_command_id=$1",
    )
    .bind(draft.command)
    .fetch_one(&n.f.pool)
    .await
    .unwrap();
    assert_eq!(run.0, "completed");
    let finished_events: i64 = sqlx::query_scalar(
        "select count(*) from events where conversation_id=$1 and kind='run_finished'
           and payload->>'input_command_id'=$2",
    )
    .bind(n.conversation)
    .bind(id.clone())
    .fetch_one(&n.f.pool)
    .await
    .unwrap();
    assert_eq!(finished_events, 1);
    let pending = workload(&n.f).await;
    assert_eq!(
        (pending.active_paid, pending.awaiting_reflection_paid),
        (0, 1)
    );
    // Повторы и поздние записи не открывают и не учитывают ход заново.
    let settled = n.snapshot().await;
    assert_eq!(
        n.ingest(
            JournalKind::Sj,
            sj,
            6,
            vec![run_finished(n.execution, draft.command, false)]
        )
        .await
        .unwrap(),
        IngestOutcome::Committed { up_to_seq: 6 }
    );
    n.commit_ingest(JournalKind::Cj, n.cj, 3, vec![stored(&id, 1)])
        .await;
    assert_eq!(
        assignment(&n, draft.command).await,
        ("completed".into(), assigned.1, Some(1))
    );
    assert_eq!(input_state(&n, draft.input).await.0, "accepted");
    assert_eq!(slot(&n).await, ("free".into(), None, None));
    assert_eq!(workload(&n.f).await.awaiting_reflection_paid, 1);
    let _ = settled;
    // Покрывающий опрос снимает завершённую нагрузку ровно один раз.
    let after = reading_now(&n.f).await;
    assert!(after.attempt > sample.attempt);
    let reflected = workload(&n.f).await;
    assert_eq!(
        (
            reflected.active_paid,
            reflected.awaiting_reflection_paid,
            reflected.unobserved_paid()
        ),
        (0, 0, 0)
    );
    reading_now(&n.f).await;
    assert_eq!(workload(&n.f).await.unobserved_paid(), 0);
}

#[tokio::test]
async fn unissued_receipt_without_intent_and_queue_cancel_stay_conservative() {
    let n = Native::new(testkit::db().await).await;
    let draft = Draft::new("synthetic unissued");
    n.submit(&draft).await.unwrap();
    let id = draft.command.to_string();
    // Квитанция до исходного намерения не доказывает ни хранение, ни активацию.
    n.commit_ingest(JournalKind::Cj, n.cj, 2, vec![stored(&id, 1)])
        .await;
    let facts: Vec<(String, Uuid, i64)> = sqlx::query_as(
        "select fact,journal_id,seq from go_native_journal_facts where command_id=$1 order by fact",
    )
    .bind(draft.command)
    .fetch_all(&n.f.pool)
    .await
    .unwrap();
    assert_eq!(facts, vec![("unissued".into(), n.cj, 2)]);
    assert_eq!(input_state(&n, draft.input).await.0, "queued");
    assert_eq!(n.snapshot().await.intents, 0);
    assert!(n.issue(&draft, Uuid::now_v7()).await.unwrap().is_none());
    assert_eq!(slot(&n).await, ("free".into(), None, None));
    let cancelled = cancel_input(
        &n.f.pool,
        n.owner(),
        draft.input,
        "cancel-unissued",
        Uuid::now_v7(),
    )
    .await
    .unwrap();
    assert_eq!(cancelled, CancelOutcome::Cancelled);
    assert_eq!(assignment(&n, draft.command).await.0, "cancelled");
    assert_eq!(workload(&n.f).await.active_paid, 0);
}

#[tokio::test]
async fn cj_rejection_after_issue_keeps_paid_charge_conservative() {
    let n = Native::new(testkit::db().await).await;
    let draft = Draft::new("synthetic rejected");
    n.submit(&draft).await.unwrap();
    n.issue(&draft, Uuid::now_v7()).await.unwrap();
    let id = draft.command.to_string();
    n.commit_ingest(JournalKind::Cj, n.cj, 2, vec![rejected(&id, 1)])
        .await;
    assert_eq!(input_state(&n, draft.input).await.0, "rejected");
    assert!(!input_state(&n, draft.input).await.1);
    assert_eq!(assignment(&n, draft.command).await.0, "uncertain");
    assert_eq!(slot(&n).await, ("free".into(), None, None));
    assert_eq!(workload(&n.f).await.active_paid, 1);
}

#[tokio::test]
async fn native_journal_excludes_adopted_foreign_and_changed_work() {
    // Приписанный, чужого поколения и пришедший через CJ конец не учитывается.
    let n = Native::new(testkit::db().await).await;
    let sj = n.sj.unwrap();
    let draft = Draft::new("synthetic excluded");
    n.submit(&draft).await.unwrap();
    n.issue(&draft, Uuid::now_v7()).await.unwrap();
    let id = draft.command.to_string();
    n.commit_ingest(JournalKind::Cj, n.cj, 2, vec![stored(&id, 1)])
        .await;
    n.commit_ingest(JournalKind::Sj, sj, 4, vec![transmission(&id, 1)])
        .await;
    n.commit_ingest(JournalKind::Sj, sj, 5, vec![accepted(&id, 1)])
        .await;
    let before = n.snapshot().await;
    n.commit_ingest(
        JournalKind::Sj,
        sj,
        6,
        vec![run_finished(n.execution, draft.command, true)],
    )
    .await;
    assert_eq!(assignment(&n, draft.command).await.0, "active");
    assert_eq!(slot(&n).await, ("running".into(), Some(draft.input), None));
    n.commit_ingest(
        JournalKind::Sj,
        sj,
        7,
        vec![run_finished(Uuid::now_v7(), draft.command, false)],
    )
    .await;
    assert_eq!(assignment(&n, draft.command).await.0, "active");
    n.commit_ingest(
        JournalKind::Cj,
        n.cj,
        3,
        vec![run_finished(n.execution, draft.command, false)],
    )
    .await;
    assert_eq!(assignment(&n, draft.command).await.0, "active");
    // Чужой или незарегистрированный журнал SJ игнорируется без освобождения слота.
    let foreign = Uuid::now_v7();
    n.commit_ingest(
        JournalKind::Sj,
        foreign,
        1,
        vec![run_finished(n.execution, draft.command, false)],
    )
    .await;
    assert_eq!(assignment(&n, draft.command).await.0, "active");
    assert_eq!(slot(&n).await, ("running".into(), Some(draft.input), None));
    assert_eq!(n.snapshot().await.facts, before.facts);
}

#[tokio::test]
async fn changed_last_record_dispute_blocks_native_completion_conservatively() {
    let n = Native::new(testkit::db().await).await;
    let sj = n.sj.unwrap();
    let draft = Draft::new("synthetic disputed");
    n.submit(&draft).await.unwrap();
    n.issue(&draft, Uuid::now_v7()).await.unwrap();
    let id = draft.command.to_string();
    n.commit_ingest(JournalKind::Cj, n.cj, 2, vec![stored(&id, 1)])
        .await;
    n.commit_ingest(JournalKind::Sj, sj, 4, vec![transmission(&id, 1)])
        .await;
    n.commit_ingest(JournalKind::Sj, sj, 5, vec![accepted(&id, 1)])
        .await;
    let before = n.snapshot().await;
    let mut changed_accept = accepted(&id, 1);
    if let Body::InputAccepted(fact) = &mut changed_accept {
        fact.machine_time_ms = 99;
    }
    assert_eq!(
        n.ingest(JournalKind::Sj, sj, 5, vec![changed_accept])
            .await
            .unwrap(),
        IngestOutcome::Committed { up_to_seq: 5 }
    );
    let disputed: bool = sqlx::query_scalar(
        "select exists(select 1 from go_native_journal_facts
          where command_id=$1 and fact='disputed')",
    )
    .bind(draft.command)
    .fetch_one(&n.f.pool)
    .await
    .unwrap();
    assert!(disputed);
    assert_eq!(n.snapshot().await.facts, before.facts);
    n.commit_ingest(
        JournalKind::Sj,
        sj,
        6,
        vec![run_finished(n.execution, draft.command, false)],
    )
    .await;
    assert_eq!(assignment(&n, draft.command).await.0, "active");
    assert_eq!(slot(&n).await, ("running".into(), Some(draft.input), None));
    assert_eq!(workload(&n.f).await.awaiting_reflection_paid, 0);
}

#[tokio::test]
async fn missing_acceptance_keeps_native_input_uncertain() {
    // Без приёма одной передачи и RunFinished недостаточно: ход остаётся неясным.
    let n = Native::new(testkit::db().await).await;
    let sj = n.sj.unwrap();
    let draft = Draft::new("synthetic missing acceptance");
    n.submit(&draft).await.unwrap();
    n.issue(&draft, Uuid::now_v7()).await.unwrap();
    let id = draft.command.to_string();
    n.commit_ingest(JournalKind::Cj, n.cj, 2, vec![stored(&id, 1)])
        .await;
    n.commit_ingest(JournalKind::Sj, sj, 4, vec![transmission(&id, 1)])
        .await;
    n.commit_ingest(
        JournalKind::Sj,
        sj,
        5,
        vec![run_finished(n.execution, draft.command, false)],
    )
    .await;
    assert_eq!(assignment(&n, draft.command).await.0, "active");
    assert_eq!(
        slot(&n).await,
        ("dispatching".into(), Some(draft.input), Some(1))
    );
    let run_count: i64 = sqlx::query_scalar("select count(*) from runs where input_command_id=$1")
        .bind(draft.command)
        .fetch_one(&n.f.pool)
        .await
        .unwrap();
    assert_eq!(run_count, 0);
}

#[tokio::test]
async fn contradictory_acceptance_and_rejection_keep_conservative_charge() {
    // Отказ адаптера после приёма противоречив: расход сохраняется.
    let n = Native::new(testkit::db().await).await;
    let sj = n.sj.unwrap();
    let draft = Draft::new("synthetic contradiction");
    n.submit(&draft).await.unwrap();
    n.issue(&draft, Uuid::now_v7()).await.unwrap();
    let id = draft.command.to_string();
    n.commit_ingest(JournalKind::Cj, n.cj, 2, vec![stored(&id, 1)])
        .await;
    n.commit_ingest(JournalKind::Sj, sj, 4, vec![transmission(&id, 1)])
        .await;
    n.commit_ingest(JournalKind::Sj, sj, 5, vec![accepted(&id, 1)])
        .await;
    n.commit_ingest(JournalKind::Sj, sj, 6, vec![input_rejected(&id, 1)])
        .await;
    assert_eq!(input_state(&n, draft.input).await.0, "accepted");
    assert_eq!(assignment(&n, draft.command).await.0, "active");
    n.commit_ingest(
        JournalKind::Sj,
        sj,
        7,
        vec![run_finished(n.execution, draft.command, false)],
    )
    .await;
    assert_eq!(
        assignment(&n, draft.command).await.0,
        "active",
        "contradictory acceptance/rejection must keep conservative charge"
    );
    assert_eq!(slot(&n).await, ("running".into(), Some(draft.input), None));
    assert_eq!(workload(&n.f).await.awaiting_reflection_paid, 0);
}

#[tokio::test]
async fn lost_journal_blocks_completion_conservatively() {
    let n = Native::new(testkit::db().await).await;
    let sj = n.sj.unwrap();
    let draft = Draft::new("synthetic lost");
    n.submit(&draft).await.unwrap();
    n.issue(&draft, Uuid::now_v7()).await.unwrap();
    let id = draft.command.to_string();
    n.commit_ingest(JournalKind::Cj, n.cj, 2, vec![stored(&id, 1)])
        .await;
    n.commit_ingest(JournalKind::Sj, sj, 4, vec![transmission(&id, 1)])
        .await;
    n.commit_ingest(JournalKind::Sj, sj, 5, vec![accepted(&id, 1)])
        .await;
    sqlx::query(
        "insert into journal_losses(journal_id,machine_id,last_intact_seq,committed_seq)
         values($1,$2,0,5)",
    )
    .bind(sj)
    .bind(n.f.scope().machine)
    .execute(&n.f.pool)
    .await
    .unwrap();
    n.commit_ingest(
        JournalKind::Sj,
        sj,
        6,
        vec![run_finished(n.execution, draft.command, false)],
    )
    .await;
    assert_eq!(assignment(&n, draft.command).await.0, "active");
    assert_eq!(slot(&n).await, ("running".into(), Some(draft.input), None));
    assert_eq!(workload(&n.f).await.awaiting_reflection_paid, 0);
}

#[tokio::test]
async fn adapter_rejection_marks_uncertain_and_frees_slot() {
    let n = Native::new(testkit::db().await).await;
    let sj = n.sj.unwrap();
    let draft = Draft::new("synthetic adapter rejection");
    n.submit(&draft).await.unwrap();
    n.issue(&draft, Uuid::now_v7()).await.unwrap();
    let id = draft.command.to_string();
    n.commit_ingest(JournalKind::Cj, n.cj, 2, vec![stored(&id, 1)])
        .await;
    n.commit_ingest(JournalKind::Sj, sj, 4, vec![transmission(&id, 1)])
        .await;
    n.commit_ingest(JournalKind::Sj, sj, 5, vec![input_rejected(&id, 1)])
        .await;
    assert_eq!(input_state(&n, draft.input).await.0, "rejected");
    assert_eq!(assignment(&n, draft.command).await.0, "uncertain");
    assert_eq!(slot(&n).await, ("free".into(), None, None));
    assert_eq!(workload(&n.f).await.active_paid, 1);
}

#[tokio::test]
async fn withdrawn_requires_real_pending_control_and_releases_once() {
    // Отвод без реальной ожидающей управляющей команды ничего не доказывает.
    let n = Native::new(testkit::db().await).await;
    let sj = n.sj.unwrap();
    let draft = Draft::new("synthetic withdrawn");
    n.submit(&draft).await.unwrap();
    n.issue(&draft, Uuid::now_v7()).await.unwrap();
    let id = draft.command.to_string();
    n.commit_ingest(JournalKind::Sj, sj, 4, vec![input_withdrawn(&id, 1)])
        .await;
    assert_eq!(assignment(&n, draft.command).await.0, "assigned");
    assert_eq!(input_state(&n, draft.input).await.0, "dispatched");
    assert_eq!(
        slot(&n).await,
        ("dispatching".into(), Some(draft.input), Some(1))
    );
    assert_eq!(workload(&n.f).await.active_paid, 1);
    let stop = request_stop(
        &n.f.pool,
        n.owner(),
        n.conversation,
        "withdraw-real-control",
        Uuid::now_v7(),
    )
    .await
    .unwrap();
    let StopOutcome::Requested {
        withdraw_command_id: Some(withdraw),
        ..
    } = stop
    else {
        panic!("stop must create a pending withdraw control");
    };
    n.commit_ingest(JournalKind::Sj, sj, 5, vec![input_withdrawn(&id, 1)])
        .await;
    assert_eq!(input_state(&n, draft.input).await.0, "cancelled");
    assert_eq!(assignment(&n, draft.command).await.0, "cancelled");
    assert_eq!(slot(&n).await, ("free".into(), None, None));
    assert_eq!(workload(&n.f).await.active_paid, 0);
    let control: (String, serde_json::Value) =
        sqlx::query_as("select delivery_state,result from commands where id=$1")
            .bind(withdraw)
            .fetch_one(&n.f.pool)
            .await
            .unwrap();
    assert_eq!(control.0, "completed");
    assert_eq!(control.1["cancelled"], true);
}

#[tokio::test]
async fn cancel_won_after_transmission_keeps_charge() {
    // Отвод после начала передачи противоречив и не возвращает расход.
    let n = Native::new(testkit::db().await).await;
    let sj = n.sj.unwrap();
    let draft = Draft::new("synthetic cancel won");
    n.submit(&draft).await.unwrap();
    n.issue(&draft, Uuid::now_v7()).await.unwrap();
    let id = draft.command.to_string();
    let CancelOutcome::CancelRequested { cancel_command_id } = cancel_input(
        &n.f.pool,
        n.owner(),
        draft.input,
        "cancel-real-control",
        Uuid::now_v7(),
    )
    .await
    .unwrap() else {
        panic!("dispatched native input must create a cancel control");
    };
    n.commit_ingest(JournalKind::Sj, sj, 4, vec![transmission(&id, 1)])
        .await;
    n.commit_ingest(JournalKind::Sj, sj, 5, vec![cancel_won(&id, 1)])
        .await;
    assert_eq!(assignment(&n, draft.command).await.0, "active");
    assert_eq!(
        slot(&n).await,
        ("dispatching".into(), Some(draft.input), Some(1))
    );
    assert_eq!(workload(&n.f).await.active_paid, 1);
    let (control, result) = control_state(&n, cancel_command_id).await;
    assert_eq!(control, "completed");
    assert_eq!(result["cancelled"], false);
    assert_eq!(result["reason"], "conflicting_evidence");
    let (state, cancel_requested, _, _) = input_state(&n, draft.input).await;
    assert_eq!(state, "transmitting");
    assert!(!cancel_requested);
}

#[tokio::test]
async fn cancel_won_with_pending_control_releases_once() {
    // Реальная ожидающая отмена до передачи снимает назначение один раз.
    let n = Native::new(testkit::db().await).await;
    let sj = n.sj.unwrap();
    let draft = Draft::new("synthetic cancel won real");
    n.submit(&draft).await.unwrap();
    n.issue(&draft, Uuid::now_v7()).await.unwrap();
    let id = draft.command.to_string();
    let CancelOutcome::CancelRequested { cancel_command_id } = cancel_input(
        &n.f.pool,
        n.owner(),
        draft.input,
        "cancel-won-real",
        Uuid::now_v7(),
    )
    .await
    .unwrap() else {
        panic!("dispatched input needs a cancel control");
    };
    n.commit_ingest(JournalKind::Sj, sj, 4, vec![cancel_won(&id, 1)])
        .await;
    assert_eq!(input_state(&n, draft.input).await.0, "cancelled");
    assert_eq!(assignment(&n, draft.command).await.0, "cancelled");
    assert_eq!(slot(&n).await, ("free".into(), None, None));
    assert_eq!(workload(&n.f).await.active_paid, 0);
    let state: String = sqlx::query_scalar("select delivery_state from commands where id=$1")
        .bind(cancel_command_id)
        .fetch_one(&n.f.pool)
        .await
        .unwrap();
    assert_eq!(state, "completed");
}

#[tokio::test]
async fn native_settles_historical_evidence_after_rights_change() {
    let n = Native::new(testkit::db().await).await;
    let sj = n.sj.unwrap();
    let draft = Draft::new("synthetic historical");
    n.submit(&draft).await.unwrap();
    n.issue(&draft, Uuid::now_v7()).await.unwrap();
    let id = draft.command.to_string();
    n.commit_ingest(JournalKind::Cj, n.cj, 2, vec![stored(&id, 1)])
        .await;
    n.commit_ingest(JournalKind::Sj, sj, 4, vec![transmission(&id, 1)])
        .await;
    n.commit_ingest(JournalKind::Sj, sj, 5, vec![accepted(&id, 1)])
        .await;
    assert!(
        approval::disable(&n.f.pool, &n.f.hub.registry, n.f.scope(), MAIN.0)
            .await
            .unwrap()
    );
    // После отключения новая выдача не разрешается.
    assert!(n.issue(&draft, Uuid::new_v4()).await.unwrap().is_none());
    n.commit_ingest(
        JournalKind::Sj,
        sj,
        6,
        vec![run_finished(n.execution, draft.command, false)],
    )
    .await;
    assert_eq!(assignment(&n, draft.command).await.0, "completed");
    assert_eq!(slot(&n).await, ("free".into(), None, None));
    let source: (Uuid, Uuid, Uuid, Uuid) = sqlx::query_as(
        "select completion_machine_id,completion_profile_id,completion_activation_epoch,
                completion_restore_generation
           from quota_turn_assignments where turn_id=$1",
    )
    .bind(draft.command)
    .fetch_one(&n.f.pool)
    .await
    .unwrap();
    let epoch: Uuid = sqlx::query_scalar(
        "select activation_epoch from go_native_reservations where command_id=$1",
    )
    .bind(draft.command)
    .fetch_one(&n.f.pool)
    .await
    .unwrap();
    assert_eq!(source.0, n.f.scope().machine);
    assert_eq!(
        source.1,
        n.binding.source_profile_id.parse::<Uuid>().unwrap()
    );
    assert_eq!(source.2, epoch);
    assert_eq!(source.3, n.f.scope().restore);
    let before = workload(&n.f).await;
    assert_eq!(
        (before.active_paid, before.awaiting_reflection_paid),
        (0, 1)
    );
    let now = n.f.now().await;
    let _ = n.f.reading_at(MAIN.1, now, now).await;
    let after = workload(&n.f).await;
    assert_eq!(after.awaiting_reflection_paid, 0);
}

#[tokio::test]
async fn disabled_approval_refuses_fresh_native_issue() {
    // В новом разговоре отключённое согласие не материализует намерение.
    let n = Native::new(testkit::db().await).await;
    let draft = Draft::new("synthetic disabled fresh");
    n.submit(&draft).await.unwrap();
    assert!(
        approval::disable(&n.f.pool, &n.f.hub.registry, n.f.scope(), MAIN.0)
            .await
            .unwrap()
    );
    assert!(n.issue(&draft, Uuid::now_v7()).await.unwrap().is_none());
    assert_eq!(slot(&n).await, ("free".into(), None, None));
    assert_eq!(n.snapshot().await.intents, 0);
}

#[tokio::test]
async fn competing_native_inputs_refuse_new_submission() {
    let n = Native::new(testkit::db().await).await;
    let first = Draft::new("synthetic first");
    n.submit(&first).await.unwrap();
    let second = Draft::new("synthetic second");
    assert!(matches!(
        n.submit(&second).await,
        Err(NativeInputError::Conflict)
    ));
    assert_eq!(n.snapshot().await.inputs, 1);
}

#[tokio::test]
async fn ordinary_queued_input_refuses_native_submission() {
    let n = Native::new(testkit::db().await).await;
    let mut tx = n.f.pool.begin().await.unwrap();
    insert_blocking_input(&n, &mut tx, 1).await;
    tx.commit().await.unwrap();
    let draft = Draft::new("synthetic competitor");
    let before = n.snapshot().await;
    assert!(matches!(
        n.submit(&draft).await,
        Err(NativeInputError::Conflict)
    ));
    assert_eq!(n.snapshot().await, before);
}

#[tokio::test]
async fn native_issue_races_permanent_purge_and_archive_anonymously() {
    let n = Native::new(testkit::db().await).await;
    let draft = Draft::new("synthetic private purge text");
    n.submit(&draft).await.unwrap();
    let command = n.key_command(draft.command).await;
    let key = testkit::NativeOperationKey {
        conversation: n.conversation,
        operation_id: draft.operation,
        command: &command,
    };
    let mut writer = n.f.pool.begin().await.unwrap();
    let holder = super::locks::pid(&mut writer).await;
    let (purge_pool, purge_pid) = purge_backend(&n.f).await;
    let mut observer = n.f.pool.acquire().await.unwrap();
    assert_eq!(
        testkit::materialize_native_input_issue_in_tx(
            &mut writer,
            &n.f.hub.registry,
            control(&n),
            key,
            Uuid::now_v7(),
            &LimitsConfig::default(),
        )
        .await
        .unwrap(),
        Some(NativeIssueOutcome::Issued)
    );
    sqlx::query(
        "update executions set state='stopped',outcome='user_stop' where conversation_id=$1",
    )
    .bind(n.conversation)
    .execute(&mut *writer)
    .await
    .unwrap();
    sqlx::query("update conversations set trashed_at=transaction_timestamp() where id=$1")
        .bind(n.conversation)
        .execute(&mut *writer)
        .await
        .unwrap();
    let purge = purge_on(&purge_pool, n.owner(), n.conversation, n.f.now().await);
    tokio::pin!(purge);
    super::locks::wait(&mut observer, purge_pid, holder, "owner", &mut purge)
        .await
        .expect("purge waits for the issuer");
    writer.commit().await.unwrap();
    timeout(WAIT, purge).await.expect("purge finishes");
    let retained: bool = sqlx::query_scalar(
        "select exists(select 1 from conversations where id=$1)
             or exists(select 1 from inputs where id=$2)
             or exists(select 1 from commands where id=$3)
             or exists(select 1 from go_native_reservations where command_id=$3)
             or exists(select 1 from go_native_input_facts where command_id=$3)
             or exists(select 1 from go_native_journal_facts where command_id=$3)
             or exists(select 1 from go_native_transfer_intents where command_id=$3)",
    )
    .bind(n.conversation)
    .bind(draft.input)
    .bind(draft.command)
    .fetch_one(&n.f.pool)
    .await
    .unwrap();
    assert!(!retained);
    let archive: Vec<String> =
        sqlx::query_scalar("select to_jsonb(w)::text from go_purged_paid_workload w")
            .fetch_all(&n.f.pool)
            .await
            .unwrap();
    assert_eq!(archive.len(), 1);
    for needle in [
        n.conversation.to_string(),
        draft.input.to_string(),
        draft.command.to_string(),
        n.execution.to_string(),
        "synthetic private purge text".to_string(),
    ] {
        assert!(archive[0].find(&needle).is_none(), "{needle}");
    }
    assert!(archive[0].contains(MAIN.1));
}

#[tokio::test]
async fn unissued_native_purge_leaves_no_anonymous_charge() {
    // Уборка невыданного ввода из очереди не оставляет анонимного расхода.
    let n = Native::new(testkit::db().await).await;
    let draft = Draft::new("synthetic unissued purge");
    n.submit(&draft).await.unwrap();
    trash_reserved_chat(&n.f, n.conversation).await;
    purge_reserved_chat(&n.f, n.conversation).await;
    assert!(archived_intent_workload(&n.f).await.is_empty());
    assert_eq!(workload(&n.f).await.unobserved_paid(), 0);
}

#[tokio::test]
async fn concurrent_identical_native_submits_serialize_to_one_replayed_effect() {
    let n = Native::new(testkit::db().await).await;
    let draft = Draft::new("synthetic concurrent");
    let mut holding = n.f.pool.begin().await.unwrap();
    let holder = sqlx::query_scalar("select pg_backend_pid()")
        .fetch_one(&mut *holding)
        .await
        .unwrap();
    let binding = n.binding.clone();
    let request = draft.request(&n, &binding);
    let first = testkit::submit_native_input_in_tx(
        &mut holding,
        &n.f.hub.registry,
        control(&n),
        &request,
        &LimitsConfig::default(),
    )
    .await
    .unwrap();
    assert!(!first.replayed);
    let waiter_binding = n.binding.clone();
    let waiter_draft = draft.clone();
    let mut waiter_tx = n.f.pool.begin().await.unwrap();
    let waiter_pid = super::locks::pid(&mut waiter_tx).await;
    let observer_pool = super::locks::dedicated_pool(&n.f.pool, 1).await;
    let mut observer = observer_pool.acquire().await.unwrap();
    let waiter = async {
        let request =
            waiter_draft.request_owned(n.owner(), n.conversation, n.execution, &waiter_binding);
        let result = testkit::submit_native_input_in_tx(
            &mut waiter_tx,
            &n.f.hub.registry,
            control(&n),
            &request,
            &LimitsConfig::default(),
        )
        .await;
        waiter_tx.commit().await.unwrap();
        result
    };
    tokio::pin!(waiter);
    super::locks::wait(&mut observer, waiter_pid, holder, "owner", &mut waiter)
        .await
        .expect("waiter blocked on owner");
    holding.commit().await.unwrap();
    let second = timeout(WAIT, waiter).await.unwrap().unwrap();
    assert!(second.replayed);
    assert_eq!(second.submitted, first.submitted);
    let snapshot = n.snapshot().await;
    assert_eq!(snapshot.inputs, 1);
    assert_eq!(snapshot.intents, 0);
    assert_eq!(snapshot.start_intents, 1);
    assert_eq!(snapshot.next_seq, 2);
    let queued: i64 = sqlx::query_scalar(
        "select count(*) from events where conversation_id=$1 and kind='input_queued'",
    )
    .bind(n.conversation)
    .fetch_one(&n.f.pool)
    .await
    .unwrap();
    assert_eq!(queued, 1);
}

#[tokio::test]
async fn concurrent_changed_native_submit_returns_conflict() {
    // Изменённый запрос с тем же ключом обязан быть конфликтом, а не отказом.
    let n = Native::new(testkit::db().await).await;
    let draft = Draft::new("synthetic foreign replay key");
    let held_draft = Draft::new("synthetic changed base");
    let mut holding = n.f.pool.begin().await.unwrap();
    let holder = sqlx::query_scalar("select pg_backend_pid()")
        .fetch_one(&mut *holding)
        .await
        .unwrap();
    let binding = n.binding.clone();
    let request = held_draft.request(&n, &binding);
    let held = testkit::submit_native_input_in_tx(
        &mut holding,
        &n.f.hub.registry,
        control(&n),
        &request,
        &LimitsConfig::default(),
    )
    .await
    .unwrap();
    assert!(!held.replayed);
    let waiter_binding = n.binding.clone();
    let mut changed = held_draft.clone();
    changed.content = content("synthetic changed content");
    let mut waiter_tx = n.f.pool.begin().await.unwrap();
    let waiter_pid = super::locks::pid(&mut waiter_tx).await;
    let observer_pool = super::locks::dedicated_pool(&n.f.pool, 1).await;
    let mut observer = observer_pool.acquire().await.unwrap();
    let waiter = async {
        let request =
            changed.request_owned(n.owner(), n.conversation, n.execution, &waiter_binding);
        let result = testkit::submit_native_input_in_tx(
            &mut waiter_tx,
            &n.f.hub.registry,
            control(&n),
            &request,
            &LimitsConfig::default(),
        )
        .await;
        waiter_tx.commit().await.unwrap();
        result
    };
    tokio::pin!(waiter);
    super::locks::wait(&mut observer, waiter_pid, holder, "owner", &mut waiter)
        .await
        .expect("waiter blocked on owner");
    holding.commit().await.unwrap();
    let conflict = timeout(WAIT, waiter).await.unwrap();
    assert!(
        matches!(conflict, Err(NativeInputError::Conflict)),
        "{conflict:?}"
    );
    let after = n.snapshot().await;
    assert_eq!(after.inputs, 1);
    assert_eq!(after.start_intents, 1);

    // Чужой владелец не получает чужой повтор по тому же ключу.
    let mut foreign = draft.clone();
    foreign.operation = Uuid::now_v7();
    foreign.command = Uuid::now_v7();
    foreign.input = Uuid::now_v7();
    let foreign_owner = Uuid::now_v7();
    let mut tx = n.f.pool.begin().await.unwrap();
    let request = foreign.request_as(
        &n,
        &n.binding,
        testkit::OperationAuthority::DirectOwner {
            owner: foreign_owner,
        },
    );
    assert!(matches!(
        testkit::submit_native_input_in_tx(
            &mut tx,
            &n.f.hub.registry,
            control(&n),
            &request,
            &LimitsConfig::default(),
        )
        .await,
        Err(NativeInputError::Invalid(_))
    ));
    tx.rollback().await.unwrap();
    assert_eq!(n.snapshot().await, after);
}

#[tokio::test]
async fn second_registered_sj_cannot_refund_or_settle_the_original_input() {
    let n = Native::new(testkit::db().await).await;
    let original = n.sj.unwrap();
    let draft = Draft::new("synthetic second journal");
    n.submit(&draft).await.unwrap();
    n.issue(&draft, Uuid::now_v7()).await.unwrap();
    let id = draft.command.to_string();
    let second = Uuid::now_v7();
    n.commit_ingest(JournalKind::Sj, second, 1, launch(n.execution))
        .await;
    let facts: Vec<String> = sqlx::query_scalar(
        "select journal_id::text from go_native_journal_facts where command_id=$1 and fact='running'",
    )
    .bind(n.start.command_id.parse::<Uuid>().unwrap())
    .fetch_all(&n.f.pool)
    .await
    .unwrap();
    assert_eq!(facts, vec![original.to_string()]);
    let stop = request_stop(
        &n.f.pool,
        n.owner(),
        n.conversation,
        "second-sj-withdraw",
        Uuid::now_v7(),
    )
    .await
    .unwrap();
    let StopOutcome::Requested {
        withdraw_command_id: Some(withdraw),
        ..
    } = stop
    else {
        panic!("stop must create a real pending withdraw control");
    };
    n.commit_ingest(JournalKind::Sj, second, 4, vec![input_withdrawn(&id, 1)])
        .await;
    assert_eq!(assignment(&n, draft.command).await.0, "assigned");
    assert_eq!(input_state(&n, draft.input).await.0, "dispatched");
    assert_eq!(
        slot(&n).await,
        ("dispatching".into(), Some(draft.input), Some(1))
    );
    assert_eq!(workload(&n.f).await.active_paid, 1);
    let control_state: String =
        sqlx::query_scalar("select delivery_state from commands where id=$1")
            .bind(withdraw)
            .fetch_one(&n.f.pool)
            .await
            .unwrap();
    assert_eq!(control_state, "pending");
    // Второй журнал не может подменить и приём/завершение.
    n.commit_ingest(JournalKind::Sj, second, 5, vec![accepted(&id, 1)])
        .await;
    assert_eq!(assignment(&n, draft.command).await.0, "assigned");
    assert_eq!(
        slot(&n).await,
        ("dispatching".into(), Some(draft.input), Some(1))
    );
    let run_count: i64 = sqlx::query_scalar("select count(*) from runs where input_command_id=$1")
        .bind(draft.command)
        .fetch_one(&n.f.pool)
        .await
        .unwrap();
    assert_eq!(run_count, 0);
    // Исходный журнал по-прежнему подтверждает передачу и приём.
    n.commit_ingest(JournalKind::Sj, original, 4, vec![transmission(&id, 1)])
        .await;
    assert_eq!(assignment(&n, draft.command).await.0, "active");
    assert_eq!(input_state(&n, draft.input).await.0, "transmitting");
    n.commit_ingest(JournalKind::Sj, original, 5, vec![accepted(&id, 1)])
        .await;
    assert_eq!(input_state(&n, draft.input).await.0, "accepted");
    assert_eq!(slot(&n).await, ("running".into(), Some(draft.input), None));
    n.commit_ingest(
        JournalKind::Sj,
        second,
        6,
        vec![run_finished(n.execution, draft.command, false)],
    )
    .await;
    assert_eq!(assignment(&n, draft.command).await.0, "active");
    assert_eq!(slot(&n).await, ("running".into(), Some(draft.input), None));
    assert_eq!(workload(&n.f).await.awaiting_reflection_paid, 0);
    n.commit_ingest(JournalKind::Sj, second, 7, vec![input_withdrawn(&id, 1)])
        .await;
    assert_eq!(assignment(&n, draft.command).await.0, "active");
    assert_eq!(workload(&n.f).await.active_paid, 1);
    // Исходный журнал завершает ход, даже если позже появился второй SJ.
    n.commit_ingest(
        JournalKind::Sj,
        original,
        6,
        vec![run_finished(n.execution, draft.command, false)],
    )
    .await;
    let assigned = assignment(&n, draft.command).await;
    assert_eq!(assigned.0, "completed");
    assert_eq!(assigned.2, Some(1));
    assert_eq!(slot(&n).await, ("free".into(), None, None));
    assert_eq!(workload(&n.f).await.awaiting_reflection_paid, 1);
}

fn unconfirmed(id: &str, attempt: u32) -> Body {
    Body::AcceptanceUnconfirmed(pb::InputAcceptanceUnconfirmed {
        command_id: id.into(),
        dispatch_attempt: attempt,
        reason: "synthetic unconfirmed".into(),
    })
}

async fn stored_pauses(n: &Native) -> Vec<serde_json::Value> {
    let value: serde_json::Value =
        sqlx::query_scalar("select pause_reasons from queue_state where conversation_id=$1")
            .bind(n.conversation)
            .fetch_one(&n.f.pool)
            .await
            .unwrap();
    value.as_array().cloned().unwrap_or_default()
}

#[tokio::test]
async fn unconfirmed_then_late_acceptance_clears_matching_pause_and_completes_once() {
    let n = Native::new(testkit::db().await).await;
    let sj = n.sj.unwrap();
    let draft = Draft::new("synthetic late acceptance");
    n.submit(&draft).await.unwrap();
    n.issue(&draft, Uuid::now_v7()).await.unwrap();
    let id = draft.command.to_string();
    n.commit_ingest(JournalKind::Cj, n.cj, 2, vec![stored(&id, 1)])
        .await;
    n.commit_ingest(JournalKind::Sj, sj, 4, vec![transmission(&id, 1)])
        .await;
    n.commit_ingest(JournalKind::Sj, sj, 5, vec![unconfirmed(&id, 1)])
        .await;
    assert_eq!(
        input_state(&n, draft.input).await.0,
        "acceptance_unconfirmed"
    );
    assert_eq!(assignment(&n, draft.command).await.0, "uncertain");
    assert_eq!(slot(&n).await, ("free".into(), None, None));
    let pauses = stored_pauses(&n).await;
    assert!(
        pauses
            .iter()
            .any(|p| p["reason"] == "unconfirmed_delivery"
                && p["input_id"] == draft.input.to_string())
    );
    // Независимая пауза не принадлежит этому вводу и должна сохраниться.
    sqlx::query(
        "update queue_state set pause_reasons=pause_reasons || '[{\"reason\":\"fatal_error\"}]'::jsonb
          where conversation_id=$1",
    )
    .bind(n.conversation)
    .execute(&n.f.pool)
    .await
    .unwrap();
    let queue_events_before: i64 = sqlx::query_scalar(
        "select count(*) from events where conversation_id=$1 and kind='queue_state_changed'",
    )
    .bind(n.conversation)
    .fetch_one(&n.f.pool)
    .await
    .unwrap();
    n.commit_ingest(JournalKind::Sj, sj, 6, vec![accepted(&id, 1)])
        .await;
    assert_eq!(input_state(&n, draft.input).await.0, "accepted");
    assert_eq!(slot(&n).await, ("running".into(), Some(draft.input), None));
    let pauses = stored_pauses(&n).await;
    assert!(pauses.iter().all(|p| p["reason"] != "unconfirmed_delivery"));
    assert!(pauses.iter().any(|p| p["reason"] == "fatal_error"));
    let queue_events_after: i64 = sqlx::query_scalar(
        "select count(*) from events where conversation_id=$1 and kind='queue_state_changed'",
    )
    .bind(n.conversation)
    .fetch_one(&n.f.pool)
    .await
    .unwrap();
    assert_eq!(queue_events_after, queue_events_before + 1);
    let payload: serde_json::Value = sqlx::query_scalar(
        "select payload from events where conversation_id=$1 and kind='queue_state_changed'
          order by scope_seq desc limit 1",
    )
    .bind(n.conversation)
    .fetch_one(&n.f.pool)
    .await
    .unwrap();
    assert_eq!(
        payload["run_slot"],
        serde_json::json!({
            "running": {
                "input_id": draft.input.to_string(),
                "command_id": draft.command.to_string(),
            }
        })
    );
    assert_eq!(
        payload["pause_reasons"],
        serde_json::json!([{ "reason": "fatal_error" }])
    );
    // Точный повтор принятой записи и повтор факта не добавляют события или запуск.
    n.commit_ingest(JournalKind::Sj, sj, 6, vec![accepted(&id, 1)])
        .await;
    n.commit_ingest(JournalKind::Sj, sj, 7, vec![accepted(&id, 1)])
        .await;
    let events_after_replay: i64 = sqlx::query_scalar(
        "select count(*) from events where conversation_id=$1 and kind='queue_state_changed'",
    )
    .bind(n.conversation)
    .fetch_one(&n.f.pool)
    .await
    .unwrap();
    assert_eq!(events_after_replay, queue_events_after);
    let run_count: i64 = sqlx::query_scalar("select count(*) from runs where input_command_id=$1")
        .bind(draft.command)
        .fetch_one(&n.f.pool)
        .await
        .unwrap();
    assert_eq!(run_count, 1);
    n.commit_ingest(
        JournalKind::Sj,
        sj,
        8,
        vec![run_finished(n.execution, draft.command, false)],
    )
    .await;
    let assigned = assignment(&n, draft.command).await;
    assert_eq!(assigned.0, "completed");
    assert_eq!(assigned.2, Some(1));
    assert_eq!(slot(&n).await, ("free".into(), None, None));
    let pauses = stored_pauses(&n).await;
    assert!(pauses.iter().all(|p| p["reason"] != "unconfirmed_delivery"));
    assert!(pauses.iter().any(|p| p["reason"] == "fatal_error"));
    let pending = workload(&n.f).await;
    assert_eq!(
        (pending.active_paid, pending.awaiting_reflection_paid),
        (0, 1)
    );
    n.commit_ingest(
        JournalKind::Sj,
        sj,
        9,
        vec![run_finished(n.execution, draft.command, false)],
    )
    .await;
    assert_eq!(assignment(&n, draft.command).await.2, Some(1));
    let now = n.f.now().await;
    let _ = n.f.reading_at(MAIN.1, now, now).await;
    assert_eq!(workload(&n.f).await.unobserved_paid(), 0);
}

#[tokio::test]
async fn late_acceptance_preserves_unrelated_slot_and_pause_rules() {
    let n = Native::new(testkit::db().await).await;
    let sj = n.sj.unwrap();
    let draft = Draft::new("synthetic unrelated slot");
    n.submit(&draft).await.unwrap();
    n.issue(&draft, Uuid::now_v7()).await.unwrap();
    let id = draft.command.to_string();
    n.commit_ingest(JournalKind::Cj, n.cj, 2, vec![stored(&id, 1)])
        .await;
    n.commit_ingest(JournalKind::Sj, sj, 4, vec![transmission(&id, 1)])
        .await;
    n.commit_ingest(JournalKind::Sj, sj, 5, vec![unconfirmed(&id, 1)])
        .await;
    let other = Uuid::now_v7();
    sqlx::query(
        "update queue_state set run_slot='running',run_slot_input_id=$2,run_slot_attempt=null
          where conversation_id=$1",
    )
    .bind(n.conversation)
    .bind(other)
    .execute(&n.f.pool)
    .await
    .unwrap();
    n.commit_ingest(JournalKind::Sj, sj, 6, vec![accepted(&id, 1)])
        .await;
    assert_eq!(input_state(&n, draft.input).await.0, "accepted");
    assert_eq!(slot(&n).await, ("running".into(), Some(other), None));
    assert!(stored_pauses(&n).await.is_empty());
    let run_count: i64 = sqlx::query_scalar("select count(*) from runs where input_command_id=$1")
        .bind(draft.command)
        .fetch_one(&n.f.pool)
        .await
        .unwrap();
    assert_eq!(run_count, 1);
    n.commit_ingest(
        JournalKind::Sj,
        sj,
        7,
        vec![run_finished(n.execution, draft.command, false)],
    )
    .await;
    assert_eq!(assignment(&n, draft.command).await.0, "completed");
    assert_eq!(slot(&n).await, ("running".into(), Some(other), None));
    assert_eq!(workload(&n.f).await.awaiting_reflection_paid, 1);
}

#[tokio::test]
async fn cj_local_cancel_won_after_stored_releases_once_and_completes_control() {
    let n = Native::new(testkit::db().await).await;
    let draft = Draft::new("synthetic cj cancel won");
    n.submit(&draft).await.unwrap();
    n.issue(&draft, Uuid::now_v7()).await.unwrap();
    let id = draft.command.to_string();
    n.commit_ingest(JournalKind::Cj, n.cj, 2, vec![stored(&id, 1)])
        .await;
    let CancelOutcome::CancelRequested { cancel_command_id } = cancel_input(
        &n.f.pool,
        n.owner(),
        draft.input,
        "cj-cancel-won-control",
        Uuid::now_v7(),
    )
    .await
    .unwrap() else {
        panic!("dispatched native input must create a cancel control");
    };
    n.commit_ingest(JournalKind::Cj, n.cj, 3, vec![cancel_won(&id, 1)])
        .await;
    let (state, cancel_requested, _, _) = input_state(&n, draft.input).await;
    assert_eq!(state, "cancelled");
    assert!(!cancel_requested);
    assert_eq!(slot(&n).await, ("free".into(), None, None));
    assert_eq!(assignment(&n, draft.command).await.0, "cancelled");
    assert_eq!(workload(&n.f).await.active_paid, 0);
    let (control, result) = control_state(&n, cancel_command_id).await;
    assert_eq!(control, "completed");
    assert_eq!(result["cancelled"], true);
    let fact: bool = sqlx::query_scalar(
        "select exists(select 1 from go_native_input_facts
          where command_id=$1 and fact='cancel_won' and journal_id=$2 and seq=3)",
    )
    .bind(draft.command)
    .bind(n.cj)
    .fetch_one(&n.f.pool)
    .await
    .unwrap();
    assert!(fact);
    let events = input_events(&n, draft.input).await;
    let cancelled_at: Option<DateTime<Utc>> =
        sqlx::query_scalar("select cancelled_at from quota_turn_assignments where turn_id=$1")
            .bind(draft.command)
            .fetch_one(&n.f.pool)
            .await
            .unwrap();
    n.commit_ingest(JournalKind::Cj, n.cj, 3, vec![cancel_won(&id, 1)])
        .await;
    assert_eq!(input_events(&n, draft.input).await, events);
    assert_eq!(
        sqlx::query_scalar::<_, Option<DateTime<Utc>>>(
            "select cancelled_at from quota_turn_assignments where turn_id=$1"
        )
        .bind(draft.command)
        .fetch_one(&n.f.pool)
        .await
        .unwrap(),
        cancelled_at
    );
    assert_eq!(workload(&n.f).await.active_paid, 0);
}

#[tokio::test]
async fn cj_local_withdraw_after_stored_via_real_stop_releases_once() {
    let n = Native::new(testkit::db().await).await;
    let draft = Draft::new("synthetic cj withdraw");
    n.submit(&draft).await.unwrap();
    n.issue(&draft, Uuid::now_v7()).await.unwrap();
    let id = draft.command.to_string();
    n.commit_ingest(JournalKind::Cj, n.cj, 2, vec![stored(&id, 1)])
        .await;
    let StopOutcome::Requested {
        withdraw_command_id: Some(withdraw),
        ..
    } = request_stop(
        &n.f.pool,
        n.owner(),
        n.conversation,
        "cj-withdraw-real-stop",
        Uuid::now_v7(),
    )
    .await
    .unwrap()
    else {
        panic!("stop must create a withdraw control");
    };
    n.commit_ingest(JournalKind::Cj, n.cj, 3, vec![input_withdrawn(&id, 1)])
        .await;
    assert_eq!(input_state(&n, draft.input).await.0, "cancelled");
    assert!(!input_state(&n, draft.input).await.1);
    assert_eq!(slot(&n).await, ("free".into(), None, None));
    assert_eq!(assignment(&n, draft.command).await.0, "cancelled");
    assert_eq!(workload(&n.f).await.active_paid, 0);
    let (control, result) = control_state(&n, withdraw).await;
    assert_eq!(control, "completed");
    assert_eq!(result["cancelled"], true);
    let fact: bool = sqlx::query_scalar(
        "select exists(select 1 from go_native_input_facts
          where command_id=$1 and fact='withdrawn' and journal_id=$2 and seq=3)",
    )
    .bind(draft.command)
    .bind(n.cj)
    .fetch_one(&n.f.pool)
    .await
    .unwrap();
    assert!(fact);
}

#[tokio::test]
async fn cj_local_cancel_won_before_stored_releases_and_later_storage_does_not_reopen() {
    let n = Native::new(testkit::db().await).await;
    let draft = Draft::new("synthetic cj cancel pre-store");
    n.submit(&draft).await.unwrap();
    n.issue(&draft, Uuid::now_v7()).await.unwrap();
    let id = draft.command.to_string();
    // Локальная победа воркера до CommandStored: цели ещё нет в CJ, но отмена
    // авторитетна и позднее сохранение не должно вернуть расход или слот.
    let CancelOutcome::CancelRequested { cancel_command_id } = cancel_input(
        &n.f.pool,
        n.owner(),
        draft.input,
        "cj-cancel-pre-store",
        Uuid::now_v7(),
    )
    .await
    .unwrap() else {
        panic!("dispatched native input must create a cancel control");
    };
    n.commit_ingest(JournalKind::Cj, n.cj, 2, vec![cancel_won(&id, 1)])
        .await;
    assert_eq!(input_state(&n, draft.input).await.0, "cancelled");
    assert_eq!(slot(&n).await, ("free".into(), None, None));
    assert_eq!(assignment(&n, draft.command).await.0, "cancelled");
    assert_eq!(workload(&n.f).await.active_paid, 0);
    let (control, result) = control_state(&n, cancel_command_id).await;
    assert_eq!(control, "completed");
    assert_eq!(result["cancelled"], true);
    n.commit_ingest(JournalKind::Cj, n.cj, 3, vec![stored(&id, 1)])
        .await;
    assert_eq!(input_state(&n, draft.input).await.0, "cancelled");
    assert_eq!(slot(&n).await, ("free".into(), None, None));
    assert_eq!(assignment(&n, draft.command).await.0, "cancelled");
    assert_eq!(workload(&n.f).await.active_paid, 0);
    let facts: Vec<String> = sqlx::query_scalar(
        "select fact from go_native_input_facts where command_id=$1 order by fact",
    )
    .bind(draft.command)
    .fetch_all(&n.f.pool)
    .await
    .unwrap();
    assert_eq!(facts, vec!["cancel_won".to_string()]);
}

#[tokio::test]
async fn cj_cancel_lost_completes_control_conservatively() {
    let n = Native::new(testkit::db().await).await;
    let draft = Draft::new("synthetic cj cancel lost");
    n.submit(&draft).await.unwrap();
    n.issue(&draft, Uuid::now_v7()).await.unwrap();
    let id = draft.command.to_string();
    n.commit_ingest(JournalKind::Cj, n.cj, 2, vec![stored(&id, 1)])
        .await;
    let CancelOutcome::CancelRequested { cancel_command_id } = cancel_input(
        &n.f.pool,
        n.owner(),
        draft.input,
        "cj-cancel-lost-control",
        Uuid::now_v7(),
    )
    .await
    .unwrap() else {
        panic!("dispatched native input must create a cancel control");
    };
    n.commit_ingest(
        JournalKind::Cj,
        n.cj,
        3,
        vec![cancel_lost(&id, 1, "too_late")],
    )
    .await;
    let (control, result) = control_state(&n, cancel_command_id).await;
    assert_eq!(control, "completed");
    assert_eq!(result["reason"], "too_late");
    let (state, cancel_requested, _, _) = input_state(&n, draft.input).await;
    assert_eq!(state, "on_machine");
    assert!(!cancel_requested);
    assert_eq!(assignment(&n, draft.command).await.0, "assigned");
    assert_eq!(
        slot(&n).await,
        ("dispatching".into(), Some(draft.input), Some(1))
    );
    assert_eq!(workload(&n.f).await.active_paid, 1);
    let unissued: bool = sqlx::query_scalar(
        "select exists(select 1 from go_native_journal_facts
          where command_id=$1 and fact='unissued')",
    )
    .bind(draft.command)
    .fetch_one(&n.f.pool)
    .await
    .unwrap();
    assert!(!unissued);
}

#[tokio::test]
async fn cj_and_sj_withdraw_refused_complete_controls_conservatively() {
    for kind in ["cj", "sj"] {
        let n = Native::new(testkit::db().await).await;
        let sj = n.sj.unwrap();
        let draft = Draft::new("synthetic withdraw refused");
        n.submit(&draft).await.unwrap();
        n.issue(&draft, Uuid::now_v7()).await.unwrap();
        let id = draft.command.to_string();
        n.commit_ingest(JournalKind::Cj, n.cj, 2, vec![stored(&id, 1)])
            .await;
        let StopOutcome::Requested {
            withdraw_command_id: Some(withdraw),
            ..
        } = request_stop(
            &n.f.pool,
            n.owner(),
            n.conversation,
            "withdraw-refused-control",
            Uuid::now_v7(),
        )
        .await
        .unwrap()
        else {
            panic!("stop must create a withdraw control");
        };
        match kind {
            "cj" => {
                n.commit_ingest(
                    JournalKind::Cj,
                    n.cj,
                    3,
                    vec![withdraw_refused(&id, 1, "too_late")],
                )
                .await
            }
            "sj" => {
                n.commit_ingest(
                    JournalKind::Sj,
                    sj,
                    4,
                    vec![withdraw_refused(&id, 1, "too_late")],
                )
                .await
            }
            _ => unreachable!(),
        }
        let (control, result) = control_state(&n, withdraw).await;
        assert_eq!(control, "completed", "{kind}");
        assert_eq!(result["refused"], "too_late", "{kind}");
        assert_eq!(input_state(&n, draft.input).await.0, "on_machine", "{kind}");
        assert_eq!(assignment(&n, draft.command).await.0, "assigned", "{kind}");
        assert_eq!(
            slot(&n).await,
            ("dispatching".into(), Some(draft.input), Some(1)),
            "{kind}"
        );
        assert_eq!(workload(&n.f).await.active_paid, 1, "{kind}");
        let fact: bool = sqlx::query_scalar(
            "select exists(select 1 from go_native_input_facts
              where command_id=$1 and fact='withdraw_refused')",
        )
        .bind(draft.command)
        .fetch_one(&n.f.pool)
        .await
        .unwrap();
        assert!(fact, "{kind}");
    }
}

#[tokio::test]
async fn late_cancel_lost_and_withdraw_refused_complete_controls_after_finish() {
    let n = Native::new(testkit::db().await).await;
    let sj = n.sj.unwrap();
    let draft = Draft::new("synthetic late controls");
    n.submit(&draft).await.unwrap();
    n.issue(&draft, Uuid::now_v7()).await.unwrap();
    let id = draft.command.to_string();
    n.commit_ingest(JournalKind::Cj, n.cj, 2, vec![stored(&id, 1)])
        .await;
    let CancelOutcome::CancelRequested { cancel_command_id } = cancel_input(
        &n.f.pool,
        n.owner(),
        draft.input,
        "late-cancel-control",
        Uuid::now_v7(),
    )
    .await
    .unwrap() else {
        panic!("dispatched native input must create a cancel control");
    };
    let StopOutcome::Requested {
        withdraw_command_id: Some(withdraw),
        ..
    } = request_stop(
        &n.f.pool,
        n.owner(),
        n.conversation,
        "late-withdraw-control",
        Uuid::now_v7(),
    )
    .await
    .unwrap()
    else {
        panic!("stop must create a withdraw control");
    };
    n.commit_ingest(JournalKind::Sj, sj, 4, vec![transmission(&id, 1)])
        .await;
    n.commit_ingest(JournalKind::Sj, sj, 5, vec![accepted(&id, 1)])
        .await;
    n.commit_ingest(
        JournalKind::Sj,
        sj,
        6,
        vec![run_finished(n.execution, draft.command, false)],
    )
    .await;
    assert_eq!(assignment(&n, draft.command).await.0, "completed");
    assert_eq!(assignment(&n, draft.command).await.2, Some(1));
    n.commit_ingest(
        JournalKind::Sj,
        sj,
        7,
        vec![cancel_lost(&id, 1, "transmission_started")],
    )
    .await;
    n.commit_ingest(
        JournalKind::Sj,
        sj,
        8,
        vec![withdraw_refused(&id, 1, "too_late")],
    )
    .await;
    let (cancel_state, cancel_result) = control_state(&n, cancel_command_id).await;
    assert_eq!(cancel_state, "completed");
    assert_eq!(cancel_result["reason"], "transmission_started");
    let (withdraw_state, withdraw_result) = control_state(&n, withdraw).await;
    assert_eq!(withdraw_state, "completed");
    assert_eq!(withdraw_result["refused"], "too_late");
    assert_eq!(assignment(&n, draft.command).await.0, "completed");
    assert_eq!(assignment(&n, draft.command).await.2, Some(1));
    assert_eq!(input_state(&n, draft.input).await.0, "accepted");
    assert_eq!(slot(&n).await, ("free".into(), None, None));
    let workload = workload(&n.f).await;
    assert_eq!(
        (workload.active_paid, workload.awaiting_reflection_paid),
        (0, 1)
    );
}

#[tokio::test]
async fn definitive_prevention_retires_both_controls_in_either_order_without_duplicate_effect() {
    for first in ["cancel_won", "withdrawn"] {
        let n = Native::new(testkit::db().await).await;
        let sj = n.sj.unwrap();
        let draft = Draft::new("synthetic both controls");
        n.submit(&draft).await.unwrap();
        n.issue(&draft, Uuid::now_v7()).await.unwrap();
        let id = draft.command.to_string();
        let CancelOutcome::CancelRequested { cancel_command_id } = cancel_input(
            &n.f.pool,
            n.owner(),
            draft.input,
            "both-controls-cancel",
            Uuid::now_v7(),
        )
        .await
        .unwrap() else {
            panic!("dispatched native input must create a cancel control");
        };
        let StopOutcome::Requested {
            withdraw_command_id: Some(withdraw),
            ..
        } = request_stop(
            &n.f.pool,
            n.owner(),
            n.conversation,
            "both-controls-withdraw",
            Uuid::now_v7(),
        )
        .await
        .unwrap()
        else {
            panic!("stop must create a withdraw control");
        };
        let body = if first == "cancel_won" {
            cancel_won(&id, 1)
        } else {
            input_withdrawn(&id, 1)
        };
        n.commit_ingest(JournalKind::Cj, n.cj, 2, vec![body]).await;
        let (cancel_state, cancel_result) = control_state(&n, cancel_command_id).await;
        assert_eq!(cancel_state, "completed", "{first}");
        assert_eq!(cancel_result["cancelled"], true, "{first}");
        let (withdraw_state, withdraw_result) = control_state(&n, withdraw).await;
        assert_eq!(withdraw_state, "completed", "{first}");
        assert_eq!(withdraw_result["cancelled"], true, "{first}");
        assert_eq!(input_state(&n, draft.input).await.0, "cancelled", "{first}");
        assert_eq!(
            assignment(&n, draft.command).await.0,
            "cancelled",
            "{first}"
        );
        assert_eq!(slot(&n).await, ("free".into(), None, None), "{first}");
        assert_eq!(workload(&n.f).await.active_paid, 0, "{first}");
        let facts: Vec<String> = sqlx::query_scalar(
            "select fact from go_native_input_facts where command_id=$1 order by fact",
        )
        .bind(draft.command)
        .fetch_all(&n.f.pool)
        .await
        .unwrap();
        assert_eq!(facts, vec![first.to_string()], "no invented receipt");
        let events = input_events(&n, draft.input).await;
        let cancelled_at: Option<DateTime<Utc>> =
            sqlx::query_scalar("select cancelled_at from quota_turn_assignments where turn_id=$1")
                .bind(draft.command)
                .fetch_one(&n.f.pool)
                .await
                .unwrap();
        let late = if first == "cancel_won" {
            input_withdrawn(&id, 1)
        } else {
            cancel_won(&id, 1)
        };
        n.commit_ingest(JournalKind::Sj, sj, 4, vec![late]).await;
        assert_eq!(input_state(&n, draft.input).await.0, "cancelled", "{first}");
        assert_eq!(
            assignment(&n, draft.command).await.0,
            "cancelled",
            "{first}"
        );
        assert_eq!(slot(&n).await, ("free".into(), None, None), "{first}");
        assert_eq!(workload(&n.f).await.active_paid, 0, "{first}");
        assert_eq!(input_events(&n, draft.input).await, events, "{first}");
        assert_eq!(
            sqlx::query_scalar::<_, Option<DateTime<Utc>>>(
                "select cancelled_at from quota_turn_assignments where turn_id=$1"
            )
            .bind(draft.command)
            .fetch_one(&n.f.pool)
            .await
            .unwrap(),
            cancelled_at,
            "{first}"
        );
        let facts: Vec<String> = sqlx::query_scalar(
            "select fact from go_native_input_facts where command_id=$1 order by fact",
        )
        .bind(draft.command)
        .fetch_all(&n.f.pool)
        .await
        .unwrap();
        assert_eq!(facts, vec![first.to_string()], "{first}");
        assert_eq!(
            control_state(&n, cancel_command_id).await,
            ("completed".into(), serde_json::json!({"cancelled": true})),
            "{first}"
        );
        assert_eq!(
            control_state(&n, withdraw).await,
            ("completed".into(), serde_json::json!({"cancelled": true})),
            "{first}"
        );
    }
}

#[tokio::test]
async fn input_rejected_retires_both_controls_without_refund() {
    let n = Native::new(testkit::db().await).await;
    let sj = n.sj.unwrap();
    let draft = Draft::new("synthetic rejected controls");
    n.submit(&draft).await.unwrap();
    n.issue(&draft, Uuid::now_v7()).await.unwrap();
    let id = draft.command.to_string();
    n.commit_ingest(JournalKind::Cj, n.cj, 2, vec![stored(&id, 1)])
        .await;
    let CancelOutcome::CancelRequested { cancel_command_id } = cancel_input(
        &n.f.pool,
        n.owner(),
        draft.input,
        "rejected-controls-cancel",
        Uuid::now_v7(),
    )
    .await
    .unwrap() else {
        panic!("dispatched native input must create a cancel control");
    };
    let StopOutcome::Requested {
        withdraw_command_id: Some(withdraw),
        ..
    } = request_stop(
        &n.f.pool,
        n.owner(),
        n.conversation,
        "rejected-controls-withdraw",
        Uuid::now_v7(),
    )
    .await
    .unwrap()
    else {
        panic!("stop must create a withdraw control");
    };
    n.commit_ingest(JournalKind::Sj, sj, 4, vec![transmission(&id, 1)])
        .await;
    n.commit_ingest(JournalKind::Sj, sj, 5, vec![input_rejected(&id, 1)])
        .await;
    let expected = serde_json::json!({"rejected": true, "reason": "synthetic refusal"});
    assert_eq!(
        control_state(&n, cancel_command_id).await,
        ("completed".into(), expected.clone())
    );
    assert_eq!(
        control_state(&n, withdraw).await,
        ("completed".into(), expected)
    );
    assert_eq!(input_state(&n, draft.input).await.0, "rejected");
    assert!(!input_state(&n, draft.input).await.1);
    assert_eq!(assignment(&n, draft.command).await.0, "uncertain");
    assert_eq!(slot(&n).await, ("free".into(), None, None));
    assert_eq!(workload(&n.f).await.active_paid, 1);
    assert_eq!(assignment(&n, draft.command).await.2, None);
    let unissued: bool = sqlx::query_scalar(
        "select exists(select 1 from go_native_journal_facts
          where command_id=$1 and fact='unissued')",
    )
    .bind(draft.command)
    .fetch_one(&n.f.pool)
    .await
    .unwrap();
    assert!(!unissued, "rejection must not invent a cancellation refund");
    n.commit_ingest(JournalKind::Sj, sj, 6, vec![cancel_won(&id, 1)])
        .await;
    assert_eq!(input_state(&n, draft.input).await.0, "rejected");
    assert_eq!(assignment(&n, draft.command).await.0, "uncertain");
    assert_eq!(workload(&n.f).await.active_paid, 1);
}

#[tokio::test]
async fn accepted_service_note_does_not_block_native_submission_or_replay() {
    let n = Native::new(testkit::db().await).await;
    let mut tx = n.f.pool.begin().await.unwrap();
    let note = submit_service_note_in_tx(
        &mut tx,
        &SubmitInput {
            owner_id: n.owner(),
            conversation_id: n.conversation,
            idempotency_key: Uuid::now_v7().to_string(),
            content: content("synthetic service note"),
            received_at: n.f.now().await,
            correlation_id: Uuid::now_v7(),
            origin: Some(serde_json::json!({"kind":"event","event":{"kind":"note"}})),
        },
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();
    assert_eq!(note.input_seq, 1);
    let stored_note: (String, bool, i64) =
        sqlx::query_as("select state,service_note,input_seq from inputs where id=$1")
            .bind(note.input_id)
            .fetch_one(&n.f.pool)
            .await
            .unwrap();
    assert_eq!(stored_note, ("accepted".into(), true, 1));
    let runs: i64 = sqlx::query_scalar("select count(*) from runs where input_command_id=$1")
        .bind(note.command_id)
        .fetch_one(&n.f.pool)
        .await
        .unwrap();
    assert_eq!(runs, 0);
    let before = n.snapshot().await;
    let draft = Draft::new("synthetic native after note");
    let outcome = n.submit(&draft).await.unwrap();
    assert!(!outcome.replayed);
    assert_eq!(outcome.submitted.input_id, draft.input);
    assert_eq!(outcome.submitted.input_seq, 2);
    let after = n.snapshot().await;
    assert_eq!(after.inputs, before.inputs + 1);
    assert_eq!(after.commands, before.commands + 1);
    assert_eq!(after.reservations, before.reservations + 1);
    assert_eq!(after.assignments, before.assignments + 1);
    assert_eq!(after.next_seq, before.next_seq + 1);
    let replay = n.submit(&draft).await.unwrap();
    assert!(replay.replayed);
    assert_eq!(replay.submitted, outcome.submitted);
    assert_eq!(n.snapshot().await, after);
    let second = Draft::new("synthetic competing after note");
    assert!(matches!(
        n.submit(&second).await,
        Err(NativeInputError::Conflict)
    ));
    assert_eq!(n.snapshot().await, after);
}

#[tokio::test]
async fn sj_transmission_and_acceptance_before_cj_storage_settle_once() {
    let n = Native::new(testkit::db().await).await;
    let sj = n.sj.unwrap();
    let draft = Draft::new("synthetic reversed storage");
    n.submit(&draft).await.unwrap();
    n.issue(&draft, Uuid::now_v7()).await.unwrap();
    let id = draft.command.to_string();
    n.commit_ingest(JournalKind::Sj, sj, 4, vec![transmission(&id, 1)])
        .await;
    assert_eq!(input_state(&n, draft.input).await.0, "transmitting");
    assert_eq!(assignment(&n, draft.command).await.0, "active");
    n.commit_ingest(JournalKind::Sj, sj, 5, vec![accepted(&id, 1)])
        .await;
    assert_eq!(input_state(&n, draft.input).await.0, "accepted");
    assert_eq!(slot(&n).await, ("running".into(), Some(draft.input), None));
    assert_eq!(workload(&n.f).await.active_paid, 1);
    n.commit_ingest(JournalKind::Cj, n.cj, 2, vec![stored(&id, 1)])
        .await;
    assert_eq!(input_state(&n, draft.input).await.0, "accepted");
    assert_eq!(assignment(&n, draft.command).await.0, "active");
    assert_eq!(slot(&n).await, ("running".into(), Some(draft.input), None));
    let runs: i64 = sqlx::query_scalar("select count(*) from runs where input_command_id=$1")
        .bind(draft.command)
        .fetch_one(&n.f.pool)
        .await
        .unwrap();
    assert_eq!(runs, 1);
    assert_eq!(workload(&n.f).await.active_paid, 1);
}

#[tokio::test]
async fn sj_cancel_won_before_cj_storage_releases_once_without_reopen() {
    let n = Native::new(testkit::db().await).await;
    let sj = n.sj.unwrap();
    let draft = Draft::new("synthetic sj cancel pre-store");
    n.submit(&draft).await.unwrap();
    n.issue(&draft, Uuid::now_v7()).await.unwrap();
    let id = draft.command.to_string();
    let CancelOutcome::CancelRequested { cancel_command_id } = cancel_input(
        &n.f.pool,
        n.owner(),
        draft.input,
        "sj-cancel-pre-store",
        Uuid::now_v7(),
    )
    .await
    .unwrap() else {
        panic!("dispatched native input must create a cancel control");
    };
    n.commit_ingest(JournalKind::Sj, sj, 4, vec![cancel_won(&id, 1)])
        .await;
    assert_eq!(control_state(&n, cancel_command_id).await.0, "completed");
    assert_eq!(input_state(&n, draft.input).await.0, "cancelled");
    assert_eq!(assignment(&n, draft.command).await.0, "cancelled");
    assert_eq!(slot(&n).await, ("free".into(), None, None));
    assert_eq!(workload(&n.f).await.active_paid, 0);
    n.commit_ingest(JournalKind::Cj, n.cj, 2, vec![stored(&id, 1)])
        .await;
    assert_eq!(input_state(&n, draft.input).await.0, "cancelled");
    assert_eq!(assignment(&n, draft.command).await.0, "cancelled");
    assert_eq!(slot(&n).await, ("free".into(), None, None));
    assert_eq!(workload(&n.f).await.active_paid, 0);
}

#[tokio::test]
async fn wrong_attempt_and_kind_control_evidence_is_ignored_then_correct_outcome_applies() {
    let n = Native::new(testkit::db().await).await;
    let sj = n.sj.unwrap();
    let draft = Draft::new("synthetic wrong control");
    n.submit(&draft).await.unwrap();
    n.issue(&draft, Uuid::now_v7()).await.unwrap();
    let id = draft.command.to_string();
    n.commit_ingest(JournalKind::Cj, n.cj, 2, vec![stored(&id, 1)])
        .await;
    let CancelOutcome::CancelRequested { cancel_command_id } = cancel_input(
        &n.f.pool,
        n.owner(),
        draft.input,
        "wrong-control-cancel",
        Uuid::now_v7(),
    )
    .await
    .unwrap() else {
        panic!("dispatched native input must create a cancel control");
    };
    n.commit_ingest(JournalKind::Sj, sj, 4, vec![cancel_won(&id, 2)])
        .await;
    assert_eq!(control_state(&n, cancel_command_id).await.0, "pending");
    n.commit_ingest(JournalKind::Sj, sj, 5, vec![input_withdrawn(&id, 1)])
        .await;
    assert_eq!(control_state(&n, cancel_command_id).await.0, "pending");
    n.commit_ingest(JournalKind::Cj, n.cj, 3, vec![cancel_won(&id, 2)])
        .await;
    assert_eq!(control_state(&n, cancel_command_id).await.0, "pending");
    assert_eq!(input_state(&n, draft.input).await.0, "on_machine");
    assert_eq!(assignment(&n, draft.command).await.0, "assigned");
    assert_eq!(
        slot(&n).await,
        ("dispatching".into(), Some(draft.input), Some(1))
    );
    n.commit_ingest(JournalKind::Sj, sj, 6, vec![cancel_won(&id, 1)])
        .await;
    let (state, result) = control_state(&n, cancel_command_id).await;
    assert_eq!(state, "completed");
    assert_eq!(result["cancelled"], true);
    assert_eq!(input_state(&n, draft.input).await.0, "cancelled");
    assert_eq!(assignment(&n, draft.command).await.0, "cancelled");
}

#[tokio::test]
async fn foreign_lost_and_disputed_control_evidence_cannot_release_or_complete() {
    // Чужой CJ/SJ журнал не авторизует исход.
    let n = Native::new(testkit::db().await).await;
    let draft = Draft::new("synthetic foreign control");
    n.submit(&draft).await.unwrap();
    n.issue(&draft, Uuid::now_v7()).await.unwrap();
    let id = draft.command.to_string();
    let CancelOutcome::CancelRequested { cancel_command_id } = cancel_input(
        &n.f.pool,
        n.owner(),
        draft.input,
        "foreign-control-cancel",
        Uuid::now_v7(),
    )
    .await
    .unwrap() else {
        panic!("dispatched native input must create a cancel control");
    };
    n.ingest(JournalKind::Cj, Uuid::now_v7(), 1, vec![cancel_won(&id, 1)])
        .await
        .unwrap();
    n.ingest(JournalKind::Sj, Uuid::now_v7(), 1, vec![cancel_won(&id, 1)])
        .await
        .unwrap();
    assert_eq!(control_state(&n, cancel_command_id).await.0, "pending");
    assert_eq!(input_state(&n, draft.input).await.0, "dispatched");
    assert_eq!(assignment(&n, draft.command).await.0, "assigned");
    assert_eq!(
        slot(&n).await,
        ("dispatching".into(), Some(draft.input), Some(1))
    );
    assert_eq!(workload(&n.f).await.active_paid, 1);

    // Потерянный CJ не даёт отменить расход.
    let n = Native::new(testkit::db().await).await;
    let draft = Draft::new("synthetic lost control");
    n.submit(&draft).await.unwrap();
    n.issue(&draft, Uuid::now_v7()).await.unwrap();
    let id = draft.command.to_string();
    let CancelOutcome::CancelRequested { cancel_command_id } = cancel_input(
        &n.f.pool,
        n.owner(),
        draft.input,
        "lost-control-cancel",
        Uuid::now_v7(),
    )
    .await
    .unwrap() else {
        panic!("dispatched native input must create a cancel control");
    };
    sqlx::query(
        "insert into journal_losses(journal_id,machine_id,last_intact_seq,committed_seq)
         values($1,$2,0,1)",
    )
    .bind(n.cj)
    .bind(n.f.scope().machine)
    .execute(&n.f.pool)
    .await
    .unwrap();
    n.commit_ingest(JournalKind::Cj, n.cj, 2, vec![cancel_won(&id, 1)])
        .await;
    assert_eq!(control_state(&n, cancel_command_id).await.0, "pending");
    assert_eq!(assignment(&n, draft.command).await.0, "assigned");
    assert_eq!(workload(&n.f).await.active_paid, 1);

    // Оспоренный вход не позволяет применить запоздалый исход управления.
    let n = Native::new(testkit::db().await).await;
    let sj = n.sj.unwrap();
    let draft = Draft::new("synthetic disputed control");
    n.submit(&draft).await.unwrap();
    n.issue(&draft, Uuid::now_v7()).await.unwrap();
    let id = draft.command.to_string();
    n.commit_ingest(JournalKind::Cj, n.cj, 2, vec![stored(&id, 1)])
        .await;
    let mut changed = stored(&id, 1);
    if let Body::CommandStored(fact) = &mut changed {
        fact.machine_time_ms = 999;
    }
    n.ingest(JournalKind::Cj, n.cj, 2, vec![changed])
        .await
        .unwrap();
    let CancelOutcome::CancelRequested { cancel_command_id } = cancel_input(
        &n.f.pool,
        n.owner(),
        draft.input,
        "disputed-control-cancel",
        Uuid::now_v7(),
    )
    .await
    .unwrap() else {
        panic!("dispatched native input must create a cancel control");
    };
    n.commit_ingest(JournalKind::Sj, sj, 4, vec![cancel_won(&id, 1)])
        .await;
    assert_eq!(control_state(&n, cancel_command_id).await.0, "pending");
    assert_eq!(input_state(&n, draft.input).await.0, "on_machine");
    assert_eq!(assignment(&n, draft.command).await.0, "assigned");
    assert_eq!(workload(&n.f).await.active_paid, 1);
}

#[tokio::test]
async fn terminal_execution_without_run_finished_stays_conservative() {
    let n = Native::new(testkit::db().await).await;
    let sj = n.sj.unwrap();
    let draft = Draft::new("synthetic terminal state");
    n.submit(&draft).await.unwrap();
    n.issue(&draft, Uuid::now_v7()).await.unwrap();
    let id = draft.command.to_string();
    n.commit_ingest(JournalKind::Cj, n.cj, 2, vec![stored(&id, 1)])
        .await;
    n.commit_ingest(JournalKind::Sj, sj, 4, vec![transmission(&id, 1)])
        .await;
    n.commit_ingest(JournalKind::Sj, sj, 5, vec![accepted(&id, 1)])
        .await;
    let mut stopped = state(n.execution, "stopped");
    if let Body::ExecutionState(fact) = &mut stopped {
        fact.outcome = "user_stop".into();
    }
    n.commit_ingest(
        JournalKind::Sj,
        sj,
        6,
        vec![state(n.execution, "stopping"), stopped],
    )
    .await;
    let exec_state: String = sqlx::query_scalar("select state from executions where id=$1")
        .bind(n.execution)
        .fetch_one(&n.f.pool)
        .await
        .unwrap();
    assert_eq!(exec_state, "stopped");
    assert_eq!(input_state(&n, draft.input).await.0, "accepted");
    assert_eq!(assignment(&n, draft.command).await.0, "active");
    assert_eq!(assignment(&n, draft.command).await.2, None);
    assert_eq!(slot(&n).await, ("free".into(), None, None));
    let workload = workload(&n.f).await;
    assert_eq!(
        (workload.active_paid, workload.awaiting_reflection_paid),
        (1, 0)
    );
}

#[tokio::test]
async fn repeated_owner_cancel_after_cancel_lost_creates_no_orphan_control() {
    let n = Native::new(testkit::db().await).await;
    let draft = Draft::new("synthetic repeated cancel");
    n.submit(&draft).await.unwrap();
    n.issue(&draft, Uuid::now_v7()).await.unwrap();
    let id = draft.command.to_string();
    n.commit_ingest(JournalKind::Cj, n.cj, 2, vec![stored(&id, 1)])
        .await;
    let CancelOutcome::CancelRequested {
        cancel_command_id: old_cancel,
    } = cancel_input(
        &n.f.pool,
        n.owner(),
        draft.input,
        "cancel-lost-old-key",
        Uuid::now_v7(),
    )
    .await
    .unwrap()
    else {
        panic!("dispatched native input must create a cancel control");
    };
    n.commit_ingest(
        JournalKind::Cj,
        n.cj,
        3,
        vec![cancel_lost(&id, 1, "too_late")],
    )
    .await;
    assert_eq!(
        control_state(&n, old_cancel).await,
        (
            "completed".into(),
            serde_json::json!({"reason": "too_late"})
        )
    );
    assert_eq!(input_state(&n, draft.input).await.0, "on_machine");
    assert!(!input_state(&n, draft.input).await.1);
    assert_eq!(assignment(&n, draft.command).await.0, "assigned");
    assert_eq!(
        slot(&n).await,
        ("dispatching".into(), Some(draft.input), Some(1))
    );
    assert_eq!(workload(&n.f).await.active_paid, 1);
    let events = input_events(&n, draft.input).await;
    let old_replay = cancel_input(
        &n.f.pool,
        n.owner(),
        draft.input,
        "cancel-lost-old-key",
        Uuid::now_v7(),
    )
    .await
    .unwrap();
    assert_eq!(
        old_replay,
        CancelOutcome::CancelRequested {
            cancel_command_id: old_cancel
        }
    );
    let again = cancel_input(
        &n.f.pool,
        n.owner(),
        draft.input,
        "cancel-lost-new-key",
        Uuid::now_v7(),
    )
    .await
    .unwrap();
    assert_eq!(
        again,
        CancelOutcome::TooLate {
            state: InputState::OnMachine
        }
    );
    assert_eq!(
        cancel_input(
            &n.f.pool,
            n.owner(),
            draft.input,
            "cancel-lost-new-key",
            Uuid::now_v7(),
        )
        .await
        .unwrap(),
        CancelOutcome::TooLate {
            state: InputState::OnMachine
        }
    );
    let controls: i64 = sqlx::query_scalar(
        "select count(*) from commands where conversation_id=$1 and kind='cancel_input'",
    )
    .bind(n.conversation)
    .fetch_one(&n.f.pool)
    .await
    .unwrap();
    assert_eq!(controls, 1);
    assert_eq!(input_events(&n, draft.input).await, events);
    assert!(!input_state(&n, draft.input).await.1);
    assert_eq!(assignment(&n, draft.command).await.0, "assigned");
    assert_eq!(
        slot(&n).await,
        ("dispatching".into(), Some(draft.input), Some(1))
    );
    assert_eq!(workload(&n.f).await.active_paid, 1);
    let pending: i64 = sqlx::query_scalar(
        "select count(*) from commands
          where conversation_id=$1 and kind in ('cancel_input','withdraw_input')
            and delivery_state<>'completed'",
    )
    .bind(n.conversation)
    .fetch_one(&n.f.pool)
    .await
    .unwrap();
    assert_eq!(pending, 0);
}

#[tokio::test]
async fn repeated_owner_stop_after_withdraw_refused_creates_no_orphan_control() {
    let n = Native::new(testkit::db().await).await;
    let draft = Draft::new("synthetic repeated withdraw");
    n.submit(&draft).await.unwrap();
    n.issue(&draft, Uuid::now_v7()).await.unwrap();
    let id = draft.command.to_string();
    n.commit_ingest(JournalKind::Cj, n.cj, 2, vec![stored(&id, 1)])
        .await;
    let first = request_stop(
        &n.f.pool,
        n.owner(),
        n.conversation,
        "withdraw-refused-old-key",
        Uuid::now_v7(),
    )
    .await
    .unwrap();
    let StopOutcome::Requested {
        interrupt_command_id: Some(_),
        withdraw_command_id: Some(withdraw),
    } = &first
    else {
        panic!("first stop must create a withdraw control");
    };
    let withdraw = *withdraw;
    n.commit_ingest(
        JournalKind::Cj,
        n.cj,
        3,
        vec![withdraw_refused(&id, 1, "too_late")],
    )
    .await;
    assert_eq!(
        control_state(&n, withdraw).await,
        (
            "completed".into(),
            serde_json::json!({"refused": "too_late"})
        )
    );
    assert_eq!(input_state(&n, draft.input).await.0, "on_machine");
    assert!(!input_state(&n, draft.input).await.1);
    assert_eq!(assignment(&n, draft.command).await.0, "assigned");
    assert_eq!(
        slot(&n).await,
        ("dispatching".into(), Some(draft.input), Some(1))
    );
    assert_eq!(workload(&n.f).await.active_paid, 1);
    let old_replay = request_stop(
        &n.f.pool,
        n.owner(),
        n.conversation,
        "withdraw-refused-old-key",
        Uuid::now_v7(),
    )
    .await
    .unwrap();
    assert_eq!(old_replay, first);
    let again = request_stop(
        &n.f.pool,
        n.owner(),
        n.conversation,
        "withdraw-refused-new-key",
        Uuid::now_v7(),
    )
    .await
    .unwrap();
    let StopOutcome::Requested {
        withdraw_command_id: None,
        ..
    } = again
    else {
        panic!("already refused withdraw must not create a new control");
    };
    let controls: i64 = sqlx::query_scalar(
        "select count(*) from commands where conversation_id=$1 and kind='withdraw_input'",
    )
    .bind(n.conversation)
    .fetch_one(&n.f.pool)
    .await
    .unwrap();
    assert_eq!(controls, 1);
    let pending: i64 = sqlx::query_scalar(
        "select count(*) from commands
          where conversation_id=$1 and kind in ('cancel_input','withdraw_input')
            and delivery_state<>'completed'",
    )
    .bind(n.conversation)
    .fetch_one(&n.f.pool)
    .await
    .unwrap();
    assert_eq!(pending, 0);
    assert_eq!(input_state(&n, draft.input).await.0, "on_machine");
    assert!(!input_state(&n, draft.input).await.1);
    assert_eq!(assignment(&n, draft.command).await.0, "assigned");
    assert_eq!(
        slot(&n).await,
        ("dispatching".into(), Some(draft.input), Some(1))
    );
    assert_eq!(workload(&n.f).await.active_paid, 1);
}

#[tokio::test]
async fn contradictory_input_withdrawn_retires_controls_truthfully_without_refund() {
    let n = Native::new(testkit::db().await).await;
    let sj = n.sj.unwrap();
    let draft = Draft::new("synthetic contradictory withdraw");
    n.submit(&draft).await.unwrap();
    n.issue(&draft, Uuid::now_v7()).await.unwrap();
    let id = draft.command.to_string();
    n.commit_ingest(JournalKind::Cj, n.cj, 2, vec![stored(&id, 1)])
        .await;
    let CancelOutcome::CancelRequested { cancel_command_id } = cancel_input(
        &n.f.pool,
        n.owner(),
        draft.input,
        "contradiction-cancel",
        Uuid::now_v7(),
    )
    .await
    .unwrap() else {
        panic!("dispatched native input must create a cancel control");
    };
    let StopOutcome::Requested {
        withdraw_command_id: Some(withdraw),
        ..
    } = request_stop(
        &n.f.pool,
        n.owner(),
        n.conversation,
        "contradiction-withdraw",
        Uuid::now_v7(),
    )
    .await
    .unwrap()
    else {
        panic!("stop must create a withdraw control");
    };
    n.commit_ingest(JournalKind::Sj, sj, 4, vec![transmission(&id, 1)])
        .await;
    n.commit_ingest(JournalKind::Sj, sj, 5, vec![input_withdrawn(&id, 1)])
        .await;
    let expected = serde_json::json!({
        "cancelled": false,
        "reason": "conflicting_evidence"
    });
    assert_eq!(
        control_state(&n, cancel_command_id).await,
        ("completed".into(), expected.clone())
    );
    assert_eq!(
        control_state(&n, withdraw).await,
        ("completed".into(), expected)
    );
    let (state, cancel_requested, _, _) = input_state(&n, draft.input).await;
    assert_eq!(state, "transmitting");
    assert!(!cancel_requested);
    assert_eq!(assignment(&n, draft.command).await.0, "active");
    assert_eq!(
        slot(&n).await,
        ("dispatching".into(), Some(draft.input), Some(1))
    );
    assert_eq!(workload(&n.f).await.active_paid, 1);
    let unissued: bool = sqlx::query_scalar(
        "select exists(select 1 from go_native_journal_facts
          where command_id=$1 and fact='unissued')",
    )
    .bind(draft.command)
    .fetch_one(&n.f.pool)
    .await
    .unwrap();
    assert!(!unissued);
}

#[tokio::test]
async fn late_cancel_won_after_finish_retires_controls_without_false_cancellation() {
    let n = Native::new(testkit::db().await).await;
    let sj = n.sj.unwrap();
    let draft = Draft::new("synthetic late cancel won");
    n.submit(&draft).await.unwrap();
    n.issue(&draft, Uuid::now_v7()).await.unwrap();
    let id = draft.command.to_string();
    n.commit_ingest(JournalKind::Cj, n.cj, 2, vec![stored(&id, 1)])
        .await;
    let CancelOutcome::CancelRequested { cancel_command_id } = cancel_input(
        &n.f.pool,
        n.owner(),
        draft.input,
        "late-won-cancel",
        Uuid::now_v7(),
    )
    .await
    .unwrap() else {
        panic!("dispatched native input must create a cancel control");
    };
    let StopOutcome::Requested {
        withdraw_command_id: Some(withdraw),
        ..
    } = request_stop(
        &n.f.pool,
        n.owner(),
        n.conversation,
        "late-won-withdraw",
        Uuid::now_v7(),
    )
    .await
    .unwrap()
    else {
        panic!("stop must create a withdraw control");
    };
    n.commit_ingest(JournalKind::Sj, sj, 4, vec![transmission(&id, 1)])
        .await;
    n.commit_ingest(JournalKind::Sj, sj, 5, vec![accepted(&id, 1)])
        .await;
    n.commit_ingest(
        JournalKind::Sj,
        sj,
        6,
        vec![run_finished(n.execution, draft.command, false)],
    )
    .await;
    let events = input_events(&n, draft.input).await;
    n.commit_ingest(JournalKind::Sj, sj, 7, vec![cancel_won(&id, 1)])
        .await;
    let expected = serde_json::json!({
        "cancelled": false,
        "reason": "conflicting_evidence"
    });
    assert_eq!(
        control_state(&n, cancel_command_id).await,
        ("completed".into(), expected.clone())
    );
    assert_eq!(
        control_state(&n, withdraw).await,
        ("completed".into(), expected)
    );
    let (state, cancel_requested, _, _) = input_state(&n, draft.input).await;
    assert_eq!(state, "accepted");
    assert!(!cancel_requested);
    assert_eq!(assignment(&n, draft.command).await.0, "completed");
    assert_eq!(assignment(&n, draft.command).await.2, Some(1));
    assert_eq!(slot(&n).await, ("free".into(), None, None));
    assert_eq!(workload(&n.f).await.awaiting_reflection_paid, 1);
    assert_eq!(input_events(&n, draft.input).await, events);
    let unissued: bool = sqlx::query_scalar(
        "select exists(select 1 from go_native_journal_facts
          where command_id=$1 and fact='unissued')",
    )
    .bind(draft.command)
    .fetch_one(&n.f.pool)
    .await
    .unwrap();
    assert!(!unissued);
}

#[tokio::test]
async fn healthy_cj_checkpoint_allows_native_input_receipt_settlement_and_replay_once() {
    let n = Native::reported(testkit::db().await, 1).await;
    let sj = n.sj.unwrap();
    assert_eq!(journal_report(&n, n.cj).await, Some((1, 0)));
    assert_eq!(journal_stop(&n, n.cj).await, None);
    let draft = Draft::new("synthetic healthy settlement");
    let first = n.submit(&draft).await.unwrap();
    assert!(!first.replayed);
    assert_eq!(first.submitted.input_id, draft.input);
    assert_eq!(first.submitted.state, InputState::Queued);
    let submitted = n.snapshot().await;
    assert_eq!(submitted.intents, 0);
    let replay = n.submit(&draft).await.unwrap();
    assert!(replay.replayed);
    assert_eq!(replay.submitted, first.submitted);
    assert_eq!(n.snapshot().await, submitted);

    let issuance = Uuid::now_v7();
    assert_eq!(
        n.issue(&draft, issuance).await.unwrap(),
        Some(NativeIssueOutcome::Issued)
    );
    let issued = n.snapshot().await;
    assert_eq!(issued.intents, submitted.intents + 1);
    assert_eq!(issued.start_intents, submitted.start_intents);
    assert_eq!(
        n.issue(&draft, issuance).await.unwrap(),
        Some(NativeIssueOutcome::AlreadyIssued)
    );
    assert_eq!(n.issue(&draft, Uuid::now_v7()).await.unwrap(), None);
    assert_eq!(n.snapshot().await, issued);
    assert_eq!(
        slot(&n).await,
        ("dispatching".into(), Some(draft.input), Some(1))
    );
    assert_eq!(input_state(&n, draft.input).await.0, "dispatched");
    assert_eq!(workload(&n.f).await.active_paid, 1);

    let id = draft.command.to_string();
    n.commit_ingest(JournalKind::Cj, n.cj, 2, vec![stored(&id, 1)])
        .await;
    assert_eq!(input_state(&n, draft.input).await.0, "on_machine");
    assert_eq!(assignment(&n, draft.command).await.0, "assigned");
    assert_eq!(
        slot(&n).await,
        ("dispatching".into(), Some(draft.input), Some(1))
    );
    assert_eq!(journal_cursor(&n, n.cj).await, Some(2));
    assert_eq!(journal_report(&n, n.cj).await, Some((1, 0)));
    assert_eq!(journal_stop(&n, n.cj).await, None);
    let receipted = n.snapshot().await;
    assert_eq!(
        n.ingest(JournalKind::Cj, n.cj, 2, vec![stored(&id, 1)])
            .await
            .unwrap(),
        IngestOutcome::Committed { up_to_seq: 2 }
    );
    assert_eq!(n.snapshot().await, receipted);
    assert_eq!(input_state(&n, draft.input).await.0, "on_machine");

    n.commit_ingest(JournalKind::Sj, sj, 4, vec![transmission(&id, 1)])
        .await;
    assert_eq!(input_state(&n, draft.input).await.0, "transmitting");
    assert_eq!(assignment(&n, draft.command).await.0, "active");
    n.commit_ingest(JournalKind::Sj, sj, 5, vec![accepted(&id, 1)])
        .await;
    assert_eq!(input_state(&n, draft.input).await.0, "accepted");
    assert_eq!(slot(&n).await, ("running".into(), Some(draft.input), None));
    let runs: i64 = sqlx::query_scalar("select count(*) from runs where input_command_id=$1")
        .bind(draft.command)
        .fetch_one(&n.f.pool)
        .await
        .unwrap();
    assert_eq!(runs, 1);
    assert_eq!(workload(&n.f).await.active_paid, 1);

    n.commit_ingest(
        JournalKind::Sj,
        sj,
        6,
        vec![run_finished(n.execution, draft.command, false)],
    )
    .await;
    let settled = assignment(&n, draft.command).await;
    assert_eq!(settled.0, "completed");
    assert_eq!(settled.2, Some(1));
    assert!(settled.1.is_some());
    assert_eq!(slot(&n).await, ("free".into(), None, None));
    assert_eq!(finished_events(&n, draft.command).await, 1);
    let pending = workload(&n.f).await;
    assert_eq!(
        (pending.active_paid, pending.awaiting_reflection_paid),
        (0, 1)
    );
    let settled_snapshot = n.snapshot().await;
    assert_eq!(
        n.ingest(
            JournalKind::Sj,
            sj,
            6,
            vec![run_finished(n.execution, draft.command, false)]
        )
        .await
        .unwrap(),
        IngestOutcome::Committed { up_to_seq: 6 }
    );
    assert_eq!(assignment(&n, draft.command).await, settled);
    assert_eq!(finished_events(&n, draft.command).await, 1);
    assert_eq!(n.snapshot().await, settled_snapshot);
    let after_replay = workload(&n.f).await;
    assert_eq!(
        (
            after_replay.active_paid,
            after_replay.awaiting_reflection_paid
        ),
        (0, 1)
    );
    assert_eq!(
        n.ingest(JournalKind::Cj, n.cj, 2, vec![stored(&id, 1)])
            .await
            .unwrap(),
        IngestOutcome::Committed { up_to_seq: 2 }
    );
    assert_eq!(n.snapshot().await, settled_snapshot);
    assert_eq!(assignment(&n, draft.command).await, settled);
    let replay_after_settle = n.submit(&draft).await.unwrap();
    assert!(replay_after_settle.replayed);
    assert_eq!(replay_after_settle.submitted, first.submitted);
    assert_eq!(n.snapshot().await, settled_snapshot);
    assert_eq!(journal_report(&n, n.cj).await, Some((1, 0)));
    assert_eq!(journal_stop(&n, n.cj).await, None);
    assert_eq!(journal_stop(&n, sj).await, None);

    let _ = reading_now(&n.f).await;
    assert_eq!(workload(&n.f).await.active_paid, 0);
    assert_eq!(workload(&n.f).await.awaiting_reflection_paid, 0);
    assert_eq!(workload(&n.f).await.unobserved_paid(), 0);
    assert_eq!(assignment(&n, draft.command).await, settled);
    assert_eq!(finished_events(&n, draft.command).await, 1);
    assert_eq!(n.snapshot().await, settled_snapshot);
    let _ = reading_now(&n.f).await;
    assert_eq!(workload(&n.f).await.unobserved_paid(), 0);
    assert_eq!(journal_stop(&n, n.cj).await, None);
    assert_eq!(journal_stop(&n, sj).await, None);
}

#[tokio::test]
async fn healthy_cj_checkpoint_allows_real_control_cancellation_once() {
    let n = Native::reported(testkit::db().await, 0).await;
    let sj = n.sj.unwrap();
    assert_eq!(journal_report(&n, n.cj).await, Some((0, 0)));
    assert_eq!(journal_stop(&n, n.cj).await, None);
    let draft = Draft::new("synthetic healthy cancel");
    n.submit(&draft).await.unwrap();
    assert_eq!(
        n.issue(&draft, Uuid::now_v7()).await.unwrap(),
        Some(NativeIssueOutcome::Issued)
    );
    let id = draft.command.to_string();
    let CancelOutcome::CancelRequested { cancel_command_id } = cancel_input(
        &n.f.pool,
        n.owner(),
        draft.input,
        "healthy-cancel",
        Uuid::now_v7(),
    )
    .await
    .unwrap() else {
        panic!("dispatched native input must create a cancel control");
    };
    assert_eq!(input_state(&n, draft.input).await.0, "dispatched");
    assert_eq!(assignment(&n, draft.command).await.0, "assigned");
    assert_eq!(
        slot(&n).await,
        ("dispatching".into(), Some(draft.input), Some(1))
    );
    assert_eq!(workload(&n.f).await.active_paid, 1);

    n.commit_ingest(JournalKind::Cj, n.cj, 2, vec![cancel_won(&id, 1)])
        .await;
    assert_eq!(
        control_state(&n, cancel_command_id).await,
        ("completed".into(), serde_json::json!({"cancelled": true}))
    );
    let (state, cancel_requested, _, _) = input_state(&n, draft.input).await;
    assert_eq!(state, "cancelled");
    assert!(!cancel_requested);
    assert_eq!(assignment(&n, draft.command).await.0, "cancelled");
    assert_eq!(slot(&n).await, ("free".into(), None, None));
    assert_eq!(workload(&n.f).await.active_paid, 0);
    let events = input_events(&n, draft.input).await;
    assert!(events >= 1);
    let snapshot = n.snapshot().await;
    let cancelled_at: Option<DateTime<Utc>> =
        sqlx::query_scalar("select cancelled_at from quota_turn_assignments where turn_id=$1")
            .bind(draft.command)
            .fetch_one(&n.f.pool)
            .await
            .unwrap();
    assert!(cancelled_at.is_some());
    let unissued: i64 = sqlx::query_scalar(
        "select count(*) from go_native_journal_facts
          where command_id=$1 and fact='unissued'",
    )
    .bind(draft.command)
    .fetch_one(&n.f.pool)
    .await
    .unwrap();
    assert_eq!(unissued, 1);
    assert_eq!(
        n.ingest(JournalKind::Cj, n.cj, 2, vec![cancel_won(&id, 1)])
            .await
            .unwrap(),
        IngestOutcome::Committed { up_to_seq: 2 }
    );
    assert_eq!(n.snapshot().await, snapshot);
    assert_eq!(input_events(&n, draft.input).await, events);
    assert_eq!(workload(&n.f).await.active_paid, 0);
    assert_eq!(
        control_state(&n, cancel_command_id).await,
        ("completed".into(), serde_json::json!({"cancelled": true}))
    );
    let controls: i64 = sqlx::query_scalar(
        "select count(*) from commands where conversation_id=$1 and kind='cancel_input'",
    )
    .bind(n.conversation)
    .fetch_one(&n.f.pool)
    .await
    .unwrap();
    assert_eq!(controls, 1);
    let pending: i64 = sqlx::query_scalar(
        "select count(*) from commands
          where conversation_id=$1 and kind in ('cancel_input','withdraw_input')
            and delivery_state<>'completed'",
    )
    .bind(n.conversation)
    .fetch_one(&n.f.pool)
    .await
    .unwrap();
    assert_eq!(pending, 0);
    assert_eq!(
        sqlx::query_scalar::<_, Option<DateTime<Utc>>>(
            "select cancelled_at from quota_turn_assignments where turn_id=$1"
        )
        .bind(draft.command)
        .fetch_one(&n.f.pool)
        .await
        .unwrap(),
        cancelled_at
    );
    assert_eq!(journal_report(&n, n.cj).await, Some((0, 0)));
    assert_eq!(journal_stop(&n, n.cj).await, None);
    assert_eq!(journal_stop(&n, sj).await, None);
}

#[tokio::test]
async fn healthy_cj_checkpoint_keeps_rejected_receipt_conservative_and_replay_stable() {
    let n = Native::reported(testkit::db().await, 1).await;
    let sj = n.sj.unwrap();
    assert_eq!(journal_report(&n, n.cj).await, Some((1, 0)));
    let draft = Draft::new("synthetic healthy rejection");
    n.submit(&draft).await.unwrap();
    n.issue(&draft, Uuid::now_v7()).await.unwrap();
    let id = draft.command.to_string();
    n.commit_ingest(JournalKind::Cj, n.cj, 2, vec![rejected(&id, 1)])
        .await;
    assert_eq!(input_state(&n, draft.input).await.0, "rejected");
    assert!(!input_state(&n, draft.input).await.1);
    assert_eq!(assignment(&n, draft.command).await.0, "uncertain");
    assert_eq!(slot(&n).await, ("free".into(), None, None));
    assert_eq!(workload(&n.f).await.active_paid, 1);
    let events = input_events(&n, draft.input).await;
    let snapshot = n.snapshot().await;
    assert_eq!(
        n.ingest(JournalKind::Cj, n.cj, 2, vec![rejected(&id, 1)])
            .await
            .unwrap(),
        IngestOutcome::Committed { up_to_seq: 2 }
    );
    assert_eq!(input_state(&n, draft.input).await.0, "rejected");
    assert_eq!(assignment(&n, draft.command).await.0, "uncertain");
    assert_eq!(workload(&n.f).await.active_paid, 1);
    assert_eq!(input_events(&n, draft.input).await, events);
    assert_eq!(n.snapshot().await, snapshot);
    let unissued: i64 = sqlx::query_scalar(
        "select count(*) from go_native_journal_facts
          where command_id=$1 and fact='unissued'",
    )
    .bind(draft.command)
    .fetch_one(&n.f.pool)
    .await
    .unwrap();
    assert_eq!(unissued, 0);
    assert_eq!(journal_report(&n, n.cj).await, Some((1, 0)));
    assert_eq!(journal_stop(&n, n.cj).await, None);
    assert_eq!(journal_stop(&n, sj).await, None);
}

#[tokio::test]
async fn healthy_metadata_replacement_keeps_native_input_blocked_by_real_cj_loss_stop() {
    let n = Native::reported(testkit::db().await, 1).await;
    let sj = n.sj.unwrap();
    let draft = Draft::new("synthetic lost cancel");
    n.submit(&draft).await.unwrap();
    n.issue(&draft, Uuid::now_v7()).await.unwrap();
    let id = draft.command.to_string();
    let CancelOutcome::CancelRequested { cancel_command_id } = cancel_input(
        &n.f.pool,
        n.owner(),
        draft.input,
        "healthy-loss-cancel",
        Uuid::now_v7(),
    )
    .await
    .unwrap() else {
        panic!("dispatched native input must create a cancel control");
    };
    let n = report_cj(n, 0).await;
    assert_eq!(journal_report(&n, n.cj).await, Some((0, 1)));
    assert_eq!(
        journal_stop(&n, n.cj).await,
        Some(("cj".into(), 2, "storage_lost_data".into()))
    );
    let other = Draft::new("synthetic refused after loss");
    assert!(matches!(
        n.submit(&other).await,
        Err(NativeInputError::Refused)
    ));
    let n = report_cj(n, 9).await;
    assert_eq!(journal_report(&n, n.cj).await, Some((9, 1)));
    assert_eq!(
        journal_stop(&n, n.cj).await,
        Some(("cj".into(), 2, "storage_lost_data".into()))
    );
    assert_eq!(journal_cursor(&n, n.cj).await, Some(1));
    assert!(matches!(
        n.submit(&other).await,
        Err(NativeInputError::Refused)
    ));

    n.commit_ingest(JournalKind::Cj, n.cj, 2, vec![cancel_won(&id, 1)])
        .await;
    assert_eq!(control_state(&n, cancel_command_id).await.0, "pending");
    assert_eq!(input_state(&n, draft.input).await.0, "dispatched");
    assert_eq!(assignment(&n, draft.command).await.0, "assigned");
    assert_eq!(
        slot(&n).await,
        ("dispatching".into(), Some(draft.input), Some(1))
    );
    assert_eq!(workload(&n.f).await.active_paid, 1);
    let events = input_events(&n, draft.input).await;
    assert_eq!(
        journal_stop(&n, n.cj).await,
        Some(("cj".into(), 2, "storage_lost_data".into()))
    );
    n.commit_ingest(JournalKind::Cj, n.cj, 3, vec![cancel_won(&id, 1)])
        .await;
    assert_eq!(control_state(&n, cancel_command_id).await.0, "pending");
    assert_eq!(input_state(&n, draft.input).await.0, "dispatched");
    assert_eq!(assignment(&n, draft.command).await.0, "assigned");
    assert_eq!(
        slot(&n).await,
        ("dispatching".into(), Some(draft.input), Some(1))
    );
    assert_eq!(workload(&n.f).await.active_paid, 1);
    assert_eq!(input_events(&n, draft.input).await, events);
    let unissued: i64 = sqlx::query_scalar(
        "select count(*) from go_native_journal_facts
          where command_id=$1 and fact='unissued'",
    )
    .bind(draft.command)
    .fetch_one(&n.f.pool)
    .await
    .unwrap();
    assert_eq!(unissued, 0);
    assert_eq!(
        journal_stop(&n, n.cj).await,
        Some(("cj".into(), 2, "storage_lost_data".into()))
    );
    assert_eq!(journal_stop(&n, sj).await, None);
}

#[tokio::test]
async fn healthy_metadata_replacement_keeps_native_completion_blocked_by_real_sj_loss_stop() {
    let n = Native::reported(testkit::db().await, 1).await;
    let sj = n.sj.unwrap();
    let draft = Draft::new("synthetic lost sj completion");
    n.submit(&draft).await.unwrap();
    n.issue(&draft, Uuid::now_v7()).await.unwrap();
    let id = draft.command.to_string();
    n.commit_ingest(JournalKind::Cj, n.cj, 2, vec![stored(&id, 1)])
        .await;
    n.commit_ingest(JournalKind::Sj, sj, 4, vec![transmission(&id, 1)])
        .await;
    n.commit_ingest(JournalKind::Sj, sj, 5, vec![accepted(&id, 1)])
        .await;
    assert_eq!(assignment(&n, draft.command).await.0, "active");
    assert_eq!(slot(&n).await, ("running".into(), Some(draft.input), None));
    assert_eq!(workload(&n.f).await.active_paid, 1);

    let n = report_sj(n, sj, 0).await;
    assert_eq!(journal_report(&n, sj).await, Some((0, 5)));
    assert_eq!(
        journal_stop(&n, sj).await,
        Some(("sj".into(), 6, "storage_lost_data".into()))
    );
    n.commit_ingest(
        JournalKind::Sj,
        sj,
        6,
        vec![run_finished(n.execution, draft.command, false)],
    )
    .await;
    assert_eq!(assignment(&n, draft.command).await.0, "active");
    assert_eq!(slot(&n).await, ("running".into(), Some(draft.input), None));
    assert_eq!(workload(&n.f).await.awaiting_reflection_paid, 0);
    let runs: (i64, i64) = sqlx::query_as(
        "select count(*),count(*) filter (where finished_at is not null)
           from runs where input_command_id=$1",
    )
    .bind(draft.command)
    .fetch_one(&n.f.pool)
    .await
    .unwrap();
    assert_eq!(runs, (1, 0));

    let n = report_sj(n, sj, 9).await;
    assert_eq!(journal_report(&n, sj).await, Some((9, 6)));
    assert_eq!(
        journal_stop(&n, sj).await,
        Some(("sj".into(), 6, "storage_lost_data".into()))
    );
    n.commit_ingest(
        JournalKind::Sj,
        sj,
        7,
        vec![run_finished(n.execution, draft.command, false)],
    )
    .await;
    assert_eq!(assignment(&n, draft.command).await.0, "active");
    assert_eq!(slot(&n).await, ("running".into(), Some(draft.input), None));
    assert_eq!(workload(&n.f).await.active_paid, 1);
    assert_eq!(workload(&n.f).await.awaiting_reflection_paid, 0);
    let runs: (i64, i64) = sqlx::query_as(
        "select count(*),count(*) filter (where finished_at is not null)
           from runs where input_command_id=$1",
    )
    .bind(draft.command)
    .fetch_one(&n.f.pool)
    .await
    .unwrap();
    assert_eq!(runs, (1, 0));
}

#[tokio::test]
async fn sealed_cj_late_ack_and_clean_report_cannot_readmit_native_input() {
    let pool = testkit::db().await;
    let n = Native::reported(pool, 0).await;
    let draft = Draft::new("synthetic late receipt");
    let n = report_cj(n, 0).await;
    assert_eq!(journal_report(&n, n.cj).await, Some((0, 1)));
    assert!(matches!(
        n.submit(&draft).await,
        Err(NativeInputError::Refused)
    ));

    // Запечатанный воркер так не пишет. Воспроизводим опоздавший пакет
    // и его повтор после потерянного ACK, затем новый отчёт того же журнала.
    let late = batch(n.cj, 2, vec![stored(&Uuid::now_v7().to_string(), 1)]);
    let (first, replay) = tokio::join!(
        n.ship_records(JournalKind::Cj, late.clone()),
        n.ship_records(JournalKind::Cj, late)
    );
    assert_eq!(first.unwrap(), 2);
    assert_eq!(replay.unwrap(), 2);
    assert_eq!(journal_cursor(&n, n.cj).await, Some(2));
    let n = report_cj(n, 2).await;
    assert_eq!(journal_report(&n, n.cj).await, Some((2, 2)));
    let before = n.snapshot().await;
    assert!(
        matches!(n.submit(&draft).await, Err(NativeInputError::Refused)),
        "late CJ ACK and clean checkpoint reopened native input admission"
    );
    assert_eq!(n.snapshot().await, before);
    assert_eq!(
        journal_stop(&n, n.cj).await,
        Some(("cj".into(), 2, "storage_lost_data".into()))
    );
    assert_eq!(journal_stop(&n, n.sj.unwrap()).await, None);
}

#[tokio::test]
async fn sealed_cj_legacy_loss_without_stop_survives_clean_report() {
    let pool = testkit::db().await;
    let n = Native::new(pool).await;
    // Состояние после обновления хаба, который уже снял стоп поздним ACK.
    sqlx::query(
        "insert into journal_losses(journal_id,machine_id,last_intact_seq,committed_seq)
         values($1,$2,0,1)",
    )
    .bind(n.cj)
    .bind(n.f.scope().machine)
    .execute(&n.f.pool)
    .await
    .unwrap();
    let draft = Draft::new("synthetic legacy loss");
    assert!(matches!(
        n.submit(&draft).await,
        Err(NativeInputError::Refused)
    ));
    let n = report_cj(n, 9).await;
    assert!(matches!(
        n.submit(&draft).await,
        Err(NativeInputError::Refused)
    ));
    assert_eq!(journal_report(&n, n.cj).await, Some((0, 1)));
    assert_eq!(journal_stop(&n, n.cj).await, None);
}

#[tokio::test]
async fn sealed_cj_record_fault_cannot_enable_native_receipt() {
    let pool = testkit::db().await;
    let n = Native::new(pool).await;
    let draft = Draft::new("synthetic stopped receipt");
    n.submit(&draft).await.unwrap();
    n.issue(&draft, Uuid::now_v7()).await.unwrap();
    let n = report_cj(n, 0).await;
    let n = report_cj(n, 9).await;
    assert_eq!(journal_report(&n, n.cj).await, Some((9, 1)));
    let error = n.ship_unknown(JournalKind::Cj, n.cj, 2).await.unwrap_err();
    assert_eq!(error.message(), "unknown_record");
    let stop = journal_stop(&n, n.cj).await;
    let receipt = stored(&draft.command.to_string(), 1);
    assert_eq!(
        n.ship(JournalKind::Cj, n.cj, 2, vec![receipt])
            .await
            .unwrap(),
        2
    );
    assert_eq!(input_state(&n, draft.input).await.0, "dispatched");
    assert_eq!(stop, Some(("cj".into(), 2, "storage_lost_data".into())));
    assert_eq!(journal_stop(&n, n.cj).await, stop);
}

#[tokio::test]
async fn sealed_sj_late_ack_and_clean_report_keep_loss_and_block_settlement() {
    let pool = testkit::db().await;
    let n = Native::new(pool).await;
    let sj = n.sj.unwrap();
    let draft = Draft::new("synthetic late transmission");
    n.submit(&draft).await.unwrap();
    n.issue(&draft, Uuid::now_v7()).await.unwrap();
    let id = draft.command.to_string();
    assert_eq!(
        n.ship(JournalKind::Cj, n.cj, 2, vec![stored(&id, 1)])
            .await
            .unwrap(),
        2
    );
    let n = report_sj(n, sj, 0).await;
    assert_eq!(journal_report(&n, sj).await, Some((0, 3)));
    for _ in 0..2 {
        assert_eq!(
            n.ship(JournalKind::Sj, sj, 4, vec![transmission(&id, 1)])
                .await
                .unwrap(),
            4
        );
    }
    assert_eq!(journal_cursor(&n, sj).await, Some(4));
    let n = report_sj(n, sj, 9).await;
    assert_eq!(journal_report(&n, sj).await, Some((9, 4)));
    let stop = journal_stop(&n, sj).await;
    let error = n.ship_unknown(JournalKind::Sj, sj, 5).await.unwrap_err();
    assert_eq!(error.message(), "unknown_record");
    let fault = journal_stop(&n, sj).await;
    assert_eq!(
        n.ship(JournalKind::Sj, sj, 5, vec![transmission(&id, 1)])
            .await
            .unwrap(),
        5
    );
    // Даже без стопа сам отчёт SJ уже закрывает расчёт. Причина потери
    // должна остаться видна и после подтверждения, и после другой ошибки.
    assert_eq!(input_state(&n, draft.input).await.0, "on_machine");
    assert_eq!(assignment(&n, draft.command).await.0, "assigned");
    assert_eq!(journal_stop(&n, n.cj).await, None);
    assert_eq!(stop, Some(("sj".into(), 4, "storage_lost_data".into())));
    assert_eq!(fault, stop);
    assert_eq!(journal_stop(&n, sj).await, stop);
}

#[tokio::test]
async fn healthy_cj_checkpoint_recovers_stored_receipt_after_ordinary_stop_through_range_ack() {
    let n = Native::reported(testkit::db().await, 0).await;
    let sj = n.sj.unwrap();
    assert_eq!(journal_report(&n, n.cj).await, Some((0, 0)));
    let draft = Draft::new("synthetic ordinary cj stop");
    n.submit(&draft).await.unwrap();
    n.issue(&draft, Uuid::now_v7()).await.unwrap();
    let id = draft.command.to_string();
    let error = n.ship_unknown(JournalKind::Cj, n.cj, 2).await.unwrap_err();
    assert_eq!(error.code(), tonic::Code::InvalidArgument);
    assert_eq!(error.message(), "unknown_record");
    assert_eq!(journal_cursor(&n, n.cj).await, Some(1));
    assert_eq!(
        journal_stop(&n, n.cj).await,
        Some(("cj".into(), 2, "unknown_record".into()))
    );
    assert_eq!(input_state(&n, draft.input).await.0, "dispatched");
    assert_eq!(
        n.ship(JournalKind::Cj, n.cj, 2, vec![stored(&id, 1)])
            .await
            .unwrap(),
        2
    );
    assert_eq!(journal_cursor(&n, n.cj).await, Some(2));
    assert_eq!(journal_stop(&n, n.cj).await, None);
    assert_eq!(input_state(&n, draft.input).await.0, "on_machine");
    assert_eq!(assignment(&n, draft.command).await.0, "assigned");
    assert_eq!(
        slot(&n).await,
        ("dispatching".into(), Some(draft.input), Some(1))
    );
    assert_eq!(workload(&n.f).await.active_paid, 1);
    assert_eq!(journal_report(&n, n.cj).await, Some((0, 0)));
    let stored_facts: i64 = sqlx::query_scalar(
        "select count(*) from go_native_journal_facts
          where command_id=$1 and fact='stored'",
    )
    .bind(draft.command)
    .fetch_one(&n.f.pool)
    .await
    .unwrap();
    assert_eq!(stored_facts, 1);
    let snapshot = n.snapshot().await;
    assert_eq!(
        n.ship(JournalKind::Cj, n.cj, 2, vec![stored(&id, 1)])
            .await
            .unwrap(),
        2
    );
    assert_eq!(n.snapshot().await, snapshot);
    assert_eq!(input_state(&n, draft.input).await.0, "on_machine");
    assert_eq!(journal_stop(&n, n.cj).await, None);
    assert_eq!(journal_stop(&n, sj).await, None);
    assert_eq!(
        sqlx::query_scalar::<_, i64>(
            "select count(*) from go_native_journal_facts
              where command_id=$1 and fact='stored'",
        )
        .bind(draft.command)
        .fetch_one(&n.f.pool)
        .await
        .unwrap(),
        1
    );
}

#[tokio::test]
async fn healthy_cj_checkpoint_recovers_cancel_control_after_ordinary_stop_through_range_ack() {
    let n = Native::reported(testkit::db().await, 1).await;
    let sj = n.sj.unwrap();
    let draft = Draft::new("synthetic ordinary cj control stop");
    n.submit(&draft).await.unwrap();
    n.issue(&draft, Uuid::now_v7()).await.unwrap();
    let id = draft.command.to_string();
    assert_eq!(
        n.ship(JournalKind::Cj, n.cj, 2, vec![stored(&id, 1)])
            .await
            .unwrap(),
        2
    );
    assert_eq!(input_state(&n, draft.input).await.0, "on_machine");
    let CancelOutcome::CancelRequested { cancel_command_id } = cancel_input(
        &n.f.pool,
        n.owner(),
        draft.input,
        "ordinary-stop-cancel",
        Uuid::now_v7(),
    )
    .await
    .unwrap() else {
        panic!("dispatched native input must create a cancel control");
    };
    let error = n.ship_unknown(JournalKind::Cj, n.cj, 3).await.unwrap_err();
    assert_eq!(error.code(), tonic::Code::InvalidArgument);
    assert_eq!(error.message(), "unknown_record");
    assert_eq!(journal_cursor(&n, n.cj).await, Some(2));
    assert_eq!(
        journal_stop(&n, n.cj).await,
        Some(("cj".into(), 3, "unknown_record".into()))
    );
    assert_eq!(control_state(&n, cancel_command_id).await.0, "pending");
    assert_eq!(
        n.ship(JournalKind::Cj, n.cj, 3, vec![cancel_won(&id, 1)])
            .await
            .unwrap(),
        3
    );
    assert_eq!(journal_cursor(&n, n.cj).await, Some(3));
    assert_eq!(journal_stop(&n, n.cj).await, None);
    assert_eq!(
        control_state(&n, cancel_command_id).await,
        ("completed".into(), serde_json::json!({"cancelled": true}))
    );
    assert_eq!(input_state(&n, draft.input).await.0, "cancelled");
    assert!(!input_state(&n, draft.input).await.1);
    assert_eq!(assignment(&n, draft.command).await.0, "cancelled");
    assert_eq!(slot(&n).await, ("free".into(), None, None));
    assert_eq!(workload(&n.f).await.active_paid, 0);
    let unissued: i64 = sqlx::query_scalar(
        "select count(*) from go_native_journal_facts
          where command_id=$1 and fact='unissued'",
    )
    .bind(draft.command)
    .fetch_one(&n.f.pool)
    .await
    .unwrap();
    assert_eq!(unissued, 1);
    let events = input_events(&n, draft.input).await;
    let snapshot = n.snapshot().await;
    assert_eq!(
        n.ship(JournalKind::Cj, n.cj, 3, vec![cancel_won(&id, 1)])
            .await
            .unwrap(),
        3
    );
    assert_eq!(n.snapshot().await, snapshot);
    assert_eq!(input_events(&n, draft.input).await, events);
    assert_eq!(
        control_state(&n, cancel_command_id).await,
        ("completed".into(), serde_json::json!({"cancelled": true}))
    );
    assert_eq!(workload(&n.f).await.active_paid, 0);
    assert_eq!(journal_stop(&n, n.cj).await, None);
    assert_eq!(journal_stop(&n, sj).await, None);
}

#[tokio::test]
async fn healthy_cj_checkpoint_recovers_sj_control_after_ordinary_stop_through_range_ack() {
    let n = Native::reported(testkit::db().await, 1).await;
    let sj = n.sj.unwrap();
    let draft = Draft::new("synthetic ordinary sj control stop");
    n.submit(&draft).await.unwrap();
    n.issue(&draft, Uuid::now_v7()).await.unwrap();
    let id = draft.command.to_string();
    assert_eq!(
        n.ship(JournalKind::Cj, n.cj, 2, vec![stored(&id, 1)])
            .await
            .unwrap(),
        2
    );
    assert_eq!(input_state(&n, draft.input).await.0, "on_machine");
    let CancelOutcome::CancelRequested { cancel_command_id } = cancel_input(
        &n.f.pool,
        n.owner(),
        draft.input,
        "ordinary-sj-stop-cancel",
        Uuid::now_v7(),
    )
    .await
    .unwrap() else {
        panic!("dispatched native input must create a cancel control");
    };
    let error = n.ship_unknown(JournalKind::Sj, sj, 4).await.unwrap_err();
    assert_eq!(error.code(), tonic::Code::InvalidArgument);
    assert_eq!(error.message(), "unknown_record");
    assert_eq!(journal_cursor(&n, sj).await, Some(3));
    assert_eq!(
        journal_stop(&n, sj).await,
        Some(("sj".into(), 4, "unknown_record".into()))
    );
    assert_eq!(control_state(&n, cancel_command_id).await.0, "pending");
    assert_eq!(
        n.ship(JournalKind::Sj, sj, 4, vec![cancel_won(&id, 1)])
            .await
            .unwrap(),
        4
    );
    assert_eq!(journal_stop(&n, sj).await, None);
    assert_eq!(
        control_state(&n, cancel_command_id).await,
        ("completed".into(), serde_json::json!({"cancelled": true}))
    );
    assert_eq!(input_state(&n, draft.input).await.0, "cancelled");
    assert_eq!(assignment(&n, draft.command).await.0, "cancelled");
    assert_eq!(slot(&n).await, ("free".into(), None, None));
    assert_eq!(workload(&n.f).await.active_paid, 0);
    let events = input_events(&n, draft.input).await;
    let snapshot = n.snapshot().await;
    assert_eq!(
        n.ship(JournalKind::Sj, sj, 4, vec![cancel_won(&id, 1)])
            .await
            .unwrap(),
        4
    );
    assert_eq!(n.snapshot().await, snapshot);
    assert_eq!(input_events(&n, draft.input).await, events);
    assert_eq!(workload(&n.f).await.active_paid, 0);
    assert_eq!(journal_stop(&n, sj).await, None);
    assert_eq!(journal_stop(&n, n.cj).await, None);
}

#[tokio::test]
async fn healthy_cj_checkpoint_recovers_sj_settlement_after_ordinary_stop_through_range_ack() {
    let n = Native::reported(testkit::db().await, 1).await;
    let sj = n.sj.unwrap();
    let draft = Draft::new("synthetic ordinary sj settlement stop");
    n.submit(&draft).await.unwrap();
    n.issue(&draft, Uuid::now_v7()).await.unwrap();
    let id = draft.command.to_string();
    assert_eq!(
        n.ship(JournalKind::Cj, n.cj, 2, vec![stored(&id, 1)])
            .await
            .unwrap(),
        2
    );
    assert_eq!(input_state(&n, draft.input).await.0, "on_machine");
    let error = n.ship_unknown(JournalKind::Sj, sj, 4).await.unwrap_err();
    assert_eq!(error.code(), tonic::Code::InvalidArgument);
    assert_eq!(error.message(), "unknown_record");
    assert_eq!(journal_cursor(&n, sj).await, Some(3));
    assert_eq!(
        journal_stop(&n, sj).await,
        Some(("sj".into(), 4, "unknown_record".into()))
    );
    assert_eq!(
        n.ship(JournalKind::Sj, sj, 4, vec![transmission(&id, 1)])
            .await
            .unwrap(),
        4
    );
    assert_eq!(journal_stop(&n, sj).await, None);
    assert_eq!(input_state(&n, draft.input).await.0, "transmitting");
    assert_eq!(assignment(&n, draft.command).await.0, "active");
    assert!(assignment(&n, draft.command).await.1.is_some());
    assert_eq!(
        n.ship(JournalKind::Sj, sj, 5, vec![accepted(&id, 1)])
            .await
            .unwrap(),
        5
    );
    assert_eq!(input_state(&n, draft.input).await.0, "accepted");
    assert_eq!(slot(&n).await, ("running".into(), Some(draft.input), None));
    let runs: i64 = sqlx::query_scalar("select count(*) from runs where input_command_id=$1")
        .bind(draft.command)
        .fetch_one(&n.f.pool)
        .await
        .unwrap();
    assert_eq!(runs, 1);
    assert_eq!(
        n.ship(
            JournalKind::Sj,
            sj,
            6,
            vec![run_finished(n.execution, draft.command, false)]
        )
        .await
        .unwrap(),
        6
    );
    let settled = assignment(&n, draft.command).await;
    assert_eq!(settled.0, "completed");
    assert_eq!(settled.2, Some(1));
    assert_eq!(slot(&n).await, ("free".into(), None, None));
    assert_eq!(finished_events(&n, draft.command).await, 1);
    let pending = workload(&n.f).await;
    assert_eq!(
        (pending.active_paid, pending.awaiting_reflection_paid),
        (0, 1)
    );
    let snapshot = n.snapshot().await;
    assert_eq!(
        n.ship(
            JournalKind::Sj,
            sj,
            6,
            vec![run_finished(n.execution, draft.command, false)]
        )
        .await
        .unwrap(),
        6
    );
    assert_eq!(n.snapshot().await, snapshot);
    assert_eq!(assignment(&n, draft.command).await, settled);
    assert_eq!(finished_events(&n, draft.command).await, 1);
    assert_eq!(journal_stop(&n, sj).await, None);
    assert_eq!(journal_stop(&n, n.cj).await, None);
    assert_eq!(journal_report(&n, n.cj).await, Some((1, 0)));
    assert_eq!(journal_report(&n, sj).await, None);
    let _ = reading_now(&n.f).await;
    assert_eq!(workload(&n.f).await.active_paid, 0);
    assert_eq!(workload(&n.f).await.awaiting_reflection_paid, 0);
    assert_eq!(workload(&n.f).await.unobserved_paid(), 0);
    assert_eq!(assignment(&n, draft.command).await, settled);
    assert_eq!(finished_events(&n, draft.command).await, 1);
}

#[sqlx::test(migrations = false)]
async fn native_input_facts_migration_upgrade_downgrade_manifest_and_privacy(pool: PgPool) {
    use canterlot_hub::db::{MIGRATOR, SchemaNewer, schema_newer_than};
    use sqlx::migrate::{MigrateError, Migrator};
    let through = |v| Migrator {
        migrations: MIGRATOR
            .iter()
            .filter(|m| m.version <= v)
            .cloned()
            .collect::<Vec<_>>()
            .into(),
        ..Migrator::DEFAULT
    };
    let old = through(233);
    old.run(&pool).await.unwrap();
    let mut n = Native::raw(pool.clone()).await;
    n.issue_start_intent().await;
    n.store_start_cj().await;
    n.launch_start_sj().await;
    let sj = n.sj.unwrap();
    let before: (i64, i64, i64, i64, i64) = sqlx::query_as(
        "select (select count(*) from commands),
                (select count(*) from inputs),
                (select count(*) from go_native_reservations),
                (select count(*) from go_native_transfer_intents),
                (select count(*) from go_native_journal_facts)",
    )
    .fetch_one(&n.f.pool)
    .await
    .unwrap();
    assert_eq!(before.2, 1);
    assert_eq!(before.3, 1);
    assert_eq!(before.4, 4);
    let new = through(234);
    new.run(&n.f.pool).await.unwrap();
    assert_eq!(schema_newer_than(&n.f.pool, &new).await.unwrap(), None);
    assert_eq!(
        schema_newer_than(&n.f.pool, &old).await.unwrap(),
        Some(SchemaNewer { from: 234, to: 233 })
    );
    assert!(matches!(
        old.run(&n.f.pool).await,
        Err(MigrateError::VersionMissing(234))
    ));
    let after: (i64, i64, i64, i64, i64) = sqlx::query_as(
        "select (select count(*) from commands),
                (select count(*) from inputs),
                (select count(*) from go_native_reservations),
                (select count(*) from go_native_transfer_intents),
                (select count(*) from go_native_journal_facts)",
    )
    .fetch_one(&n.f.pool)
    .await
    .unwrap();
    assert_eq!(after, before);
    let draft = Draft::new("synthetic upgrade");
    n.submit(&draft).await.unwrap();
    n.issue(&draft, Uuid::now_v7()).await.unwrap();
    let manifest: serde_json::Value =
        serde_json::from_str(&canterlot_hub::db::migration_manifest_json()).unwrap();
    assert!(
        manifest["migrations"]
            .as_array()
            .unwrap()
            .iter()
            .any(|row| row["version"] == 234)
    );
    let id = draft.command.to_string();
    n.commit_ingest(JournalKind::Cj, n.cj, 2, vec![stored(&id, 1)])
        .await;
    n.commit_ingest(JournalKind::Sj, sj, 4, vec![transmission(&id, 1)])
        .await;
    n.commit_ingest(JournalKind::Sj, sj, 5, vec![accepted(&id, 1)])
        .await;
    n.commit_ingest(
        JournalKind::Sj,
        sj,
        6,
        vec![run_finished(n.execution, draft.command, false)],
    )
    .await;
    let facts: Vec<(String, Uuid, i64)> = sqlx::query_as(
        "select fact,journal_id,seq from go_native_input_facts where command_id=$1 order by fact",
    )
    .bind(draft.command)
    .fetch_all(&n.f.pool)
    .await
    .unwrap();
    assert_eq!(
        facts,
        vec![
            ("accepted".into(), sj, 5),
            ("finished".into(), sj, 6),
            ("transmission".into(), sj, 4),
        ]
    );
    let changed = sqlx::query("update go_native_input_facts set seq=seq+1 where command_id=$1")
        .bind(draft.command)
        .execute(&n.f.pool)
        .await
        .unwrap_err();
    assert_eq!(
        changed.as_database_error().unwrap().code().as_deref(),
        Some("P0001")
    );
    trash_reserved_chat(&n.f, n.conversation).await;
    purge_reserved_chat(&n.f, n.conversation).await;
    let left: i64 =
        sqlx::query_scalar("select count(*) from go_native_input_facts where command_id=$1")
            .bind(draft.command)
            .fetch_one(&n.f.pool)
            .await
            .unwrap();
    assert_eq!(left, 0);
}
