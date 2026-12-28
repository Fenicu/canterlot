//! Только явное продолжение владельцем после подтверждённой остановки.
//! Право на старую выдачу не переносится на новое соединение.
use super::*;
use crate::{
    delivery::{LockedQueue, control},
    go_native_approval::{journal, lifecycle, reservation},
    model::{HoldReason, PauseReason, RunSlot},
};

pub(in crate::go_native_approval) struct Previous {
    pub(super) conversation: Uuid,
    pub(super) native: String,
    generation: i64,
    start: StartExecution,
    binding: GoNativeExecutionBinding,
    continue_queue: bool,
}

pub(crate) async fn reserve_resume_in_tx(
    tx: &mut Transaction<'_, Postgres>,
    registry: &Registry,
    owner: Uuid,
    restore: Uuid,
    conversation: Uuid,
    continue_queue: bool,
    limits: &LimitsConfig,
) -> Result<Option<NativeStartTicket>, NativeStartError> {
    // Выбор только последнего поколения. Отсутствие подтверждения не разрешает
    // искать более старый запуск или создавать новую беседу.
    let row: Option<(Uuid, Uuid, i64, String)> = sqlx::query_as(
        "select c.machine_id,e.id,e.generation,e.native_conversation_id
           from conversations c join executions e on e.conversation_id=c.id
          where c.id=$1 and c.owner_id=$2 and c.trashed_at is null
            and e.state='stopped' and e.outcome='user_stop' and e.owner_stop_requested
            and nullif(e.native_conversation_id,'') is not null
            and not exists(select 1 from executions n where n.conversation_id=c.id and n.generation>e.generation)",
    )
    .bind(conversation)
    .bind(owner)
    .fetch_optional(&mut **tx)
    .await?;
    let Some((machine, execution, generation, native)) = row else {
        return Ok(None);
    };
    let Some(connection) = registry.connection_id(machine) else {
        return Ok(None);
    };
    let scope = Scope {
        owner,
        machine,
        control: connection,
        restore,
    };
    let Some(control) = ExecutionControl::capture(registry, scope) else {
        return Ok(None);
    };
    let Some((operation_id, command)) =
        lifecycle::load_start_launch_in_tx(tx, owner, machine, conversation, execution).await?
    else {
        return Ok(None);
    };
    let Some(binding) = lifecycle::start_binding(&command) else {
        return Ok(None);
    };
    let key = OperationKey {
        conversation,
        operation_id,
        command: &command,
    };
    // Повторно сверяем в том числе эпоху активации и решение о привязке
    // источника. Старый снимок цены или замер не заменяет текущий.
    if command.execution_id != execution.to_string()
        || command.execution_generation != generation as u64
        || !reservation::revalidate_authority_in_tx(tx, registry, control, key, limits).await?
    {
        return Ok(None);
    }
    conversations::session_machine(tx, owner, machine).await?;
    let Some(Kind::GoNativeStart(GoNativeStart {
        start: Some(start), ..
    })) = command.kind
    else {
        return Ok(None);
    };
    if (generation == 1) != start.native_conversation_id.is_empty()
        || (generation > 1 && start.native_conversation_id != native)
        || start.permission_mode.is_empty()
    {
        return Ok(None);
    }
    let previous = Previous {
        conversation,
        generation,
        native,
        start,
        binding,
        continue_queue,
    };
    let binding = &previous.binding;
    let request = NativeStartRequest {
        scope,
        operation_id: Uuid::now_v7(),
        approval_request_id: binding
            .approval_request_id
            .parse()
            .map_err(|_| sqlx::Error::Protocol("invalid native approval".into()))?,
        profile: &binding.profile_name,
        harness: &binding.harness,
        model: &binding.model,
        effort: &previous.start.effort,
        permission_mode: &previous.start.permission_mode,
        workdir: &previous.start.workdir,
    };
    reserve_start_in_tx(
        tx,
        registry,
        control,
        &request,
        StartOrigin::Resume(&previous),
        limits,
    )
    .await
}

impl Previous {
    pub(super) async fn prepare(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        binding: &GoNativeExecutionBinding,
        control: ExecutionControl,
        operation: Uuid,
    ) -> Result<bool, sqlx::Error> {
        let scope = control.scope();
        if binding != &self.binding
            || !settled(
                tx,
                self.conversation,
                self.generation,
                &self.native,
                self.continue_queue,
            )
            .await?
            || !lock_start_settings(tx, control.command_scope(), self.conversation, &self.start)
                .await?
        {
            return Ok(false);
        }
        if self.continue_queue {
            match control::continue_queue_in_tx(tx, scope.owner, self.conversation, operation).await
            {
                Ok(result) => return Ok(result.remaining.is_empty()),
                Err(control::ControlError::Db(error)) => return Err(error),
                Err(_) => return Ok(false),
            }
        }
        Ok(true)
    }

    pub(super) fn matches(
        &self,
        started: &executions::StartedExecution,
        start: &StartExecution,
    ) -> bool {
        let mut expected = self.start.clone();
        expected.native_conversation_id.clone_from(&self.native);
        // Возможности транспорта набираются заново на текущем соединении.
        expected.capabilities.clear();
        started.generation == self.generation + 1 && *start == expected
    }
}

/// Проверка до снятия паузы и ещё раз под замком очереди при выдаче.
/// Факт конца из CJ, потеря владения или только закрытый курсор недостаточны.
pub(super) async fn settled(
    tx: &mut Transaction<'_, Postgres>,
    conversation: Uuid,
    generation: i64,
    native: &str,
    continue_queue: bool,
) -> Result<bool, sqlx::Error> {
    let queue = sqlx::query_as::<_, LockedQueue>(
        "select * from queue_state where conversation_id=$1 for update",
    )
    .bind(conversation)
    .fetch_optional(&mut **tx)
    .await?;
    let Some(queue) = queue else {
        return Ok(false);
    };
    if queue.closed
        || queue.journal_fatal_pause
        || queue.slot()? != RunSlot::Free
        || queue
            .pause_reasons
            .0
            .iter()
            .any(|pause| !continue_queue || *pause != PauseReason::UserStop)
        || queue.hold_reasons.0.iter().any(|hold| {
            !matches!(
                hold,
                HoldReason::NoLiveExecution | HoldReason::ExecutionStarting
            )
        })
        || crate::guarded_copy::is_guarded_in_tx(tx, conversation).await?
        || executions::resumable_native_id(tx, conversation)
            .await?
            .as_deref()
            != Some(native)
    {
        return Ok(false);
    }
    let row: Option<(Uuid, Uuid, Uuid)> = sqlx::query_as(
        "select e.id,r.command_id,r.machine_id from conversations c
          join executions e on e.conversation_id=c.id
          join go_native_reservations r on r.execution_id=e.id and r.start_anchor
         where c.id=$1 and e.generation=$2 and e.native_conversation_id=$3
           and e.state='stopped' and e.outcome='user_stop' and e.owner_stop_requested
           and not e.hibernate_requested and not e.restart_due and not e.fresh_fork
           and e.fork_recipe is null and e.retired_reason is null
           and c.trashed_at is null and c.parent_conversation_id is null and c.spawn_depth=0
           and c.side_of is null and c.worktree is null and not c.canonical_workdir
           and c.pending_settings='{}'::jsonb and c.instruction_profile='clean'
           and r.authority_actor='owner' and r.authority_initiator=c.owner_id
           and r.authority_selection in ('explicit','auto') and r.authority_origin='direct'
           and r.authority_grant_id is null
           and not go_native_execution_conflicts(e.id)
           and not exists(select 1 from go_chat_bindings where conversation_id=c.id)
           and exists(select 1 from commands s where s.execution_id=e.id and s.kind='stop_execution'
               and s.delivery_state='completed' and s.result->>'outcome'='user_stop'
               and s.payload->>'force'='false')
         for no key update of c,e",
    )
    .bind(conversation)
    .bind(generation)
    .bind(native)
    .fetch_optional(&mut **tx)
    .await?;
    let Some((execution, start, machine)) = row else {
        return Ok(false);
    };
    let Some((sj, true)) =
        lifecycle::historical_launch_journal_in_tx(tx, machine, execution, generation).await?
    else {
        return Ok(false);
    };
    if crate::rewinds::model_work_blocked(tx, execution).await?
        || !journal::protect_launch_journals(tx, start).await?
        || !journal::protect_start_disputes(tx, start).await?
    {
        return Ok(false);
    }
    sqlx::query_scalar(
        "select exists(
            select 1 from journal_cursors j
              join go_native_screened_records h on h.journal_id=j.journal_id
                and h.seq=j.committed_seq and h.command_id=$1 and h.class='closed'
                and h.outcome='applied'
             where j.journal_id=$2 and j.native_screen_floor=1 and j.native_screen_head=j.committed_seq
               and j.closed and not j.discarded and j.last_record_digest=$5
               and not exists(select 1 from go_native_screened_records prior
                               where prior.command_id=$1 and prior.class='closed'
                                 and (prior.journal_id,prior.seq)<>(h.journal_id,h.seq))
               and not exists(select 1 from journal_losses l where l.journal_id=j.journal_id)
               and not exists(select 1 from journal_cursors other where other.execution_id=j.execution_id
                              and other.journal_id<>j.journal_id))
        and exists(select 1 from go_native_journal_facts f join journal_cursors cj using(journal_id)
                    where f.command_id=$1 and f.fact='stored' and cj.machine_id=$4 and cj.kind='cj'
                      and not cj.discarded and cj.committed_seq>=f.seq
                      and not exists(select 1 from journal_losses l where l.journal_id=cj.journal_id
                                      and (l.machine_id<>cj.machine_id or l.last_intact_seq<l.committed_seq)))
        and not exists(select 1 from commands c where c.conversation_id=$3
                        and c.delivery_state not in ('native_reserved','completed'))
        and not exists(select 1 from inputs i where i.conversation_id=$3
                        and (i.state not in ('cancelled','rejected','accepted') or
                            (i.state='accepted' and not i.service_note and not exists(
                                select 1 from runs run join go_native_input_facts f
                                  on f.command_id=run.input_command_id and f.fact='finished'
                                where run.input_command_id=i.command_id and run.finished_at is not null
                                  and not run.forced_close))))
        and not exists(select 1 from go_native_reservations r
                         join go_native_reservations anchor on anchor.command_id=$1
                         left join quota_turn_assignments a on a.turn_id=r.command_id
                        where r.conversation_id=$3 and
                          (r.binding<>anchor.binding or r.activation_epoch<>anchor.activation_epoch
                           or r.confirmation_id<>anchor.confirmation_id
                           or (not r.start_anchor and (a.turn_id is null or a.state not in ('completed','cancelled')))
                           or exists(select 1 from go_native_screened_records s where s.command_id=r.command_id and s.dispute)))",
    )
    .bind(start)
    .bind(sj)
    .bind(conversation)
    .bind(machine)
    .bind(journal::applied_history::user_stop_digest(execution, generation as u64))
    .fetch_one(&mut **tx)
    .await
}
