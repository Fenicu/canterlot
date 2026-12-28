//! Первый устойчивый жизненный цикл ввода нативного Go: явный прямой ввод
//! владельца под установленным запуском, исходное намерение выдачи и приём
//! фактов журналов. Вход HTTP использует выпускной рубильник нативного Go.

use base64::{Engine as _, engine::general_purpose::STANDARD};
use canterlot_proto::go_native_execution::valid_command;
use canterlot_proto::go_native_execution::{valid_binding, valid_native_fixed_operation};
use canterlot_proto::worker::v1::{
    Command, GoNativeExecutionBinding, GoPricing, command::Kind, record_body::Body,
};
use canterlot_proto::worker::v1::{DeliverInput, GoNativeInput};
use chrono::{DateTime, Utc};
use prost::Message;
use serde_json::json;
use sqlx::{Acquire, Postgres, Transaction};
use sqlx::{PgConnection, types::Json};
use std::collections::BTreeSet;
use uuid::Uuid;

use super::authority::OperationAuthority;
use super::journal::established_in_tx;
use super::reservation::OperationKey;
use super::reservation::issuance::{
    ReservedEligibility, ReservedPrice, TransferIntentResult, check_reserved_eligibility_in_tx,
    record_transfer_intent_in_tx,
};
use super::{ApprovalError, ExecutionControl, prove_execution_in_tx};
use crate::config::LimitsConfig;
use crate::delivery::LockedQueue;
use crate::delivery::submit::ContentBlock;
use crate::delivery::submit::{SubmitError, SubmittedInput, validate_message_content};
use crate::events::{self, NewEvent, Scope};
use crate::idempotency::{self, Begin};
use crate::model::{InputState, PauseReason, RunSlot};
use crate::quota_lifecycle::GO_SUBSCRIPTION;
use crate::quota_turns::{self, TurnBilling, TurnState};
use crate::session::Registry;

pub(crate) mod delegate_input;
pub(crate) mod grant;
pub(crate) mod owner_input;

/// Нативный режим сохраняется после остановки. Любой остаток его записи
/// запрещает общему маршруту подменять допуск нативного ввода.
pub(crate) async fn native_owner_access(
    pool: &sqlx::PgPool,
    owner: Uuid,
    conversation: Uuid,
) -> Result<Option<bool>, sqlx::Error> {
    sqlx::query_scalar(
        "select owner_id=$1 and trashed_at is null from conversations x
          where id=$2 and (
              exists(select 1 from executions e where e.conversation_id=x.id
                      and go_native_execution_pinned(e.id))
              or exists(select 1 from commands c where c.conversation_id=x.id
                         and c.kind in ('go_native_start','go_native_input',
                                        'go_native_steer','go_native_compact')))",
    )
    .bind(owner)
    .bind(conversation)
    .fetch_optional(pool)
    .await
}

fn input_billing(binding: &GoNativeExecutionBinding) -> Option<TurnBilling> {
    match GoPricing::try_from(binding.pricing).ok()? {
        GoPricing::Free => Some(TurnBilling::Free),
        GoPricing::Paid => Some(TurnBilling::Paid),
        GoPricing::Unspecified => None,
    }
}

const OPERATION: &str = "submit_native_input";

#[derive(Debug, thiserror::Error)]
pub enum NativeInputError {
    #[error("invalid native input: {0}")]
    Invalid(&'static str),
    #[error("idempotency conflict")]
    Conflict,
    #[error("native input refused")]
    Refused,
    #[error(transparent)]
    Db(#[from] sqlx::Error),
    #[error(transparent)]
    Approval(#[from] ApprovalError),
    #[error(transparent)]
    Reservation(#[from] super::reservation::ReservationError),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NativeInputOutcome {
    pub submitted: SubmittedInput,
    pub replayed: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NativeIssueOutcome {
    Issued,
    AlreadyIssued,
}

#[derive(Clone, Debug)]
pub struct NativeInputRequest<'a> {
    pub owner: Uuid,
    pub conversation: Uuid,
    pub execution: Uuid,
    pub execution_generation: i64,
    pub binding: &'a GoNativeExecutionBinding,
    pub operation_id: Uuid,
    pub command_id: Uuid,
    pub input_id: Uuid,
    pub idempotency_key: &'a str,
    pub content: &'a [ContentBlock],
    pub received_at: DateTime<Utc>,
    pub correlation_id: Uuid,
    pub origin: Option<&'a serde_json::Value>,
    pub authority: OperationAuthority,
}

fn decode_native_command(payload: &str) -> Option<Command> {
    let bytes = STANDARD.decode(payload).ok()?;
    Command::decode(bytes.as_slice()).ok()
}

#[cfg(any(test, feature = "testkit"))]
fn request_hash(req: &NativeInputRequest<'_>) -> Vec<u8> {
    let binding = STANDARD.encode(req.binding.encode_to_vec());
    idempotency::request_hash(
        OPERATION,
        &json!({
            "conversation_id": req.conversation,
            "execution_id": req.execution,
            "execution_generation": req.execution_generation,
            "binding": binding,
            "operation_id": req.operation_id,
            "command_id": req.command_id,
            "input_id": req.input_id,
            "content": req.content,
        }),
    )
}

fn parse_submitted(value: serde_json::Value) -> Result<SubmittedInput, NativeInputError> {
    serde_json::from_value(value)
        .map_err(|error| NativeInputError::Db(sqlx::Error::Decode(Box::new(error))))
}

fn pending_settings_empty(settings: &serde_json::Value) -> bool {
    settings.as_object().is_some_and(|map| map.is_empty())
}

pub(super) async fn load_start_launch_in_tx(
    conn: &mut PgConnection,
    owner: Uuid,
    machine: Uuid,
    conversation: Uuid,
    execution: Uuid,
) -> Result<Option<(Uuid, Command)>, sqlx::Error> {
    let row: Option<(Uuid, String)> = sqlx::query_as(
        "select r.operation_id, c.payload->>'native_command'
           from go_native_reservations r join commands c on c.id=r.command_id
          where r.owner_id=$1 and r.machine_id=$2 and r.conversation_id=$3
            and r.execution_id=$4 and r.start_anchor and c.kind='go_native_start'
            and c.delivery_state='native_reserved'",
    )
    .bind(owner)
    .bind(machine)
    .bind(conversation)
    .bind(execution)
    .fetch_optional(conn)
    .await?;
    let Some((operation_id, payload)) = row else {
        return Ok(None);
    };
    let Some(command) = decode_native_command(&payload) else {
        return Ok(None);
    };
    Ok(Some((operation_id, command)))
}

pub(super) fn start_binding(command: &Command) -> Option<GoNativeExecutionBinding> {
    if !valid_command(command) {
        return None;
    }
    let Kind::GoNativeStart(body) = command.kind.as_ref()? else {
        return None;
    };
    let binding = body.binding.as_ref()?;
    let start = body.start.as_ref()?;
    if start.worktree.is_some()
        || start.fork_recipe.is_some()
        || !start.fork_from_native.is_empty()
        || start.fork_at
    {
        return None;
    }
    Some(binding.clone())
}

fn command_content_matches(command: &Command, stored: &serde_json::Value) -> bool {
    let Some(Kind::GoNativeInput(body)) = command.kind.as_ref() else {
        return false;
    };
    let Some(input) = body.input.as_ref() else {
        return false;
    };
    let Ok(stored) = serde_json::from_value::<Vec<ContentBlock>>(stored.clone()) else {
        return false;
    };
    if stored
        .iter()
        .any(|block| matches!(block, ContentBlock::Attachment { .. }))
    {
        return false;
    }
    stored
        .iter()
        .map(ContentBlock::to_proto)
        .eq(input.content.iter().cloned())
}

fn build_native_input_command(req: &NativeInputRequest<'_>) -> Result<Command, NativeInputError> {
    let deliver = DeliverInput {
        input_id: req.input_id.to_string(),
        conversation_id: req.conversation.to_string(),
        content: req.content.iter().map(ContentBlock::to_proto).collect(),
        settings: None,
        merge_branches: Vec::new(),
        direct_owner_input: false,
    };
    let command = Command {
        command_id: req.command_id.to_string(),
        dispatch_attempt: 1,
        execution_id: req.execution.to_string(),
        execution_generation: u64::try_from(req.execution_generation)
            .map_err(|_| NativeInputError::Invalid("execution_generation"))?,
        kind: Some(Kind::GoNativeInput(GoNativeInput {
            binding: Some(req.binding.clone()),
            input: Some(deliver),
        })),
    };
    valid_command(&command)
        .then_some(command)
        .ok_or(NativeInputError::Invalid("command"))
}

async fn submit_native_input_inner(
    tx: &mut Transaction<'_, Postgres>,
    registry: &Registry,
    control: ExecutionControl,
    req: &NativeInputRequest<'_>,
    command: &Command,
    hash: &[u8],
    limits: &LimitsConfig,
) -> Result<NativeInputOutcome, NativeInputError> {
    let scope = control.scope();
    crate::conversations::lock_owner(tx, scope.owner).await?;
    match idempotency::lookup(tx, req.owner, req.idempotency_key, OPERATION, hash).await? {
        Begin::Replay(response) => {
            return Ok(NativeInputOutcome {
                submitted: parse_submitted(response)?,
                replayed: true,
            });
        }
        Begin::Conflict => return Err(NativeInputError::Conflict),
        Begin::New => {}
    }
    let Some((start_operation, start_command)) = load_start_launch_in_tx(
        tx,
        req.owner,
        scope.machine,
        req.conversation,
        req.execution,
    )
    .await?
    else {
        return Err(NativeInputError::Refused);
    };
    let Some(anchor) = start_binding(&start_command) else {
        return Err(NativeInputError::Refused);
    };
    if anchor.pricing != req.binding.pricing {
        return Err(NativeInputError::Invalid("request"));
    }
    if !valid_native_fixed_operation(&anchor, req.binding) {
        return Err(NativeInputError::Refused);
    }
    let start_key = OperationKey {
        conversation: req.conversation,
        operation_id: start_operation,
        command: &start_command,
    };
    if !established_in_tx(&mut *tx, registry, control, start_key, limits).await?
        || !input_authority_allowed_in_tx(tx, registry, req.owner, start_key, req.authority, limits)
            .await?
    {
        return Err(NativeInputError::Refused);
    }
    let conversation: Option<(Uuid, Uuid, String, String, bool, serde_json::Value)> =
        sqlx::query_as(
            "select owner_id,machine_id,harness,model,trashed_at is null,pending_settings
           from conversations where id=$1 for no key update",
        )
        .bind(req.conversation)
        .fetch_optional(&mut **tx)
        .await?;
    let Some((owner, machine, harness, model, not_trashed, pending_settings)) = conversation else {
        return Err(NativeInputError::Refused);
    };
    if owner != scope.owner
        || machine != scope.machine
        || harness != req.binding.harness
        || model != req.binding.model
        || !not_trashed
        || !pending_settings_empty(&pending_settings)
    {
        return Err(NativeInputError::Refused);
    }
    let execution: Option<(String, Option<String>, bool, bool)> = sqlx::query_as(
        "select state,outcome,hibernate_requested,fresh_fork from executions
          where id=$1 and conversation_id=$2 and generation=$3
            and not owner_stop_requested for no key update",
    )
    .bind(req.execution)
    .bind(req.conversation)
    .bind(req.execution_generation)
    .fetch_optional(&mut **tx)
    .await?;
    let Some((state, outcome, hibernating, fresh_fork)) = execution else {
        return Err(NativeInputError::Refused);
    };
    if state != "running" || outcome.is_some() || hibernating || fresh_fork {
        return Err(NativeInputError::Refused);
    }
    if crate::guarded_copy::is_guarded_in_tx(tx, req.conversation).await? {
        return Err(NativeInputError::Refused);
    }
    let queue: LockedQueue =
        sqlx::query_as("select * from queue_state where conversation_id=$1 for update")
            .bind(req.conversation)
            .fetch_one(&mut **tx)
            .await?;
    if queue.closed || queue.slot()? != RunSlot::Free {
        return Err(NativeInputError::Refused);
    }
    // Отказ в журнале может освободить слот раньше, чем прояснится расход.
    let competing: bool = sqlx::query_scalar(
        "select exists(
            select 1 from inputs i
             where i.conversation_id=$1 and i.id<>$2
               and (i.state in ('queued','dispatched','on_machine','transmitting','acceptance_unconfirmed')
                    or (i.state='accepted' and not i.service_note and not exists(
                        select 1 from runs r where r.input_command_id=i.command_id
                           and r.finished_at is not null)))
        ) or exists(
            select 1 from go_native_reservations r
              join quota_turn_assignments a on a.turn_id=r.command_id
              join inputs i on i.command_id=r.command_id
             where r.execution_id=$3 and r.command_id<>$4
               and (i.state not in ('cancelled','rejected') or a.state='uncertain')
               and a.state not in ('completed','cancelled'))
        or exists(
            select 1 from go_native_reservations r
             where r.owner_id=$5 and r.operation_id=$6)",
    )
    .bind(req.conversation)
    .bind(req.input_id)
    .bind(req.execution)
    .bind(req.command_id)
    .bind(req.owner)
    .bind(req.operation_id)
    .fetch_one(&mut **tx)
    .await?;
    if competing {
        return Err(NativeInputError::Conflict);
    }
    let known_key: bool = sqlx::query_scalar(
        "select exists(select 1 from inputs where owner_id=$1 and client_idempotency_key=$2)",
    )
    .bind(req.owner)
    .bind(req.idempotency_key)
    .fetch_one(&mut **tx)
    .await?;
    if known_key {
        return Err(NativeInputError::Conflict);
    }
    let key = OperationKey {
        conversation: req.conversation,
        operation_id: req.operation_id,
        command,
    };
    let Some(reservation) =
        super::reservation::reserve_in_tx(tx, registry, control, key, req.authority, limits)
            .await?
    else {
        return Err(NativeInputError::Refused);
    };
    let Some(assignment) = reservation.assignment.as_ref() else {
        return Err(NativeInputError::Refused);
    };
    if reservation.command_id != req.command_id
        || Some(assignment.billing) != input_billing(req.binding)
        || assignment.state != TurnState::Assigned
        || assignment.conversation_id != req.conversation
        || assignment.harness != req.binding.harness
        || assignment.pair.subscription != GO_SUBSCRIPTION
        || assignment.pair.account != req.binding.usage_source
    {
        return Err(NativeInputError::Refused);
    }
    let input_seq: i64 =
        sqlx::query_scalar("select next_input_seq from queue_state where conversation_id=$1")
            .bind(req.conversation)
            .fetch_one(&mut **tx)
            .await?;
    sqlx::query("update queue_state set next_input_seq=next_input_seq+1 where conversation_id=$1")
        .bind(req.conversation)
        .execute(&mut **tx)
        .await?;
    let content =
        serde_json::to_value(req.content).map_err(|error| sqlx::Error::Encode(Box::new(error)))?;
    let inserted = sqlx::query(
        "insert into inputs
           (id,conversation_id,owner_id,input_seq,idempotency_key,content,state,command_id,
            received_at,client_idempotency_key,submission_hash,origin,owner_authored,direct_owner_input)
         values($1,$2,$3,$4,$5,$6,'queued',$7,$8,$5,$9,$10,$11,$11)
         on conflict (owner_id,client_idempotency_key) do nothing",
    )
    .bind(req.input_id)
    .bind(req.conversation)
    .bind(req.owner)
    .bind(input_seq)
    .bind(req.idempotency_key)
    .bind(&content)
    .bind(req.command_id)
    .bind(req.received_at)
    .bind(hash)
    .bind(req.origin)
    .bind(is_owner(req.authority))
    .execute(&mut **tx)
    .await?
    .rows_affected();
    if inserted != 1 {
        return Err(NativeInputError::Conflict);
    }
    let submitted = SubmittedInput {
        input_id: req.input_id,
        input_seq,
        command_id: req.command_id,
        state: InputState::Queued,
        go_account: Some(req.binding.usage_source.clone()),
        go_confirmed: true,
    };
    let event = events::append(
        tx,
        NewEvent {
            scope: Scope::Conversation {
                id: req.conversation,
            },
            kind: "input_queued",
            conversation_id: Some(req.conversation),
            execution_id: None,
            payload: json!({
                "input_id": submitted.input_id,
                "input_seq": input_seq,
                "idempotency_key": req.idempotency_key,
                "state": "queued",
                "content": content,
            }),
            correlation_id: req.correlation_id,
        },
    )
    .await?;
    sqlx::query("update inputs set created_seq=$2,created_at=$3 where id=$1")
        .bind(submitted.input_id)
        .bind(event.scope_seq)
        .bind(event.committed_at)
        .execute(&mut **tx)
        .await?;
    let response =
        serde_json::to_value(&submitted).map_err(|error| sqlx::Error::Encode(Box::new(error)))?;
    if !idempotency::record(
        tx,
        req.owner,
        req.idempotency_key,
        OPERATION,
        hash,
        &response,
        Some(req.conversation),
    )
    .await?
    {
        return Err(NativeInputError::Conflict);
    }
    Ok(NativeInputOutcome {
        submitted,
        replayed: false,
    })
}

/// Принять один прямой платный непустой текстовый ввод владельца под точным
/// установленным запуском. Граница тестовая: производственный отправитель не
/// подключён. Точный повтор запроса возвращает прежнюю работу без эффектов;
/// изменённый запрос с тем же ключом отклоняется конфликтом.
#[cfg(any(test, feature = "testkit"))]
pub async fn submit_native_input_in_tx(
    tx: &mut Transaction<'_, Postgres>,
    registry: &Registry,
    control: ExecutionControl,
    req: &NativeInputRequest<'_>,
    limits: &LimitsConfig,
) -> Result<NativeInputOutcome, NativeInputError> {
    let command = validate_request(control, req)?;
    let hash = request_hash(req);
    let mut savepoint = tx.begin().await?; // db::begin: savepoint
    let result = submit_native_input_inner(
        &mut savepoint,
        registry,
        control,
        req,
        &command,
        &hash,
        limits,
    )
    .await;
    match result {
        Ok(outcome) => {
            savepoint.commit().await?;
            Ok(outcome)
        }
        Err(error) => {
            let _ = savepoint.rollback().await;
            Err(error)
        }
    }
}

fn is_owner(authority: OperationAuthority) -> bool {
    matches!(authority, OperationAuthority::DirectOwner { .. })
}

async fn reserved_authority(
    tx: &mut Transaction<'_, Postgres>,
    owner: Uuid,
    command: &Command,
) -> Result<Option<OperationAuthority>, sqlx::Error> {
    let Ok(command_id) = command.command_id.parse::<Uuid>() else {
        return Ok(None);
    };
    Ok(super::authority::load_in_tx(tx, command_id)
        .await?
        .and_then(|row| row.for_owner(owner)))
}

async fn input_authority_allowed_in_tx(
    tx: &mut Transaction<'_, Postgres>,
    registry: &Registry,
    owner: Uuid,
    start: OperationKey<'_>,
    authority: OperationAuthority,
    limits: &LimitsConfig,
) -> Result<bool, sqlx::Error> {
    let Some(launch_authority) = reserved_authority(tx, owner, start.command).await? else {
        return Ok(false);
    };
    if launch_authority != authority {
        if !matches!(launch_authority, OperationAuthority::DirectDelegate { .. })
            || authority != (OperationAuthority::DirectOwner { owner })
        {
            return Ok(false);
        }
        // Прямой ввод владельца появляется только после окончания исходного
        // брифа. Одобрение запуска и разрешение делегата уже проверены под замками.
        let Ok(start_command) = start.command.command_id.parse::<Uuid>() else {
            return Ok(false);
        };
        if !delegate_input::task::brief_completed_in_tx(tx, start.conversation, start_command)
            .await?
        {
            return Ok(false);
        }
    }
    delegate_input::current_sender_in_tx(
        tx,
        registry,
        launch_authority,
        start.operation_id,
        start.conversation,
        limits,
    )
    .await
}

fn validate_request(
    control: ExecutionControl,
    req: &NativeInputRequest<'_>,
) -> Result<Command, NativeInputError> {
    if req.owner.is_nil()
        || req.conversation.is_nil()
        || req.execution.is_nil()
        || req.execution_generation <= 0
        || req.operation_id.is_nil()
        || req.command_id.is_nil()
        || req.input_id.is_nil()
        || req.owner != control.scope().owner
        || req.binding.target_machine_id != control.scope().machine.to_string()
        || match req.authority {
            OperationAuthority::Schedule { owner, run, .. } => {
                owner != req.owner
                    || run.is_nil()
                    || req.origin != Some(&json!({"kind":"schedule","chain_depth":0}))
            }
            OperationAuthority::DirectOwner { owner } => owner != req.owner || req.origin.is_some(),
            OperationAuthority::DirectDelegate {
                owner,
                sender,
                grant_id,
            } => owner != req.owner || sender.is_nil() || grant_id.is_nil() || req.origin.is_none(),
        }
        || !valid_binding(req.binding)
    {
        return Err(NativeInputError::Invalid("request"));
    }
    if let Err(reason) = idempotency::validate_key(req.idempotency_key) {
        return Err(NativeInputError::Invalid(reason));
    }
    validate_message_content(req.content, false).map_err(|error| match error {
        SubmitError::InvalidContent { reason } => NativeInputError::Invalid(reason),
        _ => NativeInputError::Invalid("content"),
    })?;
    if req.content.iter().any(|block| match block {
        ContentBlock::Text { text } => text.is_empty(),
        ContentBlock::Attachment { .. } => true,
    }) {
        return Err(NativeInputError::Invalid("content"));
    }
    build_native_input_command(req)
}

#[derive(sqlx::FromRow)]
struct InputGateRow {
    state: String,
    cancel_requested: bool,
    service_note: bool,
    owner_authored: bool,
    direct_owner_input: bool,
    no_origin: bool,
    no_retry: bool,
    content: Json<serde_json::Value>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum GatePurpose {
    Issue,
    Preflight,
    #[cfg(feature = "testkit")]
    Observe,
}

enum IssueGate {
    New { input_id: Uuid, attempt: i32 },
    Already,
}

struct GrantDecision {
    start: Uuid,
    price: ReservedPrice,
}

impl GrantDecision {
    async fn confirm(
        self,
        tx: &mut Transaction<'_, Postgres>,
        registry: &Registry,
        control: ExecutionControl,
        key: OperationKey<'_>,
        limits: &LimitsConfig,
    ) -> Result<Option<tokio::time::Instant>, NativeInputError> {
        if !super::journal::protect_launch_journals(tx, self.start).await?
            || !super::journal::protect_start_disputes(tx, self.start).await?
        {
            return Ok(None);
        }
        match self.price {
            ReservedPrice::Paid(paid) => {
                // Замки базы не удерживают прежний канал другой машины.
                // Сверяем его и после ожидания пробы и журналов, вплоть до выдачи кадра.
                let Some(Kind::GoNativeInput(input)) = key.command.kind.as_ref() else {
                    return Ok(None);
                };
                let Some(binding) = input.binding.as_ref() else {
                    return Ok(None);
                };
                if super::proof::verified_activation_in_tx(
                    tx,
                    registry,
                    control.scope(),
                    &binding.usage_source,
                )
                .await?
                .is_none()
                {
                    return Ok(None);
                }
                Ok(paid.deadline(tx).await?)
            }
            ReservedPrice::Free => {
                // Проверяем текущую цену и ограничения после ожиданий при выдаче.
                // Билет готовности сохраняет собственную исходную границу времени.
                let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(15);
                let current =
                    check_reserved_eligibility_in_tx(tx, registry, control, key, limits).await?;
                Ok((matches!(
                    current,
                    Some(ReservedEligibility {
                        price: ReservedPrice::Free,
                        ..
                    })
                ) && deadline > tokio::time::Instant::now())
                .then_some(deadline))
            }
        }
    }
}

/// Материализовать точный слот выдачи и единственное исходное намерение
/// передачи в одной транзакции. Граница тестовая: команда остаётся
/// `native_reserved` с неизменной попыткой, воркеру ничего не отправляется.
#[cfg(any(test, feature = "testkit"))]
pub async fn materialize_native_input_issue_in_tx(
    tx: &mut Transaction<'_, Postgres>,
    registry: &Registry,
    control: ExecutionControl,
    key: OperationKey<'_>,
    issuance_id: Uuid,
    limits: &LimitsConfig,
) -> Result<Option<NativeIssueOutcome>, NativeInputError> {
    Ok(
        materialize_with_deadline(tx, registry, control, key, issuance_id, limits, None)
            .await?
            .map(|(outcome, _)| outcome),
    )
}

async fn materialize_with_deadline(
    tx: &mut Transaction<'_, Postgres>,
    registry: &Registry,
    control: ExecutionControl,
    key: OperationKey<'_>,
    issuance_id: Uuid,
    limits: &LimitsConfig,
    grant: Option<grant::GrantCheck<'_>>,
) -> Result<Option<(NativeIssueOutcome, tokio::time::Instant)>, NativeInputError> {
    let command = key.command;
    let Some(Kind::GoNativeInput(body)) = command.kind.as_ref() else {
        return Ok(None);
    };
    let Some(binding) = body.binding.as_ref().filter(|_| valid_command(command)) else {
        return Ok(None);
    };
    if issuance_id.is_nil() || key.operation_id.is_nil() {
        return Ok(None);
    }
    let Ok(execution) = command.execution_id.parse::<Uuid>() else {
        return Ok(None);
    };
    let mut savepoint = tx.begin().await?; // db::begin: savepoint
    let result = async {
        let Some((outcome, decision)) = materialize_issue_inner(
            &mut savepoint,
            registry,
            control,
            key,
            binding,
            issuance_id,
            execution,
            limits,
        )
        .await?
        else {
            return Ok(None);
        };
        // Проверка журналов и свежести должна идти после всех ожиданий,
        // включая уникальный индекс пробы. Отказ откатывает и оба события.
        if let Some(grant) = grant
            && !grant.verify(&mut savepoint, control, key, outcome).await?
        {
            return Ok(None);
        }
        Ok(decision
            .confirm(&mut savepoint, registry, control, key, limits)
            .await?
            .map(|deadline| (outcome, deadline)))
    }
    .await;
    match result {
        Ok(Some(outcome)) => {
            savepoint.commit().await?;
            Ok(Some(outcome))
        }
        Ok(None) => {
            savepoint.rollback().await?;
            Ok(None)
        }
        Err(error) => {
            let _ = savepoint.rollback().await;
            Err(error)
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn materialize_issue_inner(
    tx: &mut Transaction<'_, Postgres>,
    registry: &Registry,
    control: ExecutionControl,
    key: OperationKey<'_>,
    binding: &GoNativeExecutionBinding,
    issuance_id: Uuid,
    execution: Uuid,
    limits: &LimitsConfig,
) -> Result<Option<(NativeIssueOutcome, GrantDecision)>, NativeInputError> {
    let command = key.command;
    let scope = control.scope();
    let Some(proof) = prove_execution_in_tx(&mut *tx, registry, control, binding, limits).await?
    else {
        return Ok(None);
    };
    if proof.control != control {
        return Ok(None);
    }
    quota_turns::lock_poll_state_existing_in_tx(
        tx,
        scope.owner,
        GO_SUBSCRIPTION,
        &binding.usage_source,
    )
    .await?;
    let mut queue: LockedQueue =
        sqlx::query_as("select * from queue_state where conversation_id=$1 for update")
            .bind(key.conversation)
            .fetch_optional(&mut **tx)
            .await?
            .ok_or(NativeInputError::Refused)?;
    if queue.closed {
        return Ok(None);
    }
    let gate = prepare_gates_in_tx(
        &mut *tx,
        registry,
        control,
        key,
        command,
        binding,
        execution,
        limits,
        &mut queue,
        issuance_id,
        GatePurpose::Issue,
    )
    .await?;
    let Some((gate, decision)) = gate else {
        return Ok(None);
    };
    let (input_id, attempt) = match gate {
        IssueGate::Already => return Ok(Some((NativeIssueOutcome::AlreadyIssued, decision))),
        IssueGate::New { input_id, attempt } => (input_id, attempt),
    };
    let correlation_id = Uuid::now_v7();
    queue
        .save(
            tx,
            &RunSlot::Dispatching { input_id, attempt },
            Some(execution),
            correlation_id,
        )
        .await?;
    sqlx::query("update inputs set state='dispatched' where id=$1 and state='queued'")
        .bind(input_id)
        .execute(&mut **tx)
        .await?;
    events::append(
        tx,
        NewEvent {
            scope: Scope::Conversation {
                id: key.conversation,
            },
            kind: "input_state_changed",
            conversation_id: Some(key.conversation),
            execution_id: Some(execution),
            payload: json!({"input_id": input_id, "state": "dispatched", "attempt": attempt}),
            correlation_id,
        },
    )
    .await?;
    Ok(Some((NativeIssueOutcome::Issued, decision)))
}

#[allow(clippy::too_many_arguments)]
async fn prepare_gates_in_tx(
    tx: &mut Transaction<'_, Postgres>,
    registry: &Registry,
    control: ExecutionControl,
    key: OperationKey<'_>,
    command: &Command,
    binding: &GoNativeExecutionBinding,
    execution: Uuid,
    limits: &LimitsConfig,
    queue: &mut LockedQueue,
    issuance_id: Uuid,
    purpose: GatePurpose,
) -> Result<Option<(IssueGate, GrantDecision)>, NativeInputError> {
    let scope = control.scope();
    let Ok(command_id) = command.command_id.parse::<Uuid>() else {
        return Ok(None);
    };
    let Ok(generation) = i64::try_from(command.execution_generation) else {
        return Ok(None);
    };
    let Some((start_operation, start_command)) =
        load_start_launch_in_tx(tx, scope.owner, scope.machine, key.conversation, execution)
            .await?
    else {
        return Ok(None);
    };
    let Some(anchor) = start_binding(&start_command) else {
        return Ok(None);
    };
    if !valid_native_fixed_operation(&anchor, binding) {
        return Ok(None);
    }
    let Some(authority) = reserved_authority(tx, scope.owner, command).await? else {
        return Ok(None);
    };
    let start_key = OperationKey {
        conversation: key.conversation,
        operation_id: start_operation,
        command: &start_command,
    };
    if !established_in_tx(&mut *tx, registry, control, start_key, limits).await?
        || !input_authority_allowed_in_tx(tx, registry, scope.owner, start_key, authority, limits)
            .await?
    {
        return Ok(None);
    }
    let conversation: Option<(Uuid, Uuid, String, String, bool, serde_json::Value)> =
        sqlx::query_as(
            "select owner_id,machine_id,harness,model,trashed_at is null,pending_settings
           from conversations where id=$1 for no key update",
        )
        .bind(key.conversation)
        .fetch_optional(&mut **tx)
        .await?;
    let Some((owner, machine, harness, model, not_trashed, pending_settings)) = conversation else {
        return Ok(None);
    };
    if owner != scope.owner
        || machine != scope.machine
        || harness != binding.harness
        || model != binding.model
        || !not_trashed
        || !pending_settings_empty(&pending_settings)
    {
        return Ok(None);
    }
    if let Some(Kind::GoNativeStart(body)) = &start_command.kind
        && let Some(start) = &body.start
        && !start.permission_mode.is_empty()
        && !fixed_start_settings_in_tx(tx, key.conversation, start).await?
    {
        return Ok(None);
    }
    let execution_row: Option<(String, Option<String>, bool, bool)> = sqlx::query_as(
        "select state,outcome,hibernate_requested,fresh_fork from executions
          where id=$1 and conversation_id=$2 and generation=$3
            and not owner_stop_requested for no key update",
    )
    .bind(execution)
    .bind(key.conversation)
    .bind(generation)
    .fetch_optional(&mut **tx)
    .await?;
    let Some((state, outcome, hibernating, fresh_fork)) = execution_row else {
        return Ok(None);
    };
    if state != "running" || outcome.is_some() || hibernating || fresh_fork {
        return Ok(None);
    }
    sqlx::query("select go_native_lock_execution_mode($1)")
        .bind(execution)
        .execute(&mut **tx)
        .await?;
    if !queue.pause_reasons.0.is_empty() || !queue.hold_reasons.0.is_empty() {
        return Ok(None);
    }
    if crate::guarded_copy::is_guarded_in_tx(tx, key.conversation).await? {
        return Ok(None);
    }
    if crate::rewinds::model_work_blocked(tx, execution).await?
        || crate::rewinds::unresolved(tx, key.conversation).await?
    {
        return Ok(None);
    }
    let open_requests: i64 = sqlx::query_scalar(crate::requests::LIVE_OPEN_REQUESTS)
        .bind(key.conversation)
        .fetch_one(&mut **tx)
        .await?;
    let awaiting: bool = sqlx::query_scalar(
        "select exists(select 1 from executions
          where id=$1 and phase in ('awaiting_permission','awaiting_answer'))",
    )
    .bind(execution)
    .fetch_one(&mut **tx)
    .await?;
    if open_requests > 0 || awaiting {
        return Ok(None);
    }
    let Some(Kind::GoNativeInput(body)) = command.kind.as_ref() else {
        return Ok(None);
    };
    let Some(deliver) = body.input.as_ref() else {
        return Ok(None);
    };
    let Ok(input_id) = deliver.input_id.parse::<Uuid>() else {
        return Ok(None);
    };
    if !is_owner(authority) {
        let staged: bool = sqlx::query_scalar(
            "select exists(select 1 from go_native_delegate_tasks
              where conversation_id=$1 and input_id=$2 and state='input'
                and deadline>clock_timestamp())",
        )
        .bind(key.conversation)
        .bind(input_id)
        .fetch_one(&mut **tx)
        .await?;
        if !staged {
            return Ok(None);
        }
    }
    let row: Option<InputGateRow> = sqlx::query_as(
        "select i.state,i.cancel_requested,i.service_note,i.owner_authored,i.direct_owner_input,
                i.origin is null as no_origin,i.retry_of is null as no_retry,i.content
           from inputs i
          where i.id=$1 and i.command_id=$2 and i.conversation_id=$3 and i.owner_id=$4
          for update",
    )
    .bind(input_id)
    .bind(command_id)
    .bind(key.conversation)
    .bind(scope.owner)
    .fetch_optional(&mut **tx)
    .await?;
    let Some(row) = row else {
        return Ok(None);
    };
    if row.cancel_requested
        || row.service_note
        || row.owner_authored != is_owner(authority)
        || row.direct_owner_input != is_owner(authority)
        || row.no_origin != is_owner(authority)
        || !row.no_retry
        || !command_content_matches(command, &row.content.0)
    {
        return Ok(None);
    }
    let attachments: bool =
        sqlx::query_scalar("select exists(select 1 from input_attachments where input_id=$1)")
            .bind(input_id)
            .fetch_one(&mut **tx)
            .await?;
    if attachments {
        return Ok(None);
    }
    let existing: Option<(Uuid, i32, Uuid, Uuid, String, Uuid, Uuid)> = sqlx::query_as(
        "select issuance_id,dispatch_attempt,connection_id,control_incarnation,
                report_generation::text,restore_generation,source_profile_id
           from go_native_transfer_intents where command_id=$1",
    )
    .bind(command_id)
    .fetch_optional(&mut **tx)
    .await?;
    let eligibility =
        check_reserved_eligibility_in_tx(&mut *tx, registry, control, key, limits).await?;
    let Some(ReservedEligibility {
        scope: command_scope,
        price,
    }) = eligibility
    else {
        return Ok(None);
    };
    let Ok(start) = start_command.command_id.parse() else {
        return Ok(None);
    };
    let decision = GrantDecision { start, price };
    let attempt = i32::try_from(command.dispatch_attempt)
        .map_err(|_| NativeInputError::Invalid("attempt"))?;
    let Ok(source_profile) = binding.source_profile_id.parse::<Uuid>() else {
        return Ok(None);
    };
    if let Some(existing) = existing {
        if purpose == GatePurpose::Preflight {
            return Ok(None);
        }
        let matches = existing.0 == issuance_id
            && existing.1 == attempt
            && existing.2 == command_scope.connection
            && existing.3 == command_scope.incarnation
            && existing.4 == command_scope.report_generation.to_string()
            && existing.5 == command_scope.restore
            && existing.6 == source_profile;
        let slot = queue.slot()?;
        let slot_matches = matches!(
            slot,
            RunSlot::Dispatching {
                input_id: slot_input,
                attempt: slot_attempt,
            } if slot_input == input_id && slot_attempt == attempt
        ) || matches!(slot, RunSlot::Running { input_id: slot_input } if slot_input == input_id);
        return Ok((matches && slot_matches).then_some((IssueGate::Already, decision)));
    }
    #[cfg(feature = "testkit")]
    if purpose == GatePurpose::Observe {
        return Ok(None);
    }
    if row.state != "queued" {
        return Ok(None);
    }
    if queue.slot()? != RunSlot::Free {
        return Ok(None);
    }
    let head: Option<(Uuid, Uuid)> = sqlx::query_as(
        "select id,command_id from inputs
          where conversation_id=$1 and state='queued' and quota_wake_revoked_at is null
          order by input_seq limit 1",
    )
    .bind(key.conversation)
    .fetch_optional(&mut **tx)
    .await?;
    if head != Some((input_id, command_id)) {
        return Ok(None);
    }
    let steer: bool = sqlx::query_scalar(
        "select exists(select 1 from commands
          where kind in ('steer_input','go_steer','go_native_steer')
            and target_command_id=$1 and delivery_state<>'completed')",
    )
    .bind(command_id)
    .fetch_one(&mut **tx)
    .await?;
    if steer {
        return Ok(None);
    }
    let blocked_facts: bool = sqlx::query_scalar(
        "select exists(select 1 from go_native_journal_facts
          where command_id=$1 and fact in ('unissued','disputed'))
         or exists(select 1 from go_native_input_facts where command_id=$1)",
    )
    .bind(command_id)
    .fetch_one(&mut **tx)
    .await?;
    if blocked_facts {
        return Ok(None);
    }
    if purpose == GatePurpose::Preflight {
        return Ok(Some((IssueGate::New { input_id, attempt }, decision)));
    }
    let recorded =
        record_transfer_intent_in_tx(&mut *tx, registry, control, key, issuance_id, limits).await?;
    if !matches!(recorded, Some(TransferIntentResult::Recorded)) {
        return Ok(None);
    }
    Ok(Some((IssueGate::New { input_id, attempt }, decision)))
}

pub(super) async fn fixed_start_settings_in_tx(
    conn: &mut PgConnection,
    conversation: Uuid,
    start: &canterlot_proto::worker::v1::StartExecution,
) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar(
        "select exists(select 1 from conversations c join machine_harnesses h
          on h.machine_id=c.machine_id and h.harness=c.harness
         where c.id=$1 and c.workdir=$2 and c.effort=$3 and c.permission_mode=$4
           and c.instruction_profile='clean' and h.permission_modes ? $4)",
    )
    .bind(conversation)
    .bind(&start.workdir)
    .bind(&start.effort)
    .bind(&start.permission_mode)
    .fetch_one(conn)
    .await
}

/// Отменить нативный ввод, ещё не получивший исходного намерения передачи.
/// Назначение освобождается ровно один раз; при уже записанном намерении
/// расход сохраняется.
pub(crate) async fn cancel_queued_native_input_in_tx(
    conn: &mut PgConnection,
    conversation_id: Uuid,
    input_id: Uuid,
    command_id: Uuid,
    correlation_id: Uuid,
) -> Result<(), sqlx::Error> {
    let machine: Option<Uuid> = sqlx::query_scalar(
        "select r.machine_id from go_native_reservations r
          join commands c on c.id=r.command_id and c.kind='go_native_input'
         where r.input_id=$1 and r.command_id=$2 and r.conversation_id=$3",
    )
    .bind(input_id)
    .bind(command_id)
    .bind(conversation_id)
    .fetch_optional(&mut *conn)
    .await?;
    let Some(machine) = machine else {
        return Ok(());
    };
    let has_intent: bool = sqlx::query_scalar(
        "select exists(select 1 from go_native_transfer_intents where command_id=$1)",
    )
    .bind(command_id)
    .fetch_one(&mut *conn)
    .await?;
    let updated = sqlx::query(
        "update inputs set state='cancelled',cancel_requested=false
          where id=$1 and command_id=$2 and state='queued'",
    )
    .bind(input_id)
    .bind(command_id)
    .execute(&mut *conn)
    .await?
    .rows_affected();
    if updated == 0 {
        return Ok(());
    }
    if !has_intent
        && let Some(base) = load_native_input_base_in_tx(conn, machine, command_id).await?
        && let Some(binding) = base.validated_binding(None)
        && lock_native_input_assignment(conn, &base, &binding)
            .await?
            .is_some()
    {
        let now = sqlx::query_scalar("select clock_timestamp()")
            .fetch_one(&mut *conn)
            .await?;
        quota_turns::cancel_turn_before_transmission_in_tx(conn, base.owner_id, command_id, now)
            .await
            .map_err(|error| match error {
                quota_turns::TurnAssignmentError::Db(error) => error,
                _ => sqlx::Error::Protocol("native input cancellation".into()),
            })?;
    }
    events::append(
        conn,
        NewEvent {
            scope: Scope::Conversation {
                id: conversation_id,
            },
            kind: "input_state_changed",
            conversation_id: Some(conversation_id),
            execution_id: None,
            payload: json!({"input_id": input_id, "state": "cancelled"}),
            correlation_id,
        },
    )
    .await?;
    Ok(())
}

/// Запрет правки нативного ввода до выдачи: неизменяемая команда не может
/// переписываться обычным путём.
pub(crate) async fn is_native_input_command_in_tx(
    conn: &mut PgConnection,
    command_id: Uuid,
) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar(
        "select exists(select 1 from go_native_reservations r join commands c on c.id=r.command_id
                        where r.command_id=$1 and c.kind='go_native_input')",
    )
    .bind(command_id)
    .fetch_one(conn)
    .await
}

#[derive(Clone, Debug, PartialEq, Eq, sqlx::FromRow)]
pub(crate) struct NativeInputAuthority {
    pub(crate) owner_id: Uuid,
    pub(crate) subscription: String,
    pub(crate) account: String,
    pub(crate) billing: String,
}

/// Взять пару и строку опроса до очереди — тот же порядок, что у SJ-пачки.
pub(crate) async fn prelock_native_input_authority_in_tx(
    conn: &mut PgConnection,
    authority: &NativeInputAuthority,
    now: DateTime<Utc>,
) -> Result<(), sqlx::Error> {
    let mut pairs = BTreeSet::new();
    pairs.insert((authority.subscription.clone(), authority.account.clone()));
    crate::limits::lock_provider(&mut *conn, &authority.subscription, &authority.account).await?;
    crate::limits::lock_limit_pair_advisories_in_tx(&mut *conn, authority.owner_id, &pairs).await?;
    if authority.billing == "paid" {
        crate::go_usage::lock_or_create_poll_state_in_tx(
            &mut *conn,
            authority.owner_id,
            &authority.account,
            now,
        )
        .await?;
    }
    Ok(())
}

/// Предварительное чтение пары и назначения нативного ввода для захвата
/// блокировок до очереди. Не даёт права на изменение или выдачу.
pub(crate) async fn native_input_authority_in_tx(
    conn: &mut PgConnection,
    machine_id: Uuid,
    turn_id: Uuid,
) -> Result<Option<NativeInputAuthority>, sqlx::Error> {
    sqlx::query_as(
        "select a.owner_id,a.subscription,a.account,a.billing
           from commands c
           join go_native_reservations r on r.command_id=c.id
           join conversations conv on conv.id=r.conversation_id
                and conv.owner_id=r.owner_id and conv.machine_id=r.machine_id
                and conv.harness=r.harness
           join executions e on e.id=r.execution_id
                and e.conversation_id=r.conversation_id
                and e.generation=r.execution_generation
           join inputs i on i.id=r.input_id and i.command_id=c.id
                and i.conversation_id=r.conversation_id and i.owner_id=r.owner_id
           join quota_turn_assignments a on a.turn_id=c.id and a.owner_id=r.owner_id
                and a.conversation_id=r.conversation_id and a.harness=r.harness
          where c.id=$2 and c.kind='go_native_input'
            and c.delivery_state='native_reserved' and c.machine_id=$1
            and r.machine_id=$1 and r.authority_actor in ('owner','delegate')
            and r.start_anchor=false and r.target_command_id is null
            and r.running_command_id is null and r.input_id is not null",
    )
    .bind(machine_id)
    .bind(turn_id)
    .fetch_optional(conn)
    .await
}

pub(crate) fn native_input_control_command_id(body: &Body) -> Option<Uuid> {
    let id = match body {
        Body::CancelWon(f) => &f.command_id,
        Body::CancelLost(f) => &f.command_id,
        Body::InputWithdrawn(f) => &f.command_id,
        Body::WithdrawRefused(f) => &f.command_id,
        _ => return None,
    };
    Uuid::parse_str(id).ok().filter(|id| !id.is_nil())
}

pub(crate) fn native_input_sj_command_id(body: &Body) -> Option<Uuid> {
    if let Some(command_id) = native_input_control_command_id(body) {
        return Some(command_id);
    }
    let id = match body {
        Body::TransmissionStarted(f) => &f.command_id,
        Body::InputAccepted(f) => &f.command_id,
        Body::InputRejected(f) => &f.command_id,
        Body::AcceptanceUnconfirmed(f) => &f.command_id,
        Body::RunFinished(f) => &f.input_command_id,
        _ => return None,
    };
    Uuid::parse_str(id).ok().filter(|id| !id.is_nil())
}

struct NativeInputControlSpec {
    command_id: Uuid,
    attempt: u32,
    fact: &'static str,
    control_kind: &'static str,
    won: bool,
    result: serde_json::Value,
}

fn native_input_control_spec(body: &Body) -> Option<NativeInputControlSpec> {
    let command_id = native_input_control_command_id(body)?;
    let (attempt, fact, control_kind, won, result) = match body {
        Body::CancelWon(f) => (
            f.dispatch_attempt,
            "cancel_won",
            "cancel_input",
            true,
            json!({"cancelled": true}),
        ),
        Body::InputWithdrawn(f) => (
            f.dispatch_attempt,
            "withdrawn",
            "withdraw_input",
            true,
            json!({"cancelled": true}),
        ),
        Body::CancelLost(f) => (
            f.dispatch_attempt,
            "cancel_lost",
            "cancel_input",
            false,
            json!({"reason": crate::delivery::receipts::sanitize_reason(&f.reason)}),
        ),
        Body::WithdrawRefused(f) => (
            f.dispatch_attempt,
            "withdraw_refused",
            "withdraw_input",
            false,
            json!({"refused": crate::delivery::receipts::sanitize_reason(&f.reason)}),
        ),
        _ => return None,
    };
    Some(NativeInputControlSpec {
        command_id,
        attempt,
        fact,
        control_kind,
        won,
        result,
    })
}

#[derive(sqlx::FromRow)]
struct NativeInputBase {
    command_id: Uuid,
    owner_id: Uuid,
    conversation_id: Uuid,
    execution_id: Uuid,
    execution_generation: i64,
    machine_id: Uuid,
    input_id: Option<Uuid>,
    binding: Vec<u8>,
    envelope: Option<String>,
    dispatch_attempt: i32,
    input_state: String,
    input_content: Json<serde_json::Value>,
    conv_owner_id: Uuid,
    conv_machine_id: Uuid,
    conv_harness: String,
    conv_trashed: bool,
}

async fn load_native_input_base_in_tx(
    conn: &mut PgConnection,
    machine_id: Uuid,
    command_id: Uuid,
) -> Result<Option<NativeInputBase>, sqlx::Error> {
    sqlx::query_as(
        "select c.id as command_id,r.owner_id,r.conversation_id,r.execution_id,r.execution_generation,
                r.machine_id,r.input_id,r.binding,c.payload->>'native_command' as envelope,
                c.dispatch_attempt,coalesce(i.state,'queued') as input_state,
                coalesce(i.content,'[]'::jsonb) as input_content,
                conv.owner_id as conv_owner_id,conv.machine_id as conv_machine_id,
                conv.harness as conv_harness,conv.trashed_at is not null as conv_trashed
           from commands c
           join go_native_reservations r on r.command_id=c.id
           join conversations conv on conv.id=r.conversation_id
           left join inputs i on i.id=r.input_id and i.command_id=c.id
                and i.conversation_id=r.conversation_id and i.owner_id=r.owner_id
          where c.id=$1 and c.kind='go_native_input'
            and c.delivery_state='native_reserved' and c.machine_id=$2
            and r.machine_id=$2 and r.authority_actor in ('owner','delegate')
            and r.start_anchor=false and r.target_command_id is null
            and r.running_command_id is null and r.input_id is not null
            and exists(select 1 from go_native_reservations sr
                join commands sc on sc.id=sr.command_id and sc.kind='go_native_start'
                    and sc.delivery_state='native_reserved'
               where sr.start_anchor
                 and ((sr.authority_origin=r.authority_origin and sr.authority_actor=r.authority_actor
                       and sr.authority_initiator=r.authority_initiator
                       and sr.authority_grant_id is not distinct from r.authority_grant_id)
                      or (sr.authority_origin='direct' and r.authority_origin='direct'
                          and sr.authority_actor='delegate' and r.authority_actor='owner'
                          and r.authority_initiator=r.owner_id and r.authority_grant_id is null
                          and i.input_seq>1 and i.owner_authored and i.direct_owner_input
                          and i.origin is null and not i.service_note))
                 and sr.execution_id=r.execution_id and sr.execution_generation=r.execution_generation
                 and sr.conversation_id=r.conversation_id and sr.owner_id=r.owner_id
                 and sr.machine_id=r.machine_id and sr.binding=r.binding)",
    )
    .bind(command_id)
    .bind(machine_id)
    .fetch_optional(conn)
    .await
}

pub(crate) mod terminal;

impl NativeInputBase {
    fn validated_binding(&self, attempt: Option<i32>) -> Option<GoNativeExecutionBinding> {
        let command = self.envelope.as_deref().and_then(decode_native_command)?;
        let Some(Kind::GoNativeInput(body)) = command.kind.as_ref() else {
            return None;
        };
        let binding = body.binding.as_ref()?;
        validate_native_input_command(self, binding, &command, attempt).then(|| binding.clone())
    }
}

// Журнал применяет результат по привязке уже выданной команды. Поздняя
// смена текущей цены не меняет историческое назначение.
async fn lock_native_input_assignment(
    conn: &mut PgConnection,
    base: &NativeInputBase,
    binding: &GoNativeExecutionBinding,
) -> Result<Option<String>, sqlx::Error> {
    let Some(billing) = input_billing(binding) else {
        return Ok(None);
    };
    sqlx::query_scalar(
        "select state from quota_turn_assignments where turn_id=$1 and owner_id=$2
          and conversation_id=$3 and harness=$4 and subscription=$5 and account=$6
          and billing=$7 for update",
    )
    .bind(base.command_id)
    .bind(base.owner_id)
    .bind(base.conversation_id)
    .bind(&binding.harness)
    .bind(GO_SUBSCRIPTION)
    .bind(&binding.usage_source)
    .bind(billing.as_str())
    .fetch_optional(conn)
    .await
}

fn validate_native_input_command(
    base: &NativeInputBase,
    binding: &GoNativeExecutionBinding,
    command: &Command,
    attempt: Option<i32>,
) -> bool {
    if command.command_id != base.command_id.to_string()
        || base.owner_id != base.conv_owner_id
        || base.machine_id != base.conv_machine_id
        || base.conv_trashed
        || binding.harness != base.conv_harness
        || binding.target_machine_id != base.machine_id.to_string()
        || attempt.is_some_and(|attempt| attempt != base.dispatch_attempt)
        || !valid_command(command)
    {
        return false;
    }
    let Ok(command_execution) = command.execution_id.parse::<Uuid>() else {
        return false;
    };
    if command_execution != base.execution_id
        || i64::try_from(command.execution_generation).ok() != Some(base.execution_generation)
        || command.dispatch_attempt != base.dispatch_attempt as u32
    {
        return false;
    }
    let Some(Kind::GoNativeInput(body)) = command.kind.as_ref() else {
        return false;
    };
    let Some(binding_in_command) = body.binding.as_ref() else {
        return false;
    };
    if binding_in_command.encode_to_vec() != base.binding || binding_in_command != binding {
        return false;
    }
    let Some(deliver) = body.input.as_ref() else {
        return false;
    };
    let Some(input_id) = base.input_id else {
        return false;
    };
    deliver.input_id == input_id.to_string()
        && deliver.conversation_id == base.conversation_id.to_string()
        && command_content_matches(command, &base.input_content.0)
}

pub(super) async fn valid_native_journal_in_tx(
    conn: &mut PgConnection,
    machine_id: Uuid,
    journal_id: Uuid,
    execution_id: Uuid,
    execution_generation: i64,
) -> Result<bool, sqlx::Error> {
    let row: Option<(Option<Uuid>, String, bool, bool)> = sqlx::query_as(
        "select execution_id,kind,closed,discarded from journal_cursors
          where journal_id=$1 and machine_id=$2",
    )
    .bind(journal_id)
    .bind(machine_id)
    .fetch_optional(&mut *conn)
    .await?;
    let Some((execution, kind, closed, discarded)) = row else {
        return Ok(false);
    };
    if execution != Some(execution_id) || kind != "sj" || closed || discarded {
        return Ok(false);
    }
    if journal_lost_in_tx(&mut *conn, journal_id).await? {
        return Ok(false);
    }
    Ok(
        native_launch_journal_in_tx(conn, machine_id, execution_id, execution_generation).await?
            == Some(journal_id),
    )
}

async fn native_launch_journal_in_tx(
    conn: &mut PgConnection,
    machine_id: Uuid,
    execution_id: Uuid,
    execution_generation: i64,
) -> Result<Option<Uuid>, sqlx::Error> {
    let launch =
        historical_launch_journal_in_tx(conn, machine_id, execution_id, execution_generation)
            .await?;
    Ok(launch.and_then(|(journal, closed)| (!closed).then_some(journal)))
}

/// Закрытие не меняет принадлежность SJ исходному запуску. Для новых
/// фактов по-прежнему нужен открытый журнал.
pub(super) async fn historical_launch_journal_in_tx(
    conn: &mut PgConnection,
    machine_id: Uuid,
    execution_id: Uuid,
    execution_generation: i64,
) -> Result<Option<(Uuid, bool)>, sqlx::Error> {
    sqlx::query_as(
        "select j.journal_id, j.closed from journal_cursors j
            join go_native_reservations sr
              on sr.execution_id=$2 and sr.machine_id=$1
             and sr.execution_generation=$3 and sr.start_anchor
             and sr.authority_actor in ('owner','delegate')
            join commands sc on sc.id=sr.command_id and sc.kind='go_native_start'
                 and sc.delivery_state='native_reserved' and sc.machine_id=$1
            join go_native_transfer_intents si on si.command_id=sr.command_id
                 and si.dispatch_attempt=sc.dispatch_attempt
            join go_native_journal_facts o on o.command_id=sr.command_id
                 and o.fact='opened' and o.journal_id=j.journal_id and o.seq=1
            join go_native_journal_facts st on st.command_id=sr.command_id
                 and st.fact='starting' and st.journal_id=j.journal_id and st.seq=2
            join go_native_journal_facts rn on rn.command_id=sr.command_id
                 and rn.fact='running' and rn.journal_id=j.journal_id and rn.seq>2
            join machines m on m.id=sr.machine_id and m.owner_id=sr.owner_id
            join executions e on e.id=sr.execution_id
                 and e.conversation_id=sr.conversation_id
                 and e.generation=sr.execution_generation
           where j.machine_id=$1 and j.kind='sj'
             and j.execution_id=$2 and not j.discarded
             and not exists(select 1 from go_native_journal_facts d
                             where d.command_id=sr.command_id
                               and d.fact in ('disputed','rejected','unissued'))
        ",
    )
    .bind(machine_id)
    .bind(execution_id)
    .bind(execution_generation)
    .fetch_optional(conn)
    .await
}

async fn valid_native_cj_journal_in_tx(
    conn: &mut PgConnection,
    machine_id: Uuid,
    journal_id: Uuid,
) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar(
        "select exists(
            select 1 from machines m
              join journal_cursors j
                on j.machine_id=m.id and j.journal_id=m.cj_journal_id
             where m.id=$1 and m.cj_journal_id=$2
               and j.kind='cj' and not j.closed and not j.discarded
               and not exists(select 1 from journal_losses l
                   where l.journal_id=j.journal_id
                     and (l.machine_id<>j.machine_id
                          or l.last_intact_seq<l.committed_seq))
               and not exists(select 1 from journal_stops s
                   where s.journal_id=j.journal_id and s.reason=$3)
        )",
    )
    .bind(machine_id)
    .bind(journal_id)
    .bind(crate::ingest::STORAGE_LOST_DATA)
    .fetch_one(conn)
    .await
}

async fn intent_matches_for_input_in_tx(
    conn: &mut PgConnection,
    command_id: Uuid,
    attempt: i32,
    intents: &[Uuid],
    binding: &GoNativeExecutionBinding,
) -> Result<bool, sqlx::Error> {
    let row: Option<(Uuid, i32, Uuid, Uuid)> = sqlx::query_as(
        "select issuance_id,dispatch_attempt,source_profile_id,restore_generation
           from go_native_transfer_intents where command_id=$1",
    )
    .bind(command_id)
    .fetch_optional(conn)
    .await?;
    let Some((issuance_id, stored_attempt, source_profile, restore)) = row else {
        return Ok(false);
    };
    Ok(!issuance_id.is_nil()
        && intents.contains(&issuance_id)
        && stored_attempt == attempt
        && source_profile.to_string() == binding.source_profile_id
        && restore.to_string() == binding.restore_generation)
}

/// Отчёт журнала — потеря, кроме чистого CJ на уровне курсора или выше на
/// момент отчёта. Сохранённую пару отчёта не сверяем с сегодняшним курсором;
/// отчёт SJ и стоп потери хранилища блокируют консервативно. Обычная остановка
/// записи не потеря: повтор после обновления применяется до снятия стопа range_ack.
async fn journal_lost_in_tx(
    conn: &mut PgConnection,
    journal_id: Uuid,
) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar(
        "select exists(
            select 1 from journal_losses l
            left join journal_cursors c on c.journal_id = l.journal_id
            where l.journal_id = $1
              and (c.kind is distinct from 'cj'
                   or c.machine_id is distinct from l.machine_id
                   or l.last_intact_seq < l.committed_seq)
         ) or exists(
            select 1 from journal_stops s
            where s.journal_id = $1 and s.reason = $2
         )",
    )
    .bind(journal_id)
    .bind(crate::ingest::STORAGE_LOST_DATA)
    .fetch_one(conn)
    .await
}

async fn has_disputed_or_lost_in_tx(
    conn: &mut PgConnection,
    command_id: Uuid,
    journal_id: Uuid,
) -> Result<bool, sqlx::Error> {
    let disputed: bool = sqlx::query_scalar(
        "select exists(select 1 from go_native_journal_facts
          where command_id=$1 and fact='disputed')",
    )
    .bind(command_id)
    .fetch_one(&mut *conn)
    .await?;
    if disputed {
        return Ok(true);
    }
    journal_lost_in_tx(conn, journal_id).await
}

async fn fact_exists_in_tx(
    conn: &mut PgConnection,
    command_id: Uuid,
    fact: &str,
) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar(
        "select exists(select 1 from go_native_input_facts where command_id=$1 and fact=$2)",
    )
    .bind(command_id)
    .bind(fact)
    .fetch_one(conn)
    .await
}

/// Уже разрешённый исход управления для immutable нативного ввода.
pub(crate) async fn native_input_fact_resolved_in_tx(
    conn: &mut PgConnection,
    command_id: Uuid,
    fact: &str,
) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar(
        "select exists(
            select 1 from go_native_input_facts f
              join commands c on c.id=f.command_id
             where f.command_id=$1 and f.fact=$2 and c.kind='go_native_input'
        )",
    )
    .bind(command_id)
    .bind(fact)
    .fetch_one(conn)
    .await
}

async fn cj_rejected_in_tx(conn: &mut PgConnection, command_id: Uuid) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar(
        "select exists(select 1 from go_native_journal_facts
          where command_id=$1 and fact in ('rejected','unissued','disputed'))",
    )
    .bind(command_id)
    .fetch_one(conn)
    .await
}

pub(super) async fn record_input_fact_in_tx(
    conn: &mut PgConnection,
    command_id: Uuid,
    fact: &str,
    journal_id: Uuid,
    seq: i64,
) -> Result<bool, sqlx::Error> {
    let occupied: Option<(Uuid, String)> = sqlx::query_as(
        "select command_id,fact from go_native_input_facts where journal_id=$1 and seq=$2",
    )
    .bind(journal_id)
    .bind(seq)
    .fetch_optional(&mut *conn)
    .await?;
    if let Some((other_command, other_fact)) = occupied {
        return Ok(other_command == command_id && other_fact == fact);
    }
    let inserted = sqlx::query(
        "insert into go_native_input_facts(command_id,fact,journal_id,seq)
         values($1,$2,$3,$4)
         on conflict (command_id,fact) do nothing",
    )
    .bind(command_id)
    .bind(fact)
    .bind(journal_id)
    .bind(seq)
    .execute(&mut *conn)
    .await?
    .rows_affected();
    Ok(inserted == 1)
}

async fn record_unissued_in_tx(
    conn: &mut PgConnection,
    command_id: Uuid,
    journal_id: Uuid,
    seq: i64,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "insert into go_native_journal_facts(command_id,fact,journal_id,seq)
         values($1,'unissued',$2,$3) on conflict (command_id,fact) do nothing",
    )
    .bind(command_id)
    .bind(journal_id)
    .bind(seq)
    .execute(conn)
    .await?;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn input_transition_event(
    conn: &mut PgConnection,
    conversation_id: Uuid,
    execution_id: Uuid,
    input_id: Uuid,
    state: InputState,
    attempt: i32,
    cause: &str,
    correlation_id: Uuid,
) -> Result<(), sqlx::Error> {
    let event = events::append(
        conn,
        NewEvent {
            scope: Scope::Conversation {
                id: conversation_id,
            },
            kind: "input_state_changed",
            conversation_id: Some(conversation_id),
            execution_id: Some(execution_id),
            payload: json!({
                "input_id": input_id,
                "state": state,
                "attempt": attempt,
                "cause": cause,
            }),
            correlation_id,
        },
    )
    .await?;
    if matches!(
        state,
        InputState::Transmitting
            | InputState::Accepted
            | InputState::AcceptanceUnconfirmed
            | InputState::Rejected
    ) {
        sqlx::query("update inputs set feed_seq=coalesce(feed_seq,$2) where id=$1")
            .bind(input_id)
            .bind(event.scope_seq)
            .execute(conn)
            .await?;
    }
    Ok(())
}

async fn release_resolved_input_in_tx(
    conn: &mut PgConnection,
    queue: &mut LockedQueue,
    base: &NativeInputBase,
    input_id: Uuid,
    resolve_pause: bool,
    correlation_id: Uuid,
) -> Result<(), sqlx::Error> {
    let before = queue.slot()?;
    let slot = if before
        == (RunSlot::Dispatching {
            input_id,
            attempt: base.dispatch_attempt,
        }) {
        RunSlot::Free
    } else {
        before.clone()
    };
    let pause = PauseReason::UnconfirmedDelivery { input_id };
    let clear_pause = resolve_pause && queue.pause_reasons.0.contains(&pause);
    if clear_pause {
        queue.pause_reasons.0.retain(|reason| *reason != pause);
    }
    if slot != before || clear_pause {
        queue
            .save(conn, &slot, Some(base.execution_id), correlation_id)
            .await?;
    }
    Ok(())
}

async fn pending_control_matches_in_tx(
    conn: &mut PgConnection,
    command_id: Uuid,
    attempt: i32,
    machine_id: Uuid,
    kind: &str,
) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar(
        "select exists(
            select 1 from commands ctrl
              join commands target on target.id=ctrl.target_command_id
             where ctrl.target_command_id=$1 and ctrl.kind=$2 and ctrl.machine_id=$3
               and ctrl.delivery_state<>'completed'
               and ctrl.payload->>'target_dispatch_attempt'=$4::text
               and target.kind='go_native_input'
               and ctrl.execution_id=target.execution_id
               and ctrl.execution_generation=target.execution_generation
               and ctrl.conversation_id=target.conversation_id
        )",
    )
    .bind(command_id)
    .bind(kind)
    .bind(machine_id)
    .bind(attempt)
    .fetch_one(conn)
    .await
}

#[allow(clippy::too_many_arguments)]
async fn complete_target_control_in_tx(
    conn: &mut PgConnection,
    command_id: Uuid,
    attempt: i32,
    machine_id: Uuid,
    kind: &str,
    result: serde_json::Value,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "update commands ctrl set delivery_state='completed',
                completed_at=coalesce(completed_at,now()),result=$5
          where ctrl.target_command_id=$1 and ctrl.kind=$4 and ctrl.machine_id=$3
            and ctrl.delivery_state<>'completed'
            and ctrl.payload->>'target_dispatch_attempt'=$2::text
            and exists(select 1 from commands target
                        where target.id=ctrl.target_command_id
                          and target.kind='go_native_input'
                          and ctrl.execution_id=target.execution_id
                          and ctrl.execution_generation=target.execution_generation
                          and ctrl.conversation_id=target.conversation_id)",
    )
    .bind(command_id)
    .bind(attempt.to_string())
    .bind(machine_id)
    .bind(kind)
    .bind(result)
    .execute(conn)
    .await?;
    Ok(())
}

async fn complete_prevented_target_controls_in_tx(
    conn: &mut PgConnection,
    command_id: Uuid,
    attempt: i32,
    machine_id: Uuid,
    result: serde_json::Value,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "update commands ctrl set delivery_state='completed',
                completed_at=coalesce(completed_at,now()),result=$4
          where ctrl.target_command_id=$1 and ctrl.kind in ('cancel_input','withdraw_input')
            and ctrl.machine_id=$3 and ctrl.delivery_state<>'completed'
            and ctrl.payload->>'target_dispatch_attempt'=$2::text
            and exists(select 1 from commands target
                        where target.id=ctrl.target_command_id
                          and target.kind='go_native_input'
                          and ctrl.execution_id=target.execution_id
                          and ctrl.execution_generation=target.execution_generation
                          and ctrl.conversation_id=target.conversation_id)",
    )
    .bind(command_id)
    .bind(attempt.to_string())
    .bind(machine_id)
    .bind(result)
    .execute(conn)
    .await?;
    Ok(())
}

async fn completed_control_result_in_tx(
    conn: &mut PgConnection,
    command_id: Uuid,
    attempt: i32,
    machine_id: Uuid,
    kind: &str,
) -> Result<Option<serde_json::Value>, sqlx::Error> {
    sqlx::query_scalar(
        "select ctrl.result from commands ctrl
          where ctrl.target_command_id=$1 and ctrl.kind=$4 and ctrl.machine_id=$3
            and ctrl.delivery_state='completed'
            and ctrl.payload->>'target_dispatch_attempt'=$2::text
            and exists(select 1 from commands target
                        where target.id=ctrl.target_command_id
                          and target.kind='go_native_input'
                          and ctrl.execution_id=target.execution_id
                          and ctrl.execution_generation=target.execution_generation
                          and ctrl.conversation_id=target.conversation_id)
          order by ctrl.completed_at desc nulls last, ctrl.id desc
          limit 1",
    )
    .bind(command_id)
    .bind(attempt.to_string())
    .bind(machine_id)
    .bind(kind)
    .fetch_optional(conn)
    .await
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn apply_native_input_control_in_tx(
    conn: &mut PgConnection,
    machine_id: Uuid,
    journal_kind: crate::ingest::JournalKind,
    journal_id: Uuid,
    seq: i64,
    intents: &[Uuid],
    body: &Body,
    _now: DateTime<Utc>,
    correlation_id: Uuid,
) -> Result<bool, crate::ingest::IngestError> {
    let Some(spec) = native_input_control_spec(body) else {
        return Ok(true);
    };
    let Ok(attempt) = i32::try_from(spec.attempt) else {
        return Ok(true);
    };
    let Some(base) = load_native_input_base_in_tx(&mut *conn, machine_id, spec.command_id).await?
    else {
        return Ok(true);
    };
    let Some(input_id) = base.input_id else {
        return Ok(true);
    };
    let Some(binding) = base.validated_binding(Some(attempt)) else {
        return Ok(true);
    };
    let execution_exists: bool = sqlx::query_scalar(
        "select exists(select 1 from executions
          where id=$1 and conversation_id=$2 and generation=$3)",
    )
    .bind(base.execution_id)
    .bind(base.conversation_id)
    .bind(base.execution_generation)
    .fetch_one(&mut *conn)
    .await?;
    if !execution_exists {
        return Ok(true);
    }
    let healthy = match journal_kind {
        crate::ingest::JournalKind::Cj => {
            valid_native_cj_journal_in_tx(&mut *conn, machine_id, journal_id).await?
        }
        crate::ingest::JournalKind::Sj => {
            valid_native_journal_in_tx(
                &mut *conn,
                machine_id,
                journal_id,
                base.execution_id,
                base.execution_generation,
            )
            .await?
        }
    };
    if !healthy
        || has_disputed_or_lost_in_tx(&mut *conn, spec.command_id, journal_id).await?
        || !intent_matches_for_input_in_tx(
            &mut *conn,
            spec.command_id,
            base.dispatch_attempt,
            intents,
            &binding,
        )
        .await?
    {
        return Ok(true);
    }

    let mut queue: LockedQueue =
        sqlx::query_as("select * from queue_state where conversation_id=$1 for update")
            .bind(base.conversation_id)
            .fetch_optional(&mut *conn)
            .await?
            .ok_or(crate::ingest::IngestError::Database)?;
    let current: Option<String> =
        sqlx::query_scalar("select state from inputs where id=$1 for update")
            .bind(input_id)
            .fetch_optional(&mut *conn)
            .await?;
    let Some(current) = current else {
        return Ok(true);
    };
    let Some(assignment_state) = lock_native_input_assignment(conn, &base, &binding).await? else {
        return Ok(true);
    };
    if !pending_control_matches_in_tx(
        &mut *conn,
        spec.command_id,
        base.dispatch_attempt,
        machine_id,
        spec.control_kind,
    )
    .await?
    {
        return Ok(true);
    }
    let duplicate_fact = fact_exists_in_tx(&mut *conn, spec.command_id, spec.fact).await?;
    if !duplicate_fact
        && !record_input_fact_in_tx(&mut *conn, spec.command_id, spec.fact, journal_id, seq).await?
    {
        return Ok(true);
    }
    let clean_win = spec.won
        && matches!(current.as_str(), "dispatched" | "on_machine")
        && assignment_state == "assigned"
        && !fact_exists_in_tx(&mut *conn, spec.command_id, "transmission").await?
        && !fact_exists_in_tx(&mut *conn, spec.command_id, "accepted").await?
        && !fact_exists_in_tx(&mut *conn, spec.command_id, "unconfirmed").await?
        && !fact_exists_in_tx(&mut *conn, spec.command_id, "finished").await?
        && !fact_exists_in_tx(&mut *conn, spec.command_id, "adapter_rejected").await?
        && !cj_rejected_in_tx(&mut *conn, spec.command_id).await?;
    if spec.won {
        let result = if clean_win {
            spec.result.clone()
        } else {
            match completed_control_result_in_tx(
                &mut *conn,
                spec.command_id,
                base.dispatch_attempt,
                machine_id,
                spec.control_kind,
            )
            .await?
            {
                Some(existing) if duplicate_fact => existing,
                _ => json!({"cancelled": false, "reason": "conflicting_evidence"}),
            }
        };
        complete_prevented_target_controls_in_tx(
            &mut *conn,
            spec.command_id,
            base.dispatch_attempt,
            machine_id,
            result,
        )
        .await?;
    } else {
        let result = if duplicate_fact {
            match completed_control_result_in_tx(
                &mut *conn,
                spec.command_id,
                base.dispatch_attempt,
                machine_id,
                spec.control_kind,
            )
            .await?
            {
                Some(existing) => existing,
                None => spec.result.clone(),
            }
        } else {
            spec.result.clone()
        };
        complete_target_control_in_tx(
            &mut *conn,
            spec.command_id,
            base.dispatch_attempt,
            machine_id,
            spec.control_kind,
            result,
        )
        .await?;
    }

    if clean_win {
        quota_turns::cancel_turn_before_transmission_in_tx(
            &mut *conn,
            base.owner_id,
            spec.command_id,
            _now,
        )
        .await
        .map_err(turn_error)?;
        record_unissued_in_tx(&mut *conn, spec.command_id, journal_id, seq).await?;
        let changed = sqlx::query(
            "update inputs set state='cancelled',cancel_requested=false
              where id=$1 and state in ('dispatched','on_machine')",
        )
        .bind(input_id)
        .execute(&mut *conn)
        .await?
        .rows_affected();
        if changed == 1 {
            release_resolved_input_in_tx(conn, &mut queue, &base, input_id, true, correlation_id)
                .await?;
            input_transition_event(
                &mut *conn,
                base.conversation_id,
                base.execution_id,
                input_id,
                InputState::Cancelled,
                base.dispatch_attempt,
                spec.fact,
                correlation_id,
            )
            .await?;
        }
    } else if spec.won || spec.fact == "cancel_lost" {
        sqlx::query("update inputs set cancel_requested=false where id=$1 and cancel_requested")
            .bind(input_id)
            .execute(&mut *conn)
            .await?;
    }
    Ok(false)
}

/// Применить факт SJ к нативному вводу. Вызывается под замком очереди после
/// предварительного захвата пары. Возвращает признак пропущенной записи.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn apply_native_input_sj_in_tx(
    conn: &mut PgConnection,
    machine_id: Uuid,
    journal_id: Uuid,
    seq: i64,
    intents: &[Uuid],
    body: &Body,
    at: DateTime<Utc>,
    now: DateTime<Utc>,
    prices: &crate::pricing::PriceBook,
    poll_demand: &mut bool,
    correlation_id: Uuid,
) -> Result<bool, crate::ingest::IngestError> {
    if matches!(
        body,
        Body::CancelWon(_)
            | Body::CancelLost(_)
            | Body::InputWithdrawn(_)
            | Body::WithdrawRefused(_)
    ) {
        return apply_native_input_control_in_tx(
            conn,
            machine_id,
            crate::ingest::JournalKind::Sj,
            journal_id,
            seq,
            intents,
            body,
            now,
            correlation_id,
        )
        .await;
    }
    let Some(command_id) = native_input_sj_command_id(body) else {
        return Ok(true);
    };
    let Some(base) = load_native_input_base_in_tx(&mut *conn, machine_id, command_id).await? else {
        return Ok(true);
    };
    let Some(input_id) = base.input_id else {
        return Ok(true);
    };
    let (attempt_hint, machine_time_ms): (Option<i32>, u64) = match body {
        Body::TransmissionStarted(f) => (Some(f.dispatch_attempt as i32), f.machine_time_ms),
        Body::InputAccepted(f) => (Some(f.dispatch_attempt as i32), f.machine_time_ms),
        Body::InputRejected(f) => (Some(f.dispatch_attempt as i32), 0),
        Body::AcceptanceUnconfirmed(f) => (Some(f.dispatch_attempt as i32), 0),
        Body::CancelWon(f) => (Some(f.dispatch_attempt as i32), 0),
        Body::CancelLost(f) => (Some(f.dispatch_attempt as i32), 0),
        Body::InputWithdrawn(f) => (Some(f.dispatch_attempt as i32), 0),
        Body::RunFinished(f) => (None, f.machine_time_ms),
        _ => return Ok(true),
    };
    let Some(binding) = base.validated_binding(attempt_hint) else {
        return Ok(true);
    };
    if !valid_native_journal_in_tx(
        &mut *conn,
        machine_id,
        journal_id,
        base.execution_id,
        base.execution_generation,
    )
    .await?
    {
        return Ok(true);
    }
    if has_disputed_or_lost_in_tx(&mut *conn, command_id, journal_id).await? {
        return Ok(true);
    }
    if !intent_matches_for_input_in_tx(
        &mut *conn,
        command_id,
        base.dispatch_attempt,
        intents,
        &binding,
    )
    .await?
    {
        return Ok(true);
    }
    if matches!(base.input_state.as_str(), "queued" | "cancelled") {
        return Ok(true);
    }
    let Some(assignment_state) = lock_native_input_assignment(conn, &base, &binding).await? else {
        return Ok(true);
    };
    let mut queue: LockedQueue =
        sqlx::query_as("select * from queue_state where conversation_id=$1 for update")
            .bind(base.conversation_id)
            .fetch_optional(&mut *conn)
            .await?
            .ok_or(crate::ingest::IngestError::Database)?;
    let execution_state: Option<String> = sqlx::query_scalar(
        "select state from executions where id=$1 and conversation_id=$2 and generation=$3",
    )
    .bind(base.execution_id)
    .bind(base.conversation_id)
    .bind(base.execution_generation)
    .fetch_optional(&mut *conn)
    .await?;
    let Some(execution_state) = execution_state else {
        return Ok(true);
    };
    let correlation_id = Uuid::now_v7();
    let _ = machine_time_ms;

    match body {
        Body::TransmissionStarted(fact) => {
            let inserted =
                record_input_fact_in_tx(&mut *conn, command_id, "transmission", journal_id, seq)
                    .await?;
            if !inserted {
                return Ok(true);
            }
            if !matches!(
                assignment_state.as_str(),
                "completed" | "cancelled" | "uncertain"
            ) {
                quota_turns::mark_turn_transmission_started_in_tx(
                    &mut *conn,
                    base.owner_id,
                    command_id,
                    now,
                )
                .await
                .map_err(turn_error)?;
            }
            let changed = sqlx::query(
                "update inputs set state='transmitting',
                        transmitted_machine_ms=coalesce(transmitted_machine_ms,$3)
                  where id=$1 and state in ('dispatched','on_machine')
                    and exists(select 1 from commands c
                                where c.id=inputs.command_id
                                  and c.dispatch_attempt=$2)",
            )
            .bind(input_id)
            .bind(base.dispatch_attempt)
            .bind(i64::try_from(fact.machine_time_ms).unwrap_or(i64::MAX))
            .execute(&mut *conn)
            .await?
            .rows_affected();
            if changed == 1 {
                input_transition_event(
                    &mut *conn,
                    base.conversation_id,
                    base.execution_id,
                    input_id,
                    InputState::Transmitting,
                    base.dispatch_attempt,
                    "transmission_started",
                    correlation_id,
                )
                .await?;
            }
            Ok(false)
        }
        Body::InputAccepted(fact) => {
            let inserted =
                record_input_fact_in_tx(&mut *conn, command_id, "accepted", journal_id, seq)
                    .await?;
            if !inserted {
                return Ok(true);
            }
            let finished = fact_exists_in_tx(&mut *conn, command_id, "finished").await?;
            let rejected = fact_exists_in_tx(&mut *conn, command_id, "adapter_rejected").await?;
            if finished
                || rejected
                || cj_rejected_in_tx(&mut *conn, command_id).await?
                || matches!(assignment_state.as_str(), "completed" | "cancelled")
            {
                return Ok(true);
            }
            if assignment_state == "assigned" {
                quota_turns::mark_turn_transmission_started_in_tx(
                    &mut *conn,
                    base.owner_id,
                    command_id,
                    now,
                )
                .await
                .map_err(turn_error)?;
            }
            let current: Option<String> =
                sqlx::query_scalar("select state from inputs where id=$1 for update")
                    .bind(input_id)
                    .fetch_optional(&mut *conn)
                    .await?;
            let Some(current) = current else {
                return Ok(true);
            };
            if matches!(current.as_str(), "cancelled" | "rejected") {
                return Ok(true);
            }
            let machine_ms = i64::try_from(fact.machine_time_ms).unwrap_or(i64::MAX);
            if current != "accepted" {
                sqlx::query(
                    "update inputs set state='accepted',
                            agent_confirmed_at=coalesce(agent_confirmed_at,$2),
                            transmitted_machine_ms=coalesce(transmitted_machine_ms,$3),
                            agent_confirmed_machine_ms=coalesce(agent_confirmed_machine_ms,$3),
                            cancel_requested=false
                      where id=$1",
                )
                .bind(input_id)
                .bind(now)
                .bind(machine_ms)
                .execute(&mut *conn)
                .await?;
                input_transition_event(
                    &mut *conn,
                    base.conversation_id,
                    base.execution_id,
                    input_id,
                    InputState::Accepted,
                    base.dispatch_attempt,
                    "accepted",
                    correlation_id,
                )
                .await?;
            }
            let previous_slot = queue.slot()?;
            let terminal = matches!(
                execution_state.as_str(),
                "stopped" | "failed" | "owner_lost"
            );
            let next_slot = match &previous_slot {
                RunSlot::Dispatching {
                    input_id: slot_input,
                    attempt: slot_attempt,
                } if *slot_input == input_id && *slot_attempt == base.dispatch_attempt => {
                    if terminal {
                        RunSlot::Free
                    } else {
                        RunSlot::Running { input_id }
                    }
                }
                RunSlot::Free if !terminal => RunSlot::Running { input_id },
                _ => previous_slot.clone(),
            };
            let pause = PauseReason::UnconfirmedDelivery { input_id };
            let pause_changed = queue.pause_reasons.0.contains(&pause);
            if pause_changed {
                queue.pause_reasons.0.retain(|reason| *reason != pause);
            }
            if next_slot != previous_slot || pause_changed {
                queue
                    .save(
                        &mut *conn,
                        &next_slot,
                        Some(base.execution_id),
                        correlation_id,
                    )
                    .await?;
            }
            crate::runs::start_in_tx(
                &mut *conn,
                command_id,
                &crate::blocks::ExecutionRef {
                    execution_id: base.execution_id,
                    conversation_id: base.conversation_id,
                    machine_id,
                },
                at,
                now,
            )
            .await?;
            Ok(false)
        }
        Body::InputRejected(fact) => {
            let inserted = record_input_fact_in_tx(
                &mut *conn,
                command_id,
                "adapter_rejected",
                journal_id,
                seq,
            )
            .await?;
            if !inserted {
                return Ok(true);
            }
            complete_prevented_target_controls_in_tx(
                &mut *conn,
                command_id,
                base.dispatch_attempt,
                machine_id,
                json!({
                    "rejected": true,
                    "reason": crate::delivery::receipts::sanitize_reason(&fact.reason),
                }),
            )
            .await?;
            if fact_exists_in_tx(&mut *conn, command_id, "finished").await?
                || fact_exists_in_tx(&mut *conn, command_id, "accepted").await?
                || assignment_state == "completed"
            {
                return Ok(true);
            }
            let current: Option<String> =
                sqlx::query_scalar("select state from inputs where id=$1 for update")
                    .bind(input_id)
                    .fetch_optional(&mut *conn)
                    .await?;
            let Some(current) = current else {
                return Ok(true);
            };
            if matches!(current.as_str(), "accepted" | "cancelled" | "rejected") {
                return Ok(true);
            }
            let reason = crate::delivery::receipts::sanitize_reason(&fact.reason);
            sqlx::query(
                "update inputs set state='rejected',reject_reason=$2,cancel_requested=false
                  where id=$1 and state not in ('accepted','cancelled')",
            )
            .bind(input_id)
            .bind(&reason)
            .execute(&mut *conn)
            .await?;
            if matches!(assignment_state.as_str(), "assigned" | "active") {
                quota_turns::mark_turn_uncertain_in_tx(&mut *conn, base.owner_id, command_id, now)
                    .await
                    .map_err(turn_error)?;
            }
            if queue.slot()?
                == (RunSlot::Dispatching {
                    input_id,
                    attempt: base.dispatch_attempt,
                })
            {
                queue
                    .save(
                        &mut *conn,
                        &RunSlot::Free,
                        Some(base.execution_id),
                        correlation_id,
                    )
                    .await?;
            }
            input_transition_event(
                &mut *conn,
                base.conversation_id,
                base.execution_id,
                input_id,
                InputState::Rejected,
                base.dispatch_attempt,
                "explicit_rejection",
                correlation_id,
            )
            .await?;
            Ok(false)
        }
        Body::AcceptanceUnconfirmed(_) => {
            let inserted =
                record_input_fact_in_tx(&mut *conn, command_id, "unconfirmed", journal_id, seq)
                    .await?;
            if !inserted {
                return Ok(true);
            }
            if fact_exists_in_tx(&mut *conn, command_id, "accepted").await?
                || fact_exists_in_tx(&mut *conn, command_id, "finished").await?
                || matches!(assignment_state.as_str(), "completed" | "cancelled")
            {
                return Ok(true);
            }
            let current: Option<String> =
                sqlx::query_scalar("select state from inputs where id=$1 for update")
                    .bind(input_id)
                    .fetch_optional(&mut *conn)
                    .await?;
            let Some(current) = current else {
                return Ok(true);
            };
            if matches!(current.as_str(), "accepted" | "cancelled" | "rejected") {
                return Ok(true);
            }
            sqlx::query("update inputs set state='acceptance_unconfirmed' where id=$1")
                .bind(input_id)
                .execute(&mut *conn)
                .await?;
            if matches!(assignment_state.as_str(), "assigned" | "active") {
                quota_turns::mark_turn_uncertain_in_tx(&mut *conn, base.owner_id, command_id, now)
                    .await
                    .map_err(turn_error)?;
            }
            let pause = PauseReason::UnconfirmedDelivery { input_id };
            if !queue.pause_reasons.0.contains(&pause) {
                queue.pause_reasons.0.push(pause);
            }
            if queue.slot()?
                == (RunSlot::Dispatching {
                    input_id,
                    attempt: base.dispatch_attempt,
                })
            {
                queue
                    .save(
                        &mut *conn,
                        &RunSlot::Free,
                        Some(base.execution_id),
                        correlation_id,
                    )
                    .await?;
            } else {
                let slot = queue.slot()?;
                queue
                    .save(&mut *conn, &slot, Some(base.execution_id), correlation_id)
                    .await?;
            }
            input_transition_event(
                &mut *conn,
                base.conversation_id,
                base.execution_id,
                input_id,
                InputState::AcceptanceUnconfirmed,
                base.dispatch_attempt,
                "acceptance_undetermined",
                correlation_id,
            )
            .await?;
            Ok(false)
        }
        Body::RunFinished(fact) => {
            if fact.adopted {
                return Ok(true);
            }
            let Ok(fact_execution) = fact.execution_id.parse::<Uuid>() else {
                return Ok(true);
            };
            if fact_execution != base.execution_id {
                return Ok(true);
            }
            if !fact_exists_in_tx(&mut *conn, command_id, "accepted").await? {
                return Ok(true);
            }
            if fact_exists_in_tx(&mut *conn, command_id, "adapter_rejected").await?
                || cj_rejected_in_tx(&mut *conn, command_id).await?
                || matches!(assignment_state.as_str(), "cancelled")
            {
                return Ok(true);
            }
            let inserted =
                record_input_fact_in_tx(&mut *conn, command_id, "finished", journal_id, seq)
                    .await?;
            if !inserted {
                return Ok(true);
            }
            let run = crate::blocks::ExecutionRef {
                execution_id: base.execution_id,
                conversation_id: base.conversation_id,
                machine_id,
            };
            let Some(_) =
                crate::runs::finish_classified_in_tx(&mut *conn, fact, &run, at, now, prices)
                    .await?
            else {
                return Ok(true);
            };
            let completion =
                quota_turns::complete_turn_in_tx(&mut *conn, base.owner_id, command_id, now)
                    .await
                    .map_err(turn_error)?;
            if completion.advanced_completion() {
                *poll_demand = true;
            }
            let slot = queue.slot()?;
            if matches!(
                slot,
                RunSlot::Running { input_id: slot_input } if slot_input == input_id
            ) || slot
                == (RunSlot::Dispatching {
                    input_id,
                    attempt: base.dispatch_attempt,
                })
            {
                queue
                    .save(
                        &mut *conn,
                        &RunSlot::Free,
                        Some(base.execution_id),
                        correlation_id,
                    )
                    .await?;
            }
            events::append(
                &mut *conn,
                NewEvent {
                    scope: Scope::Conversation {
                        id: base.conversation_id,
                    },
                    kind: "run_finished",
                    conversation_id: Some(base.conversation_id),
                    execution_id: Some(base.execution_id),
                    payload: json!({
                        "input_id": input_id,
                        "input_command_id": command_id,
                    }),
                    correlation_id,
                },
            )
            .await?;
            Ok(false)
        }
        _ => Ok(true),
    }
}

pub(super) fn turn_error(error: quota_turns::TurnAssignmentError) -> crate::ingest::IngestError {
    match error {
        quota_turns::TurnAssignmentError::Db(error) => crate::ingest::IngestError::from(error),
        _ => crate::ingest::IngestError::InvalidRecord,
    }
}

/// Применить квитанцию CJ (хранение или отказ) к уже выданному нативному
/// вводу. Без записи ввода или без исходного намерения эффектов нет.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn apply_cj_input_receipt_in_tx(
    conn: &mut PgConnection,
    machine_id: Uuid,
    command_id: Uuid,
    attempt: i32,
    journal_id: Uuid,
    stored: bool,
    correlation_id: Uuid,
) -> Result<(), sqlx::Error> {
    if journal_lost_in_tx(&mut *conn, journal_id).await? {
        return Ok(());
    }
    let Some(base) = load_native_input_base_in_tx(&mut *conn, machine_id, command_id).await? else {
        return Ok(());
    };
    if attempt != base.dispatch_attempt
        || base.conv_trashed
        || matches!(
            base.input_state.as_str(),
            "queued" | "cancelled" | "accepted" | "rejected"
        )
    {
        return Ok(());
    }
    let Some(input_id) = base.input_id else {
        return Ok(());
    };
    let has_intent: bool = sqlx::query_scalar(
        "select exists(select 1 from go_native_transfer_intents
          where command_id=$1 and dispatch_attempt=$2)",
    )
    .bind(command_id)
    .bind(attempt)
    .fetch_one(&mut *conn)
    .await?;
    if !has_intent {
        return Ok(());
    }
    let Some(binding) = base.validated_binding(Some(attempt)) else {
        return Ok(());
    };
    let Some(assignment) = lock_native_input_assignment(conn, &base, &binding).await? else {
        return Ok(());
    };
    if stored {
        let changed = sqlx::query(
            "update inputs set state='on_machine'
              where id=$1 and state='dispatched'",
        )
        .bind(input_id)
        .execute(&mut *conn)
        .await?
        .rows_affected();
        if changed == 1 {
            input_transition_event(
                conn,
                base.conversation_id,
                base.execution_id,
                input_id,
                InputState::OnMachine,
                attempt,
                "stored",
                correlation_id,
            )
            .await?;
        }
        return Ok(());
    }
    let updated = sqlx::query(
        "update inputs set state='rejected'
          where id=$1 and state in ('dispatched','on_machine','transmitting','acceptance_unconfirmed')",
    )
    .bind(input_id)
    .execute(&mut *conn)
    .await?
    .rows_affected();
    if updated == 0 {
        return Ok(());
    }
    if matches!(assignment.as_str(), "assigned" | "active") {
        let now = sqlx::query_scalar("select clock_timestamp()")
            .fetch_one(&mut *conn)
            .await?;
        quota_turns::mark_turn_uncertain_in_tx(&mut *conn, base.owner_id, command_id, now)
            .await
            .map_err(|error| match error {
                quota_turns::TurnAssignmentError::Db(error) => error,
                _ => sqlx::Error::Protocol("native input receipt".into()),
            })?;
    }
    if let Some(mut queue) = sqlx::query_as::<_, LockedQueue>(
        "select * from queue_state where conversation_id=$1 for update",
    )
    .bind(base.conversation_id)
    .fetch_optional(&mut *conn)
    .await?
    {
        // Отказ проясняет закрытие слота, но не отменяет настоящий факт
        // неопределённой передачи от супервизора.
        release_resolved_input_in_tx(
            conn,
            &mut queue,
            &base,
            input_id,
            base.input_state != "acceptance_unconfirmed",
            correlation_id,
        )
        .await?;
    }
    input_transition_event(
        conn,
        base.conversation_id,
        base.execution_id,
        input_id,
        InputState::Rejected,
        attempt,
        "rejected_before_transmission",
        correlation_id,
    )
    .await?;
    Ok(())
}
