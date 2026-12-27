use super::*;
use crate::go_native_approval::journal::{
    applied_history::{AppliedHistory, AppliedHistoryRequest, applied_history_in_tx},
    protect_launch_journals,
};

/// Замки остаются у вызывающего до фиксации результата. Курсоры читаются
/// без замка: аутентифицированный приём уже исключён замком реквизита.
pub(crate) async fn lock_original_scope(
    tx: &mut Transaction<'_, Postgres>,
    scope: NativeCommandScope,
    credential: &[u8],
) -> Result<bool, sqlx::Error> {
    crate::conversations::lock_owner(tx, scope.owner).await?;
    if !crate::go_native_approval::lock_machine_in_tx(tx, scope.owner, scope.machine).await? {
        return Ok(false);
    }
    let active = sqlx::query(
        "select machine_id from machine_credentials
          where machine_id=$1 and token_sha256=$2 and revoked_at is null
          for no key update nowait",
    )
    .bind(scope.machine)
    .bind(credential)
    .fetch_optional(&mut **tx)
    .await?;
    Ok(active.is_some())
}

#[derive(Clone, Copy)]
pub(crate) struct ObservationCuts {
    pub(crate) cj: u64,
    pub(crate) sj_minimum: u64,
    pub(crate) sj: Option<u64>,
    pub(crate) stored: bool,
}

pub(crate) enum HistoryDecision {
    Refused,
    Backlog,
    Covered(AppliedHistory),
}

pub(crate) async fn fenced_history_in_tx(
    tx: &mut Transaction<'_, Postgres>,
    control: ExecutionControl,
    binding: &NativeInputGrantBinding,
    probe: GrantProbe,
    cuts: ObservationCuts,
) -> Result<HistoryDecision, NativeInputError> {
    use HistoryDecision::*;
    let (Some(launch), Some(command)) = (
        binding.launch,
        binding
            .decode_command()
            .filter(|_| probe.proof && binding.valid()),
    ) else {
        return Ok(Refused);
    };
    let Some(Kind::GoNativeInput(input)) = &command.kind else {
        return Ok(Refused);
    };
    let Some(effective) = input.binding.as_ref() else {
        return Ok(Refused);
    };
    let scope = control.scope();

    // Назначение уже существует. Замки счётчиков не нужны: здесь нет
    // измерения, допуска по квоте, или записи в учёт.
    let queue: Option<LockedQueue> =
        sqlx::query_as("select * from queue_state where conversation_id=$1 for update")
            .bind(binding.conversation)
            .fetch_optional(&mut **tx)
            .await?;
    let Some(queue) =
        queue.filter(|q| !q.closed && q.pause_reasons.0.is_empty() && q.hold_reasons.0.is_empty())
    else {
        return Ok(Refused);
    };
    let attempt = i32::try_from(binding.attempt).unwrap_or(-1);
    if queue.slot()?
        != (RunSlot::Dispatching {
            input_id: binding.input_id,
            attempt,
        })
    {
        return Ok(Refused);
    }
    let owned: Option<Uuid> = sqlx::query_scalar(
        "select id from conversations where id=$1 and owner_id=$2 and machine_id=$3
          and harness=$4 and model=$5 and trashed_at is null and pending_settings='{}'::jsonb
          for no key update",
    )
    .bind(binding.conversation)
    .bind(scope.owner)
    .bind(scope.machine)
    .bind(&effective.harness)
    .bind(&effective.model)
    .fetch_optional(&mut **tx)
    .await?;
    if owned.is_none() {
        return Ok(Refused);
    }
    let generation = i64::try_from(binding.execution_generation).unwrap_or(-1);
    let running: Option<Uuid> = sqlx::query_scalar(
        "select id from executions where id=$1 and conversation_id=$2 and generation=$3
          and state='running' and coalesce(phase,'') not in ('awaiting_permission','awaiting_answer')
          and outcome is null and retired_reason is null
          and not hibernate_requested and not fresh_fork
          and not owner_stop_requested and owner_stop_input_seq is null for no key update",
    )
    .bind(binding.execution)
    .bind(binding.conversation)
    .bind(generation)
    .fetch_optional(&mut **tx)
    .await?;
    if running.is_none()
        || crate::guarded_copy::is_guarded_in_tx(tx, binding.conversation).await?
        || crate::rewinds::model_work_blocked(tx, binding.execution).await?
        || crate::rewinds::unresolved(tx, binding.conversation).await?
    {
        return Ok(Refused);
    }
    sqlx::query("select go_native_lock_execution_mode($1)")
        .bind(binding.execution)
        .execute(&mut **tx)
        .await?;
    let input_id: Option<Uuid> = sqlx::query_scalar(
        "select id from inputs where id=$1 and command_id=$2 and conversation_id=$3
          and owner_id=$4 for no key update",
    )
    .bind(binding.input_id)
    .bind(binding.command_id)
    .bind(binding.conversation)
    .bind(scope.owner)
    .fetch_optional(&mut **tx)
    .await?;
    if input_id.is_none() {
        return Ok(Refused);
    }
    let open_requests: i64 = sqlx::query_scalar(crate::requests::LIVE_OPEN_REQUESTS)
        .bind(binding.conversation)
        .fetch_one(&mut **tx)
        .await?;
    if open_requests != 0 {
        return Ok(Refused);
    }
    let assigned: Option<Uuid> = sqlx::query_scalar(
        "select a.turn_id from quota_turn_assignments a
           join go_native_reservations r on r.command_id=a.turn_id
           join go_native_reservations s on s.command_id=$9
           join quota_pair_lifecycle lifecycle on lifecycle.owner_id=r.owner_id
                and lifecycle.provider=a.subscription and lifecycle.account=a.account
           join go_native_owner_approvals approval on approval.request_id::text=$11
                and approval.owner_id=r.owner_id and approval.machine_id=r.machine_id
                and approval.harness=r.harness and approval.restore_generation=$10
           join go_native_pair_generations pair on pair.owner_id=r.owner_id
                and pair.machine_id=r.machine_id and pair.harness=r.harness
                and pair.profile_name=approval.profile_name
          where a.turn_id=$1 and a.owner_id=$2 and a.conversation_id=$3 and a.harness=$4
            and a.subscription='opencode' and a.account=$5 and a.billing='paid'
            and a.state='assigned' and a.transmission_started_at is null
            and a.completion_seq is null and a.completed_at is null and a.cancelled_at is null
            and a.completion_machine_id=r.machine_id
            and a.completion_profile_id::text=$6 and a.completion_binding_revision::text=$7
            and a.completion_account_revision=$8 and a.completion_activation_epoch=r.activation_epoch
            and a.completion_restore_generation=$10
            and s.start_anchor and s.owner_id=r.owner_id and s.machine_id=r.machine_id
            and s.conversation_id=r.conversation_id and s.execution_generation=r.execution_generation
            and s.authority_actor='owner' and s.activation_epoch=r.activation_epoch
            and s.confirmation_id=r.confirmation_id
            and lifecycle.mode='named' and lifecycle.polling_machine_id=r.machine_id
            and lifecycle.activation_epoch=r.activation_epoch and lifecycle.confirmation_id=r.confirmation_id
            and approval.state='active' and pair.state='ready'
            and approval.pair_generation=$12 and pair.generation=$12
            and pair.restore_generation=$10
            and not exists (
                select 1 from go_native_reservations other
                join go_native_transfer_intents i on i.command_id=other.command_id
                left join quota_turn_assignments peer on peer.turn_id=other.command_id
                where other.execution_id=r.execution_id and not other.start_anchor
                  and other.command_id<>r.command_id
                  and (peer.turn_id is null or peer.state not in ('completed','cancelled'))
            )
          for no key update of a",
    )
    .bind(binding.command_id)
    .bind(scope.owner)
    .bind(binding.conversation)
    .bind(&effective.harness)
    .bind(&effective.usage_source)
    .bind(&effective.source_profile_id)
    .bind(&effective.source_binding_revision)
    .bind(effective.account_revision)
    .bind(launch.start)
    .bind(scope.restore)
    .bind(&effective.approval_request_id)
    .bind(effective.pair_generation)
    .fetch_optional(&mut **tx)
    .await?;
    if assigned.is_none()
        || !protect_launch_journals(tx, launch.start).await?
        || launch_in_tx(tx, launch.start, binding.scope).await? != Some(launch)
    {
        return Ok(Refused);
    }

    let (Ok(cj_through), Ok(sj_through)) = (
        i64::try_from(cuts.cj),
        i64::try_from(cuts.sj.unwrap_or(cuts.sj_minimum)),
    ) else {
        return Ok(Refused);
    };
    // Отстающий префикс может догнать разрез, но никогда не заменяет
    // проверку истории. Замки будут сняты перед следующим ожиданием.
    let lagging: bool = sqlx::query_scalar(
        "select exists(select 1 from journal_cursors where machine_id=$1 and not closed
            and not discarded and ((journal_id=$2 and committed_seq<$3)
                or (journal_id=$4 and committed_seq<$5)))",
    )
    .bind(scope.machine)
    .bind(launch.cj)
    .bind(cj_through)
    .bind(launch.sj)
    .bind(sj_through)
    .fetch_one(&mut **tx)
    .await?;
    if lagging {
        return Ok(Backlog);
    }
    let key = OperationKey {
        conversation: binding.conversation,
        operation_id: binding.operation,
        command: &command,
    };
    let grant = GrantCheck {
        binding,
        probe,
        purpose: ProbeUse::Observe {
            stored: cuts.stored,
        },
    };
    if !grant
        .verify(tx, control, key, NativeIssueOutcome::AlreadyIssued)
        .await?
    {
        return Ok(Refused);
    }

    let history = applied_history_in_tx(
        tx,
        AppliedHistoryRequest {
            scope,
            key,
            issuance: probe.issuance_id,
            start: launch.start,
            cj: launch.cj,
            cj_through: cuts.cj,
            sj: launch.sj,
            sj_hello_bound: cuts.sj_minimum,
            sj_through: cuts.sj,
        },
    )
    .await?;
    let Some(history) = history.filter(|history| cuts.stored == history.stored_seq.is_some())
    else {
        return Ok(Refused);
    };
    Ok(Covered(history))
}
