pub(crate) mod wake;

use chrono::Utc;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::{Value, json};
use sqlx::{PgConnection, PgPool};
use thiserror::Error;
use uuid::Uuid;

use super::{LockedQueue, receipts::complete_deliver_in_tx};
use crate::{
    blocks::ExecutionRef,
    events::{self, NewEvent, Scope},
    executions,
    idempotency::{self, Begin},
    model::{
        CompactionProgress, DeliveryState, ExecutionState, HoldReason, InputState, PauseReason,
        RunSlot,
    },
};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum CancelOutcome {
    Cancelled,
    CancelRequested { cancel_command_id: Uuid },
    TooLate { state: InputState },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum StopOutcome {
    Requested {
        interrupt_command_id: Option<Uuid>,
        withdraw_command_id: Option<Uuid>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum StopExecutionOutcome {
    Requested {
        command_id: Uuid,
        force: bool,
    },
    AlreadyRequested {
        command_id: Uuid,
    },
    NothingToStop,
    /// Сопровождения нет: выход только через `resolve-owner-lost`, команда остановки не придёт.
    OwnerLost,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum ResolveOwnerLostOutcome {
    Requested { command_id: Uuid },
    AlreadyRequested { command_id: Uuid },
    NotOwnerLost,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum CompactOutcome {
    Requested { command_id: Uuid },
    AlreadyRequested { command_id: Uuid },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum GoalOutcome {
    Requested { command_id: Uuid },
    AlreadyRequested { command_id: Uuid },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
pub struct ContinueOutcome {
    pub removed: Vec<PauseReason>,
    pub remaining: Vec<PauseReason>,
}

#[derive(Debug, Error)]
pub enum ControlError {
    #[error("input or conversation not found")]
    NotFound,
    #[error("idempotency conflict")]
    IdempotencyConflict,
    #[error("invalid request: {reason}")]
    InvalidRequest { reason: &'static str },
    #[error("codex sandbox unavailable")]
    CodexSandboxUnavailable,
    /// Разговор — защищённая родная копия: работа модели обычным путём запрещена.
    #[error("guarded copy is protected")]
    GuardedCopy,
    /// Вложение в правку именованного ввода не переносится безопасно.
    #[error("attachment unsupported")]
    AttachmentUnsupported,
    #[error(transparent)]
    Db(#[from] sqlx::Error),
}

/// Проверка под уже взятой очередью: регистрация защиты берёт ту же очередь,
/// поэтому отказ не расходится с последующей записью команды.
pub(crate) async fn refuse_guarded(
    conn: &mut PgConnection,
    conversation_id: Uuid,
) -> Result<(), ControlError> {
    match crate::guarded_copy::refuse_if_guarded_in_tx(conn, conversation_id).await {
        Ok(()) => Ok(()),
        Err(crate::guarded_copy::GuardedCopyError::Protected) => Err(ControlError::GuardedCopy),
        Err(crate::guarded_copy::GuardedCopyError::Db(error)) => Err(ControlError::Db(error)),
        Err(other) => Err(ControlError::Db(other.into())),
    }
}

pub async fn cancel_input(
    pool: &PgPool,
    owner_id: Uuid,
    input_id: Uuid,
    idempotency_key: &str,
    correlation_id: Uuid,
) -> Result<CancelOutcome, ControlError> {
    idempotency::validate_key(idempotency_key)
        .map_err(|reason| ControlError::InvalidRequest { reason })?;
    const OPERATION: &str = "cancel_input";
    let hash = idempotency::request_hash(OPERATION, &json!({"input_id": input_id}));
    let idempotency_key = idempotency_key.to_owned();
    crate::db::in_tx(pool, move |conn| {
        Box::pin(async move {
    crate::go_named::prelock_named_pair_for_input_in_tx(&mut *conn, owner_id, input_id).await?;
    let queue: LockedQueue = sqlx::query_as(
        "select q.* from queue_state q
         join inputs i on i.conversation_id = q.conversation_id
         join conversations c on c.id = q.conversation_id
         where i.id = $1 and i.owner_id = $2 and c.owner_id = $2 for update of q",
    )
    .bind(input_id)
    .bind(owner_id)
    .fetch_optional(&mut *conn)
    .await?
    .ok_or(ControlError::NotFound)?;
    if let Some(outcome) = lookup(&mut *conn, owner_id, &idempotency_key, OPERATION, &hash).await? {
        return Ok(outcome);
    }
    let (state, command_id, execution_id): (String, Uuid, Option<Uuid>) =
        sqlx::query_as("select i.state, i.command_id, c.execution_id from inputs i join commands c on c.id = i.command_id where i.id = $1")
            .bind(input_id)
            .fetch_one(&mut *conn)
            .await?;
    let state = state
        .parse()
        .map_err(|error| sqlx::Error::Decode(Box::new(error)))?;
    let outcome = match state {
        InputState::Queued => {
            // «Отправить сейчас» мог уже создать вливание: отмена ввода должна
            // погасить его в той же транзакции, иначе отменённый текст всё равно
            // уедет в идущий ход. Ушедшее на машину вливание отменяем только
            // отказом: вслепую помечать его завершённым нельзя.
            let steers: Vec<(Uuid, String, bool)> = sqlx::query_as(
                "select id, delivery_state, dispatch_claimed_at is not null from commands
                 where kind in ('steer_input','go_steer') and target_command_id = $1
                   and delivery_state <> 'completed'
                 order by created_at, id",
            )
            .bind(command_id)
            .fetch_all(&mut *conn)
            .await?;
            if steers
                .iter()
                .any(|(_, state, claimed)| state != "pending" || *claimed)
            {
                return Err(ControlError::InvalidRequest {
                    reason: "steer_in_flight",
                });
            }
            if !steers.is_empty() {
                let ids: Vec<Uuid> = steers.into_iter().map(|(id, _, _)| id).collect();
                sqlx::query(
                    "update commands set delivery_state = 'completed',
                            completed_at = coalesce(completed_at, now()),
                            result = jsonb_build_object('cancelled', true)
                     where id = any($1)",
                )
                .bind(&ids)
                .execute(&mut *conn)
                .await?;
            }
            cancel_local_input(
                conn,
                queue.conversation_id,
                input_id,
                command_id,
                execution_id,
                DeliveryState::Held,
                correlation_id,
            )
            .await?;
            CancelOutcome::Cancelled
        }
        InputState::Dispatched | InputState::OnMachine => {
            if crate::go_native_approval::lifecycle::native_input_fact_resolved_in_tx(
                &mut *conn,
                command_id,
                "cancel_lost",
            )
            .await?
            {
                // Исход уже закрыт как проигранный/поздний: новая команда
                // получила бы терминал без нового факта и осталась бы сиротой.
                CancelOutcome::TooLate { state }
            } else {
                sqlx::query("update inputs set cancel_requested = true where id = $1")
                    .bind(input_id)
                    .execute(&mut *conn)
                    .await?;
                let cancel_command_id =
                    target_command(&mut *conn, command_id, "cancel_input").await?;
                events::append(
                    &mut *conn,
                    NewEvent {
                        scope: Scope::Conversation {
                            id: queue.conversation_id,
                        },
                        kind: "input_state_changed",
                        conversation_id: Some(queue.conversation_id),
                        execution_id,
                        payload: json!({"input_id": input_id, "state": state, "cancel_requested": true}),
                        correlation_id,
                    },
                )
                .await?;
                CancelOutcome::CancelRequested { cancel_command_id }
            }
        }
        InputState::Cancelled => CancelOutcome::Cancelled,
        state => CancelOutcome::TooLate { state },
    };
    record(
        &mut *conn,
        owner_id,
        &idempotency_key,
        OPERATION,
        &hash,
        queue.conversation_id,
        &outcome,
    )
    .await?;
    Ok(outcome)
        })
    })
    .await
}

async fn cancel_local_input(
    conn: &mut PgConnection,
    conversation_id: Uuid,
    input_id: Uuid,
    command_id: Uuid,
    execution_id: Option<Uuid>,
    delivery: DeliveryState,
    correlation_id: Uuid,
) -> Result<(), sqlx::Error> {
    if crate::go_native_approval::lifecycle::is_native_input_command_in_tx(&mut *conn, command_id)
        .await?
    {
        return crate::go_native_approval::lifecycle::cancel_queued_native_input_in_tx(
            conn,
            conversation_id,
            input_id,
            command_id,
            correlation_id,
        )
        .await;
    }
    sqlx::query("update inputs set state = 'cancelled', cancel_requested = false where id = $1")
        .bind(input_id)
        .execute(&mut *conn)
        .await?;
    crate::inplace_jobs::wait::note_input_state_in_tx(
        conn,
        conversation_id,
        input_id,
        "cancelled",
        None,
        correlation_id,
    )
    .await?;
    crate::go_named::cancel_named_turn_for_command_in_tx(conn, command_id).await?;
    complete_deliver_in_tx(conn, command_id, delivery, InputState::Cancelled).await?;
    events::append(
        conn,
        NewEvent {
            scope: Scope::Conversation {
                id: conversation_id,
            },
            kind: "input_state_changed",
            conversation_id: Some(conversation_id),
            execution_id,
            payload: json!({"input_id": input_id, "state": "cancelled"}),
            correlation_id,
        },
    )
    .await?;
    Ok(())
}

pub async fn request_stop(
    pool: &PgPool,
    owner_id: Uuid,
    conversation_id: Uuid,
    idempotency_key: &str,
    correlation_id: Uuid,
) -> Result<StopOutcome, ControlError> {
    idempotency::validate_key(idempotency_key)
        .map_err(|reason| ControlError::InvalidRequest { reason })?;
    let idempotency_key = idempotency_key.to_owned();
    crate::db::in_tx(pool, move |conn| {
        Box::pin(async move {
            request_stop_in_tx(
                &mut *conn,
                owner_id,
                conversation_id,
                &idempotency_key,
                correlation_id,
            )
            .await
        })
    })
    .await
}

/// На какой ход и какую отметку прогресса рассчитано автоматическое прерывание.
#[derive(Clone, Copy, Debug)]
pub struct InterruptGuard {
    pub turn_id: Uuid,
    pub progress_checkpoint: u64,
}

/// Прерывание внутри уже открытой транзакции: кнопка владельца и обычные вызовы.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn request_stop_in_tx(
    conn: &mut PgConnection,
    owner_id: Uuid,
    conversation_id: Uuid,
    idempotency_key: &str,
    correlation_id: Uuid,
) -> Result<StopOutcome, ControlError> {
    request_stop_guarded_in_tx(
        conn,
        owner_id,
        conversation_id,
        idempotency_key,
        correlation_id,
        None,
    )
    .await
}

/// Прерывание с охраной хода: воркер выполняет его, только если идёт тот же ход и после
/// отметки не было прогресса. Ключ идемпотентности обязан называть ход и эпизод:
/// прежний результат другого хода повторять нельзя. Команда с охраной берётся только
/// своя, а не любая невыполненная: старый interrupt прошлого хода не заменяет новый.
#[allow(clippy::too_many_arguments)]
pub async fn request_stop_guarded_in_tx(
    conn: &mut PgConnection,
    owner_id: Uuid,
    conversation_id: Uuid,
    idempotency_key: &str,
    correlation_id: Uuid,
    guard: Option<InterruptGuard>,
) -> Result<StopOutcome, ControlError> {
    const OPERATION: &str = "request_stop";
    // Прежний хеш без охраны сохраняет повтор старых ключей.
    let hash = match guard {
        None => idempotency::request_hash(OPERATION, &json!({"conversation_id": conversation_id})),
        Some(guard) => idempotency::request_hash(
            OPERATION,
            &json!({"conversation_id": conversation_id, "turn_id": guard.turn_id}),
        ),
    };
    {
        let manual_wake = if guard.is_none() {
            Some(wake::prelock(conn, owner_id, conversation_id).await?)
        } else {
            None
        };
        let mut queue = lock_conversation(&mut *conn, owner_id, conversation_id).await?;
        if let Some(outcome) =
            lookup(&mut *conn, owner_id, idempotency_key, OPERATION, &hash).await?
        {
            return Ok(outcome);
        }
        // Прерывание останавливает только текущий ход: очередь продолжает жить,
        // а `owner_stop_input_seq` не даёт автоматически возобновить именно его.
        mark_owner_stop(&mut *conn, conversation_id, false).await?;
        crate::crunch::clear_resume_in_tx(&mut *conn, conversation_id, None, correlation_id)
            .await?;
        let slot = match &manual_wake {
            Some(prelocked) => wake::revoke(conn, &mut queue, prelocked, correlation_id).await?,
            None => queue.slot()?,
        };
        let live = executions::live(&mut *conn, conversation_id).await?;
        let interrupt_command_id = if let Some((execution_id, generation, _)) = live {
            let expected = guard.map(|g| g.turn_id.to_string());
            let existing: Option<Uuid> = sqlx::query_scalar(
                "select id from commands where conversation_id = $1 and kind = 'interrupt'
             and execution_id = $2 and execution_generation = $3 and delivery_state <> 'completed'
             and payload->>'expected_turn_id' is not distinct from $4
             order by created_at, id limit 1",
            )
            .bind(conversation_id)
            .bind(execution_id)
            .bind(generation)
            .bind(&expected)
            .fetch_optional(&mut *conn)
            .await?;
            Some(if let Some(existing) = existing {
                existing
            } else {
                let command_id = Uuid::now_v7();
                let mut payload =
                    json!({"execution_id": execution_id, "execution_generation": generation});
                if let Some(guard) = guard {
                    payload["expected_turn_id"] = json!(guard.turn_id);
                    payload["progress_checkpoint"] = json!(guard.progress_checkpoint);
                }
                let machine_id: Uuid = sqlx::query_scalar(
                    "insert into commands (id, machine_id, conversation_id, execution_id,
                                       execution_generation, kind, payload, delivery_state)
                 select $1, machine_id, id, $3, $4, 'interrupt', $5, 'pending'
                 from conversations where id = $2 returning machine_id",
                )
                .bind(command_id)
                .bind(conversation_id)
                .bind(execution_id)
                .bind(generation)
                .bind(payload)
                .fetch_one(&mut *conn)
                .await?;
                notify_outbox(&mut *conn, machine_id).await?;
                command_id
            })
        } else {
            None
        };
        let withdraw_command_id = withdraw_dispatch(&mut *conn, &slot).await?;
        let outcome = StopOutcome::Requested {
            interrupt_command_id,
            withdraw_command_id,
        };
        record(
            &mut *conn,
            owner_id,
            idempotency_key,
            OPERATION,
            &hash,
            conversation_id,
            &outcome,
        )
        .await?;
        Ok(outcome)
    }
}

pub(crate) const COMPACT_OPERATION: &str = "request_compaction";

pub(crate) fn compact_hash(conversation: Uuid) -> Vec<u8> {
    idempotency::request_hash(COMPACT_OPERATION, &json!({"conversation_id": conversation}))
}

pub(crate) async fn check_compact_rewind(
    conn: &mut PgConnection,
    conversation: Uuid,
) -> Result<(), ControlError> {
    if crate::rewinds::live_fenced(conn, conversation).await? {
        return Err(ControlError::InvalidRequest {
            reason: "rewind_retiring",
        });
    }
    // Свежая сессия без истории начала бы ход, не зная разговора.
    if crate::rewinds::unresolved(conn, conversation).await? {
        return Err(ControlError::InvalidRequest {
            reason: "rewind_unseeded",
        });
    }
    Ok(())
}

pub(crate) fn mark_compaction_requested(queue: &mut LockedQueue) {
    for reason in &mut queue.pause_reasons.0 {
        if let PauseReason::SessionStuck { compaction }
        | PauseReason::ContextExhausted { compaction } = reason
        {
            *compaction = Some(CompactionProgress::Requested);
        }
    }
}

/// Сжатие тратит токены, поэтому только по действию владельца: между ходами живого
/// исполнения. В паузах, которые оно лечит, прогресс помечается в причине.
pub async fn request_compaction(
    pool: &PgPool,
    owner_id: Uuid,
    conversation_id: Uuid,
    idempotency_key: &str,
    correlation_id: Uuid,
) -> Result<CompactOutcome, ControlError> {
    idempotency::validate_key(idempotency_key)
        .map_err(|reason| ControlError::InvalidRequest { reason })?;
    const OPERATION: &str = COMPACT_OPERATION;
    let hash = compact_hash(conversation_id);
    let idempotency_key = idempotency_key.to_owned();
    crate::db::in_tx(pool, move |conn| {
        Box::pin(async move {
            let mut queue = lock_conversation(&mut *conn, owner_id, conversation_id).await?;
            refuse_guarded(&mut *conn, conversation_id).await?;
            if let Some(outcome) =
                lookup(&mut *conn, owner_id, &idempotency_key, OPERATION, &hash).await?
            {
                return Ok(outcome);
            }
            let slot = queue.slot()?;
            if slot != RunSlot::Free {
                return Err(ControlError::InvalidRequest {
                    reason: "run_in_progress",
                });
            }
            let Some((execution_id, generation, ExecutionState::Running)) =
                executions::live(&mut *conn, conversation_id).await?
            else {
                return Err(ControlError::InvalidRequest {
                    reason: "no_live_execution",
                });
            };
            if crate::go_native_approval::execution_pinned(&mut *conn, execution_id).await? {
                return Err(ControlError::InvalidRequest {
                    reason: "named_conversation",
                });
            }
            check_compact_rewind(conn, conversation_id).await?;
            let existing: Option<Uuid> = sqlx::query_scalar(
                "select id from commands where conversation_id = $1 and kind = 'compact_session'
                 and execution_id = $2 and execution_generation = $3
                 and delivery_state <> 'completed' order by created_at, id limit 1",
            )
            .bind(conversation_id)
            .bind(execution_id)
            .bind(generation)
            .fetch_optional(&mut *conn)
            .await?;
            let outcome = if let Some(command_id) = existing {
                CompactOutcome::AlreadyRequested { command_id }
            } else {
                // Только новая команда помечает паузы, существующие на момент запроса.
                mark_compaction_requested(&mut queue);
                let command_id = Uuid::now_v7();
                let machine_id: Uuid = sqlx::query_scalar(
                    "insert into commands (id, machine_id, conversation_id, execution_id,
                                   execution_generation, kind, payload, delivery_state)
                     select $1, machine_id, id, $3, $4, 'compact_session', $5, 'pending'
                     from conversations where id = $2 returning machine_id",
                )
                .bind(command_id)
                .bind(conversation_id)
                .bind(execution_id)
                .bind(generation)
                .bind(json!({"execution_id": execution_id, "execution_generation": generation}))
                .fetch_one(&mut *conn)
                .await?;
                notify_outbox(&mut *conn, machine_id).await?;
                queue
                    .save(&mut *conn, &slot, Some(execution_id), correlation_id)
                    .await?;
                CompactOutcome::Requested { command_id }
            };
            record(
                &mut *conn,
                owner_id,
                &idempotency_key,
                OPERATION,
                &hash,
                conversation_id,
                &outcome,
            )
            .await?;
            Ok(outcome)
        })
    })
    .await
}

/// Управление целью идёт командой адаптеру; состояние вернётся записью SJ. Команда
/// идемпотентна по ключу владельца; с другим ключом дублем считается только такая же
/// команда того же поколения, которую воркер ещё не забрал.
#[allow(clippy::too_many_arguments)]
pub async fn request_goal(
    pool: &PgPool,
    owner_id: Uuid,
    conversation_id: Uuid,
    action: canterlot_proto::goals::GoalAction,
    objective: Option<&str>,
    token_budget: Option<i64>,
    idempotency_key: &str,
    _correlation_id: Uuid,
    machine_capabilities: &[String],
) -> Result<GoalOutcome, ControlError> {
    idempotency::validate_key(idempotency_key)
        .map_err(|reason| ControlError::InvalidRequest { reason })?;
    if action == canterlot_proto::goals::GoalAction::Set {
        let Some(text) = objective else {
            return Err(ControlError::InvalidRequest {
                reason: "objective_required",
            });
        };
        if text.is_empty() || text.len() > canterlot_proto::goals::MAX_OBJECTIVE_BYTES {
            return Err(ControlError::InvalidRequest {
                reason: "objective_invalid",
            });
        }
    } else if objective.is_some() {
        return Err(ControlError::InvalidRequest {
            reason: "objective_unexpected",
        });
    }
    if token_budget.is_some_and(|budget| budget <= 0) {
        return Err(ControlError::InvalidRequest {
            reason: "budget_invalid",
        });
    }
    const OPERATION: &str = "request_goal";
    let hash = idempotency::request_hash(
        OPERATION,
        &json!({"conversation_id": conversation_id, "action": action.as_str(),
                "objective": objective, "token_budget": token_budget}),
    );
    let idempotency_key = idempotency_key.to_owned();
    let machine_capabilities = machine_capabilities.to_owned();
    let objective = objective.map(str::to_owned);
    crate::db::in_tx(pool, move |conn| {
        Box::pin(async move {
            let _queue = lock_conversation(&mut *conn, owner_id, conversation_id).await?;
            refuse_guarded(&mut *conn, conversation_id).await?;
            if let Some(outcome) =
                lookup(&mut *conn, owner_id, &idempotency_key, OPERATION, &hash).await?
            {
                return Ok(outcome);
            }
            let (harness, machine_id): (String, Uuid) = sqlx::query_as(
                "select harness, machine_id from conversations where id = $1 and owner_id = $2",
            )
            .bind(conversation_id)
            .bind(owner_id)
            .fetch_optional(&mut *conn)
            .await?
            .ok_or(ControlError::NotFound)?;
            if !matches!(harness.as_str(), "codex" | "claude_code") {
                return Err(ControlError::InvalidRequest {
                    reason: "unsupported_harness",
                });
            }
            if !machine_capabilities
                .iter()
                .any(|cap| cap == crate::session::CAPABILITY_GOALS_V1)
            {
                return Err(ControlError::InvalidRequest {
                    reason: "capability_missing",
                });
            }
            let Some((execution_id, generation, _)) =
                executions::live(&mut *conn, conversation_id).await?
            else {
                return Err(ControlError::InvalidRequest {
                    reason: "no_live_execution",
                });
            };
            // Цель запускает ходы сама: в прежнем, более широком режиме они пошли бы мимо
            // переключения в `read_only`, которое машина не применит.
            if matches!(
                action,
                canterlot_proto::goals::GoalAction::Set
                    | canterlot_proto::goals::GoalAction::Resume
            ) && crate::conversations::read_only_switch_blocked_in_tx(
                &mut *conn,
                conversation_id,
            )
            .await?
            {
                return Err(ControlError::CodexSandboxUnavailable);
            }
            if crate::rewinds::live_fenced(&mut *conn, conversation_id).await? {
                return Err(ControlError::InvalidRequest {
                    reason: "rewind_retiring",
                });
            }
            // Свежая сессия без истории начала бы ход, не зная разговора.
            if crate::rewinds::unresolved(&mut *conn, conversation_id).await? {
                return Err(ControlError::InvalidRequest {
                    reason: "rewind_unseeded",
                });
            }
            let payload = json!({"action": action.as_str(), "objective": objective,
                                 "token_budget": token_budget});
            // Дубль — только последняя команда, которая ещё не ушла воркеру и просит того
            // же. Сохранённую на машине команду воркер ничем больше не гасит (итог приходит
            // записью `GoalChanged`), а ожидающая команда с другим действием — не дубль:
            // иначе «снять цель» после «поставить» молча пропадает.
            let last: Option<(Uuid, String, Value)> = sqlx::query_as(
                "select id, delivery_state, payload from commands
                 where conversation_id = $1 and kind = 'goal_command'
                 and execution_id = $2 and execution_generation = $3
                 order by created_at desc, id desc limit 1",
            )
            .bind(conversation_id)
            .bind(execution_id)
            .bind(generation)
            .fetch_optional(&mut *conn)
            .await?;
            let existing = last
                .filter(|(_, state, sent)| state == "pending" && *sent == payload)
                .map(|(id, _, _)| id);
            let outcome = if let Some(command_id) = existing {
                GoalOutcome::AlreadyRequested { command_id }
            } else {
                let command_id = Uuid::now_v7();
                sqlx::query(
                    "insert into commands (id, machine_id, conversation_id, execution_id,
                                   execution_generation, kind, payload, delivery_state)
                     values ($1, $2, $3, $4, $5, 'goal_command', $6, 'pending')",
                )
                .bind(command_id)
                .bind(machine_id)
                .bind(conversation_id)
                .bind(execution_id)
                .bind(generation)
                .bind(&payload)
                .execute(&mut *conn)
                .await?;
                notify_outbox(&mut *conn, machine_id).await?;
                GoalOutcome::Requested { command_id }
            };
            record(
                &mut *conn,
                owner_id,
                &idempotency_key,
                OPERATION,
                &hash,
                conversation_id,
                &outcome,
            )
            .await?;
            Ok(outcome)
        })
    })
    .await
}

async fn lock_run(conn: &mut PgConnection, run: &ExecutionRef) -> Result<LockedQueue, sqlx::Error> {
    sqlx::query_as("select * from queue_state where conversation_id = $1 for update")
        .bind(run.conversation_id)
        .fetch_one(conn)
        .await
}

/// Факт воркера: один и тот же отказ подряд. Очередь встаёт, иначе ввод ушёл бы в тот же отказ.
pub async fn on_session_stuck_in_tx(
    conn: &mut PgConnection,
    run: &ExecutionRef,
    correlation_id: Uuid,
) -> Result<(), sqlx::Error> {
    let mut queue = lock_run(conn, run).await?;
    let stuck = |reason: &PauseReason| matches!(reason, PauseReason::SessionStuck { .. });
    if queue.pause_reasons.0.iter().any(stuck) {
        return Ok(());
    }
    queue
        .pause_reasons
        .0
        .push(PauseReason::SessionStuck { compaction: None });
    let slot = queue.slot()?;
    queue
        .save(conn, &slot, Some(run.execution_id), correlation_id)
        .await?;
    events::append(
        conn,
        queue_event(
            &queue,
            "queue_paused",
            Some(run.execution_id),
            correlation_id,
        ),
    )
    .await?;
    Ok(())
}

/// Запрос помечает только затронутые паузы. Метка принадлежит единственной
/// незавершённой команде сжатия живого поколения, пока паузу не заменили или не сняли.
pub(crate) async fn on_compaction_done_in_tx(
    conn: &mut PgConnection,
    run: &ExecutionRef,
    generation: i64,
    ok: bool,
    correlation_id: Uuid,
) -> Result<(), sqlx::Error> {
    let mut queue = lock_run(conn, run).await?;
    if !executions::live(conn, run.conversation_id)
        .await?
        .is_some_and(|(id, live_generation, _)| {
            id == run.execution_id && live_generation == generation
        })
    {
        return Ok(());
    }

    let mut changed = false;
    let mut overflow_cleared = false;
    queue.pause_reasons.0.retain_mut(|reason| {
        let overflow = matches!(reason, PauseReason::ContextExhausted { .. });
        if let PauseReason::SessionStuck { compaction }
        | PauseReason::ContextExhausted { compaction } = reason
            && *compaction == Some(CompactionProgress::Requested)
        {
            changed = true;
            if ok {
                overflow_cleared |= overflow;
                return false;
            }
            *compaction = Some(CompactionProgress::Failed);
        }
        true
    });
    if !changed {
        return Ok(());
    }
    if overflow_cleared && !queue.journal_fatal_pause {
        // Общую ошибку переполнения можно снять, пока она не нужна из-за отказа журнала.
        queue
            .pause_reasons
            .0
            .retain(|reason| *reason != PauseReason::FatalError);
    }
    let slot = queue.slot()?;
    queue
        .save(conn, &slot, Some(run.execution_id), correlation_id)
        .await?;
    events::append(
        conn,
        queue_event(
            &queue,
            if queue.pause_reasons.0.is_empty() {
                "queue_resumed"
            } else {
                "queue_paused"
            },
            Some(run.execution_id),
            correlation_id,
        ),
    )
    .await?;
    Ok(())
}

pub async fn request_stop_execution(
    pool: &PgPool,
    owner_id: Uuid,
    conversation_id: Uuid,
    force: bool,
    idempotency_key: &str,
    correlation_id: Uuid,
) -> Result<StopExecutionOutcome, ControlError> {
    idempotency::validate_key(idempotency_key)
        .map_err(|reason| ControlError::InvalidRequest { reason })?;
    const OPERATION: &str = "request_stop_execution";
    let hash = idempotency::request_hash(
        OPERATION,
        &json!({"conversation_id": conversation_id, "force": force}),
    );
    let idempotency_key = idempotency_key.to_owned();
    crate::db::in_tx(pool, move |conn| {
        Box::pin(async move {
            let manual_wake = wake::prelock(conn, owner_id, conversation_id).await?;
            let queue = lock_conversation(&mut *conn, owner_id, conversation_id).await?;
            if let Some(outcome) =
                lookup(&mut *conn, owner_id, &idempotency_key, OPERATION, &hash).await?
            {
                return Ok(outcome);
            }
            let outcome = stop_locked_in_tx(
                &mut *conn,
                queue,
                conversation_id,
                force,
                correlation_id,
                Some(&manual_wake),
            )
            .await?;
            record(
                &mut *conn,
                owner_id,
                &idempotency_key,
                OPERATION,
                &hash,
                conversation_id,
                &outcome,
            )
            .await?;
            Ok(outcome)
        })
    })
    .await
}

/// Остановка исполнения в чужой транзакции, без ключа идемпотентности: повтор ничего не меняет.
pub(crate) async fn stop_in_tx(
    conn: &mut PgConnection,
    owner_id: Uuid,
    conversation_id: Uuid,
    force: bool,
    correlation_id: Uuid,
) -> Result<StopExecutionOutcome, ControlError> {
    let queue = lock_conversation(&mut *conn, owner_id, conversation_id).await?;
    stop_locked_in_tx(conn, queue, conversation_id, force, correlation_id, None).await
}

async fn stop_locked_in_tx(
    conn: &mut PgConnection,
    mut queue: LockedQueue,
    conversation_id: Uuid,
    force: bool,
    correlation_id: Uuid,
    manual_wake: Option<&wake::PrelockedWake>,
) -> Result<StopExecutionOutcome, ControlError> {
    if let Some((_, _, ExecutionState::OwnerLost)) =
        executions::live(&mut *conn, conversation_id).await?
    {
        return Ok(StopExecutionOutcome::OwnerLost);
    }
    mark_owner_stop(&mut *conn, conversation_id, true).await?;
    // Остановка владельцем — конец сессии: открытые секреты отменяются, файлы отзываются.
    crate::secrets::on_session_end_in_tx(&mut *conn, conversation_id, correlation_id).await?;
    // Остановка родителя отменяет его ожидающие запуски; возобновление их не возвращает.
    let owner_id: Uuid = sqlx::query_scalar("select owner_id from conversations where id=$1")
        .bind(conversation_id)
        .fetch_one(&mut *conn)
        .await?;
    crate::session_tools::spawn_queue::cancel_for_parent_in_tx(
        &mut *conn,
        owner_id,
        conversation_id,
        "parent_stopped",
        correlation_id,
        Utc::now(),
        true,
    )
    .await?;
    crate::crunch::clear_resume_in_tx(&mut *conn, conversation_id, None, correlation_id).await?;
    if !queue.pause_reasons.0.contains(&PauseReason::UserStop) {
        queue.pause_reasons.0.push(PauseReason::UserStop);
    }
    let slot = match manual_wake {
        Some(prelocked) => wake::revoke(conn, &mut queue, prelocked, correlation_id).await?,
        None => queue.slot()?,
    };
    queue.save(&mut *conn, &slot, None, correlation_id).await?;
    let live = executions::live(&mut *conn, conversation_id).await?;
    let outcome = if let Some((execution_id, generation, _)) = live {
        enqueue_stop(&mut *conn, conversation_id, execution_id, generation, force).await?
    } else {
        StopExecutionOutcome::NothingToStop
    };
    withdraw_dispatch(&mut *conn, &slot).await?;
    events::append(
        &mut *conn,
        queue_event(
            &queue,
            "queue_paused",
            live.map(|(id, _, _)| id),
            correlation_id,
        ),
    )
    .await?;
    Ok(outcome)
}

/// Решение владельца по потерянному исполнению. Воркер сначала проверяет, не живо ли
/// сопровождение, и только потом завершает остаток группы.
pub async fn request_resolve_owner_lost(
    pool: &PgPool,
    owner_id: Uuid,
    conversation_id: Uuid,
    idempotency_key: &str,
) -> Result<ResolveOwnerLostOutcome, ControlError> {
    idempotency::validate_key(idempotency_key)
        .map_err(|reason| ControlError::InvalidRequest { reason })?;
    const OPERATION: &str = "resolve_owner_lost";
    let hash = idempotency::request_hash(OPERATION, &json!({"conversation_id": conversation_id}));
    let idempotency_key = idempotency_key.to_owned();
    crate::db::in_tx(pool, move |conn| {
        Box::pin(async move {
            lock_conversation(&mut *conn, owner_id, conversation_id).await?;
            if let Some(outcome) =
                lookup(&mut *conn, owner_id, &idempotency_key, OPERATION, &hash).await?
            {
                return Ok(outcome);
            }
            let outcome = match executions::live(&mut *conn, conversation_id).await? {
                Some((execution_id, generation, ExecutionState::OwnerLost)) => {
                    enqueue_resolve(&mut *conn, conversation_id, execution_id, generation).await?
                }
                _ => ResolveOwnerLostOutcome::NotOwnerLost,
            };
            record(
                &mut *conn,
                owner_id,
                &idempotency_key,
                OPERATION,
                &hash,
                conversation_id,
                &outcome,
            )
            .await?;
            Ok(outcome)
        })
    })
    .await
}

pub(crate) async fn enqueue_resolve(
    conn: &mut PgConnection,
    conversation_id: Uuid,
    execution_id: Uuid,
    generation: i64,
) -> Result<ResolveOwnerLostOutcome, sqlx::Error> {
    let existing: Option<Uuid> = sqlx::query_scalar(
        "select id from commands where conversation_id = $1 and kind = 'resolve_owner_lost'
             and execution_id = $2 and execution_generation = $3 and delivery_state <> 'completed'
         order by created_at, id limit 1",
    )
    .bind(conversation_id)
    .bind(execution_id)
    .bind(generation)
    .fetch_optional(&mut *conn)
    .await?;
    if let Some(command_id) = existing {
        return Ok(ResolveOwnerLostOutcome::AlreadyRequested { command_id });
    }
    let command_id = Uuid::now_v7();
    let machine_id: Uuid = sqlx::query_scalar(
        "insert into commands (id, machine_id, conversation_id, execution_id,
                               execution_generation, kind, payload, delivery_state)
         select $1, machine_id, id, $3, $4, 'resolve_owner_lost', '{}', 'pending'
         from conversations where id = $2 returning machine_id",
    )
    .bind(command_id)
    .bind(conversation_id)
    .bind(execution_id)
    .bind(generation)
    .fetch_one(&mut *conn)
    .await?;
    notify_outbox(&mut *conn, machine_id).await?;
    Ok(ResolveOwnerLostOutcome::Requested { command_id })
}

pub(crate) async fn withdraw_dispatch(
    conn: &mut PgConnection,
    slot: &RunSlot,
) -> Result<Option<Uuid>, sqlx::Error> {
    if let RunSlot::Dispatching { input_id, .. } = slot {
        let command_id: Option<Uuid> = sqlx::query_scalar(
            "select command_id from inputs where id = $1 and state in ('dispatched', 'on_machine')",
        )
        .bind(input_id)
        .fetch_optional(&mut *conn)
        .await?;
        if let Some(command_id) = command_id {
            if crate::go_native_approval::lifecycle::native_input_fact_resolved_in_tx(
                &mut *conn,
                command_id,
                "withdraw_refused",
            )
            .await?
            {
                return Ok(None);
            }
            return Ok(Some(
                target_command(conn, command_id, "withdraw_input").await?,
            ));
        }
    }
    Ok(None)
}

pub async fn continue_queue(
    pool: &PgPool,
    owner_id: Uuid,
    conversation_id: Uuid,
    idempotency_key: &str,
    correlation_id: Uuid,
) -> Result<ContinueOutcome, ControlError> {
    idempotency::validate_key(idempotency_key)
        .map_err(|reason| ControlError::InvalidRequest { reason })?;
    const OPERATION: &str = "continue_queue";
    let hash = idempotency::request_hash(OPERATION, &json!({"conversation_id": conversation_id}));
    let idempotency_key = idempotency_key.to_owned();
    crate::db::in_tx(pool, move |conn| {
        Box::pin(async move {
            let _queue = lock_conversation(&mut *conn, owner_id, conversation_id).await?;
            refuse_guarded(&mut *conn, conversation_id).await?;
            if let Some(outcome) =
                lookup(&mut *conn, owner_id, &idempotency_key, OPERATION, &hash).await?
            {
                return Ok(outcome);
            }
            let outcome =
                continue_queue_in_tx(&mut *conn, owner_id, conversation_id, correlation_id).await?;
            record(
                &mut *conn,
                owner_id,
                &idempotency_key,
                OPERATION,
                &hash,
                conversation_id,
                &outcome,
            )
            .await?;
            Ok(outcome)
        })
    })
    .await
}

pub async fn continue_queue_in_tx(
    conn: &mut PgConnection,
    owner_id: Uuid,
    conversation_id: Uuid,
    correlation_id: Uuid,
) -> Result<ContinueOutcome, ControlError> {
    let mut queue = lock_conversation(conn, owner_id, conversation_id).await?;
    refuse_guarded(conn, conversation_id).await?;
    let owner_lost: bool = sqlx::query_scalar(
        "select exists(select 1 from executions where conversation_id = $1 and state = 'owner_lost')",
    )
    .bind(conversation_id)
    .fetch_one(&mut *conn)
    .await?;
    let (remaining, removed): (Vec<_>, Vec<_>) = std::mem::take(&mut queue.pause_reasons.0)
        .into_iter()
        .partition(|reason| {
            matches!(reason, PauseReason::RestorePending)
                || (owner_lost && *reason == PauseReason::OwnerLost)
        });
    for reason in &removed {
        if let PauseReason::UnconfirmedDelivery { input_id } = reason {
            crate::inplace_jobs::wait::close_unconfirmed_in_tx(
                &mut *conn,
                conversation_id,
                *input_id,
                correlation_id,
            )
            .await?;
        }
    }
    let outcome = ContinueOutcome { removed, remaining };
    queue.pause_reasons.0 = outcome.remaining.clone();
    crate::quota_lifecycle::clear_manual_pi_pauses_in_tx(&mut *conn, conversation_id).await?;
    crate::delivery::repeated_failure::reset_streak_in_tx(conn, &mut queue).await?;
    queue
        .save(conn, &queue.slot()?, None, correlation_id)
        .await?;
    events::append(
        conn,
        queue_event(
            &queue,
            if outcome.remaining.is_empty() {
                "queue_resumed"
            } else {
                "queue_paused"
            },
            None,
            correlation_id,
        ),
    )
    .await?;
    Ok(outcome)
}

pub(crate) async fn lock_conversation(
    conn: &mut PgConnection,
    owner_id: Uuid,
    conversation_id: Uuid,
) -> Result<LockedQueue, ControlError> {
    sqlx::query_as(
        "select q.* from queue_state q join conversations c on c.id = q.conversation_id
         where q.conversation_id = $1 and c.owner_id = $2 for update of q",
    )
    .bind(conversation_id)
    .bind(owner_id)
    .fetch_optional(conn)
    .await?
    .ok_or(ControlError::NotFound)
}

pub(crate) async fn lookup<T: DeserializeOwned>(
    conn: &mut PgConnection,
    owner_id: Uuid,
    key: &str,
    operation: &str,
    hash: &[u8],
) -> Result<Option<T>, ControlError> {
    match idempotency::lookup(conn, owner_id, key, operation, hash).await? {
        Begin::New => Ok(None),
        Begin::Conflict => Err(ControlError::IdempotencyConflict),
        Begin::Replay(response) => serde_json::from_value(response)
            .map(Some)
            .map_err(|error| sqlx::Error::Decode(Box::new(error)).into()),
    }
}

pub(crate) async fn record<T: Serialize>(
    conn: &mut PgConnection,
    owner_id: Uuid,
    key: &str,
    operation: &str,
    hash: &[u8],
    conversation_id: Uuid,
    outcome: &T,
) -> Result<(), ControlError> {
    let response =
        serde_json::to_value(outcome).map_err(|error| sqlx::Error::Encode(Box::new(error)))?;
    if idempotency::record(
        conn,
        owner_id,
        key,
        operation,
        hash,
        &response,
        Some(conversation_id),
    )
    .await?
    {
        Ok(())
    } else {
        Err(ControlError::IdempotencyConflict)
    }
}

async fn enqueue_stop(
    conn: &mut PgConnection,
    conversation_id: Uuid,
    execution_id: Uuid,
    generation: i64,
    force: bool,
) -> Result<StopExecutionOutcome, sqlx::Error> {
    let existing: Option<Uuid> = sqlx::query_scalar(
        "select id from commands where conversation_id = $1 and kind = 'stop_execution'
             and execution_id = $2 and execution_generation = $3 and delivery_state <> 'completed'
             and payload->>'force' = $4 order by created_at, id limit 1",
    )
    .bind(conversation_id)
    .bind(execution_id)
    .bind(generation)
    .bind(if force { "true" } else { "false" })
    .fetch_optional(&mut *conn)
    .await?;
    if let Some(command_id) = existing {
        return Ok(StopExecutionOutcome::AlreadyRequested { command_id });
    }
    let command_id = Uuid::now_v7();
    let machine_id: Uuid = sqlx::query_scalar(
        "insert into commands (id, machine_id, conversation_id, execution_id,
                                       execution_generation, kind, payload, delivery_state)
                 select $1, machine_id, id, $3, $4, 'stop_execution', $5, 'pending'
                 from conversations where id = $2 returning machine_id",
    )
    .bind(command_id)
    .bind(conversation_id)
    .bind(execution_id)
    .bind(generation)
    .bind(json!({"force": force}))
    .fetch_one(&mut *conn)
    .await?;
    notify_outbox(&mut *conn, machine_id).await?;
    Ok(StopExecutionOutcome::Requested { command_id, force })
}

/// Хаб отказался от записи журнала этого исполнения: очередь встаёт с видимой причиной,
/// а исполнение останавливается обычным путём, и остаток журнала применяется как всегда.
pub(crate) async fn stop_after_refused_record_in_tx(
    conn: &mut PgConnection,
    conversation_id: Uuid,
    execution_id: Uuid,
    correlation_id: Uuid,
) -> Result<(), sqlx::Error> {
    let mut queue: LockedQueue =
        sqlx::query_as("select * from queue_state where conversation_id = $1 for update")
            .bind(conversation_id)
            .fetch_one(&mut *conn)
            .await?;
    let Some((live, generation, state)) = executions::live(&mut *conn, conversation_id).await?
    else {
        return Ok(());
    };
    if live != execution_id || state == ExecutionState::OwnerLost {
        return Ok(());
    }
    if !queue.pause_reasons.0.contains(&PauseReason::FatalError) {
        queue.pause_reasons.0.push(PauseReason::FatalError);
        let slot = queue.slot()?;
        queue
            .save(&mut *conn, &slot, Some(execution_id), correlation_id)
            .await?;
        events::append(
            &mut *conn,
            queue_event(&queue, "queue_paused", Some(execution_id), correlation_id),
        )
        .await?;
    }
    if !queue.journal_fatal_pause {
        sqlx::query("update queue_state set journal_fatal_pause = true where conversation_id = $1")
            .bind(conversation_id)
            .execute(&mut *conn)
            .await?;
    }
    enqueue_stop(conn, conversation_id, execution_id, generation, true).await?;
    Ok(())
}

async fn mark_owner_stop(
    conn: &mut PgConnection,
    conversation_id: Uuid,
    execution_stop: bool,
) -> Result<(), sqlx::Error> {
    sqlx::query("update executions e set owner_stop_requested=owner_stop_requested or $2,owner_stop_input_seq=greatest(owner_stop_input_seq,coalesce((select max(i.input_seq) from inputs i join commands c on c.id=i.command_id where c.execution_id=e.id),0)) where e.conversation_id=$1 and e.state not in ('stopped','failed','owner_lost')")
        .bind(conversation_id).bind(execution_stop).execute(conn).await?;
    Ok(())
}

async fn target_command(
    conn: &mut PgConnection,
    target_command_id: Uuid,
    kind: &str,
) -> Result<Uuid, sqlx::Error> {
    let existing: Option<Uuid> = sqlx::query_scalar(
        "select c.id from commands c join commands target on target.id = c.target_command_id
         where c.target_command_id = $1 and c.kind = $2 and c.delivery_state <> 'completed'
           and c.payload->>'target_dispatch_attempt' = target.dispatch_attempt::text
         order by c.created_at, c.id limit 1",
    )
    .bind(target_command_id)
    .bind(kind)
    .fetch_optional(&mut *conn)
    .await?;
    if let Some(existing) = existing {
        return Ok(existing);
    }
    let command_id = Uuid::now_v7();
    let machine_id: Uuid = sqlx::query_scalar(
        "insert into commands (id, machine_id, conversation_id, execution_id,
                               execution_generation, kind, payload, target_command_id, delivery_state)
         select $1, machine_id, conversation_id, execution_id, execution_generation, $3,
                jsonb_build_object('target_command_id', id, 'target_dispatch_attempt', dispatch_attempt), id, 'pending'
         from commands where id = $2 and kind in ('deliver_input','go_input','go_native_input') returning machine_id",
    )
    .bind(command_id)
    .bind(target_command_id)
    .bind(kind)
    .fetch_one(&mut *conn)
    .await?;
    notify_outbox(conn, machine_id).await?;
    Ok(command_id)
}

pub(crate) async fn notify_outbox(
    conn: &mut PgConnection,
    machine_id: Uuid,
) -> Result<(), sqlx::Error> {
    sqlx::query("select pg_notify('canterlot_outbox', $1::text)")
        .bind(machine_id.to_string())
        .execute(conn)
        .await?;
    Ok(())
}

fn queue_event(
    queue: &LockedQueue,
    kind: &'static str,
    execution_id: Option<Uuid>,
    correlation_id: Uuid,
) -> NewEvent {
    NewEvent {
        scope: Scope::Conversation {
            id: queue.conversation_id,
        },
        kind,
        conversation_id: Some(queue.conversation_id),
        execution_id,
        payload: json!({"pause_reasons": queue.pause_reasons.0}),
        correlation_id,
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum SendNowOutcome {
    Requested { steer_command_id: Uuid },
    AlreadyRequested { steer_command_id: Uuid },
}

/// «Отправить сейчас»: влить ожидающий ввод в идущий ход, не открывая нового.
/// Действителен, только пока ввод ещё в очереди, а ход идёт; иначе 400 с
/// причиной, которую PWA показывает подписью. Идемпотентен по ключу, а при
/// другом ключе на тот же ввод возвращает существующую команду.
pub async fn request_send_now(
    pool: &PgPool,
    owner_id: Uuid,
    conversation_id: Uuid,
    input_id: Uuid,
    idempotency_key: &str,
    correlation_id: Uuid,
    machine_capabilities: &[String],
) -> Result<SendNowOutcome, ControlError> {
    idempotency::validate_key(idempotency_key)
        .map_err(|reason| ControlError::InvalidRequest { reason })?;
    let idempotency_key = idempotency_key.to_owned();
    let machine_capabilities = machine_capabilities.to_owned();
    crate::db::in_tx(pool, move |conn| {
        Box::pin(async move {
            request_send_now_in_tx(
                &mut *conn,
                owner_id,
                conversation_id,
                input_id,
                &idempotency_key,
                correlation_id,
                &machine_capabilities,
            )
            .await
        })
    })
    .await
}

/// «Отправить сейчас» внутри открытой транзакции: спасатель зависит от блокировки
/// очереди и не может открыть вторую транзакцию.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn request_send_now_in_tx(
    conn: &mut PgConnection,
    owner_id: Uuid,
    conversation_id: Uuid,
    input_id: Uuid,
    idempotency_key: &str,
    correlation_id: Uuid,
    machine_capabilities: &[String],
) -> Result<SendNowOutcome, ControlError> {
    const OPERATION: &str = "request_send_now";
    let hash = idempotency::request_hash(
        OPERATION,
        &json!({"conversation_id": conversation_id, "input_id": input_id}),
    );
    {
        let queue = lock_conversation(&mut *conn, owner_id, conversation_id).await?;
        if let Some(outcome) =
            lookup(&mut *conn, owner_id, idempotency_key, OPERATION, &hash).await?
        {
            return Ok(outcome);
        }
        refuse_guarded(&mut *conn, conversation_id).await?;
        if crate::go_named::is_named_conversation_in_tx(&mut *conn, conversation_id).await? {
            return Err(ControlError::InvalidRequest {
                reason: "named_conversation",
            });
        }
        if queue.closed {
            return Err(ControlError::InvalidRequest {
                reason: "conversation_closed",
            });
        }
        let input: Option<(String, Uuid)> = sqlx::query_as(
            "select i.state, i.command_id from inputs i
                 where i.id = $1 and i.conversation_id = $2 and i.quota_wake_revoked_at is null",
        )
        .bind(input_id)
        .bind(conversation_id)
        .fetch_optional(&mut *conn)
        .await?;
        let (state, deliver_command_id) = input.ok_or(ControlError::NotFound)?;
        if state != InputState::Queued.as_str() {
            return Err(ControlError::InvalidRequest {
                reason: "input_not_queued",
            });
        }
        // Ход идёт, только если слот занят им и исполнение живое.
        let live = executions::live(&mut *conn, conversation_id).await?;
        let (execution_id, generation, exec_state) = live.ok_or(ControlError::InvalidRequest {
            reason: "no_running_turn",
        })?;
        if crate::go_native_approval::execution_pinned(&mut *conn, execution_id).await? {
            return Err(ControlError::InvalidRequest {
                reason: "named_conversation",
            });
        }
        if crate::rewinds::fenced(&mut *conn, execution_id).await? {
            return Err(ControlError::InvalidRequest {
                reason: "rewind_retiring",
            });
        }
        if crate::rewinds::unresolved(&mut *conn, conversation_id).await? {
            return Err(ControlError::InvalidRequest {
                reason: "rewind_unseeded",
            });
        }
        if !matches!(exec_state, ExecutionState::Running) {
            return Err(ControlError::InvalidRequest {
                reason: "no_running_turn",
            });
        }
        if !matches!(queue.slot()?, RunSlot::Running { .. }) {
            return Err(ControlError::InvalidRequest {
                reason: "no_running_turn",
            });
        }
        let running_input_id = match queue.slot()? {
            RunSlot::Running { input_id } => input_id,
            _ => {
                return Err(ControlError::InvalidRequest {
                    reason: "no_running_turn",
                });
            }
        };
        let running_command_id: Uuid =
            sqlx::query_scalar("select command_id from inputs where id = $1")
                .bind(running_input_id)
                .fetch_one(&mut *conn)
                .await?;
        let (harness, machine_id): (String, Uuid) =
            sqlx::query_as("select harness, machine_id from conversations where id = $1")
                .bind(conversation_id)
                .fetch_one(&mut *conn)
                .await?;
        if !matches!(
            harness.as_str(),
            "claude_code" | "codex" | "opencode" | "pi"
        ) {
            return Err(ControlError::InvalidRequest {
                reason: "unsupported_harness",
            });
        }
        if !machine_capabilities
            .iter()
            .any(|capability| capability == crate::session::CAPABILITY_SEND_NOW_V1)
        {
            return Err(ControlError::InvalidRequest {
                reason: "capability_missing",
            });
        }
        // Идущий ход шире, чем просил владелец: вливать в него нельзя, пока переключение в
        // `read_only` не применить.
        if crate::conversations::read_only_switch_blocked_in_tx(&mut *conn, conversation_id).await?
        {
            return Err(ControlError::CodexSandboxUnavailable);
        }
        // Открытый запрос или сжатие: вливать некуда, отказ с подписью.
        let open_requests: i64 = sqlx::query_scalar(crate::requests::LIVE_OPEN_REQUESTS)
            .bind(conversation_id)
            .fetch_one(&mut *conn)
            .await?;
        let awaiting: bool = sqlx::query_scalar::<_, Option<bool>>(
            "select phase in ('awaiting_permission', 'awaiting_answer') from executions
                 where id = $1",
        )
        .bind(execution_id)
        .fetch_one(&mut *conn)
        .await?
        .unwrap_or(false);
        if open_requests > 0 || awaiting {
            return Err(ControlError::InvalidRequest {
                reason: "request_open",
            });
        }
        if queue
            .hold_reasons
            .0
            .contains(&HoldReason::ContextMaintenance)
        {
            return Err(ControlError::InvalidRequest {
                reason: "compacting",
            });
        }
        let compacting: bool = sqlx::query_scalar(
                "select exists(select 1 from commands where conversation_id = $1
                 and kind = 'compact_session' and execution_id = $2 and delivery_state <> 'completed')",
            )
            .bind(conversation_id)
            .bind(execution_id)
            .fetch_one(&mut *conn)
            .await?;
        if compacting {
            return Err(ControlError::InvalidRequest {
                reason: "compacting",
            });
        }
        // Повтор другим ключом: та же команда, нового хода нет.
        let existing: Option<Uuid> = sqlx::query_scalar(
            "select id from commands where kind in ('steer_input','go_steer') and target_command_id = $1
                 and delivery_state <> 'completed' order by created_at, id limit 1",
        )
        .bind(deliver_command_id)
        .fetch_optional(&mut *conn)
        .await?;
        let outcome = if let Some(existing) = existing {
            SendNowOutcome::AlreadyRequested {
                steer_command_id: existing,
            }
        } else {
            let attachment_ids: Value = sqlx::query_scalar(
                    "select coalesce(payload->'attachment_ids', '[]'::jsonb) from commands where id = $1",
                )
                .bind(deliver_command_id)
                .fetch_optional(&mut *conn)
                .await?
                .unwrap_or(Value::Array(Vec::new()));
            // Текст и заметки собираются той же операцией, что при обычной выдаче: иначе
            // свободная заметка пропустила бы влитый ввод, а привязанная прошлой выдачей
            // осталась бы у принятого ввода, не побывав в тексте. `note_ids` говорит
            // квитанции, какие заметки в этом тексте были.
            let envelope =
                crate::rewinds::notes_envelope(&mut *conn, conversation_id, deliver_command_id)
                    .await?;
            let fits = |content: &Value| {
                envelope
                    .as_ref()
                    .is_none_or(|payload| crate::rewinds::fits_with_content(payload, content))
            };
            let noted =
                super::dispatch::with_service_notes(&mut *conn, conversation_id, input_id, &fits)
                    .await?;
            let steer_command_id = Uuid::now_v7();
            sqlx::query(
                    "insert into commands (id, machine_id, conversation_id, execution_id,
                                   execution_generation, kind, payload, target_command_id, delivery_state,
                                   dispatch_attempt)
                 values ($1, $2, $3, $4, $5, 'steer_input', $6, $7, 'pending', 0)",
                )
                .bind(steer_command_id)
                .bind(machine_id)
                .bind(conversation_id)
                .bind(execution_id)
                .bind(generation)
                .bind(json!({
                    "input_id": input_id,
                    "conversation_id": conversation_id,
                    "content": noted.content,
                    "note_ids": noted.notes,
                    "attachment_ids": attachment_ids,
                    "expected_running_command_id": running_command_id.to_string(),
                }))
                .bind(deliver_command_id)
                .execute(&mut *conn)
                .await?;
            notify_outbox(&mut *conn, machine_id).await?;
            // Другие вкладки видят, что ввод уже вливается.
            events::append(
                &mut *conn,
                NewEvent {
                    scope: Scope::Conversation {
                        id: conversation_id,
                    },
                    kind: "input_state_changed",
                    conversation_id: Some(conversation_id),
                    execution_id: Some(execution_id),
                    payload: json!({
                        "input_id": input_id,
                        "state": "queued",
                        "cause": "steer_requested",
                        "command_id": steer_command_id,
                    }),
                    correlation_id,
                },
            )
            .await?;
            SendNowOutcome::Requested { steer_command_id }
        };
        record(
            &mut *conn,
            owner_id,
            idempotency_key,
            OPERATION,
            &hash,
            conversation_id,
            &outcome,
        )
        .await?;
        Ok(outcome)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "snake_case")]
pub struct EditInputOutcome {
    pub input_id: Uuid,
    pub revision: i64,
}

/// Параметры правки ожидающего ввода.
pub struct EditInput {
    pub owner_id: Uuid,
    pub conversation_id: Uuid,
    pub input_id: Uuid,
    pub text: String,
    pub attachment_ids: Vec<Uuid>,
    pub expected_revision: i64,
    pub idempotency_key: String,
    pub correlation_id: Uuid,
}

/// Правка ожидающего ввода: замена текста и списка вложений сравнением-и-заменой
/// по ревизии. Действует, только пока ввод ещё в `queued`: выдача, передача,
/// приём и отмена идут мимо. Решение принимается под тем же замком очереди,
/// что и выдача, поэтому правка никогда не гоняется с диспетчером: либо новое
/// содержимое едет следующим ходом целиком, либо правка отклоняется.
pub async fn request_edit_input(
    pool: &PgPool,
    edit: EditInput,
) -> Result<EditInputOutcome, ControlError> {
    let EditInput {
        owner_id,
        conversation_id,
        input_id,
        text,
        attachment_ids,
        expected_revision,
        idempotency_key,
        correlation_id,
    } = edit;
    idempotency::validate_key(&idempotency_key)
        .map_err(|reason| ControlError::InvalidRequest { reason })?;
    const OPERATION: &str = "edit_input";
    let hash = idempotency::request_hash(
        OPERATION,
        &json!({"conversation_id": conversation_id, "input_id": input_id, "text": text, "attachment_ids": attachment_ids, "expected_revision": expected_revision}),
    );
    let idempotency_key = idempotency_key.to_owned();
    crate::db::in_tx(pool, move |conn| {
        Box::pin(async move {
            let queue = lock_conversation(&mut *conn, owner_id, conversation_id).await?;
            if let Some(outcome) =
                lookup(&mut *conn, owner_id, &idempotency_key, OPERATION, &hash).await?
            {
                return Ok(outcome);
            }
            if !attachment_ids.is_empty()
                && crate::go_named::is_named_conversation_in_tx(&mut *conn, conversation_id).await?
            {
                return Err(ControlError::AttachmentUnsupported);
            }
            if queue.closed {
                return Err(ControlError::InvalidRequest {
                    reason: "conversation_closed",
                });
            }
            let input: Option<(String, i64, Uuid)> = sqlx::query_as(
                "select i.state, i.revision, i.command_id from inputs i
                 where i.id = $1 and i.conversation_id = $2",
            )
            .bind(input_id)
            .bind(conversation_id)
            .fetch_optional(&mut *conn)
            .await?;
            let (state, revision, deliver_command_id) = input.ok_or(ControlError::NotFound)?;
            if state != InputState::Queued.as_str() {
                // Та же граница, что у «Отправить сейчас» и выдачи: выданное,
                // переданное, принятое и отменённое правится только отзывом.
                return Err(ControlError::InvalidRequest {
                    reason: "input_not_queued",
                });
            }
            if crate::go_native_approval::lifecycle::is_native_input_command_in_tx(
                &mut *conn,
                deliver_command_id,
            )
            .await?
            {
                return Err(ControlError::InvalidRequest {
                    reason: "native_input_immutable",
                });
            }
            if revision != expected_revision {
                return Err(ControlError::InvalidRequest {
                    reason: "revision_conflict",
                });
            }
            // Outbox уже выбрал вливание или обычную выдачу: payload мог уйти
            // на машину, поэтому правка закрыта до квитанции.
            let steer: Option<(bool, bool)> = sqlx::query_as(
                "select dispatch_claimed_at is not null,
                        delivery_state = 'stored_on_machine'
                 from commands where kind in ('steer_input','go_steer')
                   and target_command_id = $1 and delivery_state <> 'completed'
                 order by created_at, id limit 1",
            )
            .bind(deliver_command_id)
            .fetch_optional(&mut *conn)
            .await?;
            let deliver_claimed: bool = sqlx::query_scalar(
                "select delivery_state = 'pending' and dispatch_claimed_at is not null
                 from commands where id = $1",
            )
            .bind(deliver_command_id)
            .fetch_one(&mut *conn)
            .await?;
            if deliver_claimed || steer.is_some_and(|(claimed, stored)| claimed || stored) {
                return Err(ControlError::InvalidRequest {
                    reason: "steer_in_flight",
                });
            }
            if text.trim().is_empty() && attachment_ids.is_empty() {
                return Err(ControlError::InvalidRequest {
                    reason: "empty_content",
                });
            }
            let mut blocks = Vec::new();
            // Первый ввод ветки начинается блоком предисловия с историей: владелец правит
            // только сообщение после него, иначе агент остался бы без истории.
            if let Some(preface) =
                crate::branches::preface_of(&mut *conn, conversation_id, input_id).await?
            {
                blocks.push(crate::delivery::submit::ContentBlock::Text { text: preface });
            }
            blocks.push(crate::delivery::submit::ContentBlock::Text { text });
            // Те же правила текста, что у отправки: NUL иначе дошёл бы до jsonb.
            crate::delivery::submit::validate_message_content(&blocks, !attachment_ids.is_empty())
                .map_err(|error| match error {
                    crate::delivery::SubmitError::InvalidContent {
                        reason: "nul_character",
                    } => ControlError::InvalidRequest {
                        reason: "nul_character",
                    },
                    crate::delivery::SubmitError::InvalidContent { reason: "empty" } => {
                        ControlError::InvalidRequest {
                            reason: "empty_content",
                        }
                    }
                    _ => ControlError::InvalidRequest {
                        reason: "content_too_long",
                    },
                })?;
            if !attachment_ids.is_empty() {
                if crate::attachments::check_ids(&attachment_ids).is_err() {
                    return Err(ControlError::InvalidRequest {
                        reason: "attachment_unavailable",
                    });
                }
                let (catalog, machine) =
                    crate::attachments::gate_for(&mut *conn, conversation_id).await?;
                let kept: Vec<Uuid> = sqlx::query_scalar(
                    "select attachment_id from input_attachments where input_id = $1",
                )
                .bind(input_id)
                .fetch_all(&mut *conn)
                .await?;
                let refs = crate::attachments::relink_edited_in_tx(
                    &mut *conn,
                    owner_id,
                    conversation_id,
                    input_id,
                    &attachment_ids,
                    &kept,
                    &catalog,
                    &machine,
                )
                .await
                .map_err(|error| match error {
                    crate::attachments::AttachmentError::NotReady => {
                        ControlError::InvalidRequest {
                            reason: "attachment_not_ready",
                        }
                    }
                    crate::attachments::AttachmentError::NotFound => {
                        ControlError::InvalidRequest {
                            reason: "attachment_not_found",
                        }
                    }
                    _ => ControlError::InvalidRequest {
                        reason: "attachment_unavailable",
                    },
                })?;
                for reference in &refs {
                    blocks.push(
                        crate::delivery::submit::ContentBlock::from_ref(reference)
                            .map_err(|_| ControlError::InvalidRequest {
                                reason: "attachment_unavailable",
                            })?,
                    );
                }
            } else {
                sqlx::query("delete from input_attachments where input_id = $1")
                    .bind(input_id)
                    .execute(&mut *conn)
                    .await?;
            }
            let reserved = crate::rewinds::reserved_bytes(&mut *conn, conversation_id).await?;
            crate::delivery::submit::check_bounds_reserving(&blocks, reserved).map_err(|_| {
                ControlError::InvalidRequest {
                    reason: "content_too_long",
                }
            })?;
            let content = serde_json::to_value(&blocks)
                .map_err(|error| sqlx::Error::Encode(Box::new(error)))?;
            // Выдача собирает текст команды из строки ввода заново. Команды правятся здесь
            // же ради вливания: ещё не захваченное уйдёт с тем, что записано в нём.
            sqlx::query("update inputs set content = $2, revision = revision + 1 where id = $1")
                .bind(input_id)
                .bind(&content)
                .execute(&mut *conn)
                .await?;
            sqlx::query(
                "update commands set payload = payload || jsonb_build_object('content', $2::jsonb, 'attachment_ids', $3::jsonb)
                 where id = $1",
            )
            .bind(deliver_command_id)
            .bind(&content)
            .bind(json!(attachment_ids))
            .execute(&mut *conn)
            .await?;
            sqlx::query(
                "update commands set payload = payload || jsonb_build_object('content', $2::jsonb, 'attachment_ids', $3::jsonb)
                 where kind in ('steer_input','go_steer') and target_command_id = $1 and delivery_state = 'pending'",
            )
            .bind(deliver_command_id)
            .bind(&content)
            .bind(json!(attachment_ids))
            .execute(&mut *conn)
            .await?;
            let outcome = EditInputOutcome {
                input_id,
                revision: revision + 1,
            };
            events::append(
                &mut *conn,
                NewEvent {
                    scope: Scope::Conversation {
                        id: queue.conversation_id,
                    },
                    kind: "input_state_changed",
                    conversation_id: Some(queue.conversation_id),
                    execution_id: None,
                    payload: json!({
                        "input_id": input_id,
                        "state": "queued",
                        "attempt": 0,
                        "cause": "edited",
                        "revision": revision + 1,
                        "content": content,
                    }),
                    correlation_id,
                },
            )
            .await?;
            record(
                &mut *conn,
                owner_id,
                &idempotency_key,
                OPERATION,
                &hash,
                conversation_id,
                &outcome,
            )
            .await?;
            Ok(outcome)
        })
    })
    .await
}
