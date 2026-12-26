use sqlx::PgConnection;
use uuid::Uuid;

use super::cancel_local_input;
use crate::{
    delivery::{
        LockedQueue,
        receipts::{ApplyOutcome, InputReceipt, apply_input_receipt_in_tx, settle_steer_in_tx},
    },
    model::{DeliveryState, HoldReason, InputState, RunSlot},
};

// Один критерий для квитанций, отзыва и архива. Вливание s могло
// завершиться до привязки базовой команды c к новому исполнению.
// Поэтому сравниваем исполнение с собственной неизменяемой привязкой s.
macro_rules! unissued_named_steer {
    () => {
        "(c.kind='go_input' and s.kind='go_steer' and s.target_command_id=c.id
          and s.conversation_id=c.conversation_id and s.machine_id=c.machine_id
          and s.payload->>'input_id'=c.payload->>'input_id'
          and s.payload->>'conversation_id'=c.conversation_id::text
          and s.dispatch_attempt=1 and s.proven_unsent_through in (0,1)
          and s.dispatch_claimed_at is null and s.stored_at is null and s.machine_stored_at_ms is null
          and s.delivery_state='completed' and s.completed_at is not null
          and s.last_status_rank=3 and s.last_status='dispatch_deferred'
          and s.result->>'reason' in ('steer_expired','execution_ended')
          and exists (
              select 1 from go_command_bindings sb join go_command_bindings base
                on base.command_id=c.id and base.kind='go_input'
               where sb.command_id=s.id and sb.kind='go_steer'
                 and sb.conversation_id=s.conversation_id and sb.machine_id=s.machine_id
                 and sb.execution_id=s.execution_id and sb.execution_generation=s.execution_generation
                 and sb.account=base.account and sb.profile_id=base.profile_id
                 and sb.binding_revision=base.binding_revision and sb.harness=base.harness
                 and sb.model=base.model and sb.pricing=base.pricing
                 and sb.account_revision=base.account_revision
                 and sb.catalog_generation=base.catalog_generation
          )) is true"
    };
}
pub(crate) use unissued_named_steer;

// Результат точного отзыва сохраняется при повторной выдаче ввода.
// Сверяем его с исходной целью, чтобы перенос или подмена команды
// не подтверждали другую попытку. Локальный префикс остаётся отдельным.
macro_rules! withdrawal_control {
    () => {
        "w.kind='withdraw_input' and w.target_command_id=c.id
         and w.conversation_id=c.conversation_id and w.machine_id=c.machine_id
         and w.execution_id=c.execution_id and w.execution_generation=c.execution_generation
         and w.payload->>'target_command_id'=c.id::text
         and w.dispatch_claimed_at is not null and w.delivery_state='completed'
         and w.completed_at is not null"
    };
}
macro_rules! withdrawal_proof {
    ($through:literal) => {
        concat!(
            "(",
            $crate::delivery::control::wake::withdrawal_control!(),
            " and w.result=jsonb_build_object('withdrawn',w.payload,'input',i.id,
                                             'through',",
            $through,
            "))"
        )
    };
}
pub(crate) use withdrawal_control;
pub(crate) use withdrawal_proof;

/// Квитанция относится к текущему слоту. Под замком очереди её обработчик
/// уже завершил защитные команды. Только единственный выданный отзыв без
/// встречного отказа доказывает, что кадр не попал агенту.
pub(crate) async fn record_auto_withdrawal(
    conn: &mut PgConnection,
    command_id: Uuid,
    attempt: i32,
) -> Result<(), sqlx::Error> {
    sqlx::query(concat!(
        "update commands w set result=jsonb_build_object('withdrawn',w.payload,'input',i.id,
                                                         'through',c.dispatch_attempt)
           from commands c join inputs i on i.command_id=c.id
           join go_command_bindings b on b.command_id=c.id
           join quota_turn_assignments a on a.turn_id=c.id
           join go_command_policies p on p.command_id=c.id
          where c.id=$1 and c.dispatch_attempt=$2 and c.dispatch_attempt>0
            and c.kind='go_input' and c.dispatch_claimed_at is not null
            and c.delivery_state in ('pending','stored_on_machine') and c.last_status_rank<2
            and c.payload->>'input_id'=i.id::text and c.payload->>'conversation_id'=i.conversation_id::text
            and i.conversation_id=c.conversation_id and i.state in ('dispatched','on_machine')
            and i.transmitted_machine_ms is null and i.agent_confirmed_machine_ms is null
            and i.agent_confirmed_at is null and not i.cancel_requested
            and p.intent='auto' and p.owner_id=i.owner_id and p.conversation_id=c.conversation_id
            and b.kind=c.kind and b.conversation_id=c.conversation_id and b.machine_id=c.machine_id
            and b.execution_id=c.execution_id and b.execution_generation=c.execution_generation
            and a.state='assigned' and a.transmission_started_at is null
            and a.owner_id=i.owner_id and a.conversation_id=c.conversation_id
            and a.billing='paid' and a.account=b.account and a.harness=b.harness
            and ", withdrawal_control!(),
        " and w.result is null and w.payload->>'target_dispatch_attempt'=c.dispatch_attempt::text
          and not exists (
            select 1 from commands s where s.target_command_id=c.id and s.id<>w.id
             and ((s.kind in ('steer_input','go_steer','go_native_steer')
                   and not (",unissued_named_steer!(),"))
                  or (s.kind in ('withdraw_input','cancel_input')
                   and s.payload->>'target_dispatch_attempt'=c.dispatch_attempt::text
                   and (s.dispatch_claimed_at is not null or s.result ? 'refused'))))
          and (greatest(c.proven_unsent_through,i.quota_wake_no_transmit_through)>=c.dispatch_attempt-1
               or exists (select 1 from commands w where ",withdrawal_proof!("c.dispatch_attempt-1"),"))"
    )).bind(command_id).bind(attempt).execute(conn).await?;
    Ok(())
}

async fn extend_withdrawal_after_local_refusal(
    conn: &mut PgConnection,
    command_id: Uuid,
    attempt: i32,
) -> Result<(), sqlx::Error> {
    sqlx::query(concat!(
        "update commands w set result=jsonb_set(w.result,'{through}',to_jsonb(c.dispatch_attempt))
           from commands c join inputs i on i.command_id=c.id
          where c.id=$1 and c.dispatch_attempt=$2 and c.kind='go_input'
            and i.state='queued' and c.delivery_state='held'
            and c.dispatch_claimed_at is null and ",
        withdrawal_proof!("c.dispatch_attempt-1")
    ))
    .bind(command_id)
    .bind(attempt)
    .execute(conn)
    .await?;
    Ok(())
}

pub(super) struct PrelockedWake {
    account: Option<String>,
}

/// Пробуждение и захват берут пару раньше очереди. Даже если ввод ещё не
/// создан, блокируем пару чата: пробуждение может закончиться до захвата очереди.
pub(super) async fn prelock(
    conn: &mut PgConnection,
    owner_id: Uuid,
    conversation_id: Uuid,
) -> Result<PrelockedWake, sqlx::Error> {
    let account: Option<String> = sqlx::query_scalar(
        "select account from go_chat_bindings where conversation_id=$1 and owner_id=$2",
    )
    .bind(conversation_id)
    .bind(owner_id)
    .fetch_optional(&mut *conn)
    .await?;
    if let Some(account) = &account {
        crate::conversations::lock_owner(&mut *conn, owner_id).await?;
        crate::go_usage::lock_poll_pair_in_tx(&mut *conn, owner_id, account).await?;
    }
    Ok(PrelockedWake { account })
}

/// Штамп сохраняется в транзакции, которая записала итог с идентификатором ввода.
pub(crate) async fn record_fired_input(
    conn: &mut PgConnection,
    job_id: Uuid,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "update inputs i set quota_wake_job_id=j.id
          from scheduled_jobs j, conversations conv, commands c
         where j.id=$1 and j.kind='wake' and j.state='fired'
           and i.conversation_id=j.conversation_id and i.owner_id=j.owner_id
           and conv.id=i.conversation_id and conv.owner_id=i.owner_id
           and c.id=i.command_id and c.conversation_id=i.conversation_id
           and c.kind in ('deliver_input','go_input')
           and c.payload->>'input_id'=i.id::text
           and c.payload->>'conversation_id'=i.conversation_id::text
           and j.result->>'input_id'=i.id::text
           and i.idempotency_key='wake:' || j.id::text
           and not i.owner_authored and i.origin->>'kind'='event'
           and i.origin#>>'{event,kind}'='limit_resumed'
           and i.quota_wake_job_id is null",
    )
    .bind(job_id)
    .execute(conn)
    .await?;
    Ok(())
}

pub(super) async fn revoke(
    conn: &mut PgConnection,
    queue: &mut LockedQueue,
    prelocked: &PrelockedWake,
    correlation_id: Uuid,
) -> Result<RunSlot, sqlx::Error> {
    sqlx::query(
        "update inputs i set quota_wake_revoked_at=now()
          from commands c, conversations conv
         where i.conversation_id=$1 and conv.id=$1 and i.owner_id=conv.owner_id
           and i.quota_wake_job_id is not null and i.quota_wake_revoked_at is null
           and i.idempotency_key='wake:' || i.quota_wake_job_id::text
           and not i.owner_authored and i.origin->>'kind'='event'
           and i.origin#>>'{event,kind}'='limit_resumed'
           and c.id=i.command_id and c.conversation_id=i.conversation_id
           and c.kind in ('deliver_input','go_input')
           and c.payload->>'input_id'=i.id::text
           and c.payload->>'conversation_id'=i.conversation_id::text
           and i.state in ('queued','dispatched','on_machine','transmitting','acceptance_unconfirmed')",
    )
    .bind(queue.conversation_id)
    .execute(&mut *conn)
    .await?;
    settle_unissued(
        conn,
        queue,
        prelocked.account.as_deref(),
        None,
        correlation_id,
    )
    .await
}

#[derive(sqlx::FromRow)]
struct UnissuedWake {
    input_id: Uuid,
    owner_id: Uuid,
    command_id: Uuid,
    execution_id: Option<Uuid>,
    kind: String,
    dispatch_attempt: i32,
    queued: bool,
}

pub(crate) async fn settle_unissued(
    conn: &mut PgConnection,
    queue: &mut LockedQueue,
    locked_account: Option<&str>,
    only_command: Option<Uuid>,
    correlation_id: Uuid,
) -> Result<RunSlot, sqlx::Error> {
    let wakes: Vec<UnissuedWake> = sqlx::query_as(
        "select i.id as input_id, i.owner_id, c.id as command_id, c.execution_id,
                c.kind, c.dispatch_attempt, i.state='queued' as queued
           from inputs i join commands c on c.id=i.command_id
          where i.conversation_id=$1 and c.conversation_id=i.conversation_id
            and c.kind in ('deliver_input','go_input')
            and c.payload->>'input_id'=i.id::text
            and c.payload->>'conversation_id'=i.conversation_id::text
            and i.quota_wake_revoked_at is not null
            and ($2::uuid is null or c.id=$2)
            and i.transmitted_machine_ms is null
            and i.agent_confirmed_machine_ms is null and i.agent_confirmed_at is null
            and (
                (i.state='queued' and c.delivery_state='held'
                 and c.last_status in ('withdrawn','dispatch_deferred') and c.last_status_rank=3
                 and i.quota_wake_no_transmit_through=c.dispatch_attempt and c.dispatch_attempt>0)
                or
                (c.dispatch_claimed_at is null and c.last_status is null and c.last_status_rank=0
                 and c.stored_at is null and c.machine_stored_at_ms is null
                 and c.completed_at is null and c.result is null
                 and c.proven_unsent_through between 0 and c.dispatch_attempt
                 and ((i.state='queued' and c.delivery_state='held' and c.dispatch_attempt=0)
                      or (i.state='dispatched' and c.delivery_state='pending'
                          and c.dispatch_attempt>0
                          and greatest(i.quota_wake_no_transmit_through,c.proven_unsent_through)
                              >= c.dispatch_attempt-1)))
            )
          order by i.input_seq for update of i,c",
    )
    .bind(queue.conversation_id)
    .bind(only_command)
    .fetch_all(&mut *conn)
    .await?;
    let mut slot = queue.slot()?;
    for wake in wakes {
        // Захват текущей попытки отсутствует. Для предыдущих нужно непрерывное
        // доказательство: локальный невыход или подтверждение от воркера.
        let delivery = match (wake.queued, &slot) {
            (false, RunSlot::Dispatching { input_id, attempt })
                if *input_id == wake.input_id && wake.dispatch_attempt == *attempt =>
            {
                DeliveryState::Pending
            }
            (true, RunSlot::Running { input_id } | RunSlot::Dispatching { input_id, .. })
                if *input_id == wake.input_id =>
            {
                continue;
            }
            (true, _) => DeliveryState::Held,
            _ => continue,
        };
        if wake.kind == "go_input" && !lock_untransmitted_turn(conn, &wake, locked_account).await? {
            continue;
        }
        let steers = lock_related_steers(conn, &wake).await?;
        if steers.iter().any(|(_, unissued)| !unissued)
            || (wake.dispatch_attempt > 0 && !steers.is_empty())
        {
            continue;
        }

        for (steer, _) in steers {
            settle_steer_in_tx(conn, steer, "owner_stopped_wake", correlation_id).await?;
        }
        if delivery == DeliveryState::Pending {
            crate::quota_store::record_proven_unsent_attempt_in_tx(
                conn,
                wake.command_id,
                wake.dispatch_attempt,
            )
            .await?;
            complete_unissued_controls(conn, wake.command_id, wake.dispatch_attempt).await?;
            slot = RunSlot::Free;
            queue
                .save(conn, &slot, wake.execution_id, correlation_id)
                .await?;
        }
        cancel_local_input(
            conn,
            queue.conversation_id,
            wake.input_id,
            wake.command_id,
            wake.execution_id,
            delivery,
            correlation_id,
        )
        .await?;
    }
    // Снимок очереди хранит прочитанный слот, а вызывающий ещё сохраняет паузу.
    Ok(slot)
}

async fn lock_untransmitted_turn(
    conn: &mut PgConnection,
    wake: &UnissuedWake,
    locked_account: Option<&str>,
) -> Result<bool, sqlx::Error> {
    let turn: Option<Uuid> = sqlx::query_scalar(
        "select a.turn_id from quota_turn_assignments a
           join go_command_bindings b on b.command_id=a.turn_id
          where a.turn_id=$1 and a.owner_id=$2 and a.account=$3
            and b.kind='go_input' and b.account=a.account and b.conversation_id=a.conversation_id
            and a.state='assigned' and a.transmission_started_at is null
          for update of a",
    )
    .bind(wake.command_id)
    .bind(wake.owner_id)
    .bind(locked_account)
    .fetch_optional(conn)
    .await?;
    Ok(turn.is_some())
}

async fn lock_related_steers(
    conn: &mut PgConnection,
    wake: &UnissuedWake,
) -> Result<Vec<(Uuid, bool)>, sqlx::Error> {
    // Игнорируем только доказанно невыданные завершённые вливания.
    // Открытое можно погасить до первой выдачи базовой команды.
    sqlx::query_as(
        concat!(
        "select s.id,
                (s.delivery_state='pending' and s.dispatch_claimed_at is null
                  and s.last_status is null and s.last_status_rank=0
                  and s.stored_at is null and s.machine_stored_at_ms is null
                  and s.completed_at is null and s.result is null
                  and s.conversation_id=c.conversation_id and s.machine_id=c.machine_id
                  and s.payload->>'input_id'=$2::uuid::text
                  and coalesce(s.payload->>'conversation_id','')=c.conversation_id::text
                  and ((s.kind='steer_input' and s.dispatch_attempt=0 and s.proven_unsent_through=0)
                       or (s.kind='go_steer' and s.dispatch_attempt=1 and s.proven_unsent_through in (0,1))))
                    is true as unissued
           from commands s join commands c on c.id=s.target_command_id
          where c.id=$1 and s.kind in ('steer_input','go_steer','go_native_steer')
          and not (",unissued_named_steer!(),") order by s.id for update of s"),
    )
    .bind(wake.command_id)
    .bind(wake.input_id)
    .fetch_all(conn)
    .await
}

async fn complete_unissued_controls(
    conn: &mut PgConnection,
    command_id: Uuid,
    attempt: i32,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "update commands ctrl set delivery_state='completed', completed_at=now(),
                result=jsonb_build_object('status','superseded')
           from commands delivery
          where delivery.id=$1 and delivery.dispatch_attempt=$2
            and ctrl.target_command_id=delivery.id
            and ctrl.payload->>'target_dispatch_attempt'=$2::text
            and ctrl.kind in ('withdraw_input','cancel_input')
            and ctrl.conversation_id=delivery.conversation_id
            and ctrl.machine_id=delivery.machine_id and ctrl.execution_id=delivery.execution_id
            and ctrl.execution_generation=delivery.execution_generation
            and ctrl.delivery_state='pending' and ctrl.dispatch_claimed_at is null",
    )
    .bind(command_id)
    .bind(attempt)
    .execute(conn)
    .await?;
    Ok(())
}

/// Квитанция базовой попытки не доказывает исход вливания. Отказ точного
/// выданного отзыва является встречным доказательством даже до начала передачи в БД.
pub(crate) async fn record_base_receipt_proof(
    conn: &mut PgConnection,
    command_id: Uuid,
    input_id: Uuid,
    attempt: i32,
    withdrawn: bool,
) -> Result<Option<bool>, sqlx::Error> {
    let proof: Option<bool> = sqlx::query_scalar(
        concat!(
        "select not exists (
            select 1 from commands s where s.target_command_id=c.id
             and s.kind in ('steer_input','go_steer','go_native_steer') and not (",unissued_named_steer!(),")
           )
           from inputs i join commands c on c.id=i.command_id
          where i.id=$1 and c.id=$2 and c.conversation_id=i.conversation_id
            and c.dispatch_attempt=$4 and c.dispatch_attempt>0 and c.last_status_rank<2
            and i.quota_wake_job_id is not null
            and greatest(i.quota_wake_no_transmit_through,c.proven_unsent_through)
                >= c.dispatch_attempt-1
            and ($3 or c.dispatch_claimed_at is not null)
            and i.transmitted_machine_ms is null and i.agent_confirmed_machine_ms is null
            and i.agent_confirmed_at is null
            and (c.kind<>'go_input' or exists (
                select 1 from quota_turn_assignments a join go_command_bindings b on b.command_id=a.turn_id
                 where a.turn_id=c.id and a.owner_id=i.owner_id and a.conversation_id=i.conversation_id
                   and b.kind='go_input' and b.account=a.account and b.conversation_id=a.conversation_id
                   and a.state='assigned' and a.transmission_started_at is null))
            and (select case when $3 then count(*)=1 else true end
                         and coalesce(not bool_or(w.result ? 'refused'),true)
                   from commands w where w.kind='withdraw_input' and w.target_command_id=c.id
                    and w.conversation_id=c.conversation_id and w.machine_id=c.machine_id
                    and w.execution_id=c.execution_id and w.execution_generation=c.execution_generation
                    and w.payload->>'target_command_id'=c.id::text
                    and w.payload->>'target_dispatch_attempt'=c.dispatch_attempt::text
                    and w.dispatch_claimed_at is not null)"),
    )
    .bind(input_id)
    .bind(command_id)
    .bind(withdrawn)
    .bind(attempt)
    .fetch_optional(&mut *conn)
    .await?;
    if proof == Some(true) {
        // Отзыв доказывает отсутствие передачи агенту. Кадр мог попасть на
        // машину, поэтому локальный префикс proven_unsent_through не меняется.
        extend_no_transmission_proof(conn, input_id, attempt).await?;
    }
    Ok(proof)
}

async fn extend_no_transmission_proof(
    conn: &mut PgConnection,
    input_id: Uuid,
    attempt: i32,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "update inputs set quota_wake_no_transmit_through=$2
          where id=$1 and quota_wake_no_transmit_through<$2",
    )
    .bind(input_id)
    .bind(attempt)
    .execute(conn)
    .await?;
    Ok(())
}

pub(crate) enum LocalBlock<'a> {
    Ordinary {
        reason: &'a str,
        hold: Option<HoldReason>,
    },
    NamedForecast,
}

/// Только локальный отказ outbox до захвата. Вызывающий держит очередь и команду.
/// Ввод возвращается в held, следующая выдача получает новый номер попытки.
pub(crate) async fn apply_local_quota_block_in_tx(
    conn: &mut PgConnection,
    conversation_id: Uuid,
    command_id: Uuid,
    attempt: i32,
    block: LocalBlock<'_>,
) -> Result<(), sqlx::Error> {
    // До применения отказа проверяем старый слот, отсутствие передачи и
    // непрерывность доказательства. Состояние held само по себе этого не доказывает.
    let named = matches!(block, LocalBlock::NamedForecast);
    let (kind, reason, hold) = match block {
        LocalBlock::Ordinary { reason, hold } => ("deliver_input", reason, hold),
        LocalBlock::NamedForecast => ("go_input", "score_not_positive", None),
    };
    let target: Option<(Uuid, bool, bool, bool)> = sqlx::query_as(concat!(
        "select i.id, i.cancel_requested, i.quota_wake_job_id is not null,
                greatest(i.quota_wake_no_transmit_through,c.proven_unsent_through)
                >= c.dispatch_attempt-1
            and not exists (
                select 1 from commands s where s.target_command_id=c.id
                 and ((s.kind in ('steer_input','go_steer','go_native_steer') and not (",
        unissued_named_steer!(),
        "))
                      or (s.kind in ('withdraw_input','cancel_input')
                           and s.payload->>'target_dispatch_attempt'=$2::int::text
                           and (s.dispatch_claimed_at is not null or s.result ? 'refused'))))
           from commands c join inputs i on i.command_id=c.id
           join conversations conv on conv.id=c.conversation_id
           join queue_state q on q.conversation_id=conv.id
           join executions e on e.id=c.execution_id and e.generation=c.execution_generation
                            and e.conversation_id=conv.id
          where c.id=$1 and c.dispatch_attempt=$2 and c.dispatch_attempt>0
            and c.conversation_id=$3 and c.machine_id=conv.machine_id
            and c.kind=$4 and c.delivery_state='pending'
            and c.payload->>'input_id'=i.id::text and c.payload->>'conversation_id'=conv.id::text
            and i.owner_id=conv.owner_id and i.conversation_id=conv.id
            and i.state='dispatched'
            and i.quota_wake_revoked_at is null
            and q.run_slot='dispatching' and q.run_slot_input_id=i.id and q.run_slot_attempt=$2
            and c.dispatch_claimed_at is null and c.last_status is null and c.last_status_rank=0
            and c.stored_at is null and c.machine_stored_at_ms is null
            and c.completed_at is null and c.result is null
            and i.transmitted_machine_ms is null and i.agent_confirmed_machine_ms is null
            and i.agent_confirmed_at is null"
    ))
    .bind(command_id)
    .bind(attempt)
    .bind(conversation_id)
    .bind(kind)
    .fetch_optional(&mut *conn)
    .await?;
    // Для именованного ввода политика, пара и назначение уже проверены
    // под замками. Без точной попытки локальную квитанцию создавать нельзя.
    if named && target.is_none() {
        return Ok(());
    }
    let outcome = apply_input_receipt_in_tx(
        conn,
        command_id,
        attempt,
        InputReceipt::DispatchBlocked {
            reason: reason.to_owned(),
            hold,
        },
        Uuid::now_v7(),
    )
    .await?;
    if named {
        let expected = if target.is_some_and(|(_, cancel, _, _)| cancel) {
            InputState::Cancelled
        } else {
            InputState::Queued
        };
        if outcome
            != (ApplyOutcome::Applied {
                input_state: expected,
            })
        {
            return Err(sqlx::Error::Protocol(
                "named forecast refusal not applied".into(),
            ));
        }
    }
    if let ApplyOutcome::Applied { input_state } = outcome {
        crate::quota_store::record_proven_unsent_attempt_in_tx(conn, command_id, attempt).await?;
        if named && attempt > 1 && input_state == InputState::Queued {
            extend_withdrawal_after_local_refusal(conn, command_id, attempt).await?;
        }
        if input_state == InputState::Queued
            && let Some((input_id, _, true, true)) = target
        {
            extend_no_transmission_proof(conn, input_id, attempt).await?;
        }
    }
    Ok(())
}

pub(crate) struct DeferredSteer {
    base: Uuid,
    account: Option<String>,
}

pub(crate) async fn prelock_deferred_steer(
    conn: &mut PgConnection,
    command_id: Uuid,
) -> Result<Option<DeferredSteer>, sqlx::Error> {
    let base: Option<Uuid> = sqlx::query_scalar(
        "select i.command_id from commands s join inputs i on i.command_id=s.target_command_id
          where s.id=$1 and s.kind in ('steer_input','go_steer')
            and i.conversation_id=s.conversation_id and i.quota_wake_job_id is not null",
    )
    .bind(command_id)
    .fetch_optional(&mut *conn)
    .await?;
    let Some(base) = base else {
        return Ok(None);
    };
    let account = if let Some((owner, account)) =
        crate::go_named::named_pair_for_command_in_tx(conn, base).await?
    {
        crate::go_usage::lock_poll_pair_in_tx(conn, owner, &account).await?;
        Some(account)
    } else {
        None
    };
    Ok(Some(DeferredSteer { base, account }))
}

pub(crate) async fn settle_deferred_steer(
    conn: &mut PgConnection,
    steer: &DeferredSteer,
    command_id: Uuid,
    attempt: i32,
    correlation_id: Uuid,
) -> Result<bool, sqlx::Error> {
    // Квитанция в этой транзакции погасила только одно вливание без передачи.
    // Базовая команда ещё не выдавалась. Чужой слот вливание не освобождает.
    let wake: Option<UnissuedWake> = sqlx::query_as(
        "select i.id as input_id, i.owner_id, c.id as command_id, c.execution_id,
                c.kind, c.dispatch_attempt, true as queued
           from inputs i join commands c on c.id=i.command_id
           join commands s on s.target_command_id=c.id
          where c.id=$1 and s.id=$2 and s.dispatch_attempt=$3
            and s.delivery_state='completed' and s.last_status='dispatch_deferred'
            and s.conversation_id=c.conversation_id and s.machine_id=c.machine_id
            and s.payload->>'input_id'=i.id::text
            and c.conversation_id=i.conversation_id and c.kind in ('deliver_input','go_input')
            and i.state='queued' and i.quota_wake_revoked_at is not null
            and i.transmitted_machine_ms is null and i.agent_confirmed_machine_ms is null
            and i.agent_confirmed_at is null
            and c.delivery_state='held' and c.dispatch_attempt=0 and c.dispatch_claimed_at is null
            and c.last_status is null and c.last_status_rank=0
            and c.stored_at is null and c.machine_stored_at_ms is null
            and c.completed_at is null and c.result is null
            and not exists (select 1 from commands other where other.target_command_id=c.id
                              and other.kind in ('steer_input','go_steer','go_native_steer')
                              and other.id<>s.id)
          for update of i,c",
    )
    .bind(steer.base)
    .bind(command_id)
    .bind(attempt)
    .fetch_optional(&mut *conn)
    .await?;
    let Some(wake) = wake else {
        return Ok(false);
    };
    if wake.kind == "go_input"
        && !lock_untransmitted_turn(conn, &wake, steer.account.as_deref()).await?
    {
        return Ok(false);
    }
    let conversation = sqlx::query_scalar("select conversation_id from inputs where id=$1")
        .bind(wake.input_id)
        .fetch_one(&mut *conn)
        .await?;
    cancel_local_input(
        conn,
        conversation,
        wake.input_id,
        wake.command_id,
        wake.execution_id,
        DeliveryState::Held,
        correlation_id,
    )
    .await?;
    Ok(true)
}

/// После подтверждения передачи точные отзыв и отмена уже не могут её предотвратить.
pub(crate) async fn retire_obsolete_controls(
    conn: &mut PgConnection,
    base: Uuid,
    attempt: i32,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "with obsolete as (
            update commands w set delivery_state='completed', completed_at=coalesce(w.completed_at,now()),
                   result=coalesce(w.result,jsonb_build_object('status','superseded','reason',c.last_status))
             from commands c join inputs i on i.command_id=c.id and i.conversation_id=c.conversation_id
            where c.id=$1 and c.dispatch_attempt=$2 and c.kind in ('deliver_input','go_input')
              and i.quota_wake_job_id is not null
              and ((i.state='transmitting' and c.last_status='transmission_started')
                    or (i.state='accepted' and c.last_status='accepted'))
              and w.target_command_id=c.id and w.kind in ('withdraw_input','cancel_input')
              and w.conversation_id=c.conversation_id and w.machine_id=c.machine_id
              and w.execution_id=c.execution_id and w.execution_generation=c.execution_generation
              and w.payload->>'target_command_id'=c.id::text
              and w.payload->>'target_dispatch_attempt'=$2::text
              and w.delivery_state in ('pending','stored_on_machine')
            returning w.kind
         )
         update inputs i set cancel_requested=false
          where i.command_id=$1 and i.cancel_requested
            and exists(select 1 from obsolete where kind='cancel_input')",
    )
    .bind(base)
    .bind(attempt)
    .execute(conn)
    .await?;
    Ok(())
}
