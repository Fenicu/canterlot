//! Фазы проверки устойчивого нативного ввода поверх общего стенда запуска:
//! подача владельца, пробы готовности до выдачи, исходная выдача, доставка,
//! расчёт с опросом и переподключение/остановка.

use canterlot_hub::{
    delivery::submit::ContentBlock as InputContentBlock,
    model::InputState,
    quota_identity::QuotaPair,
    quota_turns::{self, TurnWorkload},
};
use tokio::sync::oneshot;

use super::*;

#[derive(Clone)]
struct InputDraft {
    operation: Uuid,
    command: Uuid,
    input: Uuid,
    key: String,
    content: Vec<InputContentBlock>,
    received: DateTime<Utc>,
    correlation: Uuid,
}

impl InputDraft {
    fn new(text: &str) -> Self {
        Self {
            operation: Uuid::now_v7(),
            command: Uuid::now_v7(),
            input: Uuid::now_v7(),
            key: Uuid::now_v7().to_string(),
            content: vec![InputContentBlock::Text { text: text.into() }],
            received: Utc::now(),
            correlation: Uuid::now_v7(),
        }
    }

    fn request<'a>(
        &'a self,
        owner: Uuid,
        conversation: Uuid,
        execution: Uuid,
        binding: &'a GoNativeExecutionBinding,
    ) -> testkit::NativeInputRequest<'a> {
        testkit::NativeInputRequest {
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
            origin: None,
            authority: testkit::OperationAuthority::DirectOwner { owner },
        }
    }

    fn expected_command(
        &self,
        conversation: Uuid,
        execution: Uuid,
        binding: &GoNativeExecutionBinding,
    ) -> Command {
        Command {
            command_id: self.command.to_string(),
            dispatch_attempt: 1,
            execution_id: execution.to_string(),
            execution_generation: 1,
            kind: Some(Kind::GoNativeInput(GoNativeInput {
                binding: Some(binding.clone()),
                input: Some(DeliverInput {
                    input_id: self.input.to_string(),
                    conversation_id: conversation.to_string(),
                    content: self
                        .content
                        .iter()
                        .map(InputContentBlock::to_proto)
                        .collect(),
                    settings: None,
                    merge_branches: Vec::new(),
                    direct_owner_input: false,
                }),
            })),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, sqlx::FromRow)]
struct InputRow {
    id: Uuid,
    conversation_id: Uuid,
    owner_id: Uuid,
    input_seq: i64,
    idempotency_key: String,
    client_idempotency_key: Option<String>,
    content: Json<serde_json::Value>,
    state: String,
    command_id: Uuid,
    cancel_requested: bool,
    service_note: bool,
    owner_authored: bool,
    direct_owner_input: bool,
    origin: Option<serde_json::Value>,
    retry_of: Option<Uuid>,
    reject_reason: Option<String>,
}

async fn input_row(pool: &PgPool, input_id: Uuid) -> InputRow {
    sqlx::query_as(
        "select id,conversation_id,owner_id,input_seq,idempotency_key,client_idempotency_key,
                content,state,command_id,cancel_requested,service_note,owner_authored,
                direct_owner_input,origin,retry_of,reject_reason
           from inputs where id=$1",
    )
    .bind(input_id)
    .fetch_one(pool)
    .await
    .unwrap()
}

#[derive(Debug, Clone, PartialEq, Eq, sqlx::FromRow)]
struct AssignmentRow {
    state: String,
    billing: String,
    subscription: String,
    account: String,
    harness: String,
    owner_id: Uuid,
    conversation_id: Uuid,
    completion_seq: Option<i64>,
    transmission_started_at: Option<DateTime<Utc>>,
    completed_at: Option<DateTime<Utc>>,
    completion_machine_id: Option<Uuid>,
    completion_profile_id: Option<Uuid>,
    completion_binding_revision: Option<Uuid>,
    completion_account_revision: Option<i64>,
    completion_activation_epoch: Option<Uuid>,
    completion_restore_generation: Option<Uuid>,
    confirmed_source_pin_id: Option<i64>,
    through_pin_id: Option<i64>,
}

async fn assignment_row(pool: &PgPool, command_id: Uuid) -> AssignmentRow {
    sqlx::query_as(
        "select state,billing,subscription,account,harness,owner_id,conversation_id,
                completion_seq,transmission_started_at,completed_at,completion_machine_id,
                completion_profile_id,completion_binding_revision,completion_account_revision,
                completion_activation_epoch,completion_restore_generation,
                confirmed_source_pin_id,through_pin_id
           from quota_turn_assignments where turn_id=$1",
    )
    .bind(command_id)
    .fetch_one(pool)
    .await
    .unwrap()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, sqlx::FromRow)]
pub(super) struct ConversationCounts {
    commands: i64,
    reservations: i64,
    inputs: i64,
    assignments: i64,
    intents: i64,
    start_intents: i64,
    input_events: i64,
    next_seq: i64,
}

pub(super) async fn conversation_counts(pool: &PgPool, conversation: Uuid) -> ConversationCounts {
    sqlx::query_as(
        "select
           (select count(*) from commands where conversation_id=$1) as commands,
           (select count(*) from go_native_reservations where conversation_id=$1) as reservations,
           (select count(*) from inputs where conversation_id=$1) as inputs,
           (select count(*) from quota_turn_assignments where conversation_id=$1) as assignments,
           (select count(*) from go_native_transfer_intents i
              join go_native_reservations r using(command_id)
              join commands c on c.id=r.command_id
             where r.conversation_id=$1 and c.kind='go_native_input') as intents,
           (select count(*) from go_native_transfer_intents i
              join go_native_reservations r using(command_id)
              join commands c on c.id=r.command_id
             where r.conversation_id=$1 and c.kind='go_native_start') as start_intents,
           (select count(*) from events where conversation_id=$1
              and kind in ('input_queued','input_state_changed')) as input_events,
           (select next_input_seq from queue_state where conversation_id=$1) as next_seq",
    )
    .bind(conversation)
    .fetch_one(pool)
    .await
    .unwrap()
}

async fn slot(pool: &PgPool, conversation: Uuid) -> (String, Option<Uuid>, Option<i32>) {
    sqlx::query_as(
        "select run_slot,run_slot_input_id,run_slot_attempt from queue_state
          where conversation_id=$1",
    )
    .bind(conversation)
    .fetch_one(pool)
    .await
    .unwrap()
}

async fn input_facts(pool: &PgPool, command_id: Uuid) -> Vec<(String, Uuid, i64)> {
    sqlx::query_as(
        "select fact,journal_id,seq from go_native_input_facts
          where command_id=$1 order by seq",
    )
    .bind(command_id)
    .fetch_all(pool)
    .await
    .unwrap()
}

async fn runs_for_conversation(pool: &PgPool, conversation: Uuid) -> Vec<RunRow> {
    sqlx::query_as(
        "select input_command_id,execution_id,conversation_id,outcome,
                finished_at is not null,finish_count,forced_close
           from runs where conversation_id=$1",
    )
    .bind(conversation)
    .fetch_all(pool)
    .await
    .unwrap()
}

async fn workload(pool: &PgPool, owner: Uuid, binding: &GoNativeExecutionBinding) -> TurnWorkload {
    let mut tx = pool.begin().await.unwrap();
    let pair = QuotaPair::new("opencode", &binding.usage_source).unwrap();
    let load = quota_turns::turn_workload_in_tx(&mut tx, owner, &pair)
        .await
        .unwrap();
    tx.rollback().await.unwrap();
    load
}

async fn load_poll_state(
    pool: &PgPool,
    owner: Uuid,
    binding: &GoNativeExecutionBinding,
) -> go_usage::PollState {
    let mut conn = pool.acquire().await.unwrap();
    go_usage::load_poll_state_in_tx(&mut conn, owner, &binding.usage_source)
        .await
        .unwrap()
        .expect("named poll state")
}

async fn stored_native_command(pool: &PgPool, command_id: Uuid) -> Command {
    let (encoded, exact): (Option<String>, bool) = sqlx::query_as(
        "select payload->>'native_command',
                payload = jsonb_build_object('native_command', payload->>'native_command')
           from commands where id=$1",
    )
    .bind(command_id)
    .fetch_one(pool)
    .await
    .unwrap();
    assert!(
        exact,
        "native command payload must contain only its exact immutable image"
    );
    let encoded = encoded.expect("native command payload");
    let bytes = STANDARD.decode(encoded.as_bytes()).unwrap();
    Command::decode(bytes.as_slice()).unwrap()
}

fn control_for(est: &Established<'_>, connection: Uuid) -> approval::ExecutionControl {
    approval::ExecutionControl::capture(
        &est.hub.registry,
        approval::Scope {
            owner: est.owner,
            machine: est.machine_id,
            control: connection,
            restore: est.restore,
        },
    )
    .expect("live registration control")
}

async fn heartbeat(est: &Established<'_>, connection: Uuid) {
    let count = est.session.heartbeat_acks().len();
    until("next heartbeat acknowledgement", async || {
        est.session.heartbeat_acks().len() > count
    })
    .await;
    assert_eq!(
        est.hub.registry.connection_id(est.machine_id),
        Some(connection)
    );
}

async fn fresh_readiness_scope(est: &Established<'_>) -> NativeCommandScope {
    let mut scope = None;
    until("fresh readiness scope", async || {
        let Some(info) = est.hub.registry.session_info(est.machine_id) else {
            return false;
        };
        if info.connection_id != est.connection
            || !info.data_attached
            || !est.hub.registry.is_reconciled(est.machine_id)
        {
            return false;
        }
        let Some((candidate, catalog)) = est.hub.registry.test_readiness_scope(
            est.owner,
            est.machine_id,
            info.connection_id,
            est.restore,
        ) else {
            return false;
        };
        let matches = catalog.pending_profiles.is_empty()
            && catalog.entries.iter().any(|entry| {
                entry.native_profile_id == est.binding.native_profile_id
                    && entry.native_revision == est.binding.native_revision
                    && entry.profile_name == est.binding.profile_name
                    && entry.harness == est.binding.harness
                    && entry.usage_source == est.binding.usage_source
            });
        if matches {
            scope = Some(candidate);
        }
        matches
    })
    .await;
    scope.expect("fresh readiness scope")
}

async fn probe_persisted(
    est: &Established<'_>,
    input: &SubmittedInput,
    stage: &str,
    hold_control_slot: bool,
) -> testkit::PersistedInputReadinessTicket {
    let key = testkit::NativeOperationKey {
        conversation: est.conversation,
        operation_id: input.draft.operation,
        command: &input.persisted,
    };
    if hold_control_slot {
        est.session.hold_control_slot_for_next_native_probe();
    }
    let pending = testkit::start_persisted_native_input_probe(
        &est.pool,
        &est.hub.registry,
        control_for(est, est.connection),
        key,
        &est.credential,
        ReleaseGates::tests_with_native_input_and_catalog(),
        &LimitsConfig::default(),
    )
    .await
    .unwrap()
    .expect("eligible exact FIFO head");
    let request = pending.request_id().to_owned();
    let result = pending.wait().await;
    let stages = est.session.native_readiness_stages(&request);
    if hold_control_slot {
        assert!(
            stages.contains(
                &canterlot_worker::fault_injection::NativeReadinessStage::ControlSlotHeld
            )
        );
    }
    result.unwrap_or_else(|error| {
        let original_control = est.hub.registry.connection_id(est.machine_id) == Some(est.connection);
        panic!(
            "{stage} persisted probe: {error:?}; stages={stages:?}; original_control={original_control}; data_attaches={}; supervisor_count={}",
            est.session.data_attaches(),
            est.guard.members().len()
        )
    })
}

fn record_at(
    hub: &TestHub,
    journal_id: &str,
    seq: u64,
) -> Option<canterlot_hub::fault_injection::RecordTrace> {
    for batch in hub.faults.batches() {
        if batch.journal_id == journal_id
            && let Some(record) = batch.records.into_iter().find(|record| record.seq == seq)
        {
            return Some(record);
        }
    }
    None
}

fn acknowledged(hub: &TestHub, journal_id: &str, seq: i64) -> bool {
    let seq = u64::try_from(seq).expect("positive fact sequence");
    hub.faults.grants().into_iter().any(|grant| {
        grant.journal_id == journal_id && grant.committed_seq >= seq && grant.up_to_seq >= seq
    })
}

fn input_record_counts(hub: &TestHub, command_id: &str) -> (usize, usize) {
    let mut stored = 0;
    let mut transmitted = 0;
    for batch in hub.faults.batches() {
        for record in batch.records {
            if record
                .stored_command
                .as_ref()
                .is_some_and(|(id, attempt)| id == command_id && *attempt == 1)
            {
                stored += 1;
            }
            if record.sj_fact == Some(SjFact::TransmissionStarted(command_id.to_owned(), 1)) {
                transmitted += 1;
            }
        }
    }
    (stored, transmitted)
}

struct SubmittedInput {
    draft: InputDraft,
    persisted: Command,
    input_command_id: String,
    activation_epoch: Uuid,
    scope: NativeCommandScope,
    control: approval::ExecutionControl,
    submitted: ConversationCounts,
    assigned: AssignmentRow,
    input: InputRow,
    input_image: serde_json::Value,
}

struct CommittedIssue {
    image: serde_json::Value,
}

type CursorSnapshot = Option<(String, i64, Option<Uuid>, bool, bool)>;
type RunRow = (Uuid, Uuid, Uuid, Option<String>, bool, i32, bool);
type ReservationRow = (
    Uuid,
    Vec<u8>,
    Uuid,
    Option<Uuid>,
    bool,
    Option<Uuid>,
    Option<Uuid>,
);

struct SettledSnapshot {
    counts: ConversationCounts,
    input_facts: Vec<(String, Uuid, i64)>,
    journal_facts: Vec<(String, Uuid, i64)>,
    input_image: serde_json::Value,
    start_image: serde_json::Value,
    cursors: (CursorSnapshot, CursorSnapshot),
    load: TurnWorkload,
    poll: go_usage::PollState,
    assignment: AssignmentRow,
    input: InputRow,
    runs: Vec<RunRow>,
    prompts: Vec<String>,
    launches: usize,
    supervisors: Vec<(u32, u64)>,
}

async fn before_submission(
    est: &Established<'_>,
) -> (
    ConversationCounts,
    NativeCommandScope,
    approval::ExecutionControl,
) {
    assert!(
        est.established_now,
        "actual authenticated Start must hold before persisted native input; facts={:?}",
        est.established_facts
    );
    assert_eq!(est.guard.members().len(), 1);
    assert_eq!((est.launches)(), 1);
    assert!((est.prompts)().is_empty());
    let before = conversation_counts(&est.pool, est.conversation).await;
    assert_eq!(
        before,
        ConversationCounts {
            commands: 1,
            reservations: 1,
            inputs: 0,
            assignments: 0,
            intents: 0,
            start_intents: 1,
            input_events: 0,
            next_seq: 1,
        }
    );
    for cap in [
        CAPABILITY_GO_NATIVE_EXECUTION_V1,
        CAPABILITY_GO_NATIVE_INPUT_READY_V1,
    ] {
        assert!(
            est.hub.registry.has_capability(est.machine_id, cap),
            "live worker must negotiate {cap}"
        );
    }
    let scope = fresh_readiness_scope(est).await;
    let control = control_for(est, est.connection);
    heartbeat(est, est.connection).await;

    (before, scope, control)
}

async fn submit_direct_input(est: &Established<'_>) -> SubmittedInput {
    let (before, scope, control) = before_submission(est).await;
    let draft = InputDraft::new(NATIVE_INPUT_PROMPT);
    let request = draft.request(est.owner, est.conversation, est.execution, &est.binding);
    let mut tx = est.pool.begin().await.unwrap();
    let outcome = testkit::submit_native_input_in_tx(
        &mut tx,
        &est.hub.registry,
        control,
        &request,
        &LimitsConfig::default(),
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();
    assert!(!outcome.replayed);
    let input = check_queued(est, before, scope, control, draft, &outcome.submitted).await;
    let draft = &input.draft;
    let request = draft.request(est.owner, est.conversation, est.execution, &est.binding);
    let mut tx = est.pool.begin().await.unwrap();
    let replayed = testkit::submit_native_input_in_tx(
        &mut tx,
        &est.hub.registry,
        control_for(est, est.connection),
        &request,
        &LimitsConfig::default(),
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();
    assert!(replayed.replayed);
    assert_eq!(replayed.submitted, outcome.submitted);
    assert_eq!(
        conversation_counts(&est.pool, est.conversation).await,
        input.submitted
    );
    assert_eq!(
        operation_image(&est.pool, draft.command).await,
        input.input_image
    );
    assert_eq!(
        assignment_row(&est.pool, draft.command).await,
        input.assigned
    );
    assert_eq!(input_row(&est.pool, draft.input).await, input.input);
    assert!((est.prompts)().is_empty());

    let conflict = InputDraft {
        operation: Uuid::now_v7(),
        command: Uuid::now_v7(),
        input: Uuid::now_v7(),
        key: draft.key.clone(),
        content: vec![InputContentBlock::Text {
            text: "changed native hub input".into(),
        }],
        received: draft.received,
        correlation: Uuid::now_v7(),
    };
    let conflict_request =
        conflict.request(est.owner, est.conversation, est.execution, &est.binding);
    let mut tx = est.pool.begin().await.unwrap();
    let error = testkit::submit_native_input_in_tx(
        &mut tx,
        &est.hub.registry,
        control_for(est, est.connection),
        &conflict_request,
        &LimitsConfig::default(),
    )
    .await;
    assert!(matches!(error, Err(testkit::NativeInputError::Conflict)));
    tx.rollback().await.unwrap();
    assert_eq!(
        conversation_counts(&est.pool, est.conversation).await,
        input.submitted
    );
    assert_eq!(
        operation_image(&est.pool, draft.command).await,
        input.input_image
    );
    assert!((est.prompts)().is_empty());

    input
}

async fn check_queued(
    est: &Established<'_>,
    before: ConversationCounts,
    scope: NativeCommandScope,
    control: approval::ExecutionControl,
    draft: InputDraft,
    receipt: &canterlot_hub::delivery::SubmittedInput,
) -> SubmittedInput {
    let input_command_id = draft.command.to_string();
    assert_eq!(receipt.input_id, draft.input);
    assert_eq!(receipt.command_id, draft.command);
    assert_eq!(receipt.input_seq, 1);
    assert_eq!(receipt.state, InputState::Queued);
    assert_eq!(
        receipt.go_account.as_deref(),
        Some(est.binding.usage_source.as_str())
    );
    assert!(receipt.go_confirmed);
    let submitted = conversation_counts(&est.pool, est.conversation).await;
    assert_eq!(submitted.commands, before.commands + 1);
    assert_eq!(submitted.reservations, before.reservations + 1);
    assert_eq!(submitted.inputs, before.inputs + 1);
    assert_eq!(submitted.assignments, before.assignments + 1);
    assert_eq!(submitted.intents, before.intents);
    assert_eq!(submitted.start_intents, before.start_intents);
    assert_eq!(submitted.input_events, before.input_events + 1);
    assert_eq!(submitted.next_seq, before.next_seq + 1);

    let command_row: (String, String, i32, Option<Uuid>, i64, Option<Uuid>) = sqlx::query_as(
        "select kind,delivery_state,dispatch_attempt,execution_id,
                    execution_generation,conversation_id
               from commands where id=$1",
    )
    .bind(draft.command)
    .fetch_one(&est.pool)
    .await
    .unwrap();
    assert_eq!(command_row.0, "go_native_input");
    assert_eq!(command_row.1, "native_reserved");
    assert_eq!(command_row.2, 1);
    assert_eq!(command_row.3, Some(est.execution));
    assert_eq!(command_row.4, 1);
    assert_eq!(command_row.5, Some(est.conversation));
    let persisted = stored_native_command(&est.pool, draft.command).await;
    assert!(valid_command(&persisted));
    let expected = draft.expected_command(est.conversation, est.execution, &est.binding);
    assert_eq!(persisted.encode_to_vec(), expected.encode_to_vec());
    assert_eq!(persisted.command_id, input_command_id);

    let reservation: ReservationRow = sqlx::query_as(
        "select operation_id,binding,conversation_id,input_id,start_anchor,
                    target_command_id,running_command_id
               from go_native_reservations where command_id=$1",
    )
    .bind(draft.command)
    .fetch_one(&est.pool)
    .await
    .unwrap();
    assert_eq!(reservation.0, draft.operation);
    assert_eq!(reservation.1, est.binding.encode_to_vec());
    assert_eq!(reservation.2, est.conversation);
    assert_eq!(reservation.3, Some(draft.input));
    assert!(!reservation.4);
    assert!(reservation.5.is_none());
    assert!(reservation.6.is_none());
    let reservation_auth: (String, Uuid, Uuid, i64, Uuid, Uuid) = sqlx::query_as(
        "select authority_actor,execution_id,machine_id,execution_generation,
                activation_epoch,owner_id
           from go_native_reservations where command_id=$1",
    )
    .bind(draft.command)
    .fetch_one(&est.pool)
    .await
    .unwrap();
    assert_eq!(reservation_auth.0, "owner");
    assert_eq!(reservation_auth.1, est.execution);
    assert_eq!(reservation_auth.2, est.machine_id);
    assert_eq!(reservation_auth.3, 1);
    assert_eq!(reservation_auth.5, est.owner);
    let activation_epoch = reservation_auth.4;

    let assigned = assignment_row(&est.pool, draft.command).await;
    assert_eq!(assigned.state, "assigned");
    assert_eq!(assigned.billing, "paid");
    assert_eq!(assigned.subscription, "opencode");
    assert_eq!(assigned.account, est.binding.usage_source);
    assert_eq!(assigned.harness, est.binding.harness);
    assert_eq!(assigned.owner_id, est.owner);
    assert_eq!(assigned.conversation_id, est.conversation);
    assert_eq!(assigned.completion_seq, None);
    assert_eq!(assigned.transmission_started_at, None);
    assert_eq!(assigned.completed_at, None);
    assert_eq!(assigned.completion_machine_id, Some(est.machine_id));
    assert_eq!(
        assigned.completion_profile_id,
        Some(est.binding.source_profile_id.parse::<Uuid>().unwrap())
    );
    assert_eq!(
        assigned.completion_binding_revision,
        Some(est.binding.source_binding_revision.parse::<Uuid>().unwrap())
    );
    assert_eq!(
        assigned.completion_account_revision,
        Some(est.binding.account_revision)
    );
    assert_eq!(assigned.completion_activation_epoch, Some(activation_epoch));
    assert_eq!(assigned.completion_restore_generation, Some(est.restore));
    assert_eq!(assigned.confirmed_source_pin_id, None);
    assert_eq!(assigned.through_pin_id, None);

    let queued_input = input_row(&est.pool, draft.input).await;
    assert_eq!(queued_input.id, draft.input);
    assert_eq!(queued_input.conversation_id, est.conversation);
    assert_eq!(queued_input.owner_id, est.owner);
    assert_eq!(queued_input.input_seq, 1);
    assert_eq!(queued_input.idempotency_key, draft.key);
    assert_eq!(queued_input.client_idempotency_key, Some(draft.key.clone()));
    assert_eq!(
        queued_input.content.0,
        serde_json::json!([{"type": "text", "text": NATIVE_INPUT_PROMPT}])
    );
    assert_eq!(queued_input.state, "queued");
    assert_eq!(queued_input.command_id, draft.command);
    assert!(!queued_input.cancel_requested);
    assert!(!queued_input.service_note);
    assert!(queued_input.owner_authored);
    assert!(queued_input.direct_owner_input);
    assert!(queued_input.origin.is_none());
    assert!(queued_input.retry_of.is_none());
    assert!(queued_input.reject_reason.is_none());
    let head: Option<(Uuid, Uuid)> = sqlx::query_as(
        "select id,command_id from inputs
          where conversation_id=$1 and state='queued' and quota_wake_revoked_at is null
          order by input_seq limit 1",
    )
    .bind(est.conversation)
    .fetch_optional(&est.pool)
    .await
    .unwrap();
    assert_eq!(head, Some((draft.input, draft.command)));
    assert_eq!(
        slot(&est.pool, est.conversation).await,
        ("free".into(), None, None)
    );
    assert_eq!(
        workload(&est.pool, est.owner, &est.binding).await,
        TurnWorkload {
            active_paid: 1,
            awaiting_reflection_paid: 0,
            free: 0,
            uncertain_paid: 0,
        }
    );
    let input_image = operation_image(&est.pool, draft.command).await;

    SubmittedInput {
        draft,
        persisted,
        input_command_id,
        activation_epoch,
        scope,
        control,
        submitted,
        assigned,
        input: queued_input,
        input_image,
    }
}

async fn probe_negative_ready_tickets(
    est: &Established<'_>,
    input: &SubmittedInput,
    hold_control_slot: bool,
) {
    let draft = &input.draft;
    let key = testkit::NativeOperationKey {
        conversation: est.conversation,
        operation_id: draft.operation,
        command: &input.persisted,
    };
    let mut tx = est.pool.begin().await.unwrap();
    let eligible = testkit::check_native_reserved_eligibility_in_tx(
        &mut tx,
        &est.hub.registry,
        input.control,
        key,
        &LimitsConfig::default(),
    )
    .await
    .unwrap()
    .expect("exact native input is eligible");
    tx.rollback().await.unwrap();
    assert_eq!(eligible.scope.owner, input.scope.owner);
    assert_eq!(eligible.scope.machine, input.scope.machine);
    assert_eq!(eligible.scope.connection, input.scope.connection);
    assert_eq!(eligible.scope.restore, input.scope.restore);
    assert_eq!(eligible.scope.incarnation, input.control.incarnation());
    assert_eq!(
        eligible.scope.report_generation,
        input.scope.report_generation
    );
    let mut tx = est.pool.begin().await.unwrap();
    let authority = testkit::revalidate_native_authority_in_tx(
        &mut tx,
        &est.hub.registry,
        input.control,
        key,
        &LimitsConfig::default(),
    )
    .await
    .unwrap();
    tx.rollback().await.unwrap();
    assert!(authority, "direct owner authority must remain valid");

    let obsolete = probe_persisted(est, input, "superseded", hold_control_slot).await;
    assert!(obsolete.is_current());
    let cancelled = probe_persisted(est, input, "cancelled", false).await;
    assert!(cancelled.is_current());
    assert!(!obsolete.is_current());
    let error = obsolete
        .issue(
            &est.pool,
            control_for(est, est.connection),
            &LimitsConfig::default(),
        )
        .await
        .unwrap_err();
    assert!(matches!(error, testkit::NativeGrantError::StaleScope));
    assert_eq!(
        conversation_counts(&est.pool, est.conversation).await,
        input.submitted
    );
    cancelled.cancel();
    assert!(!cancelled.is_current());
    let error = cancelled
        .issue(
            &est.pool,
            control_for(est, est.connection),
            &LimitsConfig::default(),
        )
        .await
        .unwrap_err();
    assert!(matches!(error, testkit::NativeGrantError::StaleScope));

    assert!((est.prompts)().is_empty());
    assert_eq!((est.launches)(), 1);
    assert_eq!(est.guard.members().len(), 1);
    assert_eq!(
        conversation_counts(&est.pool, est.conversation).await,
        input.submitted
    );
    assert_eq!(
        operation_image(&est.pool, draft.command).await,
        input.input_image
    );
    assert_eq!(
        slot(&est.pool, est.conversation).await,
        ("free".into(), None, None)
    );
    assert_eq!(input_row(&est.pool, draft.input).await, input.input);
    assert!(facts(&est.pool, draft.command).await.is_empty());
    assert!(input_facts(&est.pool, draft.command).await.is_empty());
    let intents: i64 =
        sqlx::query_scalar("select count(*) from go_native_transfer_intents where command_id=$1")
            .bind(draft.command)
            .fetch_one(&est.pool)
            .await
            .unwrap();
    assert_eq!(intents, 0);
    assert_eq!(
        input_record_counts(&est.hub, &input.input_command_id),
        (0, 0)
    );
    let state_events: i64 = sqlx::query_scalar(
        "select count(*) from events where conversation_id=$1
          and kind in ('input_queued','input_state_changed')
          and payload->>'input_id'=$2 and payload->>'state'<>'queued'",
    )
    .bind(est.conversation)
    .bind(draft.input.to_string())
    .fetch_one(&est.pool)
    .await
    .unwrap();
    assert_eq!(
        state_events, 0,
        "cancelled or obsolete Ready must not issue, transmit or charge"
    );
}

async fn commit_original_issue(
    est: &Established<'_>,
    input: &SubmittedInput,
    winning: testkit::PersistedInputReadinessTicket,
) -> (CommittedIssue, testkit::PersistedInputGrant) {
    let draft = &input.draft;
    let key = testkit::NativeOperationKey {
        conversation: est.conversation,
        operation_id: draft.operation,
        command: &input.persisted,
    };
    let issue_control = control_for(est, est.connection);
    assert!(
        winning.is_current(),
        "winning Ready identity must survive eligibility check before issuance"
    );
    let mut tx = est.pool.begin().await.unwrap();
    let eligible = testkit::check_native_reserved_eligibility_in_tx(
        &mut tx,
        &est.hub.registry,
        issue_control,
        key,
        &LimitsConfig::default(),
    )
    .await
    .unwrap()
    .expect("native input remains eligible after probes");
    tx.rollback().await.unwrap();
    assert_eq!(eligible.scope.connection, input.scope.connection);
    assert_eq!(eligible.scope.incarnation, issue_control.incarnation());
    assert_eq!(
        eligible.scope.report_generation,
        input.scope.report_generation
    );
    assert_eq!(eligible.scope.restore, input.scope.restore);

    let grant = winning
        .issue(&est.pool, issue_control, &LimitsConfig::default())
        .await
        .unwrap();
    let issuance_id = grant.issuance_id();
    assert!(
        grant.is_current(),
        "winning Ready identity must survive original Issued commit"
    );
    let (issued_counts, image_after_issue) =
        check_issued(est, input, issuance_id, issue_control).await;

    let mut tx = est.pool.begin().await.unwrap();
    let replay_issue = testkit::materialize_native_input_issue_in_tx(
        &mut tx,
        &est.hub.registry,
        issue_control,
        key,
        issuance_id,
        &LimitsConfig::default(),
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();
    assert_eq!(
        replay_issue,
        Some(testkit::NativeIssueOutcome::AlreadyIssued)
    );
    assert!(
        grant.is_current(),
        "AlreadyIssued replay must not create fresh Ready authority"
    );
    assert_eq!(
        conversation_counts(&est.pool, est.conversation).await,
        issued_counts
    );
    assert_eq!(
        operation_image(&est.pool, draft.command).await,
        image_after_issue
    );
    let mut tx = est.pool.begin().await.unwrap();
    let second_issue = testkit::materialize_native_input_issue_in_tx(
        &mut tx,
        &est.hub.registry,
        issue_control,
        key,
        Uuid::now_v7(),
        &LimitsConfig::default(),
    )
    .await
    .unwrap();
    tx.rollback().await.unwrap();
    assert_eq!(second_issue, None);
    assert_eq!(
        conversation_counts(&est.pool, est.conversation).await,
        issued_counts
    );
    assert_eq!(
        operation_image(&est.pool, draft.command).await,
        image_after_issue
    );
    assert!(grant.is_current());
    (
        CommittedIssue {
            image: image_after_issue,
        },
        grant,
    )
}

async fn check_issued(
    est: &Established<'_>,
    input: &SubmittedInput,
    issuance_id: Uuid,
    issue_control: approval::ExecutionControl,
) -> (ConversationCounts, serde_json::Value) {
    let draft = &input.draft;
    let intent: (Uuid, i32, Uuid, Uuid, String, Uuid, Uuid) = sqlx::query_as(
        "select issuance_id,dispatch_attempt,connection_id,control_incarnation,
                report_generation::text,restore_generation,source_profile_id
           from go_native_transfer_intents where command_id=$1",
    )
    .bind(draft.command)
    .fetch_one(&est.pool)
    .await
    .unwrap();
    assert_eq!(
        intent,
        (
            issuance_id,
            1,
            input.scope.connection,
            issue_control.incarnation(),
            input.scope.report_generation.to_string(),
            est.restore,
            est.binding.source_profile_id.parse::<Uuid>().unwrap(),
        )
    );
    assert_eq!(
        slot(&est.pool, est.conversation).await,
        ("dispatching".into(), Some(draft.input), Some(1))
    );
    let dispatched = input_row(&est.pool, draft.input).await;
    assert_eq!(dispatched.state, "dispatched");
    let dispatched_events: i64 = sqlx::query_scalar(
        "select count(*) from events where conversation_id=$1 and kind='input_state_changed'
          and payload->>'input_id'=$2 and payload->>'state'='dispatched'",
    )
    .bind(est.conversation)
    .bind(draft.input.to_string())
    .fetch_one(&est.pool)
    .await
    .unwrap();
    assert_eq!(dispatched_events, 1);
    let issued_counts = conversation_counts(&est.pool, est.conversation).await;
    assert_eq!(
        issued_counts,
        ConversationCounts {
            commands: input.submitted.commands,
            reservations: input.submitted.reservations,
            inputs: input.submitted.inputs,
            assignments: input.submitted.assignments,
            intents: 1,
            start_intents: 1,
            input_events: input.submitted.input_events + 1,
            next_seq: input.submitted.next_seq,
        }
    );
    assert_eq!(
        assignment_row(&est.pool, draft.command).await,
        input.assigned
    );
    assert_eq!(
        workload(&est.pool, est.owner, &est.binding).await,
        TurnWorkload {
            active_paid: 1,
            awaiting_reflection_paid: 0,
            free: 0,
            uncertain_paid: 0,
        }
    );
    let image_after_issue = operation_image(&est.pool, draft.command).await;
    assert_ne!(image_after_issue, input.input_image);

    (issued_counts, image_after_issue)
}

// Для HTTP всю выдачу после commit ведёт сам хаб. Удерживаем первую
// пробу и затем уже проверенную доставку, чтобы прочитать обе фазы.
async fn deliver_http_input(est: &Established<'_>) -> (SubmittedInput, CommittedIssue) {
    let (before, scope, control) = before_submission(est).await;
    let client = http::owner_client(&est.hub);
    let path = format!("/api/v1/conversations/{}/inputs", est.conversation);
    let key = Uuid::now_v7().to_string();
    let body = serde_json::json!({
        "content": [{"type":"text", "text":NATIVE_INPUT_PROMPT}], "device_id":"phone"
    });
    let post = || client.send(testkit::Method::POST, &path, Some(&key), Some(body.clone()));
    let probe = est.hub.faults.pause_next(Point::BeforeCommandSend);
    let delivery = est.hub.faults.pause_next(Point::BeforePrivateDeliveryYield);
    let response = post().await;
    assert_eq!(
        response.status.as_u16(),
        201,
        "{}",
        String::from_utf8_lossy(&response.body)
    );
    let receipt: canterlot_hub::delivery::SubmittedInput = response.json();
    let resume_probe = timeout(WAIT, probe)
        .await
        .expect("original HTTP Input probe")
        .unwrap();
    let (operation, received, correlation, saved): (Uuid, DateTime<Utc>, Uuid, serde_json::Value) =
        sqlx::query_as(
            "select r.operation_id, i.received_at, ev.correlation_id, i.owner_response
           from inputs i join go_native_reservations r on r.command_id=i.command_id
           join events ev on ev.conversation_id=i.conversation_id and ev.kind='input_queued'
              and ev.payload->>'input_id'=i.id::text
          where i.id=$1 and i.command_id=$2 and i.conversation_id=$3",
        )
        .bind(receipt.input_id)
        .bind(receipt.command_id)
        .bind(est.conversation)
        .fetch_one(&est.pool)
        .await
        .unwrap();
    assert_eq!(saved, response.json::<serde_json::Value>());
    let draft = InputDraft {
        operation,
        command: receipt.command_id,
        input: receipt.input_id,
        key: key.clone(),
        content: vec![InputContentBlock::Text {
            text: NATIVE_INPUT_PROMPT.into(),
        }],
        received,
        correlation,
    };
    let input = check_queued(est, before, scope, control, draft, &receipt).await;
    resume_probe.send(()).unwrap();
    let resume_delivery = timeout(WAIT, delivery)
        .await
        .expect("original HTTP Input delivery")
        .unwrap();
    // Повтор уже после выдачи должен вернуть исходную квитанцию очереди.
    let replay = post().await;
    assert_eq!(replay.status.as_u16(), 201);
    assert_eq!(replay.body, response.body);
    let (issuance, request): (Uuid, Uuid) = sqlx::query_as(
        "select p.issuance_id, p.request_id from go_native_input_probes p
           join go_native_transfer_intents i using(issuance_id)
          where i.command_id=$1 and p.format_version=1 and p.proof_version is null",
    )
    .bind(receipt.command_id)
    .fetch_one(&est.pool)
    .await
    .unwrap();
    assert!(!issuance.is_nil() && !request.is_nil() && issuance != request);
    let (_, image) = check_issued(est, &input, issuance, control).await;
    assert!(facts(&est.pool, receipt.command_id).await.is_empty());
    assert!(input_facts(&est.pool, receipt.command_id).await.is_empty());
    assert!((est.prompts)().is_empty());
    resume_delivery.send(()).unwrap();
    (input, CommittedIssue { image })
}

async fn deliver_committed_issue(
    est: &Established<'_>,
    input: &SubmittedInput,
    issue: &CommittedIssue,
    grant: testkit::PersistedInputGrant,
) {
    let draft = &input.draft;
    assert_eq!(
        slot(&est.pool, est.conversation).await,
        ("dispatching".into(), Some(draft.input), Some(1))
    );
    assert_eq!(operation_image(&est.pool, draft.command).await, issue.image);
    assert_eq!(input_row(&est.pool, draft.input).await.state, "dispatched");
    assert!((est.prompts)().is_empty());
    assert!(
        grant.is_current(),
        "winning Ready identity must survive issuance and replay controls"
    );
    let blocked = est.hub.faults.pause_next(Point::BeforeCommandSend);
    grant
        .enqueue(
            &est.pool,
            control_for(est, est.connection),
            &LimitsConfig::default(),
        )
        .await
        .unwrap();
    let resume = timeout(WAIT, blocked)
        .await
        .expect("delivery BeforeCommandSend barrier")
        .unwrap();
    assert!(
        !resume.is_closed(),
        "delivery BeforeCommandSend barrier was cancelled before release"
    );
    // Кадр ещё удерживается до передачи воркеру: приём и запись не начались.
    assert_eq!(input_row(&est.pool, draft.input).await.state, "dispatched");
    assert_eq!(
        slot(&est.pool, est.conversation).await,
        ("dispatching".into(), Some(draft.input), Some(1))
    );
    assert_eq!(operation_image(&est.pool, draft.command).await, issue.image);
    assert!(facts(&est.pool, draft.command).await.is_empty());
    assert!(input_facts(&est.pool, draft.command).await.is_empty());
    assert_eq!(
        input_record_counts(&est.hub, &input.input_command_id),
        (0, 0)
    );
    assert!((est.prompts)().is_empty());
    assert_eq!((est.launches)(), 1);
    resume.send(()).unwrap();
}

// Оба журнала идут независимо. После простоя SJ задерживаем сначала
// запись CJ, затем уже подготовленный ответ на ту же запись.
async fn hold_storage_ack(
    est: &Established<'_>,
    draft: &InputDraft,
    resume_cj: oneshot::Sender<()>,
) -> oneshot::Sender<()> {
    let cj = est.cj_journal.to_string();
    let command = draft.command.to_string();
    let seq = est
        .hub
        .faults
        .batches()
        .into_iter()
        .filter(|batch| batch.journal_id == cj)
        .flat_map(|batch| batch.records)
        .find(|r| {
            r.stored_command
                .as_ref()
                .is_some_and(|(id, attempt)| id == &command && *attempt == 1)
        })
        .expect("held CJ batch contains the issued input")
        .seq;
    let stored = i64::try_from(seq).unwrap();
    assert!(facts(&est.pool, draft.command).await.is_empty());
    assert!(
        cursor_row(&est.pool, est.machine_id, est.cj_journal)
            .await
            .unwrap()
            .1
            < stored
    );
    assert!(!acknowledged(&est.hub, &cj, stored));

    let ack = est.hub.faults.pause_next(Point::BeforeAckSend);
    resume_cj.send(()).unwrap();
    let resume_ack = ack.await.expect("held storage acknowledgement");
    assert_eq!(
        facts(&est.pool, draft.command).await,
        vec![("stored".to_owned(), est.cj_journal, stored)]
    );
    assert!(est.hub.faults.acks().iter().any(|a| {
        !a.dropped && a.range.journal_id == cj && a.range.up_to_seq >= seq && a.committed_seq >= seq
    }));
    assert!(!acknowledged(&est.hub, &cj, stored));
    resume_ack
}

async fn journals_acknowledged(
    est: &Established<'_>,
    draft: &InputDraft,
    sj_facts: &[(String, Uuid, i64)],
) -> bool {
    command_acknowledged(est, draft.command, sj_facts).await
}

async fn command_acknowledged(
    est: &Established<'_>,
    command: Uuid,
    sj_facts: &[(String, Uuid, i64)],
) -> bool {
    let cj_facts = facts(&est.pool, command).await;
    let [(fact, journal, seq)] = cj_facts.as_slice() else {
        return false;
    };
    if fact != "stored" || *journal != est.cj_journal {
        return false;
    }
    let cj = journal.to_string();
    let sj = est.sj_journal.to_string();
    acknowledged(&est.hub, &cj, *seq)
        && record_at(&est.hub, &cj, u64::try_from(*seq).unwrap())
            .is_some_and(|r| r.stored_command == Some((command.to_string(), 1)))
        && sj_facts.iter().all(|(_, journal, seq)| {
            *journal == est.sj_journal && acknowledged(&est.hub, &sj, *seq)
        })
}

async fn wait_input_completed(
    est: &Established<'_>,
    draft: &InputDraft,
    mut storage: Option<oneshot::Receiver<oneshot::Sender<()>>>,
) -> Vec<(String, Uuid, i64)> {
    let paid = est.binding.pricing == GoPricing::Paid as i32;
    let mut ack = None;
    let mut polls = 0u32;
    let mut observed = None;
    until(
        "native input accepted, completed, idle, slot released and both journals acknowledged",
        async || {
            polls += 1;
            let input_state: Option<String> =
                sqlx::query_scalar("select state from inputs where id=$1")
                    .bind(draft.input)
                    .fetch_optional(&est.pool)
                    .await
                    .unwrap();
            let assignment: Option<(String, Option<i64>)> = sqlx::query_as(
                "select state,completion_seq from quota_turn_assignments where turn_id=$1",
            )
            .bind(draft.command)
            .fetch_optional(&est.pool)
            .await
            .unwrap();
            let slot = slot(&est.pool, est.conversation).await;
            let facts_now = input_facts(&est.pool, draft.command).await;
            let runs = runs_for_conversation(&est.pool, est.conversation).await;
            let execution_row: (String, Option<String>) =
                sqlx::query_as("select state,phase from executions where id=$1")
                    .bind(est.execution)
                    .fetch_one(&est.pool)
                    .await
                    .unwrap();
            let cursor = cursor_row(&est.pool, est.machine_id, est.sj_journal).await;
            let settled = input_state.as_deref() == Some("accepted")
                && assignment
                    .as_ref()
                    .is_some_and(|(state, seq)| state == "completed" && *seq == paid.then_some(1))
                && slot == ("free".to_owned(), None, None)
                && runs.len() == 1
                && runs[0].0 == draft.command
                && runs[0].3.as_deref() == Some("completed")
                && runs[0].4
                && runs[0].5 == 1
                && !runs[0].6
                && facts_now.len() == 3
                && execution_row.0 == "running"
                && execution_row.1.as_deref() == Some("awaiting_input")
                && cursor
                    .as_ref()
                    .is_some_and(|(kind, committed, target, closed, discarded)| {
                        kind == "sj"
                            && *target == Some(est.execution)
                            && *committed
                                >= facts_now.last().map(|(_, _, seq)| *seq).unwrap_or(i64::MAX)
                            && !*closed
                            && !*discarded
                    });
            let done = settled && journals_acknowledged(est, draft, &facts_now).await;
            // Точка задержки ACK общая. Сначала пропускаем все ответы
            // вплоть до простоя SJ, чтобы остановить именно ответ CJ.
            if settled
                && let Some((_, committed, ..)) = cursor
                && acknowledged(&est.hub, &est.sj_journal.to_string(), committed)
                && let Some(blocked) = storage.take()
            {
                let resume_cj = blocked.await.expect("CJ storage barrier");
                let resume = hold_storage_ack(est, draft, resume_cj).await;
                ack = Some((resume, done));
            } else if let Some((resume, before_storage)) = ack.take() {
                assert!(settled, "CJ storage changed settled input");
                resume.send(()).unwrap();
                assert_eq!(
                    (before_storage, done),
                    (false, false),
                    "settlement returned early (before CJ storage, before covering CJ ACK)"
                );
            } else if done {
                assert!(storage.is_none(), "completion bypassed CJ storage barrier");
                observed = Some(facts_now);
                return true;
            }
            let terminal_bad = matches!(
                input_state.as_deref(),
                Some("cancelled" | "rejected" | "acceptance_unconfirmed")
            ) || matches!(
                assignment.as_ref().map(|(state, _)| state.as_str()),
                Some("cancelled" | "uncertain")
            );
            if terminal_bad || polls >= 1000 {
                let journal_facts = facts(&est.pool, draft.command).await;
                let cj = cursor_row(&est.pool, est.machine_id, est.cj_journal).await;
                let sj = cursor_row(&est.pool, est.machine_id, est.sj_journal).await;
                let prompts = (est.prompts)();
                let launches = (est.launches)();
                let supervisors = est.guard.members().len();
                panic!(
                    "native input did not complete cleanly: polls={polls}; \
                     input_state={input_state:?}; assignment={assignment:?}; slot={slot:?}; \
                     input_facts={facts_now:?}; journal_facts={journal_facts:?}; \
                     runs={runs:?}; execution={execution_row:?}; cj_cursor={cj:?}; \
                     sj_cursor={sj:?}; prompts={prompts:?}; launches={launches}; \
                     supervisors={supervisors}"
                );
            }
            false
        },
    )
    .await;
    observed.expect("completed input facts")
}

async fn settle_and_reflect(
    est: &Established<'_>,
    input: &SubmittedInput,
    issue: &CommittedIssue,
    storage: oneshot::Receiver<oneshot::Sender<()>>,
) -> SettledSnapshot {
    let draft = &input.draft;
    let input_command_id = &input.input_command_id;
    let completed_facts = wait_input_completed(est, draft, Some(storage)).await;
    assert_eq!((est.prompts)(), vec![NATIVE_INPUT_PROMPT.to_owned()]);
    assert_eq!((est.launches)(), 1);
    assert_eq!(est.guard.members().len(), 1);

    let journal_facts = facts(&est.pool, draft.command).await;
    let input_facts_final = input_facts(&est.pool, draft.command).await;
    assert_eq!(
        journal_facts.len(),
        1,
        "unexpected native input facts: {journal_facts:?}"
    );
    assert_eq!(journal_facts[0].0, "stored");
    assert_eq!(journal_facts[0].1, est.cj_journal);
    let stored_seq = journal_facts[0].2;
    let start_stored_seq = est
        .established_facts
        .iter()
        .find_map(|(fact, _, seq)| (fact == "stored").then_some(*seq))
        .expect("Start stored fact");
    let start_running_seq = est
        .established_facts
        .iter()
        .find_map(|(fact, _, seq)| (fact == "running").then_some(*seq))
        .expect("Start running fact");
    assert!(stored_seq > start_stored_seq);
    assert_eq!(input_facts_final, completed_facts);
    assert_eq!(input_facts_final.len(), 3);
    let names: Vec<_> = input_facts_final
        .iter()
        .map(|(fact, _, _)| fact.as_str())
        .collect();
    assert_eq!(names, ["transmission", "accepted", "finished"]);
    for (_, journal, _) in &input_facts_final {
        assert_eq!(*journal, est.sj_journal);
    }
    let transmission_seq = input_facts_final[0].2;
    let accepted_seq = input_facts_final[1].2;
    let finished_seq = input_facts_final[2].2;
    assert!(transmission_seq > start_running_seq);
    assert!(transmission_seq < accepted_seq);
    assert!(accepted_seq < finished_seq);

    let cj_name = est.cj_journal.to_string();
    let sj_name = est.sj_journal.to_string();
    let stored_record = record_at(&est.hub, &cj_name, u64::try_from(stored_seq).unwrap())
        .expect("authenticated CJ record for stored input");
    assert_eq!(
        stored_record.stored_command,
        Some((input_command_id.clone(), 1))
    );
    assert!(acknowledged(&est.hub, &cj_name, stored_seq));
    let transmission_record =
        record_at(&est.hub, &sj_name, u64::try_from(transmission_seq).unwrap())
            .expect("authenticated SJ transmission record");
    assert_eq!(
        transmission_record.sj_fact,
        Some(SjFact::TransmissionStarted(input_command_id.clone(), 1))
    );
    assert_eq!(
        transmission_record.kind,
        Some(std::mem::discriminant(&Body::TransmissionStarted(
            Default::default()
        )))
    );
    assert!(acknowledged(&est.hub, &sj_name, transmission_seq));
    for (seq, body) in [
        (accepted_seq, Body::InputAccepted(Default::default())),
        (finished_seq, Body::RunFinished(Default::default())),
    ] {
        let record = record_at(&est.hub, &sj_name, u64::try_from(seq).unwrap())
            .expect("authenticated SJ record for native input");
        assert_eq!(record.kind, Some(std::mem::discriminant(&body)));
        assert!(acknowledged(&est.hub, &sj_name, seq));
    }
    assert_eq!(input_record_counts(&est.hub, input_command_id), (1, 1));

    let cj_cursor = cursor_row(&est.pool, est.machine_id, est.cj_journal)
        .await
        .expect("CJ cursor");
    assert_eq!(cj_cursor.0, "cj");
    assert!(cj_cursor.1 >= stored_seq);
    assert!(!cj_cursor.3 && !cj_cursor.4);
    let sj_cursor = cursor_row(&est.pool, est.machine_id, est.sj_journal)
        .await
        .expect("SJ cursor");
    assert_eq!(sj_cursor.0, "sj");
    assert_eq!(sj_cursor.2, Some(est.execution));
    assert!(sj_cursor.1 >= finished_seq);
    assert!(!sj_cursor.3 && !sj_cursor.4);
    let losses: Vec<(Uuid, i64, i64)> = sqlx::query_as(
        "select journal_id,last_intact_seq,committed_seq from journal_losses
          where journal_id in ($1,$2)",
    )
    .bind(est.cj_journal)
    .bind(est.sj_journal)
    .fetch_all(&est.pool)
    .await
    .unwrap();
    assert!(
        losses.iter().all(|(_, last, committed)| last >= committed),
        "actual journal loss behind cursor: {losses:?}"
    );
    let stops: i64 =
        sqlx::query_scalar("select count(*) from journal_stops where journal_id in ($1,$2)")
            .bind(est.cj_journal)
            .bind(est.sj_journal)
            .fetch_one(&est.pool)
            .await
            .unwrap();
    assert_eq!(stops, 0);

    let completed_input = input_row(&est.pool, draft.input).await;
    assert_eq!(completed_input.state, "accepted");
    assert_eq!(completed_input.command_id, draft.command);
    assert!(!completed_input.cancel_requested);
    assert!(!completed_input.service_note);
    assert!(completed_input.owner_authored);
    assert!(completed_input.direct_owner_input);
    assert!(completed_input.origin.is_none());
    assert!(completed_input.retry_of.is_none());
    let input_times: (bool, bool, bool) = sqlx::query_as(
        "select transmitted_machine_ms is not null, agent_confirmed_machine_ms is not null,
                feed_seq is not null
           from inputs where id=$1",
    )
    .bind(draft.input)
    .fetch_one(&est.pool)
    .await
    .unwrap();
    assert_eq!(input_times, (true, true, true));
    let state_events: Vec<String> = sqlx::query_scalar(
        "select payload->>'state' from events
          where conversation_id=$1 and kind in ('input_queued','input_state_changed')
            and payload->>'input_id'=$2 order by scope_seq",
    )
    .bind(est.conversation)
    .bind(draft.input.to_string())
    .fetch_all(&est.pool)
    .await
    .unwrap();
    assert_eq!(
        state_events
            .iter()
            .filter(|state| state.as_str() == "queued")
            .count(),
        1
    );
    assert_eq!(
        state_events
            .iter()
            .filter(|state| state.as_str() == "dispatched")
            .count(),
        1
    );
    assert_eq!(
        state_events
            .iter()
            .filter(|state| state.as_str() == "transmitting")
            .count(),
        1
    );
    assert_eq!(
        state_events
            .iter()
            .filter(|state| state.as_str() == "accepted")
            .count(),
        1
    );
    assert!(
        state_events
            .iter()
            .filter(|state| state.as_str() == "on_machine")
            .count()
            <= 1
    );
    for state in &state_events {
        assert!(
            matches!(
                state.as_str(),
                "queued" | "dispatched" | "on_machine" | "transmitting" | "accepted"
            ),
            "unexpected native input state event: {state}"
        );
    }

    let completed = assignment_row(&est.pool, draft.command).await;
    assert_eq!(completed.state, "completed");
    assert_eq!(completed.billing, "paid");
    assert_eq!(completed.subscription, "opencode");
    assert_eq!(completed.account, est.binding.usage_source);
    assert_eq!(completed.harness, est.binding.harness);
    assert_eq!(completed.owner_id, est.owner);
    assert_eq!(completed.conversation_id, est.conversation);
    assert_eq!(completed.completion_seq, Some(1));
    assert!(completed.transmission_started_at.is_some());
    assert!(completed.completed_at.is_some());
    assert_eq!(completed.completion_machine_id, Some(est.machine_id));
    assert_eq!(
        completed.completion_profile_id,
        Some(est.binding.source_profile_id.parse::<Uuid>().unwrap())
    );
    assert_eq!(
        completed.completion_binding_revision,
        Some(est.binding.source_binding_revision.parse::<Uuid>().unwrap())
    );
    assert_eq!(
        completed.completion_account_revision,
        Some(est.binding.account_revision)
    );
    assert_eq!(
        completed.completion_activation_epoch,
        Some(input.activation_epoch)
    );
    assert_eq!(completed.completion_restore_generation, Some(est.restore));
    assert_eq!(completed.confirmed_source_pin_id, None);
    assert_eq!(completed.through_pin_id, None);

    let run_rows = runs_for_conversation(&est.pool, est.conversation).await;
    assert_eq!(
        run_rows,
        vec![(
            draft.command,
            est.execution,
            est.conversation,
            Some("completed".to_owned()),
            true,
            1,
            false
        )]
    );
    let finished_events: i64 = sqlx::query_scalar(
        "select count(*) from events where conversation_id=$1 and kind='run_finished'
          and payload->>'input_command_id'=$2",
    )
    .bind(est.conversation)
    .bind(input_command_id.clone())
    .fetch_one(&est.pool)
    .await
    .unwrap();
    assert_eq!(finished_events, 1);
    assert_eq!(
        slot(&est.pool, est.conversation).await,
        ("free".into(), None, None)
    );
    let queue: (bool, bool, bool) = sqlx::query_as(
        "select closed, pause_reasons = '[]'::jsonb, hold_reasons = '[]'::jsonb
           from queue_state where conversation_id=$1",
    )
    .bind(est.conversation)
    .fetch_one(&est.pool)
    .await
    .unwrap();
    assert_eq!(queue, (false, true, true));
    assert_eq!(operation_image(&est.pool, draft.command).await, issue.image);

    reflect_paid(est).await;

    let settled_input_image = operation_image(&est.pool, draft.command).await;
    let settled_start_image =
        operation_image(&est.pool, est.start.command_id.parse::<Uuid>().unwrap()).await;
    assert_eq!(settled_input_image, issue.image);
    assert_eq!(settled_start_image, est.image);
    let settled = SettledSnapshot {
        counts: conversation_counts(&est.pool, est.conversation).await,
        input_facts: input_facts(&est.pool, draft.command).await,
        journal_facts: facts(&est.pool, draft.command).await,
        input_image: settled_input_image,
        start_image: settled_start_image,
        cursors: (
            cursor_row(&est.pool, est.machine_id, est.cj_journal).await,
            cursor_row(&est.pool, est.machine_id, est.sj_journal).await,
        ),
        load: workload(&est.pool, est.owner, &est.binding).await,
        poll: load_poll_state(&est.pool, est.owner, &est.binding).await,
        assignment: assignment_row(&est.pool, draft.command).await,
        input: input_row(&est.pool, draft.input).await,
        runs: runs_for_conversation(&est.pool, est.conversation).await,
        prompts: (est.prompts)(),
        launches: (est.launches)(),
        supervisors: est.guard.members(),
    };
    assert_eq!(settled.prompts, vec![NATIVE_INPUT_PROMPT.to_owned()]);
    assert_eq!(settled.launches, 1);
    assert_eq!(settled.supervisors.len(), 1);
    assert_eq!(settled.input_facts, input_facts_final);
    assert_eq!(settled.journal_facts, journal_facts);
    assert_eq!(
        operation_image(&est.pool, draft.command).await,
        settled.input_image
    );
    settled
}

async fn reflect_paid(est: &Established<'_>) {
    let awaiting = workload(&est.pool, est.owner, &est.binding).await;
    assert_eq!(
        awaiting,
        TurnWorkload {
            active_paid: 0,
            awaiting_reflection_paid: 1,
            free: 0,
            uncertain_paid: 0,
        }
    );
    let poll_before = load_poll_state(&est.pool, est.owner, &est.binding).await;
    assert_eq!(poll_before.completion_seq, 1);
    assert_eq!(poll_before.covered_completion_seq, 0);
    assert!(poll_before.outstanding.is_none());
    assert_eq!(poll_before.latest_attempt, 1);
    assert_eq!(poll_before.last_success_attempt, Some(1));
    assert!(poll_before.pending_refresh);
    let poll_after = publish_named_poll(
        &est.pool,
        est.owner,
        est.machine_id,
        est.connection,
        est.restore,
        &est.binding,
        [5, 25, 55],
    )
    .await;
    assert_eq!(poll_after.completion_boundary, 1);
    assert_eq!(poll_after.attempt, 2);
    assert_eq!(poll_after.machine_id, est.machine_id);
    assert_eq!(poll_after.connection_id, est.connection);
    assert_eq!(
        poll_after.profile_id.to_string(),
        est.binding.source_profile_id
    );
    assert_eq!(
        poll_after.binding_revision.to_string(),
        est.binding.source_binding_revision
    );
    let poll_retired = load_poll_state(&est.pool, est.owner, &est.binding).await;
    assert_eq!(poll_retired.completion_seq, 1);
    assert_eq!(poll_retired.covered_completion_seq, 1);
    assert!(poll_retired.outstanding.is_none());
    assert_eq!(poll_retired.last_success_attempt, Some(2));
    assert_eq!(
        workload(&est.pool, est.owner, &est.binding).await,
        TurnWorkload {
            active_paid: 0,
            awaiting_reflection_paid: 0,
            free: 0,
            uncertain_paid: 0,
        }
    );
    let poll_again = publish_named_poll(
        &est.pool,
        est.owner,
        est.machine_id,
        est.connection,
        est.restore,
        &est.binding,
        [5, 25, 55],
    )
    .await;
    assert_eq!(poll_again.completion_boundary, 1);
    assert_eq!(poll_again.attempt, 3);
    let poll_settled = load_poll_state(&est.pool, est.owner, &est.binding).await;
    assert_eq!(poll_settled.completion_seq, 1);
    assert_eq!(poll_settled.covered_completion_seq, 1);
    assert!(poll_settled.outstanding.is_none());
    assert_eq!(poll_settled.last_success_attempt, Some(3));
    assert_eq!(
        workload(&est.pool, est.owner, &est.binding).await,
        TurnWorkload {
            active_paid: 0,
            awaiting_reflection_paid: 0,
            free: 0,
            uncertain_paid: 0,
        }
    );
}

async fn reconnect_after_input(est: &mut Established<'_>) -> Uuid {
    est.hub.faults.fail_control(tonic::Code::Unavailable);
    until(
        "worker control reconnected after native input finish",
        async || {
            est.hub
                .registry
                .session_info(est.machine_id)
                .is_some_and(|info| info.connection_id != est.connection)
        },
    )
    .await;
    let (reconnected, _) = wait_live_catalog(
        &est.hub,
        &est.pool,
        est.owner,
        est.machine_id,
        est.restore,
        &est.binding,
        "reconnected native profile after input finish",
    )
    .await;
    assert_ne!(reconnected, est.connection);
    wait_live(&mut est.state, "reconnected worker live after input finish").await;
    heartbeat(est, reconnected).await;
    reconnected
}

async fn reconnect_and_stop(
    mut est: Established<'_>,
    input: &SubmittedInput,
    settled: &SettledSnapshot,
) {
    let draft = &input.draft;
    let input_command_id = &input.input_command_id;
    let start_command_id: Uuid = est.start.command_id.parse().unwrap();
    let persisted = &input.persisted;
    reconnect_after_input(&mut est).await;
    assert_eq!((est.prompts)(), settled.prompts);
    assert_eq!((est.launches)(), settled.launches);
    assert_eq!(est.guard.members(), settled.supervisors);
    assert_eq!(
        conversation_counts(&est.pool, est.conversation).await,
        settled.counts
    );
    assert_eq!(
        operation_image(&est.pool, draft.command).await,
        settled.input_image
    );
    assert_eq!(
        operation_image(&est.pool, start_command_id).await,
        settled.start_image
    );
    assert_eq!(facts(&est.pool, draft.command).await, settled.journal_facts);
    assert_eq!(
        facts(&est.pool, start_command_id).await,
        est.established_facts
    );
    assert_eq!(
        input_facts(&est.pool, draft.command).await,
        settled.input_facts
    );
    assert_eq!(
        cursor_row(&est.pool, est.machine_id, est.cj_journal).await,
        settled.cursors.0
    );
    assert_eq!(
        cursor_row(&est.pool, est.machine_id, est.sj_journal).await,
        settled.cursors.1
    );
    assert_eq!(
        assignment_row(&est.pool, draft.command).await,
        settled.assignment
    );
    assert_eq!(input_row(&est.pool, draft.input).await, settled.input);
    assert_eq!(
        workload(&est.pool, est.owner, &est.binding).await,
        settled.load
    );
    assert_eq!(
        load_poll_state(&est.pool, est.owner, &est.binding).await,
        settled.poll
    );
    assert_eq!(
        slot(&est.pool, est.conversation).await,
        ("free".into(), None, None)
    );
    assert_eq!(
        runs_for_conversation(&est.pool, est.conversation).await,
        settled.runs
    );

    stop_execution(&est).await;
    let stopped_cursor = cursor_row(&est.pool, est.machine_id, est.sj_journal)
        .await
        .expect("stopped SJ cursor");
    assert!(stopped_cursor.3, "SJ journal must be closed after Stop");
    let execution_state: String = sqlx::query_scalar("select state from executions where id=$1")
        .bind(est.execution)
        .fetch_one(&est.pool)
        .await
        .unwrap();
    assert_eq!(execution_state, "stopped");
    assert_eq!(
        assignment_row(&est.pool, draft.command).await,
        settled.assignment
    );
    assert_eq!(input_row(&est.pool, draft.input).await, settled.input);
    assert_eq!(
        slot(&est.pool, est.conversation).await,
        ("free".into(), None, None)
    );
    assert_eq!(
        workload(&est.pool, est.owner, &est.binding).await,
        settled.load
    );
    assert_eq!(
        runs_for_conversation(&est.pool, est.conversation).await,
        settled.runs
    );
    assert_eq!(facts(&est.pool, draft.command).await, settled.journal_facts);
    assert_eq!(
        input_facts(&est.pool, draft.command).await,
        settled.input_facts
    );
    assert_eq!((est.prompts)(), settled.prompts);
    assert_eq!((est.launches)(), settled.launches);
    assert!(est.guard.members().is_empty());

    let Established {
        hub,
        pool: _,
        config,
        guard,
        secrets: _secrets,
        owner: _,
        machine_id: _,
        credential: _,
        binding: _,
        conversation: _,
        execution,
        start,
        start_operation: _,
        delegate: _,
        cj_journal: _,
        sj_journal: _,
        restore: _,
        connection: _,
        control_now: _,
        established_now: _,
        established_facts: _,
        loss_checkpoints: _,
        image: _,
        session: _,
        shutdown,
        state: _state,
        task,
        prompts,
        launches,
    } = est;
    stop_worker(shutdown, task).await;
    assert!(guard.members().is_empty());
    assert_eq!(launches(), 1);
    assert_eq!(prompts(), vec![NATIVE_INPUT_PROMPT.to_owned()]);
    let store = WorkerStore::open(&config.data_dir).unwrap();
    let ownership = store
        .ownership()
        .get(execution)
        .expect("durable ownership record");
    assert_eq!(ownership.phase, OwnershipPhase::Released as i32);
    let start_receipt = store
        .command_state(&start.command_id)
        .unwrap()
        .expect("durable Start receipt");
    assert_eq!(start_receipt.attempt, start.dispatch_attempt);
    assert_eq!(start_receipt.class, ReceiptClass::Stored);
    let input_receipt = store
        .command_state(input_command_id)
        .unwrap()
        .expect("durable native input receipt");
    assert_eq!(input_receipt.attempt, persisted.dispatch_attempt);
    assert_eq!(input_receipt.class, ReceiptClass::Stored);
    assert!(
        input_receipt.transmitted,
        "native input must be durably stored and transmitted by the worker"
    );
    drop(store);
    hub.shutdown.send(()).unwrap();
    timeout(WAIT, hub.join).await.unwrap().unwrap().unwrap();
    assert!(guard.members().is_empty());
    assert_eq!(launches(), 1);
    assert_eq!(prompts(), vec![NATIVE_INPUT_PROMPT.to_owned()]);
}

async fn stop_execution(est: &Established<'_>) {
    let stop = Command {
        command_id: Uuid::now_v7().to_string(),
        dispatch_attempt: 1,
        execution_id: est.execution.to_string(),
        execution_generation: 1,
        kind: Some(Kind::StopExecution(StopExecution { force: true })),
    };
    est.hub
        .registry
        .command_sender(est.machine_id)
        .unwrap()
        .try_send(frame(stop))
        .unwrap();
    wait_stopped(est).await;
}

async fn wait_stopped(est: &Established<'_>) {
    until("Stop committed and supervisor exited", async || {
        if !est.guard.members().is_empty() {
            return false;
        }
        sqlx::query_scalar::<_, bool>(
            "select exists(select 1 from journal_cursors j
              join executions e on e.id=j.execution_id
             where e.id=$1 and j.journal_id=$2 and j.closed and e.state='stopped')",
        )
        .bind(est.execution)
        .bind(est.sj_journal)
        .fetch_one(&est.pool)
        .await
        .unwrap()
    })
    .await;
}

#[path = "native_input_resume.rs"]
mod resume;

#[path = "native_input_compact.rs"]
mod compact;

async fn first_http_turn(est: Established<'_>) -> (Established<'_>, InputDraft) {
    let client = http::owner_client(&est.hub);
    let path = format!("/api/v1/conversations/{}/inputs", est.conversation);
    let key = "synthetic-first-input";
    let body = serde_json::json!({
        "content": [{"type":"text", "text":NATIVE_INPUT_PROMPT}], "device_id":"phone"
    });
    let post = || client.send(testkit::Method::POST, &path, Some(key), Some(body.clone()));
    let response = post().await;
    if response.status.as_u16() != 201 {
        stop_execution(&est).await;
        stop_worker(est.shutdown, est.task).await;
        est.hub.shutdown.send(()).unwrap();
        timeout(WAIT, est.hub.join).await.unwrap().unwrap().unwrap();
        assert!(est.guard.members().is_empty());
        assert!((est.prompts)().is_empty());
        panic!(
            "owner HTTP Input returned {}: {}",
            response.status,
            String::from_utf8_lossy(&response.body)
        );
    }
    let receipt: canterlot_hub::delivery::SubmittedInput = response.json();
    assert_eq!(receipt.input_seq, 1);
    assert_eq!(receipt.state, InputState::Queued);
    assert!(receipt.go_confirmed);
    assert_eq!(
        receipt.go_account.as_deref(),
        Some(est.binding.usage_source.as_str())
    );
    let draft = InputDraft {
        command: receipt.command_id,
        input: receipt.input_id,
        ..InputDraft::new(NATIVE_INPUT_PROMPT)
    };
    let completed = wait_input_completed(&est, &draft, None).await;
    assert_eq!(completed.len(), 3);
    assert_eq!(post().await.body, response.body);
    let command = stored_native_command(&est.pool, draft.command).await;
    assert_eq!(
        command,
        draft.expected_command(est.conversation, est.execution, &est.binding)
    );

    (est, draft)
}

async fn free_http_input(est: Established<'_>) {
    let (est, draft) = first_http_turn(est).await;
    let charge: (String, String, Option<i64>) = sqlx::query_as(
        "select billing,state,completion_seq from quota_turn_assignments where turn_id=$1",
    )
    .bind(draft.command)
    .fetch_one(&est.pool)
    .await
    .unwrap();
    assert_eq!(charge, ("free".into(), "completed".into(), None));
    assert_eq!(
        workload(&est.pool, est.owner, &est.binding)
            .await
            .unobserved_paid(),
        0
    );
    let paid_or_polled: bool = sqlx::query_scalar(
        "select exists(select 1 from quota_turn_assignments where owner_id=$1 and billing='paid')
             or exists(select 1 from go_usage_poll_state where owner_id=$1 and latest_attempt>0)",
    )
    .bind(est.owner)
    .fetch_one(&est.pool)
    .await
    .unwrap();
    assert!(!paid_or_polled);
    assert_eq!(
        conversation_counts(&est.pool, est.conversation)
            .await
            .inputs,
        1
    );
    stop_execution(&est).await;
    stop_worker(est.shutdown, est.task).await;
    est.hub.shutdown.send(()).unwrap();
    timeout(WAIT, est.hub.join).await.unwrap().unwrap().unwrap();
    assert!(est.guard.members().is_empty());
    assert_eq!((est.launches)(), 1);
    assert_eq!((est.prompts)(), vec![NATIVE_INPUT_PROMPT.to_owned()]);
}

#[path = "native_input_delegate.rs"]
pub(super) mod delegate;
#[path = "native_input_schedule.rs"]
pub(super) mod schedule;

#[path = "native_input_observation.rs"]
mod observation;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum InputPath {
    HttpResume { free: bool, purge: bool },
    HttpRecovery,
    HttpCompact { free: bool },
    Settle,
    OriginalSettle,
    Prevent,
    Lose,
    HttpSettle,
    HttpSettleWithControlBackpressure,
    HttpInput,
    HttpFreeInput,
    Delegate { free: bool },
    Schedule { free: bool },
    HttpPrevent,
    HttpLose,
}

impl InputPath {
    pub fn observes(self) -> bool {
        matches!(
            self,
            Self::Prevent | Self::Lose | Self::HttpPrevent | Self::HttpLose
        )
    }
}

pub async fn exercise_native_input(
    path: InputPath,
    pool: PgPool,
    config: WorkerConfig,
    pin: GoNativeExecutionBinding,
    spec: &StartSpec,
    prompts: impl Fn() -> Vec<String>,
    (launches, prepare_resume): (impl Fn() -> usize, impl FnOnce(&str)),
) -> Option<Uuid> {
    let est = establish_start_fixture(
        match path {
            InputPath::HttpResume { free, .. } | InputPath::HttpCompact { free } => {
                if free {
                    StartPath::HttpFree
                } else {
                    StartPath::Http
                }
            }
            InputPath::HttpRecovery => StartPath::HttpRecovery,
            InputPath::Settle => StartPath::Replay,
            InputPath::OriginalSettle => StartPath::Original,
            InputPath::HttpSettle
            | InputPath::HttpSettleWithControlBackpressure
            | InputPath::HttpInput => StartPath::Http,
            InputPath::Delegate { free } => StartPath::Delegate { free },
            InputPath::Schedule { free } => StartPath::Schedule { free },
            InputPath::HttpFreeInput => StartPath::HttpFree,
            InputPath::HttpPrevent | InputPath::HttpLose => StartPath::HttpReconcile,
            InputPath::Prevent | InputPath::Lose => StartPath::Reconcile,
        },
        pool,
        config,
        pin,
        spec,
        &prompts,
        &launches,
    )
    .await;
    if path == InputPath::HttpRecovery {
        Box::pin(resume::exercise(est, false, false, true, prepare_resume)).await;
        return None;
    }
    if let InputPath::HttpResume { free, purge } = path {
        Box::pin(resume::exercise(est, free, purge, false, prepare_resume)).await;
        return None;
    }
    if let InputPath::HttpCompact { free } = path {
        return Some(Box::pin(compact::exercise(est, free)).await);
    }
    exercise_input_path(est, path).await;
    None
}

async fn exercise_input_path(est: Established<'_>, path: InputPath) {
    let faults = est.hub.faults.clone();
    let start = est.start.clone();
    let connection = est.connection;
    if matches!(path, InputPath::Schedule { .. }) {
        Box::pin(schedule::settle(est)).await;
        assert_single_start(&faults, &start, connection);
        return;
    }
    if matches!(path, InputPath::Delegate { .. }) {
        Box::pin(delegate::settle(est)).await;
        assert_single_start(&faults, &start, connection);
        return;
    }
    if path == InputPath::HttpFreeInput {
        Box::pin(free_http_input(est)).await;
        assert_single_start(&faults, &start, connection);
        return;
    }
    if path.observes() {
        observation::exercise(est, path).await;
        assert_single_start(&faults, &start, connection);
        return;
    }
    let (input, issue, storage) = if path == InputPath::HttpInput {
        let storage = est.hub.faults.pause_next(Point::BeforeCjCommit);
        let (input, issue) = timeout(WAIT, Box::pin(deliver_http_input(&est)))
            .await
            .expect("owner HTTP Input and replay");
        (input, issue, storage)
    } else {
        let input = submit_direct_input(&est).await;
        probe_negative_ready_tickets(
            &est,
            &input,
            path == InputPath::HttpSettleWithControlBackpressure,
        )
        .await;
        // Билет победы нужен до материализации выдачи, вне SQL-блокировок;
        // один и тот же билет проходит выдачу и расходуется на отправку один раз.
        let winning = probe_persisted(&est, &input, "winning", false).await;
        assert!(winning.is_current());
        let (issue, grant) = commit_original_issue(&est, &input, winning).await;
        let storage = est.hub.faults.pause_next(Point::BeforeCjCommit);
        deliver_committed_issue(&est, &input, &issue, grant).await;
        (input, issue, storage)
    };
    let settled = settle_and_reflect(&est, &input, &issue, storage).await;
    if path != InputPath::Settle {
        heartbeat(&est, est.connection).await;
        assert_eq!(est.session.data_attaches(), 1);
        assert_eq!(est.hub.faults.hellos().len(), 1);
        assert_eq!(settled.counts.assignments, 1);
        assert_eq!(settled.counts.start_intents, 1);
        assert_eq!(settled.counts.intents, 1);
        assert_eq!(settled.runs.len(), 1);
    }
    reconnect_and_stop(est, &input, &settled).await;
    if path != InputPath::Settle {
        assert_single_start(&faults, &start, connection);
    }
}
