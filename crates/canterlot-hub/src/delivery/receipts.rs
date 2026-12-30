use serde_json::json;
use sqlx::{PgConnection, PgPool};
use uuid::Uuid;

use super::LockedQueue;
use crate::{
    events::{self, NewEvent, Scope},
    executions,
    model::{DeliveryState, HoldReason, InputState, PauseReason, RunSlot},
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InputReceipt {
    Stored,
    TransmissionStarted,
    Accepted,
    AcceptanceUndetermined,
    ExplicitRejection {
        reason: String,
    },
    RejectedBeforeTransmission {
        reason: String,
    },
    CancelWon,
    CancelLost,
    Withdrawn,
    DispatchDeferred {
        reason: String,
    },
    /// Выдача остановлена проверкой квоты до первого захвата: ввод возвращается в очередь,
    /// удержание пары фиксируется явно, а ложный `NoLiveExecution` не добавляется.
    DispatchBlocked {
        reason: String,
        hold: Option<HoldReason>,
    },
}

impl InputReceipt {
    fn rank(&self) -> i32 {
        match self {
            Self::Stored => 1,
            Self::TransmissionStarted => 2,
            _ => 3,
        }
    }

    fn status(&self) -> &'static str {
        match self {
            Self::Stored => "stored",
            Self::TransmissionStarted => "transmission_started",
            Self::Accepted => "accepted",
            Self::AcceptanceUndetermined => "acceptance_undetermined",
            Self::ExplicitRejection { .. } => "explicit_rejection",
            Self::RejectedBeforeTransmission { .. } => "rejected_before_transmission",
            Self::CancelWon => "cancel_won",
            Self::CancelLost => "cancel_lost",
            Self::Withdrawn => "withdrawn",
            Self::DispatchDeferred { .. } | Self::DispatchBlocked { .. } => "dispatch_deferred",
        }
    }

    fn reason(&self) -> Option<&str> {
        match self {
            Self::ExplicitRejection { reason }
            | Self::RejectedBeforeTransmission { reason }
            | Self::DispatchDeferred { reason }
            | Self::DispatchBlocked { reason, .. } => Some(reason),
            _ => None,
        }
    }
}

/// Обновляет удержание той же пары, не перенося его на другую пару и не теряя
/// независимые причины ожидания.
fn push_quota_hold(holds: &mut Vec<HoldReason>, hold: HoldReason) {
    let same = |existing: &HoldReason| match (existing, &hold) {
        (
            HoldReason::WeeklyReserve {
                provider: p1,
                account: a1,
                ..
            },
            HoldReason::WeeklyReserve {
                provider: p2,
                account: a2,
                ..
            },
        ) => p1 == p2 && a1 == a2,
        (
            HoldReason::QuotaExhausted {
                provider: p1,
                account: a1,
                window: w1,
                ..
            },
            HoldReason::QuotaExhausted {
                provider: p2,
                account: a2,
                window: w2,
                ..
            },
        ) => p1 == p2 && a1 == a2 && w1 == w2,
        _ => false,
    };
    if let Some(position) = holds.iter().position(same) {
        holds[position] = hold;
    } else if !holds.contains(&hold) {
        holds.push(hold);
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Ignored {
    UnknownCommand,
    StaleAttempt,
    NotMonotonic,
    Terminal,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ApplyOutcome {
    Applied { input_state: InputState },
    Ignored(Ignored),
}

#[derive(sqlx::FromRow)]
struct ReceiptTarget {
    input_id: Uuid,
    state: String,
    cancel_requested: bool,
    verified_wake: bool,
    wake_revoked: bool,
    dispatch_attempt: i32,
    last_status_rank: i32,
    delivery_state: String,
    execution_id: Option<Uuid>,
    execution_state: Option<String>,
    command_kind: String,
    deliver_command_id: Option<Uuid>,
}

pub async fn apply_input_receipt(
    pool: &PgPool,
    command_id: Uuid,
    attempt: i32,
    receipt: InputReceipt,
    correlation_id: Uuid,
) -> Result<ApplyOutcome, sqlx::Error> {
    crate::db::in_tx(pool, move |conn| {
        Box::pin(async move {
            apply_worker_input_receipt_in_tx(
                &mut *conn,
                command_id,
                attempt,
                receipt,
                correlation_id,
            )
            .await
        })
    })
    .await
}

/// Для квитанции воркера о непереданном вливании пара базового ввода
/// берётся до очереди. Внутренние страховки уже могут держать очередь.
pub(crate) async fn apply_worker_input_receipt_in_tx(
    conn: &mut PgConnection,
    command_id: Uuid,
    attempt: i32,
    receipt: InputReceipt,
    correlation_id: Uuid,
) -> Result<ApplyOutcome, sqlx::Error> {
    let definitive_defer = matches!(&receipt, InputReceipt::DispatchDeferred { reason }
        if reason != "already_transmitted");
    let steer = if definitive_defer {
        super::control::wake::prelock_deferred_steer(conn, command_id).await?
    } else {
        None
    };
    let result =
        apply_input_receipt_in_tx(conn, command_id, attempt, receipt, correlation_id).await?;
    if let Some(steer) = steer
        && matches!(
            result,
            ApplyOutcome::Applied {
                input_state: InputState::Queued
            }
        )
        && super::control::wake::settle_deferred_steer(
            conn,
            &steer,
            command_id,
            attempt,
            correlation_id,
        )
        .await?
    {
        return Ok(ApplyOutcome::Applied {
            input_state: InputState::Cancelled,
        });
    }
    Ok(result)
}

pub async fn apply_input_receipt_in_tx(
    conn: &mut PgConnection,
    command_id: Uuid,
    attempt: i32,
    receipt: InputReceipt,
    correlation_id: Uuid,
) -> Result<ApplyOutcome, sqlx::Error> {
    // Пара именованного хода берётся до очереди: завершение и выдача идут тем же
    // порядком, а поздняя квитанция не должна давать встречный цикл замков.
    crate::go_named::prelock_named_input_pair_for_command_in_tx(&mut *conn, command_id).await?;
    let queue: Option<LockedQueue> = sqlx::query_as(
        "select q.* from queue_state q join commands c on c.conversation_id = q.conversation_id
         where c.id = $1 for update of q",
    )
    .bind(command_id)
    .fetch_optional(&mut *conn)
    .await?;
    let target: Option<ReceiptTarget> = sqlx::query_as(
        "select i.id as input_id, i.state, i.cancel_requested,
                i.quota_wake_job_id is not null as verified_wake,
                i.quota_wake_revoked_at is not null as wake_revoked, c.dispatch_attempt, c.last_status_rank,
                c.delivery_state, c.execution_id, e.state as execution_state, c.kind as command_kind,
                case when c.kind in ('steer_input','go_steer') then c.target_command_id else c.id end as deliver_command_id
         from commands c join inputs i on i.command_id = case when c.kind in ('steer_input','go_steer')
                then c.target_command_id else c.id end
         left join executions e on e.id = c.execution_id
         where c.id = $1 and c.kind in ('deliver_input', 'steer_input', 'go_input', 'go_steer')",
    ).bind(command_id).fetch_optional(&mut *conn).await?;
    let (Some(mut queue), Some(target)) = (queue, target) else {
        return Ok(ApplyOutcome::Ignored(Ignored::UnknownCommand));
    };
    // Итог steer-команды: ввод влился в идущий ход (или остался в очереди),
    // слот хода при этом не трогается — второй ход не открывается.
    let steer = matches!(target.command_kind.as_str(), "steer_input" | "go_steer");
    let state: InputState = target
        .state
        .parse()
        .map_err(|error| sqlx::Error::Decode(Box::new(error)))?;
    // Родную сессию источника форкнуть не удалось до передачи: ветка повторяется текстом.
    // Ввод мог передаваться и не быть принят, но не дошёл, поэтому его возвращает в очередь
    // новый старт: исполнение закрывается, а первый ввод уходит следующей выдачей с
    // предисловием, которое снималось только для нативного пути.
    if !steer
        && attempt == target.dispatch_attempt
        && target.last_status_rank < 2
        && !matches!(
            state,
            InputState::Accepted | InputState::Rejected | InputState::Cancelled
        )
        && let InputReceipt::ExplicitRejection { reason }
        | InputReceipt::RejectedBeforeTransmission { reason } = &receipt
        && reason == crate::executions::FORK_FAILED_OUTCOME
        && let Some(execution_id) = target.execution_id
        && crate::branches::pending_native_first_input_in_tx(
            conn,
            queue.conversation_id,
            target.input_id,
        )
        .await?
        && crate::branches::fallback_to_text_in_tx(conn, queue.conversation_id, correlation_id)
            .await?
    {
        Box::pin(crate::branches::fail_branch_execution_in_tx(
            conn,
            queue.conversation_id,
            execution_id,
            !target.cancel_requested,
            correlation_id,
        ))
        .await?;
        // Отменённый ввод не возвращается в очередь: владелец уже отказался от него.
        let (next, cause) = if target.cancel_requested {
            (InputState::Cancelled, "fork_failed_cancelled")
        } else {
            (InputState::Queued, "fork_failed")
        };
        sqlx::query(
            "update commands set delivery_state='completed', last_status=$2, last_status_rank=3,
                    result=$3, dispatch_claimed_at=null,
                    completed_at=coalesce(completed_at, now())
              where id=$1",
        )
        .bind(command_id)
        .bind("fork_failed")
        .bind(json!({"reason": "fork_failed"}))
        .execute(&mut *conn)
        .await?;
        sqlx::query("update inputs set state=$2, reject_reason=null where id=$1")
            .bind(target.input_id)
            .bind(next.as_str())
            .execute(&mut *conn)
            .await?;
        crate::inplace_jobs::wait::note_input_state_in_tx(
            conn,
            queue.conversation_id,
            target.input_id,
            next.as_str(),
            None,
            correlation_id,
        )
        .await?;
        let mut slot = queue.slot()?;
        if matches!(slot, RunSlot::Dispatching { input_id, .. } if input_id == target.input_id) {
            slot = RunSlot::Free;
        }
        queue
            .save(conn, &slot, target.execution_id, correlation_id)
            .await?;
        events::append(
            conn,
            NewEvent {
                scope: Scope::Conversation {
                    id: queue.conversation_id,
                },
                kind: "input_state_changed",
                conversation_id: Some(queue.conversation_id),
                execution_id: target.execution_id,
                payload: json!({"input_id": target.input_id, "state": next,
                                "attempt": attempt, "cause": cause}),
                correlation_id,
            },
        )
        .await?;
        return Ok(ApplyOutcome::Applied { input_state: next });
    }
    if steer
        && matches!(
            receipt,
            InputReceipt::Withdrawn | InputReceipt::CancelWon | InputReceipt::CancelLost
        )
    {
        return Ok(ApplyOutcome::Ignored(Ignored::NotMonotonic));
    }
    if matches!(
        receipt,
        InputReceipt::Withdrawn
            | InputReceipt::DispatchDeferred { .. }
            | InputReceipt::DispatchBlocked { .. }
            | InputReceipt::CancelWon
            | InputReceipt::CancelLost
    ) {
        sqlx::query(
            "update commands set delivery_state = 'completed', completed_at = coalesce(completed_at, now())
             where target_command_id = $1 and kind in ('cancel_input', 'withdraw_input')
               and delivery_state <> 'completed' and payload->>'target_dispatch_attempt' = $2::text",
        )
        .bind(command_id)
        .bind(attempt.to_string())
        .execute(&mut *conn)
        .await?;
    }
    // Команда уже передавалась агенту: молча повторять её нельзя, а удержание
    // «нет исполнения» на живом исполнении не снялось бы. Решает владелец.
    let receipt = match receipt {
        InputReceipt::DispatchDeferred { reason } if !steer && reason == "already_transmitted" => {
            InputReceipt::AcceptanceUndetermined
        }
        receipt => receipt,
    };
    let late_acceptance =
        state == InputState::AcceptanceUnconfirmed && receipt == InputReceipt::Accepted;
    let ignored = if attempt != target.dispatch_attempt {
        Some(Ignored::StaleAttempt)
    } else if receipt == InputReceipt::CancelLost {
        (!target.cancel_requested).then_some(Ignored::NotMonotonic)
    } else if receipt.rank() <= target.last_status_rank && !late_acceptance {
        Some(Ignored::NotMonotonic)
    } else if matches!(
        state,
        InputState::Accepted | InputState::Rejected | InputState::Cancelled
    ) {
        Some(Ignored::Terminal)
    } else if steer {
        // Steer действует на ввод, который ждёт в очереди или уже передаётся
        // влитым кадром (или на запоздалое доказательство непринятого): ушедший
        // дальше ввод принадлежит обычной доставке. Хранение steer не присылает,
        // а начало передачи законно только из очереди.
        if !matches!(state, InputState::Queued | InputState::Transmitting) && !late_acceptance
            || receipt == InputReceipt::Stored
            || (receipt == InputReceipt::TransmissionStarted && state != InputState::Queued)
        {
            Some(Ignored::NotMonotonic)
        } else {
            None
        }
    } else if state == InputState::Queued
        || (state == InputState::Transmitting
            && matches!(
                receipt,
                InputReceipt::Withdrawn
                    | InputReceipt::DispatchDeferred { .. }
                    | InputReceipt::DispatchBlocked { .. }
                    | InputReceipt::CancelWon
                    | InputReceipt::RejectedBeforeTransmission { .. }
            ))
    {
        Some(Ignored::NotMonotonic)
    } else {
        None
    };
    if let Some(ignored) = ignored {
        return Ok(ApplyOutcome::Ignored(ignored));
    }
    let mut slot = queue.slot()?;
    let exact_slot = slot
        == (RunSlot::Dispatching {
            input_id: target.input_id,
            attempt,
        });
    let auto_withdrawal =
        exact_slot && target.command_kind == "go_input" && receipt == InputReceipt::Withdrawn;
    let base_no_transmission_receipt = target.verified_wake
        && !steer
        && matches!(
            receipt,
            InputReceipt::Withdrawn
                | InputReceipt::DispatchDeferred { .. }
                | InputReceipt::DispatchBlocked { .. }
        );
    let settle_revoked = if base_no_transmission_receipt {
        let proof = if exact_slot {
            super::control::wake::record_base_receipt_proof(
                conn,
                command_id,
                target.input_id,
                attempt,
                receipt == InputReceipt::Withdrawn,
            )
            .await?
        } else {
            None
        };
        if target.wake_revoked && proof.is_none() {
            return Ok(ApplyOutcome::Ignored(Ignored::NotMonotonic));
        }
        target.wake_revoked && proof == Some(true)
    } else {
        false
    };
    if auto_withdrawal && !target.wake_revoked {
        super::control::wake::record_auto_withdrawal(conn, command_id, attempt).await?;
    }
    let mut settings_reconciled = false;
    match &receipt {
        InputReceipt::Accepted => {
            crate::conversations::promote_settings_in_tx(conn, command_id, correlation_id).await?;
            settings_reconciled = true;
        }
        InputReceipt::ExplicitRejection { reason }
        | InputReceipt::RejectedBeforeTransmission { reason }
            if crate::conversations::SETTINGS_REJECTION_REASONS.contains(&reason.as_str()) =>
        {
            crate::conversations::drop_settings_rejected_for_in_tx(
                conn,
                command_id,
                reason,
                correlation_id,
            )
            .await?;
            settings_reconciled = true;
        }
        _ => {}
    }
    // Подтверждение или отказ смены модели сверяет удержания в своей копии очереди. Наша
    // копия загружена до неё: перечитываем, иначе сохранение ниже вернуло бы снятые
    // удержания и паузы, а ожидания сброса остались бы отменёнными.
    if settings_reconciled {
        queue = sqlx::query_as("select * from queue_state where conversation_id=$1 for update")
            .bind(queue.conversation_id)
            .fetch_one(&mut *conn)
            .await?;
        slot = queue.slot()?;
    }
    let mut delivery = target.delivery_state.as_str();
    let reason = receipt.reason().map(sanitize_reason);
    let mut reject_reason = None;
    let input_state = match &receipt {
        InputReceipt::Stored => {
            delivery = "stored_on_machine";
            InputState::OnMachine
        }
        InputReceipt::TransmissionStarted => {
            delivery = "stored_on_machine";
            InputState::Transmitting
        }
        InputReceipt::Accepted => {
            delivery = "completed";
            if late_acceptance {
                queue.pause_reasons.0.retain(|reason| {
                    *reason
                        != PauseReason::UnconfirmedDelivery {
                            input_id: target.input_id,
                        }
                });
                // Доказательство пришло после паузы, но ход уже начался: слот снова занят.
                // Иначе хаб до конца хода считал бы исполнение свободным.
                // Steer слот не занимает: влитый ввод принадлежит чужому ходу.
                if !steer
                    && slot == RunSlot::Free
                    && matches!(
                        target.execution_state.as_deref(),
                        Some("created" | "starting" | "running" | "stopping")
                    )
                {
                    slot = RunSlot::Running {
                        input_id: target.input_id,
                    };
                }
            } else if !steer
                && matches!(slot, RunSlot::Dispatching { input_id, .. } if input_id == target.input_id)
            {
                slot = if matches!(
                    target.execution_state.as_deref(),
                    Some("stopped" | "failed")
                ) {
                    RunSlot::Free
                } else {
                    RunSlot::Running {
                        input_id: target.input_id,
                    }
                };
            }
            InputState::Accepted
        }
        InputReceipt::AcceptanceUndetermined => {
            let pause = PauseReason::UnconfirmedDelivery {
                input_id: target.input_id,
            };
            if !queue.pause_reasons.0.contains(&pause) {
                queue.pause_reasons.0.push(pause);
            }
            // Steer не открывал ход: слот чужого хода остаётся занят.
            if !steer {
                slot = RunSlot::Free;
            }
            delivery = "completed";
            InputState::AcceptanceUnconfirmed
        }
        InputReceipt::ExplicitRejection { .. } if steer => {
            // Отказ влить ввод в идущий ход не губит ввод: он остаётся в
            // очереди и уйдёт обычным следующим ходом. Причина остаётся у
            // команды вливания и в событии.
            delivery = "completed";
            InputState::Queued
        }
        InputReceipt::ExplicitRejection { .. }
        | InputReceipt::RejectedBeforeTransmission { .. } => {
            reject_reason = reason.as_deref();
            if !steer {
                slot = RunSlot::Free;
            }
            delivery = "completed";
            InputState::Rejected
        }
        InputReceipt::CancelWon => {
            slot = RunSlot::Free;
            delivery = "completed";
            InputState::Cancelled
        }
        InputReceipt::CancelLost => state,
        InputReceipt::Withdrawn
        | InputReceipt::DispatchDeferred { .. }
        | InputReceipt::DispatchBlocked { .. } => {
            if steer {
                // Ход кончился между кликом и доставкой: ввод остаётся в очереди
                // и уйдёт следующим ходом, дубля нет. Отказ воркера (запрос,
                // сжатие) — та же ветвь: ввод не потерян, подпись показала хаб.
                delivery = "completed";
                InputState::Queued
            } else if settle_revoked {
                slot = RunSlot::Free;
                delivery = "completed";
                InputState::Cancelled
            } else {
                if let InputReceipt::DispatchBlocked {
                    hold: Some(hold), ..
                } = &receipt
                {
                    push_quota_hold(&mut queue.hold_reasons.0, hold.clone());
                } else if let InputReceipt::DispatchDeferred { reason } = &receipt
                    && executions::live(conn, queue.conversation_id)
                        .await?
                        .is_some_and(|(id, _, _)| Some(id) == target.execution_id)
                {
                    // Нехватку возможности сеанса диспетчер вычисляет сам при каждой
                    // выдаче (`capability_missing`), и сеанс с ней снимает удержание.
                    let hold = match reason.as_str() {
                        "storage_low" => Some(HoldReason::StorageLow),
                        "capability_missing" => None,
                        _ => Some(HoldReason::NoLiveExecution),
                    };
                    if let Some(hold) = hold
                        && !queue.hold_reasons.0.contains(&hold)
                    {
                        queue.hold_reasons.0.push(hold);
                    }
                }
                slot = RunSlot::Free;
                if target.cancel_requested {
                    delivery = "completed";
                    InputState::Cancelled
                } else {
                    delivery = "held";
                    InputState::Queued
                }
            }
        }
    };
    if receipt == InputReceipt::CancelLost {
        sqlx::query("update inputs set cancel_requested = false where id = $1")
            .bind(target.input_id)
            .execute(&mut *conn)
            .await?;
    } else {
        sqlx::query(
            "update inputs set state = $2, reject_reason = coalesce($3, reject_reason),
                    agent_confirmed_at = case when $4 then coalesce(agent_confirmed_at, now()) else agent_confirmed_at end
             where id = $1",
        )
        .bind(target.input_id)
        .bind(input_state.as_str())
        .bind(reject_reason)
        .bind(receipt == InputReceipt::Accepted)
        .execute(&mut *conn)
        .await?;
        sqlx::query(
            "update commands set delivery_state = $2, last_status = $3, last_status_rank = $4, result = $5,
                    stored_at = case when $6 then coalesce(stored_at, now()) else stored_at end,
                    completed_at = case when $2 = 'completed' then coalesce(completed_at, now()) else completed_at end
             where id = $1",
        )
        .bind(command_id)
        .bind(delivery)
        .bind(receipt.status())
        .bind(receipt.rank())
        .bind(reason.as_ref().map(|reason| json!({"reason": reason})))
        .bind(matches!(receipt, InputReceipt::Stored | InputReceipt::TransmissionStarted))
        .execute(&mut *conn)
        .await?;
        if steer {
            release_steer_notes_in_tx(&mut *conn, command_id, target.input_id, input_state).await?;
        } else if target.verified_wake
            && matches!(
                receipt,
                InputReceipt::TransmissionStarted | InputReceipt::Accepted
            )
        {
            super::control::wake::retire_obsolete_controls(conn, command_id, attempt).await?;
        }
        // Ввод, дошедший до агента вливанием, или отменённый владельцем, больше
        // не ждёт обычной выдачи: его удержанная команда завершается здесь же,
        // иначе она навсегда остаётся «held» и выглядит ждущей доставки.
        if let Some(deliver_command_id) = target.deliver_command_id {
            complete_held_deliver_in_tx(&mut *conn, deliver_command_id, input_state).await?;
        }
        queue
            .save(conn, &slot, target.execution_id, correlation_id)
            .await?;
        crate::inplace_jobs::wait::note_input_state_in_tx(
            conn,
            queue.conversation_id,
            target.input_id,
            input_state.as_str(),
            reject_reason,
            correlation_id,
        )
        .await?;
        crate::go_named::on_input_receipt_in_tx(
            conn,
            command_id,
            &target.command_kind,
            &receipt,
            input_state,
            correlation_id,
        )
        .await?;
    }
    let event = events::append(
        conn,
        NewEvent {
            scope: Scope::Conversation {
                id: queue.conversation_id,
            },
            kind: "input_state_changed",
            conversation_id: Some(queue.conversation_id),
            execution_id: target.execution_id,
            payload: if steer && input_state == InputState::Queued {
                let cause = if matches!(receipt, InputReceipt::ExplicitRejection { .. }) {
                    "steer_rejected"
                } else {
                    "steer_deferred"
                };
                let mut payload = json!({"input_id": target.input_id, "state": input_state, "attempt": attempt, "cause": cause, "command_id": command_id});
                if let Some(reason) = &reason {
                    payload["reason"] = json!(reason);
                }
                payload
            } else {
                json!({"input_id": target.input_id, "state": input_state, "attempt": attempt, "cause": receipt.status()})
            },
            correlation_id,
        },
    )
    .await?;
    if matches!(
        input_state,
        InputState::Transmitting
            | InputState::Accepted
            | InputState::AcceptanceUnconfirmed
            | InputState::Rejected
    ) {
        sqlx::query("update inputs set feed_seq=coalesce(feed_seq,$2) where id=$1")
            .bind(target.input_id)
            .bind(event.scope_seq)
            .execute(&mut *conn)
            .await?;
    }
    if input_state == InputState::Accepted && !steer {
        crate::rewinds::on_accepted_in_tx(conn, command_id, correlation_id).await?;
    }
    if steer {
        // Вливание спасения зависшего хода считается состоявшимся только по квитанции.
        crate::rescue::on_steer_receipt_in_tx(
            conn,
            command_id,
            input_state != InputState::Queued,
            chrono::Utc::now(),
            correlation_id,
        )
        .await?;
    }
    if !steer && matches!(input_state, InputState::Accepted) {
        // Первый ввод нативной ветки принят: рецепт форка израсходован, даже если точка
        // не записалась или сопровождение не успело назвать родную сессию ребёнка.
        crate::branches::mark_fork_consumed_in_tx(conn, command_id).await?;
    }
    Ok(ApplyOutcome::Applied { input_state })
}

/// Заметки после исхода вливания. Вливание привязывает к вводу заметки своего текста
/// (`dispatch::with_service_notes`, список в `note_ids`). Ввод вернулся в очередь (отказ,
/// отсрочка): заметки отпускаются и едут со следующей выдачей, какой бы ввод она ни
/// несла. Ввод принят или ждёт уточнения: у него остаются только заметки, что были в
/// тексте вливания; привязанные позже он агенту не нёс, их несёт следующая выдача.
async fn release_steer_notes_in_tx(
    conn: &mut PgConnection,
    steer_command_id: Uuid,
    input_id: Uuid,
    input_state: InputState,
) -> Result<(), sqlx::Error> {
    let keep_carried = match input_state {
        InputState::Queued => false,
        InputState::Accepted | InputState::AcceptanceUnconfirmed => true,
        _ => return Ok(()),
    };
    sqlx::query(
        "update inputs n set note_attached_to = null
         where n.note_attached_to = $2 and n.service_note
           and not ($3 and n.id::text in (
                 select jsonb_array_elements_text(coalesce(c.payload->'note_ids', '[]'::jsonb))
                 from commands c where c.id = $1))",
    )
    .bind(steer_command_id)
    .bind(input_id)
    .bind(keep_carried)
    .execute(conn)
    .await?;
    Ok(())
}

/// Терминальный ввод не держит свою выдачу: текст уже дошёл до агента другим
/// путём (вливание) или отменён владельцем. Команда гасится тем же итогом, что
/// и обычная завершённая выдача, чтобы не выглядеть ждущей отправки. Уже
/// завершённые команды и вводы в очереди не трогаются.
pub(crate) async fn complete_held_deliver_in_tx(
    conn: &mut PgConnection,
    deliver_command_id: Uuid,
    input_state: InputState,
) -> Result<(), sqlx::Error> {
    complete_deliver_in_tx(conn, deliver_command_id, DeliveryState::Held, input_state).await
}

pub(super) async fn complete_deliver_in_tx(
    conn: &mut PgConnection,
    deliver_command_id: Uuid,
    delivery_state: DeliveryState,
    input_state: InputState,
) -> Result<(), sqlx::Error> {
    let (last_status, result) = match input_state {
        InputState::Accepted => ("accepted", json!({"superseded": "accepted"})),
        InputState::Rejected => ("explicit_rejection", json!({"superseded": "rejected"})),
        InputState::Cancelled => ("cancel_won", json!({"cancelled": true})),
        _ => return Ok(()),
    };
    sqlx::query(
        "update commands set delivery_state = 'completed',
                completed_at = coalesce(completed_at, now()),
                last_status = $2, last_status_rank = 3, result = $3
         where id = $1 and kind in ('deliver_input','go_input') and delivery_state = $4",
    )
    .bind(deliver_command_id)
    .bind(last_status)
    .bind(result)
    .bind(delivery_state.as_str())
    .execute(conn)
    .await?;
    Ok(())
}

/// Страховка для вливания без итога. Не ушедшее с хаба вливание просто
/// гасится, и ввод остаётся в очереди. Ушедшее (захваченное или хранимое
/// на машине) считается неподтверждённым: решает владелец, повторно хаб
/// ничего не отправляет. Позднее доказательство воркера по-прежнему принимается.
pub(crate) async fn settle_steer_in_tx(
    conn: &mut PgConnection,
    steer_command_id: Uuid,
    reason: &str,
    correlation_id: Uuid,
) -> Result<bool, sqlx::Error> {
    sqlx::query(
        "select q.conversation_id from queue_state q join commands c on c.conversation_id = q.conversation_id
         where c.id = $1 for update of q",
    )
    .bind(steer_command_id)
    .execute(&mut *conn)
    .await?;
    let open: Option<(String, bool, i32)> = sqlx::query_as(
        "select delivery_state, dispatch_claimed_at is not null, dispatch_attempt from commands
         where id = $1 and kind in ('steer_input','go_steer') and delivery_state <> 'completed'",
    )
    .bind(steer_command_id)
    .fetch_optional(&mut *conn)
    .await?;
    let Some((delivery, claimed, attempt)) = open else {
        return Ok(false);
    };
    let receipt = if delivery == "pending" && !claimed {
        InputReceipt::DispatchDeferred {
            reason: reason.to_owned(),
        }
    } else {
        InputReceipt::AcceptanceUndetermined
    };
    apply_input_receipt_in_tx(conn, steer_command_id, attempt, receipt, correlation_id).await?;
    sqlx::query(
        "update commands set delivery_state = 'completed', completed_at = coalesce(completed_at, now()),
                result = coalesce(result, jsonb_build_object('reason', $2::text))
         where id = $1 and delivery_state <> 'completed'",
    )
    .bind(steer_command_id)
    .bind(reason)
    .execute(&mut *conn)
    .await?;
    Ok(true)
}

/// Гасит вливания исполнения, которое кончилось: итога от него уже не будет.
pub(crate) async fn settle_steers_of_execution_in_tx(
    conn: &mut PgConnection,
    execution_id: Uuid,
    correlation_id: Uuid,
) -> Result<(), sqlx::Error> {
    let steers: Vec<Uuid> = sqlx::query_scalar(
        "select id from commands where kind in ('steer_input','go_steer') and execution_id = $1
           and delivery_state <> 'completed' order by created_at, id",
    )
    .bind(execution_id)
    .fetch_all(&mut *conn)
    .await?;
    for steer in steers {
        settle_steer_in_tx(conn, steer, "execution_ended", correlation_id).await?;
    }
    Ok(())
}

/// Недогасшие вливания старше `$1` секунд; под неё заведён частичный индекс
/// `commands_steer_open`. Уже передающееся вливание сюда не попадает: его
/// доказательство ждёт границы шага идущего хода, а не срока команды. Потерю
/// такого вливания закрывает конец исполнения и срок воркера.
pub const OPEN_STEERS_SQL: &str = "select id from commands where kind in ('steer_input','go_steer')
   and delivery_state <> 'completed'
   and coalesce(last_status, '') <> 'transmission_started'
   and created_at < now() - make_interval(secs => $1) order by created_at, id";

/// Гасит вливания, итог которых не пришёл за `older_than`. Возвращает их число.
pub async fn expire_steers(
    pool: &PgPool,
    older_than: std::time::Duration,
) -> Result<u64, sqlx::Error> {
    let steers: Vec<Uuid> = sqlx::query_scalar(OPEN_STEERS_SQL)
        .bind(older_than.as_secs_f64())
        .fetch_all(pool)
        .await?;
    let mut settled = 0;
    for steer in steers {
        let done = crate::db::in_tx(pool, move |conn| {
            Box::pin(async move {
                settle_steer_in_tx(&mut *conn, steer, "steer_expired", Uuid::now_v7()).await
            })
        })
        .await?;
        if done {
            tracing::warn!(kind = "steer_expired", command_id = %steer, "steer outcome timeout");
            settled += 1;
        }
    }
    Ok(settled)
}

pub async fn apply_run_finished(
    pool: &PgPool,
    execution_id: Uuid,
    input_command_id: Uuid,
    correlation_id: Uuid,
) -> Result<(), sqlx::Error> {
    crate::db::in_tx(pool, move |conn| {
        Box::pin(async move {
            apply_run_finished_in_tx(&mut *conn, execution_id, input_command_id, correlation_id)
                .await
        })
    })
    .await
}

pub async fn apply_run_finished_in_tx(
    conn: &mut PgConnection,
    execution_id: Uuid,
    input_command_id: Uuid,
    correlation_id: Uuid,
) -> Result<(), sqlx::Error> {
    let queue: Option<LockedQueue> = sqlx::query_as(
        "select q.* from queue_state q join commands c on c.conversation_id = q.conversation_id
         where c.id = $1 for update of q",
    )
    .bind(input_command_id)
    .fetch_optional(&mut *conn)
    .await?;
    let input_id: Option<Uuid> = sqlx::query_scalar(
        "select i.id from inputs i join commands c on c.id = i.command_id
         where c.id = $1 and c.execution_id = $2 and c.kind in ('deliver_input','go_input')",
    )
    .bind(input_command_id)
    .bind(execution_id)
    .fetch_optional(&mut *conn)
    .await?;
    if let (Some(mut queue), Some(input_id)) = (queue, input_id)
        && queue.slot()? == (RunSlot::Running { input_id })
    {
        queue
            .save(conn, &RunSlot::Free, Some(execution_id), correlation_id)
            .await?;
        events::append(
            conn,
            NewEvent {
                scope: Scope::Conversation {
                    id: queue.conversation_id,
                },
                kind: "run_finished",
                conversation_id: Some(queue.conversation_id),
                execution_id: Some(execution_id),
                payload: json!({"input_id": input_id, "input_command_id": input_command_id}),
                correlation_id,
            },
        )
        .await?;
        crate::inplace_jobs::wait::mark_handled_for_input_in_tx(
            conn,
            queue.conversation_id,
            input_id,
            chrono::Utc::now(),
        )
        .await?;
    }
    Ok(())
}

pub(crate) fn sanitize_reason(reason: &str) -> String {
    let mut reason = reason.replace('\0', "");
    if reason.len() > 1024 {
        let mut end = 1024 - '…'.len_utf8();
        while !reason.is_char_boundary(end) {
            end -= 1;
        }
        reason.truncate(end);
        reason.push('…');
    }
    reason
}

pub(crate) async fn store_machine_time_in_tx(
    conn: &mut PgConnection,
    command_id: Uuid,
    attempt: i32,
    receipt: &InputReceipt,
    machine_time_ms: i64,
) -> Result<(), sqlx::Error> {
    match receipt {
        InputReceipt::Stored => {
            sqlx::query("update commands set machine_stored_at_ms = coalesce(machine_stored_at_ms, $3) where id = $1 and dispatch_attempt = $2")
                .bind(command_id).bind(attempt).bind(machine_time_ms).execute(conn).await?;
        }
        InputReceipt::TransmissionStarted | InputReceipt::Accepted => {
            sqlx::query("update inputs i set transmitted_machine_ms = case when $4 then coalesce(transmitted_machine_ms, $3) else transmitted_machine_ms end, agent_confirmed_machine_ms = case when not $4 then coalesce(agent_confirmed_machine_ms, $3) else agent_confirmed_machine_ms end from commands c where c.id = $1 and c.dispatch_attempt = $2 and i.command_id = case when c.kind in ('steer_input','go_steer') then c.target_command_id else c.id end")
                .bind(command_id).bind(attempt).bind(machine_time_ms).bind(*receipt == InputReceipt::TransmissionStarted).execute(conn).await?;
        }
        _ => {}
    }
    Ok(())
}
