use serde_json::{Value, json};
use sqlx::{PgConnection, PgPool};
use uuid::Uuid;

use super::LockedQueue;
use crate::{
    events::{self, NewEvent, Scope},
    executions,
    model::{ExecutionState, HoldReason, PauseReason, RunSlot},
    session::{CAPABILITY_GIT_MERGE_PROBE_V1, CAPABILITY_INSTRUCTIONS_V1},
};

#[derive(Debug, Clone)]
pub struct GateInputs {
    pub machine_available: bool,
    pub machine_reconciled: bool,
    pub session_capabilities: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BlockReason {
    Closed,
    Paused(Vec<PauseReason>),
    Held(Vec<HoldReason>),
    SlotBusy,
    NoLiveRunningExecution,
    MachineUnavailable,
    MachineNotReconciled,
    CapabilityMissing {
        input_id: Uuid,
    },
    SteerInFlight {
        input_id: Uuid,
    },
    /// Ввод вместе с историей после отката не помещается в сообщение протокола.
    InputTooLarge {
        input_id: Uuid,
    },
    /// Защищённая копия: обычная выдача запрещена, включая приставку родителя.
    GuardedCopy,
    /// Конфликт или потерянная цель ручной привязки: автоматический запуск ждёт,
    /// пока владелец исправит привязку; неизвестность не считается разрешением.
    BindingConflict,
    /// Именованная команда Go не может быть выдана по указанной причине; исход
    /// виден вызывающему явно, без подмены обычной командой и без повтора вслепую.
    NamedBinding(&'static str),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DispatchOutcome {
    Dispatched {
        input_id: Uuid,
        command_id: Uuid,
        attempt: i32,
        machine_id: Uuid,
        execution_id: Uuid,
        generation: i64,
    },
    Blocked(Vec<BlockReason>),
    Empty,
}

/// Резерв читается по эффективной паре резолвера без блокировки: окончательное
/// решение всё равно перепроверяется под замком пары на первом захвате outbox.
pub(crate) async fn derived_reserve(
    conn: &mut sqlx::PgConnection,
    conversation_id: Uuid,
) -> Result<Option<HoldReason>, sqlx::Error> {
    let Some(delivery) =
        crate::limits_exemption::next_resolved_in_tx(&mut *conn, conversation_id).await?
    else {
        return Ok(None);
    };
    let now: chrono::DateTime<chrono::Utc> = sqlx::query_scalar("select clock_timestamp()")
        .fetch_one(&mut *conn)
        .await?;
    match &delivery.identity {
        crate::quota_identity::QuotaIdentity::Subscription { pair, .. } => {
            if !crate::subscription_registry::by_id(&pair.subscription).is_some_and(
                |subscription| {
                    subscription
                        .windows
                        .contains(&crate::limits::Window::Weekly)
                },
            ) {
                return Ok(None);
            }
            let Some(binding) = delivery.binding() else {
                return Ok(None);
            };
            if crate::crunch::reserve_override_active_in_tx(
                &mut *conn,
                binding.owner_id,
                conversation_id,
                pair,
                binding,
                now,
            )
            .await?
            {
                let Some(subscription) = crate::subscription_registry::by_id(&pair.subscription)
                else {
                    return Ok(None);
                };
                if let Some((window, reset)) = crate::crunch::pair_full_quota_window_in_tx(
                    &mut *conn,
                    pair,
                    subscription.windows,
                    &delivery.model,
                    now,
                )
                .await?
                {
                    return Ok(Some(HoldReason::QuotaExhausted {
                        provider: pair.subscription.clone(),
                        account: pair.account.clone(),
                        window: window.as_str().into(),
                        wake_at: reset.unwrap_or(now),
                        unmetered: false,
                    }));
                }
                return Ok(None);
            }
            let (active, resets_at) =
                crate::crunch::reserve_active_reset_in_tx(&mut *conn, pair).await?;
            if active {
                Ok(Some(HoldReason::WeeklyReserve {
                    provider: pair.subscription.clone(),
                    account: pair.account.clone(),
                    resets_at,
                }))
            } else {
                Ok(None)
            }
        }
        crate::quota_identity::QuotaIdentity::LegacyUnknown { .. } => {
            let Some(provider) = canterlot_proto::harness::provider_of(&delivery.harness) else {
                return Ok(None);
            };
            if let Some((owner_id, pair, binding)) =
                crate::crunch::legacy_native_target_in_tx(&mut *conn, conversation_id, &delivery)
                    .await?
                && crate::crunch::reserve_override_active_in_tx(
                    &mut *conn,
                    owner_id,
                    conversation_id,
                    &pair,
                    &binding,
                    now,
                )
                .await?
            {
                if let Some(subscription) = crate::subscription_registry::by_id(&pair.subscription)
                    && let Some((window, reset)) = crate::crunch::pair_full_quota_window_in_tx(
                        &mut *conn,
                        &pair,
                        subscription.windows,
                        &delivery.model,
                        now,
                    )
                    .await?
                {
                    return Ok(Some(HoldReason::QuotaExhausted {
                        provider: pair.subscription.clone(),
                        account: pair.account.clone(),
                        window: window.as_str().into(),
                        wake_at: reset.unwrap_or(now),
                        unmetered: false,
                    }));
                }
                return Ok(None);
            }
            let account = &delivery.account;
            let (active, resets_at) =
                match crate::quota_identity::QuotaPair::new(provider, account.clone()) {
                    Ok(pair) => {
                        crate::crunch::reserve_active_reset_in_tx(&mut *conn, &pair).await?
                    }
                    Err(_) => (false, None),
                };
            if active {
                Ok(Some(HoldReason::WeeklyReserve {
                    provider: provider.into(),
                    account: account.clone(),
                    resets_at,
                }))
            } else {
                Ok(None)
            }
        }
        _ => Ok(None),
    }
}

pub async fn dispatch_next(
    pool: &PgPool,
    conversation_id: Uuid,
    gate: GateInputs,
    correlation_id: Uuid,
) -> Result<DispatchOutcome, sqlx::Error> {
    dispatch_next_with_named_context(pool, conversation_id, gate, None, correlation_id).await
}

/// Выдача с доверенным контекстом именованной пары: текущее соединение,
/// поколение восстановления, свежесть и шов политики. Без него именованный чат
/// закрыт явной блокировкой, а обычный путь работает как прежде.
pub async fn dispatch_next_with_named_context(
    pool: &PgPool,
    conversation_id: Uuid,
    gate: GateInputs,
    named_context: Option<crate::go_named::NamedValidationContext>,
    correlation_id: Uuid,
) -> Result<DispatchOutcome, sqlx::Error> {
    crate::db::in_tx(pool, move |conn| {
        Box::pin(async move {
    if let Some(outcome) = crate::go_named::dispatch_named_next_in_tx(
        &mut *conn,
        conversation_id,
        gate.clone(),
        named_context.as_ref(),
        correlation_id,
    )
    .await?
    {
        return Ok(outcome);
    }
    let mut queue: LockedQueue =
        sqlx::query_as("select * from queue_state where conversation_id = $1 for update")
            .bind(conversation_id)
            .fetch_one(&mut *conn)
            .await?;
    // Защита проверяется первой под очередью: дальше выдача правит настройки,
    // собирает приставку родителя и заметки — всё это защищённой копии не нужно.
    if crate::guarded_copy::is_guarded_in_tx(&mut *conn, conversation_id).await? {
        return Ok(DispatchOutcome::Blocked(vec![BlockReason::GuardedCopy]));
    }
    let slot = queue.slot()?;
    let live = executions::live(&mut *conn, conversation_id).await?;
    if let Some((execution, _, _)) = live
        && crate::go_native_approval::execution_pinned(&mut *conn, execution).await?
    {
        return Ok(DispatchOutcome::Blocked(vec![BlockReason::BindingConflict]));
    }
    // Повторная проверка ожидающих настроек идёт раньше решения об освобождении: модель,
    // отброшенная ею, не считается следующей доставкой, и судится подтверждённая.
    let (mut pending, rev, switch_blocked) =
        crate::conversations::revalidate_pending_in_tx(&mut *conn, conversation_id, correlation_id)
            .await?;
    // Сверка удержаний с моделью следующей доставки — тот же путь, что при смене настроек:
    // удержания, паузы и ожидания пары харнесса снимаются или возвращаются в одном месте.
    crate::crunch::reconcile_exemption_in_tx(&mut *conn, conversation_id, &mut queue, correlation_id)
        .await?;
    let mut reasons = Vec::new();
    let next_delivery =
        crate::limits_exemption::next_resolved_in_tx(&mut *conn, conversation_id).await?;
    let delivery_model = next_delivery
        .as_ref()
        .map(|delivery| delivery.model.clone())
        .unwrap_or_default();
    if next_delivery
        .as_ref()
        .is_some_and(|delivery| delivery.conflict())
    {
        reasons.push(BlockReason::BindingConflict);
    }
    // Забор отката: отгороженному исполнению ввод не уходит, пока оно не кончится.
    let retiring = crate::rewinds::live_fenced(&mut *conn, conversation_id).await?;
    if retiring != queue.hold_reasons.0.contains(&HoldReason::RewindRetiring) {
        if retiring {
            queue.hold_reasons.0.push(HoldReason::RewindRetiring);
        } else {
            queue
                .hold_reasons
                .0
                .retain(|r| *r != HoldReason::RewindRetiring);
        }
        queue
            .save(&mut *conn, &slot, live.map(|(id, _, _)| id), correlation_id)
            .await?;
    }
    // Удержание о переключении в `read_only` снимается, как только повод пропал (выбран другой
    // режим, песочница вернулась), даже если выдачу держит что-то ещё. Ставит его проверка
    // головы очереди ниже.
    let sandbox_hold =
        |reason: &HoldReason| matches!(reason, HoldReason::CodexSandboxUnavailable { .. });
    if queue.hold_reasons.0.iter().any(sandbox_hold)
        && !crate::conversations::read_only_switch_blocked_in_tx(&mut *conn, conversation_id)
            .await?
    {
        queue.hold_reasons.0.retain(|reason| !sandbox_hold(reason));
        queue
            .save(&mut *conn, &slot, live.map(|(id, _, _)| id), correlation_id)
            .await?;
    }
    if queue.closed {
        reasons.push(BlockReason::Closed);
    }
    if !queue.pause_reasons.0.is_empty() {
        reasons.push(BlockReason::Paused(queue.pause_reasons.0.clone()));
    }
    let open_requests_count: i64 = sqlx::query_scalar(crate::requests::LIVE_OPEN_REQUESTS)
    .bind(conversation_id)
    .fetch_one(&mut *conn)
    .await?;

    let is_awaiting_phase = sqlx::query_scalar::<_, Option<bool>>(
        "select phase in ('awaiting_permission', 'awaiting_answer') from executions where conversation_id = $1 and state = 'running' order by generation desc limit 1",
    )
    .bind(conversation_id)
    .fetch_optional(&mut *conn)
    .await?
    .flatten()
    .unwrap_or(false);

    if open_requests_count > 0 || is_awaiting_phase {
        if !queue
            .hold_reasons
            .0
            .contains(&HoldReason::AwaitingUserRequest)
        {
            queue.hold_reasons.0.push(HoldReason::AwaitingUserRequest);
            queue
                .save(&mut *conn, &slot, live.map(|(id, _, _)| id), correlation_id)
                .await?;
        }
    } else if queue
        .hold_reasons
        .0
        .contains(&HoldReason::AwaitingUserRequest)
    {
        queue
            .hold_reasons
            .0
            .retain(|r| *r != HoldReason::AwaitingUserRequest);
        queue
            .save(&mut *conn, &slot, live.map(|(id, _, _)| id), correlation_id)
            .await?;
    }
    let mut holds: Vec<_> = queue
        .hold_reasons
        .0
        .iter()
        .filter(|reason| {
            !matches!(
                reason,
                HoldReason::RunInProgress
                    | HoldReason::WorkdirBusy { .. }
                    | HoldReason::AttachmentsPending { .. }
                    // Перепроверяется ниже на самой голове очереди: правка или отмена снимают.
                    | HoldReason::RewindPrefaceTooLarge { .. }
                    | HoldReason::CodexSandboxUnavailable { .. }
            )
        })
        .cloned()
        .collect();
    // Окно, которым текущая модель не расходует квоту (Fable у Opus/Sonnet), не
    // держит очередь; неизвестная модель остаётся консервативной.
    holds.retain(|hold| {
        !matches!(
            hold,
            HoldReason::QuotaExhausted { window, .. }
                if !crate::crunch::window_text_applies_to_model(window, &delivery_model)
        )
    });
    if let Some(reserve) = derived_reserve(&mut *conn, conversation_id).await?
        && !holds.iter().any(|h| h.same_reserve(&reserve))
    {
        holds.push(reserve);
    }
    if !holds.is_empty() {
        reasons.push(BlockReason::Held(holds));
    }
    if slot != RunSlot::Free {
        reasons.push(BlockReason::SlotBusy);
    }
    if !matches!(live, Some((_, _, ExecutionState::Running))) {
        reasons.push(BlockReason::NoLiveRunningExecution);
    }
    if !gate.machine_available {
        reasons.push(BlockReason::MachineUnavailable);
    } else if !gate.machine_reconciled {
        reasons.push(BlockReason::MachineNotReconciled);
    }
    if !reasons.is_empty() {
        return Ok(DispatchOutcome::Blocked(reasons));
    }
    // Голова с вливанием в пути ждёт его итога: позже поставленный ввод не
    // обгоняет её, а обычная выдача не дублирует вливание.
    let head: Option<(Uuid, Uuid, bool)> = sqlx::query_as(
        "select id, command_id, exists (select 1 from commands where kind = 'steer_input'
                         and target_command_id = inputs.command_id
                         and delivery_state <> 'completed')
         from inputs where conversation_id = $1 and state = 'queued'
           and quota_wake_revoked_at is null
         order by input_seq limit 1",
    )
    .bind(conversation_id)
    .fetch_optional(&mut *conn)
    .await?;
    // Удержания о самом вводе относятся только к нему.
    let head_id = head.map(|(id, _, _)| id);
    let stale = |reason: &HoldReason| {
        matches!(reason, HoldReason::RewindPrefaceTooLarge { input_id }
            | HoldReason::CodexSandboxUnavailable { input_id } if Some(*input_id) != head_id)
    };
    if queue.hold_reasons.0.iter().any(stale) {
        queue.hold_reasons.0.retain(|reason| !stale(reason));
        queue
            .save(&mut *conn, &slot, live.map(|(id, _, _)| id), correlation_id)
            .await?;
    }
    let Some((input_id, command_id, steering)) = head else {
        return Ok(DispatchOutcome::Empty);
    };
    if steering {
        return Ok(DispatchOutcome::Blocked(vec![BlockReason::SteerInFlight {
            input_id,
        }]));
    }
    // Владелец просил `read_only`, а применить его нечем: ввод ждёт в очереди, переключение —
    // в настройках.
    if switch_blocked {
        let hold = HoldReason::CodexSandboxUnavailable { input_id };
        if !queue.hold_reasons.0.contains(&hold) {
            queue.hold_reasons.0.push(hold.clone());
            queue
                .save(&mut *conn, &slot, live.map(|(id, _, _)| id), correlation_id)
                .await?;
        }
        return Ok(DispatchOutcome::Blocked(vec![BlockReason::Held(vec![hold])]));
    }
    queue.hold_reasons.0.retain(|reason| !sandbox_hold(reason));
    // Снимок инструкций рядом со ссылкой: текст текущей версии пресета.
    if let Some(profile) = pending
        .get("instruction_profile")
        .and_then(serde_json::Value::as_str)
        .map(str::to_owned)
    {
        let owner_id: uuid::Uuid =
            sqlx::query_scalar("select owner_id from conversations where id=$1")
                .bind(conversation_id)
                .fetch_one(&mut *conn)
                .await?;
        let resolved = match crate::presets::PresetRef::parse(&profile) {
            Ok(reference) => {
                match crate::presets::resolve_in_tx(&mut *conn, owner_id, &reference, None).await {
                    Ok(resolved) => Some(resolved),
                    Err(crate::presets::PresetError::Db(error)) => return Err(error),
                    Err(_) => None,
                }
            }
            Err(_) => None,
        };
        if let Some(resolved) = resolved {
            pending["instructions"] = serde_json::json!({
                "mode": resolved.mode,
                "preset_id": resolved.preset_id.map(|id| id.to_string()).unwrap_or_default(),
                "revision": resolved.revision.unwrap_or(0),
                "title": resolved.title,
                "text": resolved.text.unwrap_or_default(),
            });
        } else {
            // Пресет пропал после повторной проверки: ссылка отбрасывается так же, как
            // в ней, а ввод уходит без смены инструкций вместо вечного простоя очереди.
            if let Some(settings) = pending.as_object_mut() {
                settings.remove("instruction_profile");
            }
            crate::conversations::reject_pending_in_tx(
                &mut *conn,
                owner_id,
                conversation_id,
                &pending,
                &["instruction_profile"],
                correlation_id,
            )
            .await?;
        }
    }
    // Ссылки на вложения и настройки понимает только сеанс с `pilot_v1`.
    let carries_refs: bool = sqlx::query_scalar(
        "select jsonb_array_length(coalesce(payload->'attachment_ids','[]'::jsonb)) > 0 from commands where id = $1",
    )
    .bind(command_id)
    .fetch_one(&mut *conn)
    .await?;
    if (carries_refs || pending.as_object().is_some_and(|v| !v.is_empty()))
        && !gate.session_capabilities.iter().any(|v| v == "pilot_v1")
    {
        return Ok(DispatchOutcome::Blocked(vec![
            BlockReason::CapabilityMissing { input_id },
        ]));
    }
    // Не-владельческий пресет, включая «Без инструкций», понимает только сеанс с instructions_v1.
    if pending
        .get("instruction_profile")
        .and_then(Value::as_str)
        .is_some_and(|profile| profile != "owner")
        && !gate
            .session_capabilities
            .iter()
            .any(|v| v == CAPABILITY_INSTRUCTIONS_V1)
    {
        return Ok(DispatchOutcome::Blocked(vec![
            BlockReason::CapabilityMissing { input_id },
        ]));
    }
    sqlx::query("update commands set payload=case when $2::jsonb='{}'::jsonb then payload-'settings'-'settings_rev' else (payload-'settings'-'settings_rev') || jsonb_build_object('settings',$2::jsonb,'settings_rev',$3::bigint) end where id=$1")
        .bind(command_id).bind(&pending).bind(rev).execute(&mut *conn).await?;
    // Сводка о родителе прикладывается к первой выдаче ввода и остаётся в команде:
    // повтор после обрыва отправит тот же текст, а не соберёт новую картину.
    let side: Option<Uuid> = sqlx::query_scalar(
        "select side_of from conversations where id=$1 and side_of is not null",
    )
    .bind(conversation_id)
    .fetch_optional(&mut *conn)
    .await?;
    if side.is_some() {
        let missing: bool = sqlx::query_scalar("select not(payload ? 'side_preface') from commands where id=$1")
            .bind(command_id)
            .fetch_one(&mut *conn)
            .await?;
        if missing
            && let Some(text) = crate::side::compose_preface(&mut *conn, conversation_id).await?
        {
            sqlx::query("update commands set payload = payload || jsonb_build_object('side_preface',$2) where id=$1")
                .bind(command_id)
                .bind(text)
                .execute(&mut *conn)
                .await?;
        }
    }
    // Пробу слияния веток делегатов воркер делает на конец хода; список свежий на каждую
    // выдачу, старый воркер поле не получает.
    let branches = if gate
        .session_capabilities
        .iter()
        .any(|v| v == CAPABILITY_GIT_MERGE_PROBE_V1)
    {
        crate::reminders::plan::merge_branches_in_tx(&mut *conn, conversation_id).await?
    } else {
        Vec::new()
    };
    if branches.is_empty() {
        sqlx::query("update commands set payload = payload - 'merge_branches' where id=$1 and payload ? 'merge_branches'")
            .bind(command_id)
            .execute(&mut *conn)
            .await?;
    } else {
        sqlx::query("update commands set payload = payload || jsonb_build_object('merge_branches', $2::text[]) where id=$1")
            .bind(command_id)
            .bind(&branches)
            .execute(&mut *conn)
            .await?;
    }
    // Прямой ввод владельца для динамического вопроса Codex: независимое второе
    // условие к происхождению корня и точная привязка к этой команде ввода.
    let direct_owner_input = gate
        .session_capabilities
        .iter()
        .any(|v| v == crate::session::CAPABILITY_CODEX_MULTIPLE_CHOICE_V1)
        && crate::multiple_choice::eligible_in_tx(&mut *conn, conversation_id).await?
        && sqlx::query_scalar::<_, bool>(
            "select i.direct_owner_input
               from inputs i
              where i.id = $1 and i.command_id = $2",
        )
        .bind(input_id)
        .bind(command_id)
        .fetch_optional(&mut *conn)
        .await?
        .unwrap_or(false);
    if direct_owner_input {
        sqlx::query(
            "update commands set payload = payload || jsonb_build_object('direct_owner_input', true)
              where id = $1",
        )
        .bind(command_id)
        .execute(&mut *conn)
        .await?;
    } else {
        sqlx::query(
            "update commands set payload = payload - 'direct_owner_input'
              where id = $1 and payload ? 'direct_owner_input'",
        )
        .bind(command_id)
        .execute(&mut *conn)
        .await?;
    }
    // Напоминания складываются заметками прямо перед сборкой приставки и едут с этим вводом;
    // откат выдачи откатывает и их, и отметку о том, что они сказаны.
    crate::reminders::prepare_in_tx(&mut *conn, conversation_id, correlation_id).await?;
    let (execution_id, generation, _) = live.ok_or(sqlx::Error::RowNotFound)?;
    // Сначала обязательное — ввод и приставка отката, затем заметки в оставшееся место.
    let preface = crate::rewinds::attach_preface_in_tx(
        &mut *conn,
        conversation_id,
        command_id,
        generation,
        correlation_id,
    )
    .await?;
    let too_large = HoldReason::RewindPrefaceTooLarge { input_id };
    let fitted = match preface {
        crate::rewinds::Preface::NotNeeded => None,
        crate::rewinds::Preface::Attached(payload) => Some(payload),
        crate::rewinds::Preface::TooLarge => {
            if !queue.hold_reasons.0.contains(&too_large) {
                queue.hold_reasons.0.push(too_large);
                queue
                    .save(&mut *conn, &slot, Some(execution_id), correlation_id)
                    .await?;
            }
            return Ok(DispatchOutcome::Blocked(vec![BlockReason::InputTooLarge {
                input_id,
            }]));
        }
    };
    queue.hold_reasons.0.retain(|reason| *reason != too_large);
    let envelope = match fitted {
        Some(payload) => Some(payload),
        None => crate::rewinds::notes_envelope(&mut *conn, conversation_id, command_id).await?,
    };
    let fits = |content: &Value| {
        envelope
            .as_ref()
            .is_none_or(|payload| crate::rewinds::fits_with_content(payload, content))
    };
    let noted = with_service_notes(&mut *conn, conversation_id, input_id, &fits).await?;
    // Нативная ветка несёт только слова владельца и вложения: блок родословной с историей
    // уже есть в родной сессии. Путь зафиксирован при создании и мог смениться на текстовый
    // только до этой выдачи.
    let content = crate::branches::delivered_content_in_tx(
        &mut *conn,
        conversation_id,
        input_id,
        noted.content,
    )
    .await?;
    // Всегда: после отложенной или отозванной выдачи в команде остаётся прежний текст с
    // заметками, которые могли перестать помещаться.
    sqlx::query("update commands set payload=jsonb_set(payload,'{content}',$2::jsonb) where id=$1")
        .bind(command_id)
        .bind(&content)
        .execute(&mut *conn)
        .await?;
    let (attempt, machine_id): (i32, Uuid) = sqlx::query_as(
        "update commands set delivery_state = 'pending', dispatch_attempt = dispatch_attempt + 1,
                execution_id = $2, execution_generation = $3, last_status = null,
                last_status_rank = 0, result = null, stored_at = null, machine_stored_at_ms = null,
                completed_at = null, dispatch_claimed_at = null
         where id = $1 returning dispatch_attempt, machine_id",
    )
    .bind(command_id)
    .bind(execution_id)
    .bind(generation)
    .fetch_one(&mut *conn)
    .await?;
    let reset: Vec<Uuid> = sqlx::query_scalar(
        "update input_attachments set machine_state='pending', machine_reason=null,
                retryable=null, updated_at=clock_timestamp()
         where input_id=$1 and (machine_state,machine_reason,retryable)
             is distinct from ('pending',null,null) returning attachment_id",
    )
    .bind(input_id)
    .fetch_all(&mut *conn)
    .await?;
    for attachment_id in reset {
        events::append(
            &mut *conn,
            NewEvent {
                scope: Scope::Conversation {
                    id: conversation_id,
                },
                kind: "attachment_state_changed",
                conversation_id: Some(conversation_id),
                execution_id: Some(execution_id),
                payload: json!({"input_id":input_id,"attachment_id":attachment_id,
                    "machine_state":"pending","machine_reason":null}),
                correlation_id,
            },
        )
        .await?;
    }
    queue
        .save(
            &mut *conn,
            &RunSlot::Dispatching { input_id, attempt },
            Some(execution_id),
            correlation_id,
        )
        .await?;
    sqlx::query("update inputs set state = 'dispatched' where id = $1")
        .bind(input_id)
        .execute(&mut *conn)
        .await?;
    events::append(
        &mut *conn,
        NewEvent {
            scope: Scope::Conversation {
                id: conversation_id,
            },
            kind: "input_state_changed",
            conversation_id: Some(conversation_id),
            execution_id: Some(execution_id),
            payload: json!({"input_id": input_id, "state": "dispatched", "attempt": attempt}),
            correlation_id,
        },
    )
    .await?;
    sqlx::query("select pg_notify('canterlot_outbox', $1::text)")
        .bind(machine_id.to_string())
        .execute(&mut *conn)
        .await?;
    Ok(DispatchOutcome::Dispatched {
        input_id,
        command_id,
        attempt,
        machine_id,
        execution_id,
        generation,
    })
        })
    })
    .await
}

/// Текст ввода для агента и заметки, которые в нём едут.
#[derive(Debug, Clone)]
pub(crate) struct NotedContent {
    pub content: Value,
    /// Заметки в приставке; пусто — `content` равен собственному тексту ввода.
    pub notes: Vec<Uuid>,
}

/// Служебные строки, накопившиеся до этого ввода, идут агенту одним коротким блоком
/// перед текстом владельца или событием. Сами они хода не начинали; приставка
/// собирается здесь, при каждой выдаче и каждом вливании («Отправить сейчас»), заново:
/// из заметок и собственного текста ввода, и заметки привязываются к вводу.
/// Выдача может не состояться (отзыв, отложенная выдача, отказ вливания), и ввод
/// вернётся в очередь с уже привязанными заметками. Поэтому берутся и свободные заметки,
/// и привязанные к этому вводу (правка между выдачами заменяет текст команды и стёрла бы
/// приставку), и привязанные к вводу, который до агента так и не дошёл: отменён или
/// отклонён. Карточка «Ход завис» (`turn_hung_notice`) адресована только владельцу: она
/// остаётся в ленте и к агенту не идёт никогда. Заметки, записанные до отката разговора,
/// тоже не идут: свежая сессия не продолжает того, к чему они относились.
pub(crate) async fn with_service_notes(
    conn: &mut PgConnection,
    conversation_id: Uuid,
    input_id: Uuid,
    fits: &(dyn Fn(&Value) -> bool + Send + Sync),
) -> Result<NotedContent, sqlx::Error> {
    // Основа — текст самого ввода, а не прежнее содержимое команды: в команде после
    // несостоявшейся выдачи уже стоит приставка, и вторая легла бы поверх первой.
    let own: Value = sqlx::query_scalar("select content from inputs where id=$1")
        .bind(input_id)
        .fetch_one(&mut *conn)
        .await?;
    let plain = |own: Value| NotedContent {
        content: own,
        notes: Vec::new(),
    };
    let notes: Vec<(Uuid, Value)> = sqlx::query_as(
        "select n.id,n.content from inputs n
         where n.conversation_id=$1 and n.service_note
           and (n.note_attached_to is null
                or n.note_attached_to=$2
                or exists(select 1 from inputs carrier where carrier.id=n.note_attached_to
                          and carrier.state in ('cancelled','rejected')))
           and coalesce(n.origin#>>'{event,turn_hung_notice}','') <> 'true'
           and coalesce(n.origin#>>'{event,branch_fallback}','') <> 'true'
           and not exists(select 1 from conversation_rewinds r
                           where r.conversation_id=n.conversation_id and r.state<>'undone'
                             and n.feed_seq<r.created_seq)
         order by n.input_seq for update of n",
    )
    .bind(conversation_id)
    .bind(input_id)
    .fetch_all(&mut *conn)
    .await?;
    // Заметки берутся по порядку, пока текст помещается; остальные ждут следующей выдачи.
    let blocks = own.as_array().cloned().unwrap_or_default();
    let mut texts: Vec<&str> = Vec::new();
    let mut content = blocks.clone();
    let mut ids: Vec<Uuid> = Vec::new();
    let mut left: Vec<Uuid> = Vec::new();
    for (id, note) in &notes {
        let text = note
            .as_array()
            .and_then(|blocks| blocks.first())
            .and_then(|block| block.get("text"))
            .and_then(Value::as_str);
        if !left.is_empty() {
            left.push(*id);
            continue;
        }
        if let Some(text) = text {
            texts.push(text);
            let joined = texts.join("\n\n");
            let mut candidate = blocks.clone();
            if !joined.is_empty() {
                candidate.insert(0, json!({"type":"text","text":joined}));
            }
            if !fits(&json!(candidate)) {
                texts.pop();
                left.push(*id);
                continue;
            }
            content = candidate;
        }
        ids.push(*id);
    }
    // Не поместившаяся заметка не остаётся за вводом, который её не несёт.
    if !left.is_empty() {
        sqlx::query(
            "update inputs set note_attached_to=null where id=any($1) and note_attached_to=$2",
        )
        .bind(&left)
        .bind(input_id)
        .execute(&mut *conn)
        .await?;
    }
    if texts.iter().all(|text| text.is_empty()) {
        return Ok(plain(own));
    }
    sqlx::query(
        "update inputs set note_attached_to=$2
         where id=any($1) and note_attached_to is distinct from $2",
    )
    .bind(&ids)
    .bind(input_id)
    .execute(&mut *conn)
    .await?;
    Ok(NotedContent {
        content: json!(content),
        notes: ids,
    })
}
