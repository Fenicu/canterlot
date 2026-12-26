use sqlx::PgConnection;
use uuid::Uuid;

use super::cancel_local_input;
use crate::{
    delivery::{LockedQueue, receipts::settle_steer_in_tx},
    model::{DeliveryState, RunSlot},
};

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

#[derive(sqlx::FromRow)]
struct UnissuedWake {
    input_id: Uuid,
    owner_id: Uuid,
    command_id: Uuid,
    execution_id: Option<Uuid>,
    kind: String,
    dispatch_attempt: i32,
}

pub(super) async fn cancel_unissued(
    conn: &mut PgConnection,
    queue: &mut LockedQueue,
    prelocked: &PrelockedWake,
    correlation_id: Uuid,
) -> Result<RunSlot, sqlx::Error> {
    // Результат задания и происхождение ввода устанавливает одна транзакция.
    // Само задание здесь только читается: таймер берёт его раньше очереди.
    let wakes: Vec<UnissuedWake> = sqlx::query_as(
        "select i.id as input_id, i.owner_id, c.id as command_id, c.execution_id,
                c.kind, c.dispatch_attempt
           from inputs i join commands c on c.id=i.command_id
          where i.conversation_id=$1 and c.conversation_id=i.conversation_id
            and c.kind in ('deliver_input','go_input')
            and c.payload->>'input_id'=i.id::text
            and c.payload->>'conversation_id'=i.conversation_id::text
            and not i.owner_authored and i.origin->>'kind'='event'
            and i.origin#>>'{event,kind}'='limit_resumed'
            and exists (
                select 1 from scheduled_jobs j
                 where j.kind='wake' and j.state='fired'
                   and j.conversation_id=i.conversation_id and j.owner_id=i.owner_id
                   and i.idempotency_key='wake:' || j.id::text
                   and j.result->>'input_id'=i.id::text
            )
            and c.dispatch_claimed_at is null and c.last_status is null and c.last_status_rank=0
            and c.stored_at is null and c.machine_stored_at_ms is null
            and c.completed_at is null and c.result is null
            and i.transmitted_machine_ms is null
            and i.agent_confirmed_machine_ms is null and i.agent_confirmed_at is null
            and c.proven_unsent_through between 0 and c.dispatch_attempt
            and ((i.state='queued' and c.delivery_state='held' and c.dispatch_attempt=0)
                 or (i.state='dispatched' and c.delivery_state='pending' and c.dispatch_attempt=1))
          order by i.input_seq for update of i,c",
    )
    .bind(queue.conversation_id)
    .fetch_all(&mut *conn)
    .await?;
    let mut slot = queue.slot()?;
    for wake in wakes {
        // Первый незахваченный dispatch безопасен и после доказанного отказа
        // транспорта. После повторной выдачи пустая отметка не доказывает
        // отсутствие передачи предыдущей попытки.
        let delivery = match (wake.dispatch_attempt, &slot) {
            (
                1,
                RunSlot::Dispatching {
                    input_id,
                    attempt: 1,
                },
            ) if *input_id == wake.input_id => DeliveryState::Pending,
            (0, RunSlot::Running { input_id } | RunSlot::Dispatching { input_id, .. })
                if *input_id == wake.input_id =>
            {
                continue;
            }
            (0, _) => DeliveryState::Held,
            _ => continue,
        };
        if wake.kind == "go_input"
            && !lock_untransmitted_turn(conn, &wake, prelocked.account.as_deref()).await?
        {
            continue;
        }
        let steers = lock_related_steers(conn, &wake).await?;
        if steers.iter().any(|(_, unissued)| !unissued)
            || (delivery == DeliveryState::Pending && !steers.is_empty())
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
    // Даже завершённое вливание может оставить доказательство отправки. Пока
    // безопасно гасить только открытые первые попытки без признаков выдачи.
    sqlx::query_as(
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
          order by s.id for update of s",
    )
    .bind(wake.command_id)
    .bind(wake.input_id)
    .fetch_all(conn)
    .await
}
