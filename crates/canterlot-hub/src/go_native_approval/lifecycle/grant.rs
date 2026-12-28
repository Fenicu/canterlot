//! Допуск одного сохранённого нативного ввода:
//! проба только допустимого головного ввода, единственная выдача по билету и
//! повторная проверка перед постановкой в приватную очередь и перед отправкой.
//!
//! Граница решения о попытке — перевод билета в Attempted под замками транзакции
//! проверки перед выдачей. Отмена, Stop или замена области, зафиксированные до
//! этой границы, не пропускают кадр; уже выданный кадр отозвать нельзя, и
//! разрыв соединения с PostgreSQL после границы не доказывает неотправку.
//! Исходная неопределённость и плата сохраняются: автоматической повторной
//! выдачи или возврата нет, гарантий удалённого ограждения воркера нет.

use super::*;
use crate::session::{NativeCommandScope, native_readiness::ReadyReadinessTicket};
use canterlot_proto::go_native_input_readiness::valid_control_delivery;
use canterlot_proto::worker::v1::GoNativeInputDelivery;
use tokio::time::Instant;

// Нижние границы относятся к установленному запуску, а не к моменту Ready.
#[derive(Clone, Copy, Debug, PartialEq, Eq, sqlx::FromRow)]
pub(crate) struct Launch {
    pub(crate) start: Uuid,
    issuance_id: Uuid,
    pub(crate) same_control: bool,
    pub(crate) cj: Uuid,
    pub(crate) stored: i64,
    pub(crate) sj: Uuid,
    pub(crate) running: i64,
}

async fn launch_in_tx(
    tx: &mut Transaction<'_, Postgres>,
    start: Uuid,
    scope: NativeCommandScope,
) -> Result<Option<Launch>, sqlx::Error> {
    // Вызывается после established_in_tx под замком очереди. Для нового
    // журнала важна также связь намерения Start с исходным Control.
    sqlx::query_as(
        "select c.command_id as start,c.journal_id as cj,c.seq as stored,
                s.journal_id as sj,s.seq as running,i.issuance_id,
                (i.connection_id=$2 and i.control_incarnation=$3
                 and i.report_generation::text=$4) as same_control
           from go_native_journal_facts c join go_native_journal_facts s using(command_id)
           join go_native_transfer_intents i using(command_id)
          where c.command_id=$1 and c.fact='stored' and s.fact='running'
            and c.journal_id<>s.journal_id and c.seq>0 and s.seq>0",
    )
    .bind(start)
    .bind(scope.connection)
    .bind(scope.incarnation)
    .bind(scope.report_generation.to_string())
    .fetch_optional(&mut **tx)
    .await
}

/// Точная сохранённая личность ввода, с которой связывается билет готовности.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct NativeInputGrantBinding {
    pub(crate) launch: Option<Launch>,
    pub(crate) scope: NativeCommandScope,
    pub(crate) conversation: Uuid,
    pub(crate) operation: Uuid,
    pub(crate) execution: Uuid,
    pub(crate) execution_generation: u64,
    pub(crate) command_id: Uuid,
    pub(crate) input_id: Uuid,
    pub(crate) attempt: u32,
    pub(crate) command_bytes: Vec<u8>,
}

impl NativeInputGrantBinding {
    pub(crate) fn decode_command(&self) -> Option<Command> {
        Command::decode(self.command_bytes.as_slice()).ok()
    }

    pub(crate) fn valid(&self) -> bool {
        valid_grant_binding(self)
    }
}

fn control_scope(control: ExecutionControl) -> NativeCommandScope {
    let scope = control.scope();
    NativeCommandScope {
        owner: scope.owner,
        machine: scope.machine,
        connection: scope.control,
        restore: scope.restore,
        incarnation: control.incarnation(),
        report_generation: control.report_generation,
    }
}

fn valid_grant_binding(binding: &NativeInputGrantBinding) -> bool {
    let Some(command) = binding.decode_command().filter(valid_command) else {
        return false;
    };
    let Some(Kind::GoNativeInput(body)) = command.kind.as_ref() else {
        return false;
    };
    let Some(binding_in_command) = body.binding.as_ref().filter(|value| valid_binding(value))
    else {
        return false;
    };
    let Some(input) = body.input.as_ref() else {
        return false;
    };
    !binding.scope.owner.is_nil()
        && !binding.scope.machine.is_nil()
        && !binding.scope.connection.is_nil()
        && !binding.scope.restore.is_nil()
        && !binding.scope.incarnation.is_nil()
        && !binding.conversation.is_nil()
        && !binding.operation.is_nil()
        && !binding.execution.is_nil()
        && !binding.command_id.is_nil()
        && !binding.input_id.is_nil()
        && binding.execution_generation > 0
        && binding.attempt > 0
        && i32::try_from(binding.attempt).is_ok()
        && command.command_id == binding.command_id.to_string()
        && command.execution_id == binding.execution.to_string()
        && command.execution_generation == binding.execution_generation
        && command.dispatch_attempt == binding.attempt
        && input.input_id == binding.input_id.to_string()
        && input.conversation_id == binding.conversation.to_string()
        && input.settings.is_none()
        && input.merge_branches.is_empty()
        && !input.content.is_empty()
        && input.content.iter().all(|block| match &block.block {
            Some(canterlot_proto::worker::v1::content_block::Block::Text(text)) => {
                !text.text.is_empty()
            }
            _ => false,
        })
        && binding_in_command.target_machine_id == binding.scope.machine.to_string()
        && binding_in_command.restore_generation == binding.scope.restore.to_string()
        && command.encode_to_vec() == binding.command_bytes
}

fn key_matches_binding(key: OperationKey<'_>, binding: &NativeInputGrantBinding) -> bool {
    let Some(command) = binding.decode_command() else {
        return false;
    };
    key.conversation == binding.conversation
        && key.operation_id == binding.operation
        && key.command.command_id == binding.command_id.to_string()
        && key.command.execution_id == binding.execution.to_string()
        && key.command.execution_generation == binding.execution_generation
        && key.command.dispatch_attempt == binding.attempt
        && key.command.encode_to_vec() == binding.command_bytes
        && command.encode_to_vec() == binding.command_bytes
}

async fn issuance_available_in_tx(
    tx: &mut Transaction<'_, Postgres>,
    command_id: Uuid,
    issuance_id: Uuid,
) -> Result<bool, sqlx::Error> {
    if issuance_id.is_nil() {
        return Ok(false);
    }
    let collision: bool = sqlx::query_scalar(
        "select exists(select 1 from go_native_transfer_intents
          where issuance_id=$1 and command_id<>$2)",
    )
    .bind(issuance_id)
    .bind(command_id)
    .fetch_one(&mut **tx)
    .await?;
    Ok(!collision)
}

#[derive(sqlx::FromRow)]
struct StoredGrantRow {
    kind: String,
    delivery_state: String,
    machine_id: Uuid,
    conversation_id: Uuid,
    execution_id: Option<Uuid>,
    execution_generation: i64,
    dispatch_attempt: i32,
    native_payload: Option<String>,
    exact_payload: bool,
    owner_id: Uuid,
    operation_id: Uuid,
    r_conversation_id: Uuid,
    r_execution_id: Uuid,
    r_execution_generation: i64,
    r_machine_id: Uuid,
    harness: String,
    binding: Vec<u8>,
    start_anchor: bool,
    input_id: Option<Uuid>,
    target_command_id: Option<Uuid>,
    running_command_id: Option<Uuid>,
    authority_actor: Option<String>,
    authority_initiator: Option<Uuid>,
    authority_origin: Option<String>,
    authority_selection: Option<String>,
    authority_grant_id: Option<Uuid>,
}

type StoredInputRow = (
    String,
    bool,
    bool,
    bool,
    bool,
    bool,
    bool,
    Json<serde_json::Value>,
    bool,
    bool,
);

async fn verify_grant_identity_in_tx(
    tx: &mut Transaction<'_, Postgres>,
    control: ExecutionControl,
    key: OperationKey<'_>,
    binding: &NativeInputGrantBinding,
    issuance_id: Option<Uuid>,
    expected_scope: NativeCommandScope,
    expected_state: Option<&str>,
) -> Result<bool, NativeInputError> {
    let scope = control_scope(control);
    if scope != expected_scope
        || !valid_grant_binding(binding)
        || !key_matches_binding(key, binding)
        || issuance_id.is_some_and(|id| id.is_nil())
    {
        return Ok(false);
    }
    let Some(command) = binding.decode_command() else {
        return Ok(false);
    };
    let Some(Kind::GoNativeInput(body)) = command.kind.as_ref() else {
        return Ok(false);
    };
    let Some(command_binding) = body.binding.as_ref() else {
        return Ok(false);
    };
    let expected_encoded = STANDARD.encode(&binding.command_bytes);
    let row: Option<StoredGrantRow> = sqlx::query_as(
        "select c.kind,c.delivery_state,c.machine_id,c.conversation_id,c.execution_id,
                c.execution_generation,c.dispatch_attempt,
                c.payload->>'native_command' as native_payload,
                c.payload = jsonb_build_object('native_command', c.payload->>'native_command')
                    as exact_payload,
                r.owner_id,r.operation_id,r.conversation_id as r_conversation_id,
                r.execution_id as r_execution_id,
                r.execution_generation as r_execution_generation,
                r.machine_id as r_machine_id,r.harness,r.binding,r.start_anchor,r.input_id,
                r.target_command_id,r.running_command_id,r.authority_actor,
                r.authority_initiator,r.authority_origin,r.authority_selection,
                r.authority_grant_id
           from commands c join go_native_reservations r on r.command_id=c.id
          where c.id=$1 and r.owner_id=$2
            and exists(select 1 from go_native_reservations s where s.execution_id=r.execution_id
                and s.start_anchor and s.authority_selection=r.authority_selection
                and s.provenance->'auto_selection' is not distinct from r.provenance->'auto_selection')
          for key share of c,r",
    )
    .bind(binding.command_id)
    .bind(scope.owner)
    .fetch_optional(&mut **tx)
    .await?;
    let Some(row) = row else {
        return Ok(false);
    };
    let generation = i64::try_from(binding.execution_generation).unwrap_or(-1);
    let attempt = i32::try_from(binding.attempt).unwrap_or(-1);
    let source_profile = command_binding.source_profile_id.parse::<Uuid>().ok();
    let Some(authority) = reserved_authority(tx, scope.owner, &command).await? else {
        return Ok(false);
    };
    let (actor, initiator, grant) = authority.columns();
    let exact_row = row.kind == "go_native_input"
        && row.delivery_state == "native_reserved"
        && row.machine_id == scope.machine
        && row.conversation_id == binding.conversation
        && row.execution_id == Some(binding.execution)
        && row.execution_generation == generation
        && row.dispatch_attempt == attempt
        && row.native_payload.as_deref() == Some(expected_encoded.as_str())
        && row.exact_payload
        && row.owner_id == scope.owner
        && row.operation_id == binding.operation
        && !row.operation_id.is_nil()
        && row.r_conversation_id == binding.conversation
        && row.r_execution_id == binding.execution
        && row.r_execution_generation == generation
        && row.r_machine_id == scope.machine
        && row.harness == command_binding.harness
        && row.binding == command_binding.encode_to_vec()
        && !row.start_anchor
        && row.input_id == Some(binding.input_id)
        && row.target_command_id.is_none()
        && row.running_command_id.is_none()
        && row.authority_actor.as_deref() == Some(actor)
        && row.authority_initiator == Some(initiator)
        && row.authority_origin.as_deref() == Some(authority.origin())
        && matches!(
            row.authority_selection.as_deref(),
            Some("explicit" | "auto")
        )
        && row.authority_grant_id == grant;
    if !exact_row {
        return Ok(false);
    }
    let intent: Option<(Uuid, i32, Uuid, Uuid, String, Uuid, Uuid)> = sqlx::query_as(
        "select issuance_id,dispatch_attempt,connection_id,control_incarnation,
                report_generation::text,restore_generation,source_profile_id
           from go_native_transfer_intents where command_id=$1",
    )
    .bind(binding.command_id)
    .fetch_optional(&mut **tx)
    .await?;
    let intent_matches = match issuance_id {
        Some(issuance_id) => {
            intent
                == Some((
                    issuance_id,
                    attempt,
                    scope.connection,
                    scope.incarnation,
                    scope.report_generation.to_string(),
                    scope.restore,
                    source_profile.unwrap_or_else(Uuid::nil),
                ))
        }
        None => intent.is_none(),
    };
    if !intent_matches {
        return Ok(false);
    }
    let input: Option<StoredInputRow> = sqlx::query_as(
        "select state,cancel_requested,service_note,owner_authored,direct_owner_input,
                    origin is null,retry_of is null,content,
                    transmitted_machine_ms is null,agent_confirmed_at is null
               from inputs
              where id=$1 and command_id=$2 and conversation_id=$3 and owner_id=$4",
    )
    .bind(binding.input_id)
    .bind(binding.command_id)
    .bind(binding.conversation)
    .bind(scope.owner)
    .fetch_optional(&mut **tx)
    .await?;
    let Some((
        state,
        cancel_requested,
        service_note,
        owner_authored,
        direct_owner_input,
        no_origin,
        no_retry,
        content,
        no_transmitted,
        no_confirmed,
    )) = input
    else {
        return Ok(false);
    };
    if expected_state.is_some_and(|expected| state != expected)
        || cancel_requested
        || service_note
        || owner_authored != is_owner(authority)
        || direct_owner_input != is_owner(authority)
        || no_origin != is_owner(authority)
        || !no_retry
        || !no_transmitted
        || !no_confirmed
        || !command_content_matches(&command, &content.0)
    {
        return Ok(false);
    }
    let attachments: bool =
        sqlx::query_scalar("select exists(select 1 from input_attachments where input_id=$1)")
            .bind(binding.input_id)
            .fetch_one(&mut **tx)
            .await?;
    Ok(!attachments)
}

async fn verify_dispatched_state_in_tx(
    tx: &mut Transaction<'_, Postgres>,
    control: ExecutionControl,
    binding: &NativeInputGrantBinding,
    stored: bool,
) -> Result<bool, sqlx::Error> {
    let scope = control_scope(control);
    let attempt = i32::try_from(binding.attempt).unwrap_or(-1);
    let slot: Option<(String, Option<Uuid>, Option<i32>)> = sqlx::query_as(
        "select run_slot,run_slot_input_id,run_slot_attempt
           from queue_state where conversation_id=$1",
    )
    .bind(binding.conversation)
    .fetch_optional(&mut **tx)
    .await?;
    if slot != Some(("dispatching".into(), Some(binding.input_id), Some(attempt))) {
        return Ok(false);
    }
    let input_state: Option<String> = sqlx::query_scalar("select state from inputs where id=$1")
        .bind(binding.input_id)
        .fetch_optional(&mut **tx)
        .await?;
    if input_state.as_deref() != Some(if stored { "on_machine" } else { "dispatched" }) {
        return Ok(false);
    }
    let pending_control: bool = sqlx::query_scalar(
        "select exists(select 1 from commands
          where target_command_id=$1 and kind in ('cancel_input','withdraw_input')
            and delivery_state<>'completed'
            and payload->>'target_dispatch_attempt'=$2)
          or exists(select 1 from commands
          where execution_id=$3 and kind='stop_execution'
            and delivery_state<>'completed')",
    )
    .bind(binding.command_id)
    .bind(attempt.to_string())
    .bind(binding.execution)
    .fetch_one(&mut **tx)
    .await?;
    if pending_control {
        return Ok(false);
    }
    let owner_stopped: bool =
        sqlx::query_scalar("select owner_stop_requested from executions where id=$1")
            .bind(binding.execution)
            .fetch_one(&mut **tx)
            .await?;
    if owner_stopped {
        return Ok(false);
    }
    let progressed: bool = sqlx::query_scalar(
        "select exists(select 1 from go_native_journal_facts where command_id=$1 and (not $2 or fact<>'stored'))
             or exists(select 1 from go_native_input_facts where command_id=$1)
             or exists(select 1 from runs where input_command_id=$1)",
    )
    .bind(binding.command_id)
    .bind(stored)
    .fetch_one(&mut **tx)
    .await?;
    if progressed {
        return Ok(false);
    }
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
               and a.state not in ('completed','cancelled')
        ) or exists(
            select 1 from go_native_reservations r
             where r.owner_id=$5 and r.operation_id=$6 and r.command_id<>$4
        )",
    )
    .bind(binding.conversation)
    .bind(binding.input_id)
    .bind(binding.execution)
    .bind(binding.command_id)
    .bind(scope.owner)
    .bind(binding.operation)
    .fetch_one(&mut **tx)
    .await?;
    Ok(!competing)
}

#[derive(Clone, Copy)]
pub(crate) struct GrantProbe {
    pub(crate) proof: bool,
    pub(crate) issuance_id: Uuid,
    pub(crate) request_id: Uuid,
}

#[derive(Clone, Copy)]
enum ProbeUse {
    Issue,
    Delivery,
    #[cfg(feature = "testkit")]
    Observe {
        stored: bool,
    },
}

pub(super) struct GrantCheck<'a> {
    binding: &'a NativeInputGrantBinding,
    probe: GrantProbe,
    purpose: ProbeUse,
}

impl GrantCheck<'_> {
    async fn materialize(
        self,
        tx: &mut Transaction<'_, Postgres>,
        registry: &Registry,
        control: ExecutionControl,
        key: OperationKey<'_>,
        limits: &LimitsConfig,
    ) -> Result<Option<(NativeIssueOutcome, Instant)>, NativeInputError> {
        let binding = self.binding;
        let issuance_id = self.probe.issuance_id;
        if !valid_grant_binding(binding)
            || !key_matches_binding(key, binding)
            || issuance_id.is_nil()
            || self.probe.request_id.is_nil()
            || self.probe.request_id == issuance_id
            || binding.scope != control_scope(control)
            || !issuance_available_in_tx(tx, binding.command_id, issuance_id).await?
        {
            return Ok(None);
        }
        materialize_with_deadline(tx, registry, control, key, issuance_id, limits, Some(self)).await
    }

    pub(super) async fn verify(
        self,
        tx: &mut Transaction<'_, Postgres>,
        control: ExecutionControl,
        key: OperationKey<'_>,
        outcome: NativeIssueOutcome,
    ) -> Result<bool, NativeInputError> {
        let binding = self.binding;
        let issuance_id = self.probe.issuance_id;
        match (self.purpose, outcome) {
            // Старое намерение остаётся диагностикой, даже если пробы у него нет.
            (ProbeUse::Issue, NativeIssueOutcome::AlreadyIssued) => {
                return verify_grant_identity_in_tx(
                    tx,
                    control,
                    key,
                    binding,
                    Some(issuance_id),
                    binding.scope,
                    None,
                )
                .await;
            }
            #[cfg(feature = "testkit")]
            (ProbeUse::Observe { .. }, NativeIssueOutcome::Issued) => return Ok(false),
            #[cfg(feature = "testkit")]
            (ProbeUse::Observe { .. }, NativeIssueOutcome::AlreadyIssued) => {}
            (ProbeUse::Delivery, NativeIssueOutcome::Issued) => return Ok(false),
            (ProbeUse::Issue, NativeIssueOutcome::Issued) => {
                // Готовность к вводу сама по себе не доказывает согласование сверки.
                let inserted = sqlx::query(
                    "insert into go_native_input_probes
                        (issuance_id,request_id,format_version,proof_version)
                     select $1,$2,1,$3
                      where not exists(select from go_native_transfer_intents where issuance_id=$2)
                        and not exists(select from go_native_input_probes where request_id=$1)
                     on conflict do nothing",
                )
                .bind(issuance_id)
                .bind(self.probe.request_id)
                .bind(self.probe.proof.then_some(1_i16))
                .execute(&mut **tx)
                .await?;
                if inserted.rows_affected() != 1 {
                    return Ok(false);
                }
            }
            (ProbeUse::Delivery, NativeIssueOutcome::AlreadyIssued) => {}
        }
        let stored = match self.purpose {
            #[cfg(feature = "testkit")]
            ProbeUse::Observe { stored } => stored,
            _ => false,
        };
        if !verify_grant_identity_in_tx(
            tx,
            control,
            key,
            binding,
            Some(issuance_id),
            binding.scope,
            Some(if stored { "on_machine" } else { "dispatched" }),
        )
        .await?
            || !verify_dispatched_state_in_tx(tx, control, binding, stored).await?
        {
            return Ok(false);
        }
        // Намерение уже сверено с командой, попыткой и областью. Удерживаем
        // точную связь до решения, в том числе при снятии кадра с очереди.
        let request: Option<Uuid> = sqlx::query_scalar(
            "select p.request_id from go_native_input_probes p
               join go_native_transfer_intents i using(issuance_id)
              where i.issuance_id=$1 and i.command_id=$2
                and p.format_version=1 and p.proof_version is not distinct from $3
              for share",
        )
        .bind(issuance_id)
        .bind(binding.command_id)
        .bind(self.probe.proof.then_some(1_i16))
        .fetch_optional(&mut **tx)
        .await?;
        Ok(request == Some(self.probe.request_id))
    }
}

/// Немутирующая предпроверка допустимого головного ввода под замками.
/// Использует те же общие ворота выдачи, но не пишет намерение, слот, ввод
/// или события. Проверка удерживает замки до завершения транзакции.
pub(crate) async fn load_persisted_input_probe_binding_in_tx(
    tx: &mut Transaction<'_, Postgres>,
    registry: &Registry,
    control: ExecutionControl,
    key: OperationKey<'_>,
    limits: &LimitsConfig,
) -> Result<Option<(NativeInputGrantBinding, Instant)>, NativeInputError> {
    let scope = control_scope(control);
    let command = key.command;
    let Some(Kind::GoNativeInput(body)) = command.kind.as_ref().filter(|_| valid_command(command))
    else {
        return Ok(None);
    };
    let Some(command_binding) = body.binding.as_ref().filter(|value| valid_binding(value)) else {
        return Ok(None);
    };
    let Some(input) = body.input.as_ref() else {
        return Ok(None);
    };
    let (Ok(command_id), Ok(execution), Ok(conversation), Ok(input_id)) = (
        command.command_id.parse::<Uuid>(),
        command.execution_id.parse::<Uuid>(),
        input.conversation_id.parse::<Uuid>(),
        input.input_id.parse::<Uuid>(),
    ) else {
        return Ok(None);
    };
    if conversation != key.conversation
        || key.operation_id.is_nil()
        || command_binding.target_machine_id != scope.machine.to_string()
        || command_binding.restore_generation != scope.restore.to_string()
        || input.settings.is_some()
        || !input.merge_branches.is_empty()
    {
        return Ok(None);
    }
    let mut binding = NativeInputGrantBinding {
        launch: None,
        scope,
        conversation,
        operation: key.operation_id,
        execution,
        execution_generation: command.execution_generation,
        command_id,
        input_id,
        attempt: command.dispatch_attempt,
        command_bytes: command.encode_to_vec(),
    };
    if !valid_grant_binding(&binding) || !key_matches_binding(key, &binding) {
        return Ok(None);
    }
    let Some((_, decision)) = read_gate_in_tx(
        tx,
        registry,
        control,
        key,
        &binding,
        Uuid::nil(),
        GatePurpose::Preflight,
        limits,
    )
    .await?
    else {
        return Ok(None);
    };
    if registry.proof_negotiated(scope) {
        binding.launch = launch_in_tx(tx, decision.start, scope).await?;
    }
    if !verify_grant_identity_in_tx(tx, control, key, &binding, None, scope, Some("queued")).await?
    {
        return Ok(None);
    }
    Ok(decision
        .confirm(tx, registry, control, key, limits)
        .await?
        .map(|deadline| (binding, deadline)))
}

#[allow(clippy::too_many_arguments)]
async fn read_gate_in_tx(
    tx: &mut Transaction<'_, Postgres>,
    registry: &Registry,
    control: ExecutionControl,
    key: OperationKey<'_>,
    binding: &NativeInputGrantBinding,
    issuance_id: Uuid,
    purpose: GatePurpose,
    limits: &LimitsConfig,
) -> Result<Option<(IssueGate, GrantDecision)>, NativeInputError> {
    let scope = control.scope();
    let command = key.command;
    let execution = binding.execution;
    let conversation = binding.conversation;
    let Some(Kind::GoNativeInput(body)) = command.kind.as_ref() else {
        return Ok(None);
    };
    let Some(command_binding) = body.binding.as_ref() else {
        return Ok(None);
    };
    let Some(proof) = prove_execution_in_tx(tx, registry, control, command_binding, limits).await?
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
        &command_binding.usage_source,
    )
    .await?;
    let mut queue: LockedQueue =
        sqlx::query_as("select * from queue_state where conversation_id=$1 for update")
            .bind(conversation)
            .fetch_optional(&mut **tx)
            .await?
            .ok_or(NativeInputError::Refused)?;
    if queue.closed {
        return Ok(None);
    }
    super::prepare_gates_in_tx(
        tx,
        registry,
        control,
        key,
        command,
        command_binding,
        execution,
        limits,
        &mut queue,
        issuance_id,
        purpose,
    )
    .await
}

// Не заходим в материализацию даже при исчезновении намерения. Блокировки
// держим только пока читаем состояние. Ожидание сети всегда вне транзакции.
#[cfg(feature = "testkit")]
pub(crate) async fn observation_in_tx(
    tx: &mut Transaction<'_, Postgres>,
    registry: &Registry,
    binding: &NativeInputGrantBinding,
    probe: GrantProbe,
    limits: &LimitsConfig,
) -> Result<Option<(Instant, Option<i64>)>, NativeInputError> {
    let scope = binding.scope;
    let Some(control) = ExecutionControl::capture(
        registry,
        crate::go_native_approval::Scope {
            owner: scope.owner,
            machine: scope.machine,
            control: scope.connection,
            restore: scope.restore,
        },
    )
    .filter(|c| control_scope(*c) == scope) else {
        return Ok(None);
    };
    let Some(command) = binding
        .decode_command()
        .filter(|_| probe.proof && binding.valid())
    else {
        return Ok(None);
    };
    let key = OperationKey {
        conversation: binding.conversation,
        operation_id: binding.operation,
        command: &command,
    };
    let Some((IssueGate::Already, decision)) = read_gate_in_tx(
        tx,
        registry,
        control,
        key,
        binding,
        probe.issuance_id,
        GatePurpose::Observe,
        limits,
    )
    .await?
    else {
        return Ok(None);
    };
    let Some(launch) = binding.launch else {
        return Ok(None);
    };
    if !matches!(decision.price, ReservedPrice::Paid(_)) {
        return Ok(None);
    }
    if launch_in_tx(tx, decision.start, scope).await? != Some(launch) {
        return Ok(None);
    }
    // Допустима только точная квитанция хранения этого ввода в исходном CJ.
    let stored: Option<i64> = sqlx::query_scalar(
        "select f.seq from go_native_journal_facts f join journal_cursors j using(journal_id)
          where f.command_id=$1 and f.fact='stored' and f.journal_id=$2 and f.seq>$3
            and j.committed_seq>=f.seq",
    )
    .bind(binding.command_id)
    .bind(launch.cj)
    .bind(launch.stored)
    .fetch_optional(&mut **tx)
    .await?;
    let grant = GrantCheck {
        binding,
        probe,
        purpose: ProbeUse::Observe {
            stored: stored.is_some(),
        },
    };
    if !grant
        .verify(tx, control, key, NativeIssueOutcome::AlreadyIssued)
        .await?
    {
        return Ok(None);
    }
    Ok(decision
        .confirm(tx, registry, control, key, limits)
        .await?
        .map(|deadline| (deadline, stored)))
}

/// Исходная выдача по билету: только новый Issued, без повтора и без
/// самостоятельной выдачи из AlreadyIssued. Вызывающий фиксирует транзакцию
/// после окончательной проверки билета.
pub(crate) async fn issue_native_input_grant_in_tx(
    tx: &mut Transaction<'_, Postgres>,
    registry: &Registry,
    control: ExecutionControl,
    key: OperationKey<'_>,
    binding: &NativeInputGrantBinding,
    ticket: &ReadyReadinessTicket,
    limits: &LimitsConfig,
) -> Result<Option<(NativeIssueOutcome, Instant)>, NativeInputError> {
    let Some(probe) = ticket.persisted_probe(binding) else {
        return Ok(None);
    };
    let grant = GrantCheck {
        binding,
        probe,
        purpose: ProbeUse::Issue,
    };
    grant.materialize(tx, registry, control, key, limits).await
}

/// Повторная полная проверка перед единственной постановкой в приватную
/// очередь. AlreadyIssued сам по себе не годен: проверяются удержанный слот
/// выдачи, отсутствие отмены, Stop, паузы, фактов и конфликтующей работы.
pub(crate) async fn validate_native_input_grant_enqueue_in_tx(
    tx: &mut Transaction<'_, Postgres>,
    registry: &Registry,
    control: ExecutionControl,
    key: OperationKey<'_>,
    binding: &NativeInputGrantBinding,
    probe: GrantProbe,
    limits: &LimitsConfig,
) -> Result<Option<Instant>, NativeInputError> {
    let grant = GrantCheck {
        binding,
        probe,
        purpose: ProbeUse::Delivery,
    };
    let outcome = grant
        .materialize(tx, registry, control, key, limits)
        .await?;
    let Some((NativeIssueOutcome::AlreadyIssued, deadline)) = outcome else {
        return Ok(None);
    };
    Ok(Some(deadline))
}

/// Окончательная проверка приватного кадра перед единственным решением о
/// попытке. Ничего не пишет; вызывающий держит замки до attempt_delivery.
pub(crate) async fn validate_native_input_dequeue_in_tx(
    tx: &mut Transaction<'_, Postgres>,
    registry: &Registry,
    control: ExecutionControl,
    delivery: &GoNativeInputDelivery,
    limits: &LimitsConfig,
) -> Result<Option<Instant>, NativeInputError> {
    if !valid_control_delivery(delivery) {
        return Ok(None);
    }
    let Some((binding, probe)) = registry.queued_grant(control_scope(control), delivery) else {
        return Ok(None);
    };
    let key = OperationKey {
        conversation: binding.conversation,
        operation_id: binding.operation,
        command: delivery.command.as_ref().expect("validated delivery"),
    };
    validate_native_input_grant_enqueue_in_tx(tx, registry, control, key, &binding, probe, limits)
        .await
}

/// Узнать, относится ли кадр к сохранённой нативной команде. Нужен только
/// для того, чтобы низкоуровневый транспортный тестовый канал не мог доставить
/// сохранённый ввод в обход интегрированного потребителя.
#[cfg(any(test, feature = "testkit"))]
pub(crate) async fn delivery_command_is_persisted(
    pool: &sqlx::PgPool,
    delivery: &GoNativeInputDelivery,
) -> Result<bool, sqlx::Error> {
    let Some(command) = delivery.command.as_ref() else {
        return Ok(false);
    };
    let Ok(command_id) = Uuid::parse_str(&command.command_id) else {
        return Ok(false);
    };
    let approval_request = command
        .kind
        .as_ref()
        .and_then(|kind| match kind {
            Kind::GoNativeInput(body) => body
                .binding
                .as_ref()
                .and_then(|binding| binding.approval_request_id.parse::<Uuid>().ok()),
            _ => None,
        })
        .filter(|id| !id.is_nil());
    sqlx::query_scalar(
        "select exists(select 1 from go_native_reservations r
          join commands c on c.id=r.command_id
         where c.id=$1 and c.kind='go_native_input')
           or ($2::uuid is not null and exists(
                select 1 from go_native_owner_approvals where request_id=$2))",
    )
    .bind(command_id)
    .bind(approval_request)
    .fetch_one(pool)
    .await
}

#[cfg(feature = "testkit")]
pub(crate) mod observation_history;
