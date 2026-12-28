use base64::{Engine as _, engine::general_purpose::STANDARD};
use canterlot_proto::go_native_execution::{
    valid_command, valid_native_fixed_operation, valid_native_input_switch,
};
use canterlot_proto::worker::v1::{Command, GoNativeExecutionBinding, GoPricing, command::Kind};
use prost::Message;
use serde_json::json;
use sqlx::{Acquire, Postgres, Transaction};
use uuid::Uuid;

use super::authority::{self, OperationAuthority};
use super::auto;
use super::eligibility::{PaidProjection, check_proved_operation_in_tx};
use super::{
    ApprovalError, ExecutionControl, ExecutionMeasurement, ExecutionProof, NewOperationDecision,
    prove_execution_in_tx,
};
use crate::config::LimitsConfig;
use crate::delivery::submit::ContentBlock;
use crate::go_usage;
use crate::quota_identity::QuotaPair;
use crate::quota_lifecycle::{self, source_pair_evidence::AssignmentSource};
use crate::quota_turns::{
    self, RegistrationSource, TurnAssignment, TurnAssignmentError, TurnBilling, TurnRegistration,
    TurnRegistrationOutcome, TurnState,
};
use crate::session::Registry;

pub(crate) mod issuance;

#[derive(Debug, PartialEq, Eq)]
pub struct Reservation {
    pub command_id: Uuid,
    pub assignment: Option<TurnAssignment>,
}

#[derive(Debug, thiserror::Error)]
pub enum ReservationError {
    #[error(transparent)]
    Proof(#[from] ApprovalError),
    #[error(transparent)]
    Assignment(#[from] TurnAssignmentError),
    #[error(transparent)]
    Db(#[from] sqlx::Error),
}

struct Operation<'a> {
    kind: &'static str,
    binding: &'a GoNativeExecutionBinding,
    conversation: Option<&'a str>,
    input: Option<Uuid>,
    running: Option<Uuid>,
    model: Option<&'a str>,
}

impl<'a> Operation<'a> {
    fn parse(command: &'a Command) -> Option<Self> {
        let mut operation = Self {
            kind: "",
            binding: match command.kind.as_ref()? {
                Kind::GoNativeStart(body) => body.binding.as_ref()?,
                Kind::GoNativeInput(body) => body.binding.as_ref()?,
                Kind::GoNativeSteer(body) => body.binding.as_ref()?,
                Kind::GoNativeCompact(body) => body.binding.as_ref()?,
                _ => return None,
            },
            conversation: None,
            input: None,
            running: None,
            model: None,
        };
        match command.kind.as_ref()? {
            Kind::GoNativeStart(body) => {
                operation.kind = "go_native_start";
                operation.conversation = Some(&body.start.as_ref()?.conversation_id);
            }
            Kind::GoNativeInput(body) => {
                let input = body.input.as_ref()?;
                operation.kind = "go_native_input";
                operation.conversation = Some(&input.conversation_id);
                operation.input = Some(input.input_id.parse().ok()?);
                operation.model = input
                    .settings
                    .as_ref()
                    .map(|settings| settings.model.as_str());
            }
            Kind::GoNativeSteer(body) => {
                let steer = body.steer.as_ref()?;
                operation.kind = "go_native_steer";
                operation.conversation = Some(&steer.conversation_id);
                operation.input = Some(steer.input_id.parse().ok()?);
                operation.running = Some(steer.expected_running_command_id.parse().ok()?);
            }
            Kind::GoNativeCompact(_) => operation.kind = "go_native_compact",
            _ => return None,
        }
        Some(operation)
    }

    fn charges_turn(&self) -> bool {
        matches!(self.kind, "go_native_input" | "go_native_compact")
    }
}

#[derive(sqlx::FromRow)]
struct SteerTarget {
    command_id: Uuid,
    payload: String,
    content: sqlx::types::Json<Vec<ContentBlock>>,
    running_payload: String,
    running_attempt: i32,
    running_input: Uuid,
}

fn reserved_command(payload: &str) -> Option<Command> {
    let bytes = STANDARD.decode(payload).ok()?;
    Command::decode(bytes.as_slice()).ok()
}

// Перед вливанием сверяем команду, назначение и материализованный ввод под
// замком очереди. В исходном вводе не должно быть эффектов вне тела вливания.
async fn steer_target(
    tx: &mut Transaction<'_, Postgres>,
    proof: &super::ExecutionProof,
    execution: Uuid,
    binding: &GoNativeExecutionBinding,
    steer: &canterlot_proto::worker::v1::SteerInput,
) -> Result<Option<Uuid>, sqlx::Error> {
    let (Ok(input_id), Ok(running)) = (
        steer.input_id.parse::<Uuid>(),
        steer.expected_running_command_id.parse::<Uuid>(),
    ) else {
        return Ok(None);
    };
    if steer.settings.as_ref().is_some_and(|settings| {
        !settings.model.is_empty()
            || !settings.effort.is_empty()
            || !settings.permission_mode.is_empty()
            || settings.instructions.is_some()
    }) {
        return Ok(None);
    }
    let row: Option<SteerTarget> = sqlx::query_as(
        "select t.command_id, tc.payload->>'native_command' as payload, ti.content,
                rc.payload->>'native_command' as running_payload,
                rc.dispatch_attempt as running_attempt, i.id as running_input
           from go_native_reservations t
           join commands tc on tc.id=t.command_id and tc.kind='go_native_input'
           join inputs ti on ti.id=t.input_id and ti.command_id=t.command_id
                         and ti.conversation_id=t.conversation_id and ti.owner_id=t.owner_id
           join quota_turn_assignments a on a.turn_id=t.command_id and a.owner_id=t.owner_id
                                        and a.conversation_id=t.conversation_id and a.harness=t.harness
           join go_native_reservations r on r.execution_id=t.execution_id
           join commands rc on rc.id=r.command_id and rc.kind='go_native_input'
           join queue_state q on q.conversation_id=r.conversation_id
           join quota_turn_assignments ra on ra.turn_id=r.command_id and ra.owner_id=r.owner_id
                                         and ra.conversation_id=r.conversation_id and ra.harness=r.harness
           join inputs i on i.id=q.run_slot_input_id and i.command_id=r.command_id
                        and i.conversation_id=r.conversation_id and i.owner_id=r.owner_id
          where t.execution_id=$1 and t.input_id=$2 and r.command_id=$4
            and t.binding=$3 and r.binding=$3 and r.command_id<>t.command_id
            and t.activation_epoch=$5 and r.activation_epoch=$5
            and t.confirmation_id=$6 and r.confirmation_id=$6
            and a.account=$7 and ra.account=$7 and a.subscription='opencode' and ra.subscription='opencode'
            and a.billing='free' and a.state='assigned' and ra.billing='free' and ra.state='active'
            and ti.state='queued' and not ti.cancel_requested and not ti.service_note
            and i.state='accepted' and i.agent_confirmed_at is not null and not i.cancel_requested
            and r.input_id=i.id and q.run_slot='running' and q.run_slot_attempt is null
            and rc.dispatch_attempt>0",
    )
    .bind(execution)
    .bind(input_id)
    .bind(binding.encode_to_vec())
    .bind(running)
    .bind(proof.activation_epoch)
    .bind(proof.confirmation_id)
    .bind(&binding.usage_source)
    .fetch_optional(&mut **tx)
    .await?;
    let Some(row) = row else {
        return Ok(None);
    };
    // У занятого слота канонически нет номера попытки. Попытка закреплена за
    // неизменяемой командой принятого ввода и её сохранённым конвертом.
    let Some(confirmed) = reserved_command(&row.running_payload) else {
        return Ok(None);
    };
    let confirmed_id = confirmed.command_id == steer.expected_running_command_id
        && confirmed.dispatch_attempt == row.running_attempt as u32
        && confirmed.execution_id == execution.to_string();
    let confirmed_input = matches!(confirmed.kind, Some(Kind::GoNativeInput(body))
        if body.input.as_ref().is_some_and(|input| input.input_id == row.running_input.to_string()
            && input.conversation_id == steer.conversation_id));
    if !confirmed_id || !confirmed_input {
        return Ok(None);
    }
    let target = reserved_command(&row.payload);
    let Some(Kind::GoNativeInput(target)) = target.and_then(|command| command.kind) else {
        return Ok(None);
    };
    let Some(target) = target.input else {
        return Ok(None);
    };
    Ok((target.input_id == steer.input_id
        && target.conversation_id == steer.conversation_id
        && target.settings.is_none()
        && target.merge_branches.is_empty()
        && !target.direct_owner_input
        && target.content == steer.content
        && row
            .content
            .iter()
            .map(ContentBlock::to_proto)
            .eq(target.content))
    .then_some(row.command_id))
}

/// Личность операции и исходный конверт, сохранённый в резерве.
#[derive(Clone, Copy)]
pub struct OperationKey<'a> {
    pub conversation: Uuid,
    pub operation_id: Uuid,
    pub command: &'a Command,
}

fn policy_matches_command(authority: OperationAuthority, command: &Command) -> bool {
    !matches!((authority, &command.kind),
        (OperationAuthority::DirectDelegate { .. } | OperationAuthority::Schedule { .. }, Some(Kind::GoNativeInput(body)))
            if body.input.as_ref().is_some_and(|input| input.direct_owner_input))
}

async fn stored_authority_matches(
    tx: &mut Transaction<'_, Postgres>,
    owner: Uuid,
    command_id: Uuid,
    authority: OperationAuthority,
) -> Result<bool, sqlx::Error> {
    Ok(authority::load_in_tx(tx, command_id)
        .await?
        .and_then(|row| row.for_owner(owner))
        == Some(authority))
}

/// Повторно доказать полномочия сохранённой операции под замками живого
/// доказательства. Вызывающий сохраняет транзакцию до решения о выдаче.
/// Проверка не меняет резерв, состояние команды или учёт передачи.
#[cfg_attr(not(any(test, feature = "testkit")), allow(dead_code))]
pub async fn revalidate_authority_in_tx(
    tx: &mut Transaction<'_, Postgres>,
    registry: &Registry,
    control: ExecutionControl,
    key: OperationKey<'_>,
    limits: &LimitsConfig,
) -> Result<bool, ApprovalError> {
    let command = key.command;
    let Some(op) = Operation::parse(command).filter(|_| valid_command(command)) else {
        return Ok(false);
    };
    if op.running.is_some() && op.binding.pricing != GoPricing::Free as i32 {
        return Ok(false);
    }
    let Ok(command_id) = command.command_id.parse::<Uuid>() else {
        return Ok(false);
    };
    let Some(proof) = prove_execution_in_tx(tx, registry, control, op.binding, limits).await?
    else {
        return Ok(false);
    };
    Ok(
        revalidate_proved_authority_in_tx(tx, key, &op, command_id, &proof)
            .await?
            .is_some(),
    )
}

async fn revalidate_proved_authority_in_tx(
    tx: &mut Transaction<'_, Postgres>,
    key: OperationKey<'_>,
    op: &Operation<'_>,
    command_id: Uuid,
    proof: &ExecutionProof,
) -> Result<Option<(i64, Option<auto::Pin>)>, ApprovalError> {
    let OperationKey {
        conversation,
        operation_id,
        command,
    } = key;
    let scope = proof.control.scope();
    let row: Option<(Option<Uuid>,)> = sqlx::query_as(
        "select r.target_command_id from go_native_reservations r
           join commands c on c.id=r.command_id
          where r.command_id=$1 and r.owner_id=$2 and r.machine_id=$3 and r.conversation_id=$4
            and r.operation_id=$5 and r.binding=$6 and r.activation_epoch=$7
            and r.confirmation_id=$8 and c.kind=$9 and c.payload=$10",
    )
    .bind(command_id)
    .bind(scope.owner)
    .bind(scope.machine)
    .bind(conversation)
    .bind(operation_id)
    .bind(op.binding.encode_to_vec())
    .bind(proof.activation_epoch)
    .bind(proof.confirmation_id)
    .bind(op.kind)
    .bind(json!({"native_command": STANDARD.encode(command.encode_to_vec())}))
    .fetch_optional(&mut **tx)
    .await?;
    let Some((target,)) = row else {
        return Ok(None);
    };
    let Some(stored) = authority::load_in_tx(tx, command_id).await? else {
        return Ok(None);
    };
    let Some(authority) = stored.for_owner(scope.owner) else {
        return Ok(None);
    };
    if !policy_matches_command(authority, command) {
        return Ok(None);
    }
    let minutes = authority
        .authorized_minutes_in_tx(
            tx,
            scope.owner,
            proof.approval.request_id,
            op.kind,
            key,
            op.input,
        )
        .await?;
    let Some(mut minutes) = minutes else {
        return Ok(None);
    };
    let pin = stored.auto_selection.map(|value| value.0);
    if let Some(pin) = &pin {
        if !pin
            .valid(tx, scope.owner, proof.approval.request_id, false)
            .await?
        {
            return Ok(None);
        }
        minutes = pin.expected_minutes;
    }
    let minutes = Some((minutes, pin));
    match (op.running, target) {
        (Some(_), Some(target)) => Ok(
            if stored_authority_matches(tx, scope.owner, target, authority).await? {
                minutes
            } else {
                None
            },
        ),
        (None, None) => Ok(minutes),
        _ => Ok(None),
    }
}

// Замки владельца и пары уже взяты до очереди. После ожидания сверяем
// тот же замер, включая срок и поколение восстановления, без новых замков.
async fn registration_source_in_tx<'a>(
    conn: &mut sqlx::PgConnection,
    registry: &Registry,
    proof: &'a ExecutionProof,
    binding: &GoNativeExecutionBinding,
    limits: &LimitsConfig,
) -> Result<Option<RegistrationSource<'a>>, sqlx::Error> {
    let ExecutionMeasurement::Paid(sample) = &proof.measurement else {
        return Ok(Some(RegistrationSource::NativeFree));
    };
    let scope = proof.control.scope();
    let account = &binding.usage_source;
    let now = sqlx::query_scalar("select clock_timestamp()")
        .fetch_one(&mut *conn)
        .await?;
    let current = quota_lifecycle::current_go_snapshot_in_tx(
        conn,
        scope.owner,
        account,
        now,
        quota_lifecycle::snapshot_max_age(limits),
    )
    .await?;
    if !current.is_ok_and(|current| current.snapshot == **sample)
        || !go_usage::has_current_named_provenance_in_tx(conn, scope.owner, account, sample.attempt)
            .await?
        || ExecutionControl::capture(registry, scope) != Some(proof.control)
    {
        return Ok(None);
    }
    // Ревизия учётной записи сверена с объявлением при доказательстве.
    // Профиль входа исполнителя не определяет источник расхода.
    Ok(Some(RegistrationSource::NativePaid(AssignmentSource {
        owner_id: sample.owner_id,
        account: &sample.pair.account,
        machine_id: sample.machine_id,
        profile_id: sample.profile_id,
        binding_revision: sample.binding_revision,
        account_revision: binding.account_revision,
        activation_epoch: proof.activation_epoch,
        restore_generation: sample.restore_generation,
    })))
}

/// Резервировать точную операцию в транзакции READ COMMITTED до взятия
/// замков вызывающим. Результат удостоверяет запись, но не право на выдачу.
/// Отказ возвращает None и не оставляет частичных записей.
pub async fn reserve_in_tx(
    tx: &mut Transaction<'_, Postgres>,
    registry: &Registry,
    control: ExecutionControl,
    key: OperationKey<'_>,
    authority: OperationAuthority,
    limits: &LimitsConfig,
) -> Result<Option<Reservation>, ReservationError> {
    reserve_selected_in_tx(tx, registry, control, key, authority, limits, None).await
}

pub(super) async fn reserve_selected_in_tx(
    tx: &mut Transaction<'_, Postgres>,
    registry: &Registry,
    control: ExecutionControl,
    key: OperationKey<'_>,
    authority: OperationAuthority,
    limits: &LimitsConfig,
    initial: Option<&auto::Pin>,
) -> Result<Option<Reservation>, ReservationError> {
    let OperationKey {
        conversation,
        operation_id,
        command,
    } = key;
    if !valid_command(command) || conversation.is_nil() || operation_id.is_nil() {
        return Ok(None);
    }
    let Some(op) = Operation::parse(command) else {
        return Ok(None);
    };
    if op
        .conversation
        .is_some_and(|id| id != conversation.to_string())
        || (op.running.is_some() && op.binding.pricing != GoPricing::Free as i32)
    {
        return Ok(None);
    }
    let (Ok(command_id), Ok(execution), Ok(generation)) = (
        command.command_id.parse::<Uuid>(),
        command.execution_id.parse::<Uuid>(),
        i64::try_from(command.execution_generation),
    ) else {
        return Ok(None);
    };
    let Some(mut proof) = prove_execution_in_tx(tx, registry, control, op.binding, limits).await?
    else {
        return Ok(None);
    };
    let scope = control.scope();
    if !policy_matches_command(authority, command) {
        return Ok(None);
    }
    let Some(mut expected_minutes) = authority
        .authorized_minutes_in_tx(
            tx,
            scope.owner,
            proof.approval.request_id,
            op.kind,
            key,
            op.input,
        )
        .await?
    else {
        return Ok(None);
    };
    // Очередь берётся после доказательства и до строк исполнения и команд.
    let open: Option<bool> = sqlx::query_scalar(
        "select not closed from queue_state where conversation_id=$1 for update",
    )
    .bind(conversation)
    .fetch_optional(&mut **tx)
    .await?;
    if open != Some(true) {
        return Ok(None);
    }
    // Привязка чата берёт строку разговора, назначение команды — строку исполнения.
    let verified: Option<Uuid> = sqlx::query_scalar(
        "select id from conversations
          where id=$1 and owner_id=$2 and machine_id=$3 and harness=$4 and trashed_at is null
            and ($5::text is null or workdir=$5)
          for no key update",
    )
    .bind(conversation)
    .bind(scope.owner)
    .bind(scope.machine)
    .bind(&op.binding.harness)
    .bind(match command.kind.as_ref() {
        Some(Kind::GoNativeStart(body)) => body.start.as_ref().map(|start| start.workdir.as_str()),
        _ => None,
    })
    .fetch_optional(&mut **tx)
    .await?;
    if verified.is_none() {
        return Ok(None);
    }
    let state: Option<(String, Option<String>, bool)> = sqlx::query_as(
        "select e.state,e.native_conversation_id,e.fork_recipe is not null from executions e
          where e.id=$1 and e.conversation_id=$2 and e.generation=$3
          for no key update of e",
    )
    .bind(execution)
    .bind(conversation)
    .bind(generation)
    .fetch_optional(&mut **tx)
    .await?;
    let Some((state, resume_id, has_fork_recipe)) = state else {
        return Ok(None);
    };
    sqlx::query("select go_native_lock_execution_mode($1)")
        .bind(execution)
        .execute(&mut **tx)
        .await?;
    // Предикаты из других строк читаются заново после ожидания замков.
    let incompatible: bool = sqlx::query_scalar(
        "select exists(select 1 from go_chat_bindings where conversation_id=$1)
             or exists(select 1 from executions where conversation_id=$1 and generation>$3)
             or go_native_execution_conflicts($2)
             or exists(select 1 from commands where execution_id=$2 and kind='stop_execution'
                        and delivery_state<>'completed')",
    )
    .bind(conversation)
    .bind(execution)
    .bind(generation)
    .fetch_one(&mut **tx)
    .await?;
    if incompatible
        || !matches!(state.as_str(), "created" | "starting" | "running")
        || crate::rewinds::model_work_blocked(tx, execution).await?
    {
        return Ok(None);
    }
    // У повторного запуска и всех последующих операций выбор наследуется
    // только от исходной команды. Клиент не может передать новое согласие.
    let start = op.kind == "go_native_start";
    let inherited = if start && generation == 1 {
        None
    } else {
        let anchor: Option<Option<sqlx::types::Json<auto::Pin>>> = sqlx::query_scalar(
            "select provenance->'auto_selection' from go_native_reservations
              where conversation_id=$1 and execution_generation=$2 and start_anchor and owner_id=$3"
        ).bind(conversation).bind(if start {generation-1}else{generation}).bind(scope.owner)
        .fetch_optional(&mut **tx).await?;
        let Some(pin) = anchor else { return Ok(None) };
        pin
    };
    if initial.is_some()
        && (!start
            || generation != 1
            || initial.and_then(|p| p.delegation) != authority.columns().2)
    {
        return Ok(None);
    }
    let selection = initial.or(inherited.as_deref());
    if let Some(pin) = selection {
        if !pin
            .valid(
                tx,
                scope.owner,
                proof.approval.request_id,
                start && generation == 1,
            )
            .await?
            || !auto::available(tx, scope.owner, op.binding, Some(conversation)).await?
        {
            return Ok(None);
        }
        expected_minutes = pin.expected_minutes;
    }
    let binding = op.binding.encode_to_vec();
    let payload = json!({"native_command": STANDARD.encode(command.encode_to_vec())});
    let mut target = None;
    if let Some(Kind::GoNativeSteer(body)) = command.kind.as_ref() {
        let Some(steer) = &body.steer else {
            return Ok(None);
        };
        if state != "running" {
            return Ok(None);
        }
        target = steer_target(tx, &proof, execution, op.binding, steer).await?;
        let Some(target_id) = target else {
            return Ok(None);
        };
        if !stored_authority_matches(tx, scope.owner, target_id, authority).await? {
            return Ok(None);
        }
    }
    let exact: Option<bool> = sqlx::query_scalar(
        "select r.command_id=$1 and c.kind=$2 and c.payload=$3 and c.dispatch_attempt=$4
                and r.conversation_id=$5 and r.execution_id=$6 and r.execution_generation=$7
                and r.machine_id=$8 and r.binding=$9 and r.activation_epoch=$10
                and r.confirmation_id=$11 and r.target_command_id is not distinct from $14
                and r.provenance->'auto_selection' is not distinct from $15
           from go_native_reservations r join commands c on c.id=r.command_id
          where r.owner_id=$12 and r.operation_id=$13",
    )
    .bind(command_id)
    .bind(op.kind)
    .bind(&payload)
    .bind(command.dispatch_attempt as i32)
    .bind(conversation)
    .bind(execution)
    .bind(generation)
    .bind(scope.machine)
    .bind(&binding)
    .bind(proof.activation_epoch)
    .bind(proof.confirmation_id)
    .bind(scope.owner)
    .bind(operation_id)
    .bind(target)
    .bind(selection.map(sqlx::types::Json))
    .fetch_optional(&mut **tx)
    .await?;

    let billing = match proof.measurement {
        ExecutionMeasurement::Free => TurnBilling::Free,
        ExecutionMeasurement::Paid(_) => TurnBilling::Paid,
    };
    let pair = QuotaPair::new("opencode", &op.binding.usage_source)
        .map_err(|_| TurnAssignmentError::Invalid("invalid native reservation pair"))?;
    if let Some(exact) = exact {
        if !exact || !stored_authority_matches(tx, scope.owner, command_id, authority).await? {
            return Ok(None);
        }
        let assignment = quota_turns::turn_assignment_in_tx(tx, scope.owner, command_id).await?;
        if op.charges_turn() != assignment.is_some()
            || assignment.as_ref().is_some_and(|row| {
                row.state != TurnState::Assigned
                    || row.pair != pair
                    || row.billing != billing
                    || row.conversation_id != conversation
                    || row.harness != op.binding.harness
            })
        {
            return Ok(None);
        }
        return Ok(Some(Reservation {
            command_id,
            assignment,
        }));
    }

    if op.kind == "go_native_input" && super::compact::in_flight(tx, execution, None).await? {
        return Ok(None);
    }

    if let Some(Kind::GoNativeStart(body)) = command.kind.as_ref() {
        let Some(body) = &body.start else {
            return Ok(None);
        };
        // Идентификатор после запуска обновляется журналом. Для повтора выше
        // источником намерения остаётся неизменяемое тело первой команды.
        if state != "created"
            || body.native_conversation_id != resume_id.as_deref().unwrap_or("")
            || has_fork_recipe
            || body.fork_recipe.is_some()
            || !body.fork_from_native.is_empty()
            || body.fork_at
        {
            return Ok(None);
        }
    } else {
        let anchor: Option<Vec<u8>> = sqlx::query_scalar(
            "select s.binding from go_native_reservations s
              where s.execution_id=$1 and s.start_anchor and s.activation_epoch=$2 and s.confirmation_id=$3
                and s.authority_actor is not null
                and not exists (
                    select 1 from go_native_reservations p join commands c on c.id=p.command_id
                     where p.execution_id=s.execution_id and p.binding<>s.binding
                       and c.kind='go_native_input'
                )",
        )
        .bind(execution)
        .bind(proof.activation_epoch)
        .bind(proof.confirmation_id)
        .fetch_optional(&mut **tx)
        .await?;
        // После первого запроса на смену модель неоднозначна до доверенного
        // подтверждения эффективной привязки, которое вводится при выдаче.
        let Some(anchor) =
            anchor.and_then(|body| GoNativeExecutionBinding::decode(body.as_slice()).ok())
        else {
            return Ok(None);
        };
        let matching = if op.kind == "go_native_input" {
            valid_native_input_switch(&anchor, op.binding, op.model)
        } else {
            valid_native_fixed_operation(&anchor, op.binding)
        };
        if !matching {
            return Ok(None);
        }
    }
    if target.is_none()
        && let Some(input) = op.input
    {
        let exists: bool = sqlx::query_scalar("select exists (select 1 from inputs where id=$1)")
            .bind(input)
            .fetch_one(&mut **tx)
            .await?;
        if exists {
            return Ok(None);
        }
    }
    if !start || initial.is_some() {
        proof = match check_proved_operation_in_tx(
            tx,
            control,
            op.binding,
            proof,
            PaidProjection::NewTurn,
            expected_minutes,
            selection.map(|_| limits),
        )
        .await?
        {
            NewOperationDecision::Free(proof) | NewOperationDecision::Paid { proof, .. } => proof,
            NewOperationDecision::Denied(_) => return Ok(None),
        };
    }
    let measurement = match &proof.measurement {
        ExecutionMeasurement::Free => None,
        ExecutionMeasurement::Paid(sample) => Some(json!({
            "attempt": sample.attempt, "connection_id": sample.connection_id,
            "hub_started_at": sample.hub_started_at, "hub_received_at": sample.hub_received_at,
            "worker_fetched_at": sample.worker_fetched_at,
            "completion_boundary": sample.completion_boundary,
        })),
    };
    let mut provenance = json!({
        "control": scope.control, "incarnation": control.incarnation(),
        "attempt_floor": proof.approval.attempt_floor,
        "checked_at": proof.checked_at, "measurement": measurement,
    });
    if let Some(pin) = selection {
        provenance["auto_selection"] = json!(pin);
    }
    let (actor, initiator, grant_id) = authority.columns();
    let mut write = tx.begin().await?; // db::begin: savepoint
    let result: Result<_, ReservationError> = async {
        let inserted = sqlx::query(
            "insert into commands (id,machine_id,conversation_id,execution_id,execution_generation,
                                   kind,payload,target_command_id,delivery_state,dispatch_attempt)
             select $1,$2,$3,$4,$5,$6,$7,$8,'native_reserved',$9
              where not exists (select 1 from commands where id=$1)
             on conflict (id) do nothing",
        )
        .bind(command_id)
        .bind(scope.machine)
        .bind(conversation)
        .bind(execution)
        .bind(generation)
        .bind(op.kind)
        .bind(payload)
        .bind(target)
        .bind(command.dispatch_attempt as i32)
        .execute(&mut *write)
        .await?;
        if inserted.rows_affected() != 1 {
            return Ok(None);
        }
        let inserted = sqlx::query(
            "insert into go_native_reservations
               (command_id,owner_id,operation_id,conversation_id,execution_id,execution_generation,
                machine_id,harness,binding,activation_epoch,confirmation_id,provenance,
                start_anchor,input_id,target_command_id,running_command_id,
                authority_actor,authority_initiator,authority_origin,authority_selection,authority_grant_id)
             values ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$13,$14,$15,$16,
                     $17,$18,$20,$21,$19)
             on conflict do nothing",
        )
        .bind(command_id)
        .bind(scope.owner)
        .bind(operation_id)
        .bind(conversation)
        .bind(execution)
        .bind(generation)
        .bind(scope.machine)
        .bind(&op.binding.harness)
        .bind(binding)
        .bind(proof.activation_epoch)
        .bind(proof.confirmation_id)
        .bind(provenance)
        .bind(start)
        .bind(op.input)
        .bind(target)
        .bind(op.running)
        .bind(actor)
        .bind(initiator)
        .bind(grant_id)
        .bind(authority.origin())
        .bind(if selection.is_some() {"auto"} else {"explicit"})
        .execute(&mut *write)
        .await?;
        if inserted.rows_affected() != 1 {
            return Ok(None);
        }
        let assignment = if op.charges_turn() {
            let Some(source) = registration_source_in_tx(
                &mut write, registry, &proof, op.binding, limits,
            ).await? else {
                return Ok(None);
            };
            let outcome = quota_turns::register_turn_with_source_in_tx(
                &mut write,
                &TurnRegistration {
                    turn_id: command_id,
                    owner_id: scope.owner,
                    conversation_id: conversation,
                    harness: op.binding.harness.clone(),
                    pair,
                    billing,
                },
                proof.checked_at,
                source,
            )
            .await?;
            Some(match outcome {
                TurnRegistrationOutcome::Created(assignment) => assignment,
                TurnRegistrationOutcome::Replayed(_) => return Ok(None),
            })
        } else {
            None
        };
        Ok(Some(Reservation {
            command_id,
            assignment,
        }))
    }
    .await;
    if matches!(result, Ok(Some(_))) {
        write.commit().await?;
    } else {
        write.rollback().await?;
    }
    result
}
