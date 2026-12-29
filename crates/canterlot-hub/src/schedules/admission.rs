//! Приём заявленного запуска: проверки, предпроверка и dispatch вне тика.

use std::collections::BTreeSet;

use chrono::{DateTime, Utc};
use serde_json::{Value, json};
use sqlx::{PgConnection, PgPool};
use uuid::Uuid;

use crate::{
    config::LimitsConfig,
    conversations::{self, CrunchSetting, NewConversation, SubmitMessage, submit_message_in_tx},
    delivery::ContentBlock,
    events::{self, NewEvent, Scope},
    go_native_approval::schedule as native,
    http::AppState,
    limit_settings, limits,
    model::HoldReason,
    quota_store::{GrantValidation, validate_reserve_grant_in_tx},
    scheduler::Scheduler,
    session::{CAPABILITY_SCHEDULE_PRECHECK_V1, PrecheckFailure},
    session_tools::routing::{self, QuotaRouteInputs, RouteError, RouteRequest},
};

use super::go::{self, ExistingNamedPlan, GoScheduleError};
use super::{
    ClaimedRun, OverlapPolicy, RunState, Schedule, ScheduleError, ScheduleGoIntent, ScheduleRun,
    ScheduleTarget, delay_ms, render_title,
};

#[derive(Debug)]
struct Skip {
    state: RunState,
    detail: Value,
}
impl Skip {
    fn new(state: RunState, reason: &str) -> Self {
        Self {
            state,
            detail: json!({"reason": reason}),
        }
    }
    fn with(state: RunState, detail: Value) -> Self {
        Self { state, detail }
    }
}

/// Успех приёма: dispatch уже закоммитил `started` вместе с событием (14),
/// финалу писать нечего. Неуспех несёт состояние, из которого финал пишет.
struct AdmitOk;
struct AdmitStop {
    skip: Skip,
    /// Состояние, из которого финал условно пишет (A): `claimed` без
    /// предпроверки, `prechecking` после неё.
    from: RunState,
}
/// `Superseded` — строкой уже владеет другой (восстановление или вторая
/// приёмка): ничего не пишем, исход чужой.
enum AdmitEnd {
    Stop(AdmitStop),
    Superseded,
    /// Имитация гибели процесса (только точки отказа тестов): ничего не пишем.
    Crashed,
}
type AdmitResult = Result<AdmitOk, AdmitEnd>;

fn stop(skip: Skip, from: RunState) -> AdmitEnd {
    AdmitEnd::Stop(AdmitStop { skip, from })
}

/// Обработка одного `claimed`-запуска. Все проверки идут вне транзакции тика.
/// Владение строкой — попытка из заявки (A): каждый переход условный,
/// проигрыш — молчаливый выход, исход пишет победитель.
pub async fn admit(scheduler: &Scheduler, claimed: ClaimedRun) {
    // Точка управляемой остановки тестов: заявка есть, приёмка ещё не начата.
    super::fault::stall(claimed.schedule.id).await;
    #[cfg(feature = "testkit")]
    assert!(
        !super::fault::hit(claimed.schedule.id, super::fault::Fault::PanicAdmission),
        "synthetic admission failure"
    );
    let _guard = super::AdmittingGuard::insert(claimed.run.id);
    #[cfg(test)]
    crate::background::tests::checkpoint("admission");
    // Точка управляемой остановки тестов: сторож взят, dispatch ещё не начат.
    super::fault::stall_guarded(claimed.schedule.id).await;
    let run = claimed.run;
    let schedule = claimed.schedule;
    let result = admit_inner(scheduler, &schedule, &run, run.run_anyway, run.manual).await;
    let finish = match result {
        // Dispatch закоммитил `started` и событие сам: финалу делать нечего.
        Ok(_) => return,
        Err(AdmitEnd::Superseded | AdmitEnd::Crashed) => return,
        Err(AdmitEnd::Stop(stop)) => stop,
    };
    let mut detail = run.detail.clone();
    merge(&mut detail, finish.skip.detail);
    if let Err(error) = write_outcome_retrying(
        scheduler.pool(),
        &schedule,
        &run,
        finish.from,
        finish.skip.state,
        &detail,
        Uuid::now_v7(),
    )
    .await
    {
        tracing::error!(kind = "schedule_admit_db", error = %crate::dberr::describe(&error), "cannot record run outcome");
    }
}

/// Сбой, после которого итог стоит записать ещё раз: временный сбой базы
/// (взаимоблокировка, сериализация), таймаут замка (`55P03`, обычный исход
/// кратковременной блокировки расписания) и ошибки пула соединений.
fn recoverable(error: &sqlx::Error) -> bool {
    crate::db::TransientError::is_transient(error)
        || matches!(
            error,
            sqlx::Error::Database(db) if db.code().as_deref() == Some("55P03")
        )
        || matches!(error, sqlx::Error::PoolTimedOut | sqlx::Error::Io(_))
}

/// Временный сбой базы не должен оставлять запуск до истечения аренды (5):
/// финал повторяется ограниченное число раз с короткой паузой.
#[doc(hidden)]
pub async fn write_outcome_retrying(
    pool: &PgPool,
    schedule: &Schedule,
    run: &ScheduleRun,
    from: RunState,
    state: RunState,
    detail: &Value,
    correlation_id: Uuid,
) -> Result<(), sqlx::Error> {
    const ATTEMPTS: u32 = 4;
    let mut attempt = 0;
    loop {
        attempt += 1;
        match write_outcome(pool, schedule, run, from, state, detail, correlation_id).await {
            Ok(()) => return Ok(()),
            Err(error) if attempt < ATTEMPTS && recoverable(&error) => {
                tokio::time::sleep(crate::db::retry_delay(Uuid::now_v7(), attempt)).await;
            }
            Err(error) => return Err(error),
        }
    }
}

/// Итог приёма одной транзакцией: под замком расписания (порядок B:
/// расписание, затем запуск), переход условный (A): чужую строку не
/// перезаписываем. `Ok` и при проигрыше владения — исход тогда чужой.
async fn write_outcome(
    pool: &PgPool,
    schedule: &Schedule,
    run: &ScheduleRun,
    from: RunState,
    state: RunState,
    detail: &Value,
    correlation_id: Uuid,
) -> Result<(), sqlx::Error> {
    let mut tx = crate::db::begin(pool).await?;
    let schedule_exists: bool =
        sqlx::query_scalar("select exists(select 1 from schedules where id=$1 for update)")
            .bind(schedule.id)
            .fetch_one(&mut *tx)
            .await?;
    if !schedule_exists {
        // Расписание удалили, пока шёл приём: строка запуска ушла
        // каскадом, событие о призраке не публикуем.
        tx.rollback().await?;
        return Ok(());
    }
    let moved = super::transition_run(
        &mut tx,
        run.id,
        from,
        run.attempt_id,
        state,
        detail.clone(),
        None,
        None,
        None,
        None,
    )
    .await?;
    if !moved {
        // Строку забрало восстановление или вторая приёмка: исход чужой.
        tx.rollback().await?;
        return Ok(());
    }
    let updated = apply_outcome(run, state, detail.clone(), None, None, None, None);
    let payload = serde_json::to_value(&updated).map_err(|e| sqlx::Error::Encode(Box::new(e)))?;
    events::append(
        &mut tx,
        NewEvent {
            scope: Scope::Schedules {
                owner_id: schedule.owner_id,
            },
            kind: "schedule_run_changed",
            conversation_id: None,
            execution_id: None,
            payload,
            correlation_id,
        },
    )
    .await?;
    super::finalize_manual_key(&mut tx, schedule.owner_id, &updated).await?;
    if state == RunState::Failed {
        let reason = detail
            .get("reason")
            .and_then(Value::as_str)
            .unwrap_or("failed");
        // Рутина, не дошедшая до копии, оставляет в ленте карточку с ошибкой:
        // «Повторить» на ней — «Запустить сейчас» расписания.
        if let ScheduleTarget::SessionReport { conversation_id } = &schedule.target {
            crate::routines::record_failure_in_tx(
                &mut tx,
                schedule,
                *conversation_id,
                &updated,
                reason,
                correlation_id,
            )
            .await?;
        }
        crate::notify::enqueue_schedule_failure_in_tx(&mut tx, schedule.id, &schedule.name, reason)
            .await?;
    }
    tx.commit().await
}

/// Итоговая строка запуска: база из заявки плюс исход приёма.
#[allow(clippy::too_many_arguments)]
fn apply_outcome(
    run: &ScheduleRun,
    state: RunState,
    detail: Value,
    session_id: Option<Uuid>,
    input_id: Option<Uuid>,
    started_at: Option<DateTime<Utc>>,
    delay: Option<i64>,
) -> ScheduleRun {
    ScheduleRun {
        id: run.id,
        schedule_id: run.schedule_id,
        scheduled_at: run.scheduled_at,
        claimed_revision: run.claimed_revision,
        state,
        created_at: run.created_at,
        started_at,
        delay_ms: delay,
        session_id,
        input_id,
        manual: run.manual,
        run_anyway: run.run_anyway,
        attempt_id: run.attempt_id,
        idempotency_key: run.idempotency_key.clone(),
        detail,
    }
}

fn merge(target: &mut Value, extra: Value) {
    if let (Some(object), Some(extra)) = (target.as_object_mut(), extra.as_object()) {
        for (key, value) in extra {
            object.insert(key.clone(), value.clone());
        }
    }
}

fn route_error_skip(error: RouteError) -> Skip {
    match error {
        // Только лимитные вердикты — пропуск по лимитам; остальные
        // (не в списке, не тот уровень, каталога нет) — ошибка расписания.
        RouteError::NoExecutor { considered, reset } => {
            let limit_only = !considered.is_empty()
                && considered.iter().all(|entry| {
                    matches!(
                        entry.verdict.as_str(),
                        "limits_over"
                            | "projected_over_threshold"
                            | "quota_paused"
                            | "model_exhausted"
                            | "limits_unknown"
                            | "parallel_busy"
                    )
                });
            if limit_only {
                Skip::with(
                    RunState::SkippedLimits,
                    json!({"reason": "no_executor", "considered": considered, "reset": reset}),
                )
            } else {
                Skip::with(
                    RunState::Failed,
                    json!({"reason": "no_executor", "considered": considered, "reset": reset}),
                )
            }
        }
        RouteError::UnknownTask { available } => Skip::with(
            RunState::Failed,
            json!({"reason": "unknown_task_type", "available": available}),
        ),
    }
}

fn go_error_skip(error: GoScheduleError) -> Skip {
    match error {
        GoScheduleError::Route(error) => route_error_skip(error),
        GoScheduleError::Window(detail) => Skip::with(RunState::SkippedLimits, detail),
        GoScheduleError::Policy(reason) => Skip::with(
            RunState::Failed,
            json!({"reason": "go_policy_denied", "detail": reason}),
        ),
        GoScheduleError::Named(reason) => Skip::with(
            RunState::Failed,
            json!({"reason": "go_named_failed", "detail": reason}),
        ),
        GoScheduleError::PinnedAccountMismatch => Skip::with(
            RunState::Failed,
            json!({"reason": "pinned_account_mismatch"}),
        ),
        GoScheduleError::NamedChatRequired => {
            Skip::with(RunState::Failed, json!({"reason": "named_chat_required"}))
        }
        GoScheduleError::NamedReportUnsupported => Skip::with(
            RunState::Failed,
            json!({"reason": "named_report_unsupported"}),
        ),
        GoScheduleError::GoIntentRequiresRoute => Skip::with(
            RunState::Failed,
            json!({"reason": "go_intent_requires_route"}),
        ),
        GoScheduleError::DeclarationMissing => {
            Skip::with(RunState::Failed, json!({"reason": "declaration_missing"}))
        }
        GoScheduleError::DeclarationChanged => {
            Skip::with(RunState::Failed, json!({"reason": "declaration_changed"}))
        }
        GoScheduleError::MissingChatPolicy => {
            Skip::with(RunState::Failed, json!({"reason": "go_intent_missing"}))
        }
        GoScheduleError::MissingModel => Skip::with(
            RunState::Failed,
            json!({"reason": "conversation_model_missing"}),
        ),
        GoScheduleError::PendingSettingsUnresolved => Skip::with(
            RunState::Failed,
            json!({"reason": "pending_settings_unresolved"}),
        ),
        GoScheduleError::TargetUnavailable => Skip::with(
            RunState::Failed,
            json!({"reason": "conversation_not_found"}),
        ),
        GoScheduleError::WorkerOffline => {
            Skip::with(RunState::Failed, json!({"reason": "worker_offline"}))
        }
        GoScheduleError::InstallationMissing => {
            Skip::with(RunState::Failed, json!({"reason": "installation_missing"}))
        }
        GoScheduleError::Database => {
            Skip::with(RunState::Failed, json!({"reason": "database_unavailable"}))
        }
        GoScheduleError::PricingUnavailable => {
            Skip::with(RunState::Failed, json!({"reason": "pricing_unavailable"}))
        }
        GoScheduleError::InvalidIntent => {
            Skip::with(RunState::Failed, json!({"reason": "invalid_go_intent"}))
        }
        GoScheduleError::SettingsUnavailable => Skip::with(
            RunState::Failed,
            json!({"reason": "limit_settings_unavailable"}),
        ),
    }
}

/// Более ранние запуски, блокирующие данный при политике `skip`:
/// `claimed/prechecking` или `started`, чей ввод ещё не принят
/// (`queued/dispatched/on_machine/transmitting/acceptance_unconfirmed`)
/// или чья сессия работает/ждёт владельца. Поздние заявки ранних не блокируют.
async fn earlier_blocking(
    conn: &mut PgConnection,
    schedule_id: Uuid,
    run_id: Uuid,
) -> Result<i64, Skip> {
    sqlx::query_scalar(
        "select count(*) from schedule_runs r
         left join inputs i on i.id = r.input_id
         left join conversation_derived d on d.conversation_id = r.session_id
         where r.schedule_id = $1
           and r.scheduled_at < (select scheduled_at from schedule_runs where id = $2)
           and (r.state in ('claimed','prechecking')
                or (r.state = 'started'
                    and case when r.detail ? 'report'
                         -- Отчёт блокирует следующий, пока копия собирает его: занятость
                         -- родителя и состояние ввода копии здесь ни при чём. Смотрим на
                         -- живую карточку, а не на запись в журнале запуска: карточка
                         -- могла уйти каскадом вместе с родителем.
                         then exists(select 1 from routine_reports rr
                                      where rr.run_id = r.id and rr.state = 'pending')
                         when exists(select 1 from go_native_delegate_tasks t
                               where t.conversation_id=r.session_id and t.state='pending'
                                 and t.deadline>clock_timestamp()) then true
                         else (i.state in ('queued','dispatched','on_machine','transmitting','acceptance_unconfirmed')
                               or d.activity_state in ('working','waiting_for_user','stalled'))
                         end))",
    )
    .bind(schedule_id)
    .bind(run_id)
    .fetch_one(&mut *conn)
    .await
    .map_err(|_| Skip::new(RunState::Failed, "database_unavailable"))
}

impl From<Skip> for AdmitEnd {
    fn from(skip: Skip) -> Self {
        stop(skip, RunState::Claimed)
    }
}

async fn admit_inner(
    scheduler: &Scheduler,
    schedule: &Schedule,
    run: &ScheduleRun,
    run_anyway: bool,
    manual: bool,
) -> AdmitResult {
    // Граница параллельных приёмов: каждый приём держит соединение лишь
    // короткими участками, но предпроверка ждёт воркер до минуты.
    // Без семафора 32 заявленных тиком приёма занимают весь пул.
    static ADMIT_SEMAPHORE: std::sync::OnceLock<tokio::sync::Semaphore> =
        std::sync::OnceLock::new();
    let semaphore = ADMIT_SEMAPHORE.get_or_init(|| tokio::sync::Semaphore::new(8));
    let _permit = semaphore
        .acquire()
        .await
        .map_err(|_| Skip::new(RunState::Failed, "database_unavailable"))?;
    // Продлеваем аренду владения (A): восстановление меряет возраст от
    // последней смены владельца и не заберёт строку посреди приёма.
    // Ноль строк — строкой уже владеет другой: выходим молча.
    {
        let mut conn = scheduler
            .pool()
            .acquire()
            .await
            .map_err(|_| Skip::new(RunState::Failed, "database_unavailable"))?;
        let owned = sqlx::query(
            "update schedule_runs set lease_at=clock_timestamp(),updated_at=clock_timestamp()
              where id=$1 and state='claimed'
                and ((attempt_id=$2) or (attempt_id is null and $2 is null))",
        )
        .bind(run.id)
        .bind(run.attempt_id)
        .execute(&mut *conn)
        .await
        .map_err(|_| Skip::new(RunState::Failed, "database_unavailable"))?
        .rows_affected();
        if owned == 0 {
            return Err(AdmitEnd::Superseded);
        }
    }
    if !run_anyway && !manual && schedule.overlap == OverlapPolicy::Skip {
        let mut conn = scheduler
            .pool()
            .acquire()
            .await
            .map_err(|_| Skip::new(RunState::Failed, "database_unavailable"))?;
        if earlier_blocking(&mut conn, schedule.id, run.id).await? > 0 {
            return Err(Skip::new(RunState::SkippedOverlap, "earlier_run_in_flight").into());
        }
    }

    let (machine_id, existing_conversation, existing_workdir) = match &schedule.target {
        ScheduleTarget::NewSession { machine_id, .. } => (*machine_id, None, None),
        ScheduleTarget::ExistingSession { conversation_id }
        | ScheduleTarget::SessionReport { conversation_id } => {
            let mut conn = scheduler
                .pool()
                .acquire()
                .await
                .map_err(|_| Skip::new(RunState::Failed, "database_unavailable"))?;
            let row: Option<(Uuid, Uuid, String)> = sqlx::query_as(
                "select c.machine_id,q.conversation_id,c.workdir from conversations c
                 join queue_state q on q.conversation_id=c.id
                 where c.id=$1 and c.owner_id=$2 and c.trashed_at is null
                   and (c.side_of is null or $3)",
            )
            .bind(conversation_id)
            .bind(schedule.owner_id)
            .bind(!matches!(
                &schedule.target,
                ScheduleTarget::SessionReport { .. }
            ))
            .fetch_optional(&mut *conn)
            .await
            .map_err(|_| Skip::new(RunState::Failed, "database_unavailable"))?;
            let Some((machine_id, conversation_id, workdir)) = row else {
                return Err(Skip::new(RunState::Failed, "conversation_not_found").into());
            };
            if workdir.is_empty() {
                return Err(Skip::new(RunState::Failed, "conversation_not_found").into());
            }
            (machine_id, Some(conversation_id), Some(workdir))
        }
    };
    let registry = scheduler
        .registry()
        .ok_or_else(|| Skip::new(RunState::SkippedMachineOffline, "no_registry"))?;
    if registry.command_sender(machine_id).is_none() {
        return Err(Skip::new(RunState::SkippedMachineOffline, "worker_offline").into());
    }
    let runtime = go::runtime_for(scheduler).map_err(go_error_skip)?;

    let mut tx = crate::db::begin(scheduler.pool())
        .await
        .map_err(|_| Skip::new(RunState::Failed, "database_unavailable"))?;
    let early: Result<(ResolvedExecutor, String, Value), AdmitEnd> = async {
    let copy_model = matches!(&schedule.target, ScheduleTarget::SessionReport { .. });
    let intent = go::load_intent(&mut tx, schedule.id)
        .await
        .map_err(|_| Skip::new(RunState::Failed, "schedule_origin_unavailable"))?;
    if intent == ScheduleGoIntent::NativeAuto && !scheduler.routing_enabled() {
        return Err(go_error_skip(GoScheduleError::Policy("native_routing_disabled".into())).into());
    }
    let agent_origin = go::is_agent_origin(&mut tx, schedule.id)
        .await
        .map_err(|_| Skip::new(RunState::Failed, "schedule_origin_unavailable"))?;
    enum AdmitPlan {
        Legacy,
        NamedNew,
        NamedExisting,
    }
    let plan = match &schedule.target {
        ScheduleTarget::NewSession { executor, .. } => {
            if matches!(&intent, ScheduleGoIntent::Absent) {
                AdmitPlan::Legacy
            } else if executor.is_some() {
                return Err(go_error_skip(GoScheduleError::GoIntentRequiresRoute).into());
            } else {
                AdmitPlan::NamedNew
            }
        }
        ScheduleTarget::ExistingSession { conversation_id } => {
            let bound: bool = sqlx::query_scalar(
                "select exists(select 1 from go_chat_bindings where conversation_id=$1 and owner_id=$2)",
            )
            .bind(conversation_id)
            .bind(schedule.owner_id)
            .fetch_one(&mut *tx)
            .await
            .map_err(|_| Skip::new(RunState::Failed, "database_unavailable"))?;
            if bound {
                AdmitPlan::NamedExisting
            } else if !matches!(&intent, ScheduleGoIntent::Absent) {
                return Err(go_error_skip(GoScheduleError::NamedChatRequired).into());
            } else {
                AdmitPlan::Legacy
            }
        }
        ScheduleTarget::SessionReport { conversation_id } => {
            let bound: bool = sqlx::query_scalar(
                "select exists(select 1 from go_chat_bindings where conversation_id=$1 and owner_id=$2)",
            )
            .bind(conversation_id)
            .bind(schedule.owner_id)
            .fetch_one(&mut *tx)
            .await
            .map_err(|_| Skip::new(RunState::Failed, "database_unavailable"))?;
            if bound || !matches!(&intent, ScheduleGoIntent::Absent) {
                return Err(go_error_skip(GoScheduleError::NamedReportUnsupported).into());
            }
            AdmitPlan::Legacy
        }
    };
    let mut named_existing_plan: Option<(
        ExistingNamedPlan,
        crate::go_named::NamedValidationContext,
    )> = None;
    let executor = match (&plan, existing_conversation) {
        (AdmitPlan::NamedNew, _) => {
            let native = Box::pin(native::plan(&mut tx, &runtime, schedule, &intent, agent_origin, run.id))
                .await
                .map_err(go_error_skip)?;
            let preview = if let Some(plan) = native {
                go::NamedNewPreview {
                    harness: plan.choice.harness,
                    model: plan.choice.model,
                    effort: plan.choice.effort,
                    preset: "clean".into(),
                    mode: plan.choice.mode,
                }
            } else {
                go::preview_new(&mut tx, &runtime, schedule, &intent, agent_origin)
                    .await
                    .map_err(go_error_skip)?
            };
            ResolvedExecutor {
                harness: preview.harness,
                model: preview.model,
                effort: preview.effort,
                preset: preview.preset,
                mode: Some(preview.mode),
            }
        }
        (AdmitPlan::NamedExisting, Some(conversation_id)) => {
            let context = go::named_context(&mut tx, &runtime, machine_id)
                .await
                .map_err(go_error_skip)?;
            let existing =
                go::existing_plan(&mut tx, schedule, conversation_id, &intent, &context)
                    .await
                    .map_err(go_error_skip)?;
            go::check_existing_policy(
                &mut tx,
                conversation_id,
                &existing,
                agent_origin,
                &context,
            )
            .await
            .map_err(go_error_skip)?;
            let executor = ResolvedExecutor {
                harness: existing.choice.harness.clone(),
                model: existing.choice.model.clone(),
                effort: String::new(),
                preset: "clean".to_owned(),
                mode: None,
            };
            named_existing_plan = Some((existing, context));
            executor
        }
        (_, Some(conversation_id)) => {
            // Модель — из авторитетной строки: проекция `conversation_derived`
            // отстаёт от подтверждённой смены настроек. Ожидающая смена главнее: её несёт
            // следующий ввод, и окна проверяются по ней. Копия отчёта идёт на подтверждённой
            // модели родителя, поэтому ожидающую смену не берёт.
            let row: (String, Option<String>, Option<Value>) = sqlx::query_as(
                "select c.harness, c.model, c.pending_settings from conversations c where c.id = $1",
            )
            .bind(conversation_id)
            .fetch_one(&mut *tx)
            .await
            .map_err(|_| Skip::new(RunState::Failed, "conversation_not_found"))?;
            let model = if copy_model {
                row.1.unwrap_or_default()
            } else {
                effective_next_model(row.1.as_deref().unwrap_or_default(), row.2.as_ref())
                    .to_owned()
            };
            ResolvedExecutor {
                harness: row.0,
                // Окно Fable существующей сессии — по её действующей модели.
                model,
                effort: String::new(),
                preset: "clean".to_owned(),
                mode: None,
            }
        }
        (_, None) => resolve_route(scheduler, &mut tx, schedule, run, run_anyway, &[]).await?,
    };

    if let Err(reason) = super::agent::check_fire(
        &mut tx,
        schedule,
        machine_id,
        &executor.harness,
        executor.mode.as_deref(),
    )
    .await
    {
        return Err(Skip::new(RunState::SkippedChanged, &reason).into());
    }
    if let Some((existing, context)) = named_existing_plan.as_ref()
        && let Some(detail) = go::schedule_window_skip(
            &mut tx,
            schedule,
            &existing.choice,
            context,
            runtime.limits,
        )
        .await
        .map_err(go_error_skip)?
    {
        return Err(Skip::with(RunState::SkippedLimits, detail).into());
    }
    let provider = canterlot_proto::harness::provider_of(&executor.harness).unwrap_or("");
    let named = !matches!(plan, AdmitPlan::Legacy);
    // Зонд лимитов (`known`/`unknown`) едет в журнал запуска дальше.
    let mut limits_probe = json!({"limits": "unknown"});
    if !named && !run_anyway && !provider.is_empty() {
        let (skip, probe) = limits_skip(
            &mut tx,
            schedule.owner_id,
            machine_id,
            &executor.harness,
            &executor.model,
            existing_conversation,
            copy_model,
            None,
            scheduler.limits_config(),
            Utc::now(),
        )
        .await?;
        limits_probe = probe;
        if let Some(detail) = skip {
            return Err(Skip::with(RunState::SkippedLimits, detail).into());
        }
    }

        Ok((executor, provider.to_owned(), limits_probe))
    }
    .await;
    // Транзакция ранних проверок и предпросмотра коротка и откатывается до
    // ожидания воркера предпроверки; ошибка отката тоже останавливает приём.
    if tx.rollback().await.is_err() {
        return Err(Skip::new(RunState::Failed, "database_unavailable").into());
    }
    let (executor, provider, limits_probe) = early?;

    let mut from = RunState::Claimed;
    if !run_anyway && let Some(command) = schedule.precheck.as_deref() {
        precheck(
            scheduler,
            registry,
            run,
            schedule,
            command,
            machine_id,
            existing_workdir.as_deref(),
        )
        .await?;
        from = RunState::Prechecking;
    }

    dispatch(
        scheduler,
        schedule,
        run,
        &executor,
        &provider,
        run_anyway,
        manual,
        limits_probe,
        from,
    )
    .await
}

#[derive(Debug, Clone)]
struct ResolvedExecutor {
    harness: String,
    model: String,
    effort: String,
    preset: String,
    mode: Option<String>,
}

async fn resolve_route(
    scheduler: &Scheduler,
    conn: &mut PgConnection,
    schedule: &Schedule,
    run: &ScheduleRun,
    run_anyway: bool,
    busy_after_routing: &[(String, String)],
) -> Result<ResolvedExecutor, Skip> {
    let (task_type, level, explicit) = match &schedule.target {
        ScheduleTarget::NewSession {
            route,
            executor,
            preset,
            permission_mode,
            ..
        } => {
            let explicit_executor = executor.clone().map(|executor| ResolvedExecutor {
                harness: executor.harness,
                model: executor.model,
                effort: executor.effort,
                preset: preset.clone().unwrap_or_else(|| "clean".to_owned()),
                mode: permission_mode.clone(),
            });
            if let Some(resolved) = explicit_executor {
                return Ok(resolved);
            }
            let route = route
                .as_ref()
                .ok_or_else(|| Skip::new(RunState::Failed, "invalid_executor"))?;
            (
                route.task_type.clone(),
                route.level.clone(),
                permission_mode.clone(),
            )
        }
        ScheduleTarget::ExistingSession { .. } | ScheduleTarget::SessionReport { .. } => {
            unreachable!("existing sessions are not routed")
        }
    };
    let (policy, revision) = routing::load_policy(conn, schedule.owner_id)
        .await
        .map_err(|_| Skip::new(RunState::Failed, "routing_policy_unavailable"))?;
    let (machine_id, workdir) = match &schedule.target {
        ScheduleTarget::NewSession {
            machine_id,
            workdir,
            ..
        } => (*machine_id, workdir.clone()),
        _ => unreachable!(),
    };
    let catalogs = routing::load_catalogs(conn, machine_id)
        .await
        .map_err(|_| Skip::new(RunState::Failed, "machine_catalog_unavailable"))?;
    let whitelist = crate::session_tools::whitelist::view(conn, schedule.owner_id)
        .await
        .map_err(|_| Skip::new(RunState::Failed, "whitelist_unavailable"))?
        .entries;
    let now = Utc::now();
    let quota = routing::load_quota_read(conn, schedule.owner_id, now)
        .await
        .map_err(|_| Skip::new(RunState::Failed, "limits_unavailable"))?;
    // Занятость считаем с корнями (F): запланированные сессии — корни, как
    // интерактивные. Занятая пара отбрасывает кандидата в маршрутизации,
    // и выбор падает на свободный запасной, а не в отказ на dispatch.
    let live = routing::load_live_sessions(conn, schedule.owner_id, false, &quota.snapshot)
        .await
        .map_err(|_| Skip::new(RunState::Failed, "live_counts_unavailable"))?;
    // Правила расписаний общие с приёмом: тот же порог остатка и свежесть.
    let settings = limit_settings::effective(conn, schedule.owner_id, scheduler.limits_config())
        .await
        .map_err(|_| Skip::new(RunState::Failed, "limit_settings_unavailable"))?;
    let rules = routing::ScheduleRules {
        danger_remaining_pct: f64::from(settings.danger_remaining_pct),
        fresh_for: scheduler.limits_config().stale_after,
    };
    let exhausted = crate::free_tier::active_in_tx(conn, machine_id, now)
        .await
        .map_err(|_| Skip::new(RunState::Failed, "limits_unavailable"))?;
    // Корневые умолчания нового сеанса (10): пропущенный режим — режим
    // создания (`bypass`), а не дочерний (`read_only`). Иначе маршрутизация
    // отбрасывает харнесс, у которого нет дочернего режима, хотя creation
    // потом всё равно поставил бы `bypass`.
    let mode = explicit
        .clone()
        .unwrap_or_else(|| crate::conversations::DEFAULT_PERMISSION_MODE.to_owned());
    let request = RouteRequest {
        task_type,
        level,
        parent_harness: String::new(),
        parent_mode: String::new(),
        explicit_mode: Some(mode.clone()),
        workdir,
        remote: false,
    };
    let decision = routing::route_quota(QuotaRouteInputs {
        policy: &policy,
        revision,
        whitelist: &whitelist,
        catalogs: &catalogs,
        quota: &quota,
        live: &live,
        force_busy: busy_after_routing,
        owner_id: schedule.owner_id,
        machine_id,
        stale: scheduler.routing_stale(),
        now,
        request: &request,
        bypass_limits: run_anyway,
        exhausted: &exhausted,
        schedule_rules: Some(rules),
    })
    .map_err(route_error_skip)?;
    let _ = run;
    // Пресет расписания важнее политики: владелец выбрал его в редакторе.
    let preset = match &schedule.target {
        ScheduleTarget::NewSession {
            preset: schedule_preset,
            ..
        } => schedule_preset
            .clone()
            .unwrap_or_else(|| "clean".to_owned()),
        ScheduleTarget::ExistingSession { .. } | ScheduleTarget::SessionReport { .. } => {
            "clean".to_owned()
        }
    };
    Ok(ResolvedExecutor {
        harness: decision.harness,
        model: decision.model,
        effort: decision.effort,
        preset,
        mode: Some(mode),
    })
}

fn pending_model(pending: Option<&Value>) -> Option<&str> {
    pending
        .and_then(|value| value.get("model"))
        .and_then(Value::as_str)
        .filter(|model| !model.is_empty())
}

fn effective_next_model<'a>(current: &'a str, pending: Option<&'a Value>) -> &'a str {
    pending_model(pending).unwrap_or(current)
}

async fn read_target_row(
    conn: &mut PgConnection,
    conversation_id: Uuid,
) -> Result<Option<(String, String, Option<Value>)>, sqlx::Error> {
    let row: Option<(String, Option<String>, Option<Value>)> = sqlx::query_as(
        "select c.harness,c.model,c.pending_settings from conversations c where c.id=$1",
    )
    .bind(conversation_id)
    .fetch_optional(conn)
    .await?;
    Ok(row.map(|(harness, model, pending)| (harness, model.unwrap_or_default(), pending)))
}

async fn prelock_existing_pairs(
    conn: &mut PgConnection,
    owner_id: Uuid,
    machine_id: Uuid,
    conversation_id: Uuid,
    copy_model: bool,
    now: DateTime<Utc>,
) -> Result<BTreeSet<(String, String)>, Skip> {
    let (harness, current, pending) = read_target_row(&mut *conn, conversation_id)
        .await
        .map_err(|_| Skip::new(RunState::Failed, "database_unavailable"))?
        .ok_or_else(|| Skip::new(RunState::Failed, "conversation_not_found"))?;
    let quota = routing::load_quota_read(&mut *conn, owner_id, now)
        .await
        .map_err(|_| Skip::new(RunState::Failed, "limits_unavailable"))?;
    let mut pairs = BTreeSet::new();
    if let Some(key) = routing::harness_lock_key(&quota, machine_id, &harness) {
        pairs.insert(key);
    }
    {
        let mut add_model = |model: &str, is_pending: bool| {
            let evidence = routing::model_evidence(&quota, machine_id, &harness, model, is_pending);
            let target = routing::resolve_target_quota(
                &quota, owner_id, machine_id, &harness, model, evidence,
            );
            for key in routing::target_lock_keys(&target) {
                pairs.insert(key);
            }
        };
        add_model(&current, false);
        if !copy_model && let Some(model) = pending_model(pending.as_ref()) {
            add_model(model, true);
        }
    }
    for (provider, account) in &pairs {
        limits::share_provider(&mut *conn, provider, account)
            .await
            .map_err(|_| Skip::new(RunState::Failed, "limits_unavailable"))?;
    }
    Ok(pairs)
}

#[allow(clippy::too_many_arguments)]
async fn limits_skip(
    conn: &mut PgConnection,
    owner_id: Uuid,
    machine_id: Uuid,
    harness_arg: &str,
    model_arg: &str,
    existing_conversation: Option<Uuid>,
    copy_model: bool,
    prelocked: Option<&BTreeSet<(String, String)>>,
    config: &LimitsConfig,
    now: DateTime<Utc>,
) -> Result<(Option<Value>, Value), Skip> {
    let initial = routing::load_quota_read(conn, owner_id, now)
        .await
        .map_err(|_| Skip::new(RunState::Failed, "limits_unavailable"))?;
    let (harness, current_model, pending) = if let Some(conversation_id) = existing_conversation {
        read_target_row(conn, conversation_id)
            .await
            .map_err(|_| Skip::new(RunState::Failed, "database_unavailable"))?
            .ok_or_else(|| Skip::new(RunState::Failed, "conversation_not_found"))?
    } else {
        (harness_arg.to_owned(), model_arg.to_owned(), None)
    };
    // Замки пар — по возрастанию физической и эффективной пары — до очереди.
    let mut locked_pairs = prelocked.cloned().unwrap_or_default();
    if prelocked.is_none() {
        if let Some(key) = routing::harness_lock_key(&initial, machine_id, &harness) {
            locked_pairs.insert(key);
        }
        {
            let mut add_model = |model: &str, is_pending: bool| {
                let evidence =
                    routing::model_evidence(&initial, machine_id, &harness, model, is_pending);
                let target = routing::resolve_target_quota(
                    &initial, owner_id, machine_id, &harness, model, evidence,
                );
                for key in routing::target_lock_keys(&target) {
                    locked_pairs.insert(key);
                }
            };
            if existing_conversation.is_some() {
                add_model(&current_model, false);
                if !copy_model && let Some(model) = pending_model(pending.as_ref()) {
                    add_model(model, true);
                }
            } else {
                add_model(model_arg, true);
            }
        }
        for (provider, account) in &locked_pairs {
            limits::share_provider(&mut *conn, provider, account)
                .await
                .map_err(|_| Skip::new(RunState::Failed, "limits_unavailable"))?;
        }
    }
    if let Some(conversation_id) = existing_conversation {
        sqlx::query("select conversation_id from queue_state where conversation_id=$1 for update")
            .bind(conversation_id)
            .fetch_optional(&mut *conn)
            .await
            .map_err(|_| Skip::new(RunState::Failed, "queue_unavailable"))?;
    }
    // Перечитываем снимок и авторитетную модель под замками: ожидающая смена
    // у входящего в разговор важнее подтверждённой, копия отчёта идёт только по
    // подтверждённой модели родителя.
    let quota = routing::load_quota_read(conn, owner_id, now)
        .await
        .map_err(|_| Skip::new(RunState::Failed, "limits_unavailable"))?;
    let (harness, effective_model, is_pending) =
        if let Some(conversation_id) = existing_conversation {
            let (harness, current, pending) = read_target_row(conn, conversation_id)
                .await
                .map_err(|_| Skip::new(RunState::Failed, "database_unavailable"))?
                .ok_or_else(|| Skip::new(RunState::Failed, "conversation_not_found"))?;
            if copy_model {
                (harness, current, false)
            } else if let Some(model) = pending_model(pending.as_ref()) {
                (harness, model.to_owned(), true)
            } else {
                (harness, current, false)
            }
        } else {
            (harness_arg.to_owned(), model_arg.to_owned(), true)
        };
    let evidence =
        routing::model_evidence(&quota, machine_id, &harness, &effective_model, is_pending);
    let target = routing::resolve_target_quota(
        &quota,
        owner_id,
        machine_id,
        &harness,
        &effective_model,
        evidence,
    );
    let target_keys = routing::target_lock_keys(&target);
    let physical_key = routing::harness_lock_key(&quota, machine_id, &harness);
    let drift = target_keys.iter().any(|key| !locked_pairs.contains(key))
        || physical_key
            .as_ref()
            .is_some_and(|key| !locked_pairs.contains(key));
    if drift {
        // Под очередью новые пары не берутся: расхождение привязки прерывает попытку.
        return Err(Skip::with(
            RunState::Failed,
            json!({"reason": "quota_binding_changed"}),
        ));
    }
    let (pair, view, identity) = match target {
        routing::TargetQuota::Subscription {
            pair,
            view,
            identity,
            ..
        } => (pair, view, Some(identity)),
        routing::TargetQuota::Fallback { pair, view, .. } => (pair, view, None),
        routing::TargetQuota::Outside { .. } => {
            return Ok((None, json!({"limits": "unmetered"})));
        }
        routing::TargetQuota::Conflict { reason, .. } => {
            return Err(Skip::with(
                RunState::Failed,
                json!({"reason": "quota_conflict", "detail": reason}),
            ));
        }
    };
    let settings = limit_settings::effective(conn, owner_id, config)
        .await
        .map_err(|_| Skip::new(RunState::Failed, "limit_settings_unavailable"))?;
    // Предикат окон один с маршрутизацией (`schedule_window_verdict`):
    // строгое сравнение остатка, как PWA, только свежие показания.
    let mut probe = json!({"limits": "unknown"});
    let fable =
        pair.subscription == "claude" && effective_model.to_ascii_lowercase().contains("fable");
    let reading = |window: Option<&routing::WindowReading>| {
        window.map(|w| (w.used_percent, w.observed_at, w.resets_at))
    };
    let mut windows = vec![
        ("five_hour", reading(view.five_hour.as_ref())),
        ("weekly", reading(view.weekly.as_ref())),
    ];
    if fable {
        windows.push(("weekly_fable", reading(view.weekly_fable.as_ref())));
    }
    let verdict = routing::schedule_window_verdict(
        windows,
        routing::ScheduleRules {
            danger_remaining_pct: f64::from(settings.danger_remaining_pct),
            fresh_for: config.stale_after,
        },
        now,
    );
    if let Some((name, remaining)) = verdict.red {
        return Ok((
            Some(json!({
                "reason": "red_window",
                "window": name,
                "remaining_pct": remaining,
                "provider": pair.subscription,
                "account": pair.account
            })),
            probe,
        ));
    }
    if verdict.known {
        probe = json!({"limits": "known"});
    }
    // Недельный резерв читается из строки эффективной пары, а не только из
    // проекции удержаний; голый срок разрешения не действует.
    let active_reserve = view.reserve_active;
    if let Some(conversation_id) = existing_conversation
        && !copy_model
    {
        let (holds,): (sqlx::types::Json<Vec<HoldReason>>,) =
            sqlx::query_as("select hold_reasons from queue_state where conversation_id=$1")
                .bind(conversation_id)
                .fetch_one(&mut *conn)
                .await
                .map_err(|_| Skip::new(RunState::Failed, "queue_unavailable"))?;
        let has_quota_hold = holds.0.iter().any(|hold| {
            matches!(
                hold,
                HoldReason::QuotaExhausted { provider, account, window, .. }
                    if provider == &pair.subscription
                        && account == &pair.account
                        && crate::crunch::window_text_applies_to_model(
                            window,
                            &effective_model,
                        )
            )
        });
        let has_weekly_hold = holds.0.iter().any(|hold| {
            matches!(
                hold,
                HoldReason::WeeklyReserve { provider, account, .. }
                    if provider == &pair.subscription && account == &pair.account
            )
        });
        let weekly_blocked = active_reserve || has_weekly_hold;
        let mut grant_active = false;
        if weekly_blocked
            && !has_quota_hold
            && let Some(identity) = identity.as_ref()
        {
            match validate_reserve_grant_in_tx(
                &mut *conn,
                owner_id,
                conversation_id,
                &pair,
                identity,
                now,
            )
            .await
            {
                Ok(GrantValidation::Active(_)) => grant_active = true,
                Ok(_) => {}
                Err(_) => {
                    return Err(Skip::new(RunState::Failed, "database_unavailable"));
                }
            }
        }
        // Разрешение резерва снимает недельное удержание, но не полное окно
        // фактически расходующей модели; обычный строгий/устаревший порог
        // расписания остаётся прежним, когда разрешения нет.
        if grant_active
            && let Some(subscription) = crate::subscription_registry::by_id(&pair.subscription)
            && crate::crunch::pair_full_quota_in_tx(
                &mut *conn,
                &pair,
                subscription.windows,
                &effective_model,
                now,
            )
            .await
            .map_err(|_| Skip::new(RunState::Failed, "limits_unavailable"))?
        {
            return Ok((
                Some(json!({
                    "reason": "queue_hold",
                    "provider": pair.subscription,
                    "account": pair.account
                })),
                probe,
            ));
        }
        if has_quota_hold || (weekly_blocked && !grant_active) {
            return Ok((
                Some(json!({
                    "reason": "queue_hold",
                    "provider": pair.subscription,
                    "account": pair.account
                })),
                probe,
            ));
        }
    } else if active_reserve {
        return Ok((
            Some(json!({
                "reason": "initial_hold",
                "provider": pair.subscription,
                "account": pair.account
            })),
            probe,
        ));
    }
    Ok((None, probe))
}

async fn precheck(
    scheduler: &Scheduler,
    registry: &crate::session::Registry,
    run: &ScheduleRun,
    schedule: &Schedule,
    command: &str,
    machine_id: Uuid,
    existing_workdir: Option<&str>,
) -> Result<(), AdmitEnd> {
    let attempt_id = Uuid::now_v7();
    let mut conn = scheduler
        .pool()
        .acquire()
        .await
        .map_err(|_| Skip::new(RunState::Failed, "database_unavailable"))?;
    // Условный переход (A): чужую строку не трогаем.
    let mut detail = run.detail.clone();
    merge(
        &mut detail,
        json!({"precheck_attempt_id": attempt_id, "precheck_started_at": Utc::now()}),
    );
    let moved = super::transition_run(
        &mut conn,
        run.id,
        RunState::Claimed,
        run.attempt_id,
        RunState::Prechecking,
        detail,
        None,
        None,
        None,
        None,
    )
    .await
    .map_err(|_| Skip::new(RunState::Failed, "database_unavailable"))?;
    if !moved {
        return Err(AdmitEnd::Superseded);
    }
    drop(conn);
    let fail = |skip: Skip| stop(skip, RunState::Prechecking);
    let (workdir, timeout_seconds) = match &schedule.target {
        ScheduleTarget::NewSession { workdir, .. } => {
            (workdir.clone(), schedule.precheck_timeout_seconds)
        }
        ScheduleTarget::ExistingSession { .. } | ScheduleTarget::SessionReport { .. } => {
            let Some(workdir) = existing_workdir else {
                return Err(fail(Skip::new(RunState::Failed, "conversation_not_found")));
            };
            (workdir.to_owned(), schedule.precheck_timeout_seconds)
        }
    };
    let request = canterlot_proto::worker::v1::SchedulePrecheck {
        attempt_id: attempt_id.to_string(),
        workdir,
        command: command.to_owned(),
        timeout_seconds: timeout_seconds as u32,
    };
    let wait =
        std::time::Duration::from_secs(timeout_seconds as u64) + std::time::Duration::from_secs(5);
    let reply = match registry.ask_precheck(machine_id, request, wait).await {
        Ok(reply) => reply,
        Err(PrecheckFailure::CapabilityMissing) => {
            return Err(fail(Skip::with(
                RunState::Failed,
                json!({"reason": "precheck_capability_missing", "capability": CAPABILITY_SCHEDULE_PRECHECK_V1}),
            )));
        }
        Err(PrecheckFailure::NoSession | PrecheckFailure::NoAnswer | PrecheckFailure::Busy) => {
            return Err(fail(Skip::new(RunState::Failed, "precheck_result_unknown")));
        }
        Err(PrecheckFailure::Invalid) => {
            return Err(fail(Skip::new(
                RunState::Failed,
                "precheck_invalid_attempt",
            )));
        }
    };
    if reply.attempt_id != attempt_id.to_string() {
        return Err(fail(Skip::new(
            RunState::Failed,
            "precheck_attempt_mismatch",
        )));
    }
    match reply.outcome {
        Some(canterlot_proto::worker::v1::precheck_result::Outcome::Finished(finished)) => {
            if finished.exit_code == 0 && !finished.timed_out {
                Ok(())
            } else {
                Err(fail(Skip::with(
                    RunState::SkippedPrecheck,
                    json!({
                        "reason": if finished.timed_out { "precheck_timeout" } else { "precheck_nonzero" },
                        "exit_code": finished.exit_code,
                        "output_tail": finished.output_tail,
                    }),
                )))
            }
        }
        Some(canterlot_proto::worker::v1::precheck_result::Outcome::Error(error)) => {
            Err(fail(Skip::with(
                RunState::Failed,
                json!({"reason": "precheck_error", "detail": error.reason}),
            )))
        }
        None => Err(fail(Skip::new(RunState::Failed, "precheck_empty_reply"))),
    }
}

#[allow(clippy::too_many_arguments)]
async fn dispatch(
    scheduler: &Scheduler,
    schedule: &Schedule,
    run: &ScheduleRun,
    executor: &ResolvedExecutor,
    provider: &str,
    run_anyway: bool,
    manual: bool,
    limits_probe: Value,
    from: RunState,
) -> AdmitResult {
    let fail = |skip: Skip| stop(skip, from);
    let begun = if super::fault::hit(schedule.id, super::fault::Fault::DispatchBeginError) {
        Err(sqlx::Error::PoolTimedOut)
    } else {
        crate::db::begin(scheduler.pool()).await
    };
    let mut tx = begun
        .map_err(|_| Skip::new(RunState::Failed, "database_unavailable"))
        .map_err(fail)?;
    let current: Option<super::ScheduleRow> =
        sqlx::query_as("select * from schedules where id=$1 and owner_id=$2 for update")
            .bind(schedule.id)
            .bind(schedule.owner_id)
            .fetch_optional(&mut *tx)
            .await
            .map_err(|_| Skip::new(RunState::Failed, "database_unavailable"))
            .map_err(fail)?;
    let Some(current) = current else {
        let _ = tx.rollback().await;
        return Err(fail(Skip::new(
            RunState::SkippedChanged,
            "schedule_deleted",
        )));
    };
    // Владение строкой (A): чужая приёмка или восстановление уже забрали
    // запуск — второй сессии не создаём, ничего не перезаписываем.
    let owned: Option<(String, Option<Uuid>)> = sqlx::query_as(
        "select state,attempt_id from schedule_runs where id=$1
            and schedule_id=$2 and owner_id=$3 and claimed_revision=$4",
    )
    .bind(run.id)
    .bind(schedule.id)
    .bind(schedule.owner_id)
    .bind(run.claimed_revision)
    .fetch_optional(&mut *tx)
    .await
    .map_err(|_| Skip::new(RunState::Failed, "database_unavailable"))
    .map_err(fail)?;
    let Some((state, attempt)) = owned else {
        let _ = tx.rollback().await;
        return Err(fail(Skip::new(
            RunState::SkippedChanged,
            "schedule_deleted",
        )));
    };
    if state != from.as_str() || attempt != run.attempt_id {
        let _ = tx.rollback().await;
        return Err(AdmitEnd::Superseded);
    }
    // Повтор после сбоя сразу после commit dispatch: не создаём вторую сессию
    // и не ставим второй ввод; возвращаем уже зафиксированные идентификаторы.
    // (Состояние `started` при нашем владении сюда попасть не может, но ветвь
    // оставляем как страховку от повторного вызова после commit.)
    let already: Option<(Uuid, Uuid)> = sqlx::query_as(
        "select session_id,input_id from schedule_runs where id=$1 and state='started'",
    )
    .bind(run.id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(|_| Skip::new(RunState::Failed, "database_unavailable"))
    .map_err(fail)?;
    if already.is_some() {
        let _ = tx.rollback().await;
        return Ok(AdmitOk);
    }
    let current = current
        .into_schedule()
        .map_err(|_| Skip::new(RunState::Failed, "invalid_schedule"))
        .map_err(fail)?;
    // Ручной запуск с кнопки разрешён и на приостановленном расписании:
    // важно лишь, что его не правили посреди приёма (ревизия та же).
    // Пауза во время приёма тихого тика — это `skipped_changed`.
    if current.revision != run.claimed_revision {
        let _ = tx.rollback().await;
        return Err(fail(Skip::new(
            RunState::SkippedChanged,
            "schedule_revision_changed",
        )));
    }
    if !manual && !run_anyway && !current.enabled {
        let _ = tx.rollback().await;
        return Err(fail(Skip::new(RunState::SkippedChanged, "schedule_paused")));
    }
    // Замок владельца как у прочих запускаемых сессий: параллельные приёмки
    // одного владельца упорядочиваются здесь, а не расходятся в две сессии.
    crate::conversations::lock_owner(&mut tx, schedule.owner_id)
        .await
        .map_err(|_| Skip::new(RunState::Failed, "database_unavailable"))
        .map_err(fail)?;
    // Порядок замков как у обычного создания: владелец, машина, затем строка
    // провайдера (лимиты). Иначе создание держит провайдера и ждёт машину, пока
    // отзыв держит машину и ждёт учётные данные, а приём журнала держит
    // учётные данные и ждёт провайдера: цикл из трёх транзакций.
    if let ScheduleTarget::NewSession { machine_id, .. } = &schedule.target {
        sqlx::query("select id from machines where id=$1 and owner_id=$2 for no key update")
            .bind(machine_id)
            .bind(schedule.owner_id)
            .fetch_optional(&mut *tx)
            .await
            .map_err(|_| Skip::new(RunState::Failed, "database_unavailable"))
            .map_err(fail)?;
    }
    // Решение о пересечении повторяется под замками dispatch: ранняя проверка
    // в приёме могла пропустить заявку, чей ввод встал в очередь после неё.
    if !run_anyway
        && !manual
        && current.overlap == OverlapPolicy::Skip
        && earlier_blocking(&mut tx, schedule.id, run.id)
            .await
            .map_err(fail)?
            > 0
    {
        let _ = tx.rollback().await;
        return Err(fail(Skip::new(
            RunState::SkippedOverlap,
            "earlier_run_in_flight",
        )));
    }
    let go_intent = match go::load_intent(&mut tx, schedule.id).await {
        Ok(intent) => intent,
        Err(_) => {
            let _ = tx.rollback().await;
            return Err(fail(Skip::new(
                RunState::Failed,
                "schedule_origin_unavailable",
            )));
        }
    };
    let agent_origin = match go::is_agent_origin(&mut tx, schedule.id).await {
        Ok(origin) => origin,
        Err(_) => {
            let _ = tx.rollback().await;
            return Err(fail(Skip::new(
                RunState::Failed,
                "schedule_origin_unavailable",
            )));
        }
    };
    enum GoDispatch {
        Legacy,
        New,
        Existing(Uuid),
    }
    let go_path = match &current.target {
        ScheduleTarget::NewSession { executor, .. } => {
            if matches!(&go_intent, ScheduleGoIntent::Absent) {
                GoDispatch::Legacy
            } else if executor.is_some() {
                let _ = tx.rollback().await;
                return Err(fail(go_error_skip(GoScheduleError::GoIntentRequiresRoute)));
            } else {
                GoDispatch::New
            }
        }
        ScheduleTarget::ExistingSession { conversation_id } => {
            let bound: bool = sqlx::query_scalar(
                "select exists(select 1 from go_chat_bindings where conversation_id=$1 and owner_id=$2)",
            )
            .bind(conversation_id)
            .bind(schedule.owner_id)
            .fetch_one(&mut *tx)
            .await
            .map_err(|_| Skip::new(RunState::Failed, "database_unavailable"))
            .map_err(fail)?;
            if bound {
                GoDispatch::Existing(*conversation_id)
            } else if !matches!(&go_intent, ScheduleGoIntent::Absent) {
                let _ = tx.rollback().await;
                return Err(fail(go_error_skip(GoScheduleError::NamedChatRequired)));
            } else {
                GoDispatch::Legacy
            }
        }
        ScheduleTarget::SessionReport { conversation_id } => {
            let bound: bool = sqlx::query_scalar(
                "select exists(select 1 from go_chat_bindings where conversation_id=$1 and owner_id=$2)",
            )
            .bind(conversation_id)
            .bind(schedule.owner_id)
            .fetch_one(&mut *tx)
            .await
            .map_err(|_| Skip::new(RunState::Failed, "database_unavailable"))
            .map_err(fail)?;
            if bound || !matches!(&go_intent, ScheduleGoIntent::Absent) {
                let _ = tx.rollback().await;
                return Err(fail(go_error_skip(GoScheduleError::NamedReportUnsupported)));
            }
            GoDispatch::Legacy
        }
    };
    match go_path {
        GoDispatch::New => {
            return Box::pin(dispatch_named_new(NamedNewDispatch {
                scheduler,
                tx,
                schedule: &current,
                run,
                from,
                intent: go_intent,
                agent_origin,
                run_anyway,
            }))
            .await;
        }
        GoDispatch::Existing(conversation_id) => {
            return dispatch_named_existing(NamedExistingDispatch {
                scheduler,
                tx,
                schedule: &current,
                run,
                from,
                conversation_id,
                intent: go_intent,
                agent_origin,
                run_anyway,
            })
            .await;
        }
        GoDispatch::Legacy => {}
    }
    let mut executor = executor.clone();
    let mut provider = provider.to_owned();
    // Пересчёт параллельности с корнями: `live_counts` в маршрутизации видит
    // только детей (`parent_conversation_id is not null`), а запланированные
    // сессии — корни, как и интерактивные. Два расписания под `max_parallel=1`
    // иначе проходят проверку одновременно. Занятая после маршрутизации пара
    // не отказывает сразу (F): маршрутизируемая цель выбирает следующего
    // кандидата под теми же замками.
    if let ScheduleTarget::NewSession {
        machine_id: busy_machine,
        ..
    } = &schedule.target
    {
        let busy_machine = *busy_machine;
        let routed = matches!(
            &schedule.target,
            ScheduleTarget::NewSession {
                executor: None,
                route: Some(_),
                ..
            }
        );
        let mut busy_pairs: Vec<(String, String)> = Vec::new();
        loop {
            let (policy, _) = routing::load_policy(&mut tx, schedule.owner_id)
                .await
                .map_err(|_| Skip::new(RunState::Failed, "routing_policy_unavailable"))
                .map_err(fail)?;
            let pair = format!("{}/{}", executor.harness, executor.model);
            let Some(limit) = policy.max_parallel.get(&pair) else {
                break;
            };
            // Та же занятость по эффективной паре, что в маршрутизации (с корнями
            // и ожидающими толчками): иначе явный исполнитель и маршрут расходятся.
            let busy = routing::live_busy_for(
                &mut tx,
                schedule.owner_id,
                busy_machine,
                false,
                &executor.harness,
                &executor.model,
            )
            .await
            .map_err(|_| Skip::new(RunState::Failed, "database_unavailable"))
            .map_err(fail)?;
            let injected = super::fault::hit(schedule.id, super::fault::Fault::BusyAfterRouting);
            if busy < *limit && !injected {
                break;
            }
            let busy_detail =
                json!({"reason": "parallel_busy", "pair": pair, "busy": busy, "limit": limit});
            if !routed {
                let _ = tx.rollback().await;
                return Err(fail(Skip::with(RunState::SkippedLimits, busy_detail)));
            }
            busy_pairs.push((executor.harness.clone(), executor.model.clone()));
            match resolve_route(scheduler, &mut tx, schedule, run, run_anyway, &busy_pairs).await {
                Ok(next) => {
                    provider = canterlot_proto::harness::provider_of(&next.harness)
                        .unwrap_or("")
                        .to_owned();
                    executor = next;
                }
                Err(skip) => {
                    let _ = tx.rollback().await;
                    return Err(fail(skip));
                }
            }
        }
    }
    // Действующая модель существующей сессии перечитывается под замками (8):
    // сначала разделяемые строки физической и эффективной пар, затем очередь,
    // и только потом чтение. До предпроверки модель могла смениться, окно — вместе с ней.
    let schedule_machine: Uuid = match &schedule.target {
        ScheduleTarget::NewSession { machine_id, .. } => *machine_id,
        other => match other.conversation_id() {
            Some(conversation_id) => {
                sqlx::query_scalar("select machine_id from conversations where id=$1")
                    .bind(conversation_id)
                    .fetch_one(&mut *tx)
                    .await
                    .map_err(|_| Skip::new(RunState::Failed, "database_unavailable"))
                    .map_err(fail)?
            }
            None => Uuid::nil(),
        },
    };
    let copy_model = matches!(&schedule.target, ScheduleTarget::SessionReport { .. });
    let mut locked_pairs: Option<BTreeSet<(String, String)>> = None;
    if let Some(conversation_id) = schedule.target.conversation_id() {
        let pairs = prelock_existing_pairs(
            &mut tx,
            schedule.owner_id,
            schedule_machine,
            conversation_id,
            copy_model,
            Utc::now(),
        )
        .await
        .map_err(fail)?;
        sqlx::query("select conversation_id from queue_state where conversation_id=$1 for update")
            .bind(conversation_id)
            .fetch_optional(&mut *tx)
            .await
            .map_err(|_| Skip::new(RunState::Failed, "queue_unavailable"))
            .map_err(fail)?;
        // Авторитетная модель под замком очереди: её меняет транзакция
        // подтверждённых настроек, проекция может отставать.
        // Ожидающая смена модели уходит с вводом при выдаче (delivery::dispatch),
        // поэтому окна проверяются по ней, если она есть: решение и выдача
        // читают одну и ту же строку под одним замком очереди и не расходятся.
        let fresh: Option<(String, bool)> = sqlx::query_as(
            "select case when $2 then c.model
                        else coalesce(nullif(c.pending_settings->>'model', ''), c.model) end,
                    not $2 and coalesce(c.pending_settings->>'model', '') <> ''
                   from conversations c where c.id = $1",
        )
        .bind(conversation_id)
        .bind(copy_model)
        .fetch_optional(&mut *tx)
        .await
        .map_err(|_| Skip::new(RunState::Failed, "database_unavailable"))
        .map_err(fail)?;
        if let Some((model, pending)) = fresh
            && !model.is_empty()
        {
            // Выбранную модель проверяем по каталогу машины: она могла уйти из него
            // после смены настроек. Действующую модель жившей сессии не трогаем.
            if pending && executor.harness == "opencode" {
                let models: Option<Value> = sqlx::query_scalar(
                    "select models from machine_harnesses where machine_id=$1 and harness=$2",
                )
                .bind(schedule_machine)
                .bind(&executor.harness)
                .fetch_optional(&mut *tx)
                .await
                .map_err(|_| Skip::new(RunState::Failed, "database_unavailable"))
                .map_err(fail)?;
                if let Some(models) = models
                    && !crate::opencode_catalog::model_allowed(&models, &model)
                {
                    let _ = tx.rollback().await;
                    return Err(fail(Skip::new(
                        RunState::SkippedPrecheck,
                        "model_not_in_catalog",
                    )));
                }
            }
            executor.model = model;
        }
        locked_pairs = Some(pairs);
    }
    // Повторная проверка лимитов внутри транзакции dispatch под замками:
    // между ранней проверкой и commit лежит ожидание воркера,
    // окна и удержания могли покраснеть. Та же проверка, что и до предпроверки.
    let mut limits_probe = limits_probe;
    if !run_anyway && !provider.is_empty() {
        let existing = schedule.target.conversation_id();
        let (skip, probe) = limits_skip(
            &mut tx,
            schedule.owner_id,
            schedule_machine,
            &executor.harness,
            &executor.model,
            existing,
            copy_model,
            locked_pairs.as_ref(),
            scheduler.limits_config(),
            Utc::now(),
        )
        .await
        .map_err(fail)?;
        limits_probe = probe;
        if let Some(detail) = skip {
            let _ = tx.rollback().await;
            return Err(fail(Skip::with(RunState::SkippedLimits, detail)));
        }
    }
    let now = Utc::now();
    let content = vec![ContentBlock::Text {
        text: schedule.prompt.clone(),
    }];
    // `report` — карточка отчёта для журнала запуска; `wake` — чьей выдаче дать толчок.
    let mut report: Option<Value> = None;
    let agent_origin = super::agent::is_agent_origin(&mut tx, schedule.id)
        .await
        .map_err(|_| Skip::new(RunState::Failed, "schedule_origin_unavailable"))?;
    let (session_id, input_id, wake) = match &schedule.target {
        ScheduleTarget::NewSession {
            machine_id,
            workdir,
            group_id,
            ..
        } => {
            let title = render_title(&schedule.title_template, &schedule.name, run.scheduled_at);
            let created = conversations::create_in_tx(
                &mut tx,
                NewConversation {
                    owner_id: schedule.owner_id,
                    machine_id: *machine_id,
                    harness: executor.harness.clone(),
                    workdir: workdir.clone(),
                    model: executor.model.clone(),
                    effort: executor.effort.clone(),
                    permission_mode: executor.mode.clone(),
                    instruction_profile: Some(executor.preset.clone()),
                    title: Some(title),
                    color: None,
                    group_ids: group_id.iter().copied().collect(),
                    crunch: CrunchSetting::default(),
                    start: true,
                    resume_native_id: None,
                    parent: None,
                    worktree_source: None,
                    branch_from: None,
                    canonical_workdir: agent_origin,
                },
                LimitsConfig::default(),
                Uuid::now_v7(),
                scheduler.registry().expect("registry checked earlier"),
                None,
                false,
            )
            .await
            .map_err(|error| match error {
                conversations::CreateError::CodexSandboxUnavailable => {
                    Skip::new(RunState::Failed, "codex_sandbox_unavailable")
                }
                error => Skip::with(
                    RunState::Failed,
                    json!({"reason": "create_failed", "detail": format!("{error:?}")}),
                ),
            })
            .map_err(fail)?
            .conversation_id;
            let submitted = submit_message_in_tx(
                &mut tx,
                &SubmitMessage {
                    owner_id: schedule.owner_id,
                    conversation_id: created,
                    key: format!("scheduled-input:{}", run.id),
                    content,
                    attachment_ids: Vec::new(),
                    retry_of: None,
                    received_at: run.scheduled_at,
                },
                Uuid::now_v7(),
            )
            .await
            .map_err(|error| {
                Skip::with(
                    RunState::Failed,
                    json!({"reason": "submit_failed", "detail": format!("{error:?}")}),
                )
            })
            .map_err(fail)?;
            (created, submitted.input_id, created)
        }
        ScheduleTarget::SessionReport { conversation_id } => {
            let started =
                start_report_copy(scheduler, &mut tx, schedule, run, *conversation_id, content)
                    .await
                    .map_err(fail)?;
            report = Some(started.report);
            // Родитель не трогается: толчок выдачи получает только копия.
            (*conversation_id, started.input_id, started.copy_id)
        }
        ScheduleTarget::ExistingSession { conversation_id } => {
            let submitted = submit_message_in_tx(
                &mut tx,
                &SubmitMessage {
                    owner_id: schedule.owner_id,
                    conversation_id: *conversation_id,
                    key: format!("scheduled-input:{}", run.id),
                    content,
                    attachment_ids: Vec::new(),
                    retry_of: None,
                    received_at: run.scheduled_at,
                },
                Uuid::now_v7(),
            )
            .await
            .map_err(|error| {
                Skip::with(
                    RunState::Failed,
                    json!({"reason": "submit_failed", "detail": format!("{error:?}")}),
                )
            })
            .map_err(fail)?;
            (*conversation_id, submitted.input_id, *conversation_id)
        }
    };
    let delay = delay_ms(run.scheduled_at, now);
    // «Запустить в любом случае» обходит приёмку, но crunch всё равно может
    // держать поставленный ввод: фиксируем удержание в журнале запуска.
    let mut final_detail = if run_anyway {
        json!({"reason": "run_anyway", "provider": provider})
    } else {
        let mut base = json!({"provider": provider});
        merge(&mut base, limits_probe);
        base
    };
    if let Some(report) = report.take() {
        final_detail["report"] = report;
    }
    if run_anyway
        && let Ok(holds) = sqlx::query_scalar::<_, Value>(
            "select to_jsonb(hold_reasons) from queue_state where conversation_id=$1",
        )
        .bind(session_id)
        .fetch_optional(&mut *tx)
        .await
        && let Some(holds) = holds
        && holds != json!([])
    {
        final_detail["queue_hold"] = holds;
    }
    finish_started(StartedRun {
        scheduler,
        tx,
        schedule,
        run,
        from,
        final_detail,
        session_id,
        input_id,
        wake: Some(wake),
        now,
        delay,
    })
    .await
}

struct StartedRun<'a> {
    scheduler: &'a Scheduler,
    tx: sqlx::Transaction<'static, sqlx::Postgres>,
    schedule: &'a Schedule,
    run: &'a ScheduleRun,
    from: RunState,
    final_detail: Value,
    session_id: Uuid,
    input_id: Uuid,
    wake: Option<Uuid>,
    now: DateTime<Utc>,
    delay: i64,
}

async fn finish_started(started: StartedRun<'_>) -> AdmitResult {
    let StartedRun {
        scheduler,
        mut tx,
        schedule,
        run,
        from,
        final_detail,
        session_id,
        input_id,
        wake,
        now,
        delay,
    } = started;
    let fail = |skip: Skip| stop(skip, from);
    // `started` и его событие — одна транзакция dispatch (14): крах между
    // commit'ами больше невозможен. Переход условный (A): чужую строку
    // не перезаписываем.
    let moved = super::transition_run(
        &mut tx,
        run.id,
        from,
        run.attempt_id,
        RunState::Started,
        final_detail.clone(),
        Some(now),
        Some(delay),
        Some(session_id),
        Some(input_id),
    )
    .await
    .map_err(|_| Skip::new(RunState::Failed, "database_unavailable"))
    .map_err(fail)?;
    if !moved {
        let _ = tx.rollback().await;
        return Err(AdmitEnd::Superseded);
    }
    let started = apply_outcome(
        run,
        RunState::Started,
        final_detail,
        Some(session_id),
        Some(input_id),
        Some(now),
        Some(delay),
    );
    let payload = serde_json::to_value(&started)
        .map_err(|_| Skip::new(RunState::Failed, "database_unavailable"))
        .map_err(fail)?;
    events::append(
        &mut tx,
        NewEvent {
            scope: Scope::Schedules {
                owner_id: schedule.owner_id,
            },
            kind: "schedule_run_changed",
            conversation_id: None,
            execution_id: None,
            payload,
            correlation_id: Uuid::now_v7(),
        },
    )
    .await
    .map_err(|_| Skip::new(RunState::Failed, "database_unavailable"))
    .map_err(fail)?;
    // Ответ ручного запуска — в той же транзакции (3): после commit
    // повтор по ключу получает уже начатый запуск, а не второй dispatch.
    super::finalize_manual_key(&mut tx, schedule.owner_id, &started)
        .await
        .map_err(|_| Skip::new(RunState::Failed, "database_unavailable"))
        .map_err(fail)?;
    if super::fault::hit(schedule.id, super::fault::Fault::BeforeDispatchCommit) {
        drop(tx);
        return Err(AdmitEnd::Crashed);
    }
    tx.commit()
        .await
        .map_err(|_| Skip::new(RunState::Failed, "database_unavailable"))
        .map_err(fail)?;
    if let Some(wake) = wake {
        scheduler.dispatcher().trigger(wake);
    }
    Ok(AdmitOk)
}

struct NamedNewDispatch<'a> {
    scheduler: &'a Scheduler,
    tx: sqlx::Transaction<'static, sqlx::Postgres>,
    schedule: &'a Schedule,
    run: &'a ScheduleRun,
    from: RunState,
    intent: ScheduleGoIntent,
    agent_origin: bool,
    run_anyway: bool,
}

async fn dispatch_named_new(dispatch: NamedNewDispatch<'_>) -> AdmitResult {
    let NamedNewDispatch {
        scheduler,
        mut tx,
        schedule,
        run,
        from,
        intent,
        agent_origin,
        run_anyway,
    } = dispatch;
    let fail = |skip: Skip| stop(skip, from);
    let runtime = match go::runtime_for(scheduler) {
        Ok(runtime) => runtime,
        Err(_) => {
            let _ = tx.rollback().await;
            return Err(fail(Skip::new(
                RunState::SkippedMachineOffline,
                "no_registry",
            )));
        }
    };
    let ScheduleTarget::NewSession {
        permission_mode, ..
    } = &schedule.target
    else {
        let _ = tx.rollback().await;
        return Err(fail(Skip::new(RunState::Failed, "invalid_executor")));
    };
    let mode = permission_mode
        .clone()
        .unwrap_or_else(|| crate::conversations::DEFAULT_PERMISSION_MODE.to_owned());
    if let Some(plan) = Box::pin(native::plan(
        &mut tx,
        &runtime,
        schedule,
        &intent,
        agent_origin,
        run.id,
    ))
    .await
    .map_err(go_error_skip)
    .map_err(fail)?
    {
        use crate::go_native_approval::lifecycle::owner_input::Context;
        let choice = &plan.choice;
        let ScheduleTarget::NewSession { machine_id, .. } = &schedule.target else {
            unreachable!()
        };
        super::agent::check_fire(&mut tx, schedule, *machine_id, &choice.harness, Some(&mode))
            .await
            .map_err(|reason| fail(Skip::new(RunState::SkippedChanged, &reason)))?;
        let ticket = Box::pin(plan.reserve(&mut tx, &runtime, schedule, run))
            .await
            .map_err(go_error_skip)
            .map_err(fail)?;
        let session_id = ticket.conversation();
        let launch = ticket.delegate_launch();
        launch
            .stage(&mut tx, &schedule.prompt, 0)
            .await
            .map_err(|_| fail(Skip::new(RunState::Failed, "schedule_task_unavailable")))?;
        let mut detail = json!({
            "provider":canterlot_proto::harness::provider_of(&choice.harness).unwrap_or(""),
            "go":{"account":choice.account,"harness":choice.harness,"model":choice.model,
                  "pricing":choice.price.as_str(),"intent":"explicit"},
        });
        if let Some(selected) = &plan.selected {
            detail["go"]["intent"] = json!("native_auto");
            detail["go"]["reason"] = json!(selected.pin.reason);
            detail["go"]["candidate_index"] = json!(selected.pin.candidate_index);
            detail["go"]["effort"] = json!(selected.effort);
        }
        if run_anyway {
            detail["reason"] = json!("run_anyway");
        }
        let context = Context {
            pool: scheduler.pool().clone(),
            registry: runtime.registry.clone(),
            limits: std::sync::Arc::new(runtime.limits.clone()),
            release: runtime.registry.schedule_release,
            restore: launch.control.scope().restore,
            shutdown: scheduler.submissions.stop_token(),
        };
        let notices = crate::bus::EventBus::local().subscribe();
        let now = Utc::now();
        // В журнале заранее закрепляем идентификатор ввода. Сам ввод появится
        // только после свидетельств запуска в обоих журналах исходной связи.
        finish_started(StartedRun {
            scheduler,
            tx,
            schedule,
            run,
            from,
            final_detail: detail,
            session_id,
            input_id: Uuid::now_v7(),
            wake: None,
            now,
            delay: delay_ms(run.scheduled_at, now),
        })
        .await?;
        let enqueued = !context.registry.is_shutting_down() && ticket.enqueue().is_ok();
        #[cfg(feature = "testkit")]
        let wait_for_stop = super::fault::hit(schedule.id, super::fault::Fault::WaitForNativeStop);
        #[cfg(feature = "testkit")]
        let panic_submit = super::fault::hit(schedule.id, super::fault::Fault::PanicNativeSubmit)
            .then_some(schedule.id);
        scheduler
            .submissions
            .track("schedule_native_input", async move {
                use futures_util::FutureExt;
                let submit = async {
                    #[cfg(feature = "testkit")]
                    if let Some(id) = panic_submit {
                        super::fault::stall(id).await;
                        panic!("synthetic native submission panic");
                    }
                    #[cfg(feature = "testkit")]
                    if wait_for_stop {
                        context.shutdown.cancelled().await;
                    }
                    launch
                        .submit(
                            &context,
                            notices,
                            enqueued && !context.shutdown.is_cancelled(),
                        )
                        .await;
                };
                if let Err(panic) = std::panic::AssertUnwindSafe(submit).catch_unwind().await {
                    launch.hold_after_panic(&context).await;
                    std::panic::resume_unwind(panic);
                }
            });
        return Ok(AdmitOk);
    }
    let placed = match go::place_new(
        &mut tx,
        go::NewPlacement {
            runtime: &runtime,
            schedule,
            run,
            intent: &intent,
            agent_origin,
            correlation_id: Uuid::now_v7(),
        },
    )
    .await
    {
        Ok(placed) => placed,
        Err(error) => {
            let _ = tx.rollback().await;
            return Err(fail(go_error_skip(error)));
        }
    };
    if let Err(reason) = super::agent::check_fire(
        &mut tx,
        schedule,
        placed.choice.machine_id,
        &placed.choice.harness,
        Some(&mode),
    )
    .await
    {
        let _ = tx.rollback().await;
        return Err(fail(Skip::new(RunState::SkippedChanged, &reason)));
    }
    let provider = canterlot_proto::harness::provider_of(&placed.choice.harness).unwrap_or("");
    let mut final_detail = if run_anyway {
        json!({"reason": "run_anyway", "provider": provider})
    } else {
        json!({
            "provider": provider,
            "limits": if placed.choice.pricing == crate::go_named::GoPricing::Paid {
                "known"
            } else {
                "unknown"
            }
        })
    };
    final_detail["go"] = go::go_detail(&placed.choice, &placed.intent);
    let now = Utc::now();
    let delay = delay_ms(run.scheduled_at, now);
    let session_id = placed.created.conversation_id;
    let input_id = placed.submitted.input_id;
    finish_started(StartedRun {
        scheduler,
        tx,
        schedule,
        run,
        from,
        final_detail,
        session_id,
        input_id,
        wake: Some(session_id),
        now,
        delay,
    })
    .await
}

struct NamedExistingDispatch<'a> {
    scheduler: &'a Scheduler,
    tx: sqlx::Transaction<'static, sqlx::Postgres>,
    schedule: &'a Schedule,
    run: &'a ScheduleRun,
    from: RunState,
    conversation_id: Uuid,
    intent: ScheduleGoIntent,
    agent_origin: bool,
    run_anyway: bool,
}

async fn dispatch_named_existing(dispatch: NamedExistingDispatch<'_>) -> AdmitResult {
    let NamedExistingDispatch {
        scheduler,
        mut tx,
        schedule,
        run,
        from,
        conversation_id,
        intent,
        agent_origin,
        run_anyway,
    } = dispatch;
    let fail = |skip: Skip| stop(skip, from);
    let runtime = match go::runtime_for(scheduler) {
        Ok(runtime) => runtime,
        Err(_) => {
            let _ = tx.rollback().await;
            return Err(fail(Skip::new(
                RunState::SkippedMachineOffline,
                "no_registry",
            )));
        }
    };
    let machine: Option<Uuid> = sqlx::query_scalar(
        "select machine_id from conversations where id=$1 and owner_id=$2 and trashed_at is null",
    )
    .bind(conversation_id)
    .bind(schedule.owner_id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(|_| Skip::new(RunState::Failed, "database_unavailable"))
    .map_err(fail)?;
    let Some(machine_id) = machine else {
        let _ = tx.rollback().await;
        return Err(fail(Skip::new(RunState::Failed, "conversation_not_found")));
    };
    sqlx::query("select id from machines where id=$1 and owner_id=$2 for no key update")
        .bind(machine_id)
        .bind(schedule.owner_id)
        .fetch_optional(&mut *tx)
        .await
        .map_err(|_| Skip::new(RunState::Failed, "database_unavailable"))
        .map_err(fail)?;
    if let Some(chat) = crate::go_named::chat_binding_in_tx(&mut tx, conversation_id)
        .await
        .map_err(|_| Skip::new(RunState::Failed, "database_unavailable"))
        .map_err(fail)?
    {
        crate::go_usage::lock_poll_pair_in_tx(&mut tx, chat.owner_id, &chat.account)
            .await
            .map_err(|_| Skip::new(RunState::Failed, "database_unavailable"))
            .map_err(fail)?;
    }
    let context = match go::named_context(&mut tx, &runtime, machine_id).await {
        Ok(context) => context,
        Err(error) => {
            let _ = tx.rollback().await;
            return Err(fail(go_error_skip(error)));
        }
    };
    let plan = match go::existing_plan(&mut tx, schedule, conversation_id, &intent, &context).await
    {
        Ok(plan) => plan,
        Err(error) => {
            let _ = tx.rollback().await;
            return Err(fail(go_error_skip(error)));
        }
    };
    if let Err(reason) =
        super::agent::check_fire(&mut tx, schedule, machine_id, &plan.choice.harness, None).await
    {
        let _ = tx.rollback().await;
        return Err(fail(Skip::new(RunState::SkippedChanged, &reason)));
    }
    let window_skip =
        match go::schedule_window_skip(&mut tx, schedule, &plan.choice, &context, runtime.limits)
            .await
        {
            Ok(detail) => detail,
            Err(error) => {
                let _ = tx.rollback().await;
                return Err(fail(go_error_skip(error)));
            }
        };
    if let Some(detail) = window_skip {
        let _ = tx.rollback().await;
        return Err(fail(Skip::with(RunState::SkippedLimits, detail)));
    }
    let content = vec![ContentBlock::Text {
        text: schedule.prompt.clone(),
    }];
    let submitted = match go::submit_existing(
        &mut tx,
        go::ExistingSubmitRequest {
            owner_id: schedule.owner_id,
            conversation_id,
            key: format!("scheduled-input:{}", run.id),
            content,
            received_at: run.scheduled_at,
            correlation_id: Uuid::now_v7(),
            plan: &plan,
            agent_origin,
            context: &context,
        },
    )
    .await
    {
        Ok(submitted) => submitted,
        Err(error) => {
            let _ = tx.rollback().await;
            return Err(fail(go_error_skip(error)));
        }
    };
    let provider = canterlot_proto::harness::provider_of(&plan.choice.harness).unwrap_or("");
    let mut final_detail = if run_anyway {
        json!({"reason": "run_anyway", "provider": provider})
    } else {
        json!({
            "provider": provider,
            "limits": if plan.choice.pricing == crate::go_named::GoPricing::Paid {
                "known"
            } else {
                "unknown"
            }
        })
    };
    final_detail["go"] = go::go_detail(&plan.choice, &plan.intent);
    let now = Utc::now();
    let delay = delay_ms(run.scheduled_at, now);
    finish_started(StartedRun {
        scheduler,
        tx,
        schedule,
        run,
        from,
        final_detail,
        session_id: conversation_id,
        input_id: submitted.input_id,
        wake: Some(conversation_id),
        now,
        delay,
    })
    .await
}

struct StartedReport {
    copy_id: Uuid,
    input_id: Uuid,
    report: Value,
}

/// Копия-читатель для запуска «Отчёт из сессии»: тот же путь, что у бокового чата
/// (read-only, форк от нативной записи родителя, боковой MCP, сводка о родителе при выдаче),
/// но копия своего вида, так что чат владельца не затрагивается. Родитель только читается:
/// ни ввода, ни изменения очереди, ни пробуждения. Всё в транзакции dispatch.
async fn start_report_copy(
    scheduler: &Scheduler,
    tx: &mut sqlx::Transaction<'static, sqlx::Postgres>,
    schedule: &Schedule,
    run: &ScheduleRun,
    parent_id: Uuid,
    content: Vec<ContentBlock>,
) -> Result<StartedReport, Skip> {
    let db = |_| Skip::new(RunState::Failed, "database_unavailable");
    let parent = sqlx::query(
        "select machine_id,harness,workdir,model,effort,title from conversations
          where id=$1 and owner_id=$2 and trashed_at is null and side_of is null
          for update",
    )
    .bind(parent_id)
    .bind(schedule.owner_id)
    .fetch_optional(&mut **tx)
    .await
    .map_err(db)?
    .ok_or_else(|| Skip::new(RunState::Failed, "conversation_not_found"))?;
    use sqlx::Row;
    // Защищённая копия отчётов не порождает: её история несёт только будущая выдача.
    if crate::guarded_copy::is_guarded_in_tx(tx, parent_id)
        .await
        .map_err(db)?
    {
        return Err(Skip::new(RunState::Failed, "guarded_copy"));
    }
    let machine_id: Uuid = parent.try_get("machine_id").map_err(db)?;
    let capable = scheduler.registry().is_some_and(|r| {
        r.has_capability(machine_id, crate::session::CAPABILITY_SIDE_CHAT_V1)
            && r.has_capability(machine_id, crate::session::CAPABILITY_RUN_OUTCOME_V1)
    });
    if !capable {
        return Err(Skip::new(RunState::Failed, "report_capability_missing"));
    }
    // Форкать нечего: сессия ещё не сделала ни одного хода.
    // При незасеянном откате родителя копия ждёт свежую сессию, а не форкает прежнюю.
    let source = crate::executions::fork_source(tx, parent_id)
        .await
        .map_err(db)?;
    if source.native.is_none() && !source.rewinding {
        return Err(Skip::new(RunState::Failed, "no_native_session"));
    }
    // Копия отчёта `read_only`: без песочницы Codex она не запустится.
    if crate::side::codex_sandbox_missing(tx, parent_id)
        .await
        .map_err(db)?
    {
        return Err(Skip::new(RunState::Failed, "codex_sandbox_unavailable"));
    }
    let copy = crate::side::insert_copy_in_tx(tx, schedule.owner_id, parent_id, &parent, "report")
        .await
        .map_err(|error| {
            Skip::with(
                RunState::Failed,
                json!({"reason": "create_failed", "detail": format!("{error:?}")}),
            )
        })?;
    let submitted = submit_message_in_tx(
        tx,
        &SubmitMessage {
            owner_id: schedule.owner_id,
            conversation_id: copy,
            key: format!("scheduled-input:{}", run.id),
            content,
            attachment_ids: Vec::new(),
            retry_of: None,
            received_at: run.scheduled_at,
        },
        Uuid::now_v7(),
    )
    .await
    .map_err(|error| {
        Skip::with(
            RunState::Failed,
            json!({"reason": "submit_failed", "detail": format!("{error:?}")}),
        )
    })?;
    // Копия сама поднимает исполнение; OpenCode при занятом родителе держит ввод.
    crate::side::start_for_input_in_tx(tx, schedule.owner_id, copy, Uuid::now_v7())
        .await
        .map_err(|error| {
            Skip::with(
                RunState::Failed,
                json!({"reason": "create_failed", "detail": error.to_string()}),
            )
        })?;
    let title = render_title(&schedule.title_template, &schedule.name, run.scheduled_at);
    let card = crate::routines::open_in_tx(
        tx,
        crate::routines::NewCard {
            owner_id: schedule.owner_id,
            conversation_id: parent_id,
            schedule_id: schedule.id,
            run_id: run.id,
            copy_id: Some(copy),
            title: &title,
            state: crate::routines::ReportState::Pending,
            error: None,
        },
        Uuid::now_v7(),
    )
    .await
    .map_err(db)?;
    Ok(StartedReport {
        copy_id: copy,
        input_id: submitted.input_id,
        report: json!({"state": "pending", "report_id": card, "title": title}),
    })
}

/// Тот же advisory-замок, что `idempotency::run_in_tx`: ключ первым,
/// затем доменные строки. Короткая резервная транзакция его не держит
/// дольше вставки.
async fn lock_idempotency_key(
    tx: &mut sqlx::Transaction<'static, sqlx::Postgres>,
    owner_id: Uuid,
    key: &str,
) -> Result<(), sqlx::Error> {
    use sha2::{Digest, Sha256};
    let mut lock_hash = Sha256::new();
    lock_hash.update(b"canterlot:idempotency:");
    lock_hash.update(owner_id.as_bytes());
    lock_hash.update(key.as_bytes());
    let lock_id = i64::from_be_bytes(lock_hash.finalize()[..8].try_into().expect("eight bytes"));
    sqlx::query("select pg_advisory_xact_lock($1)")
        .bind(lock_id)
        .execute(&mut **tx)
        .await?;
    Ok(())
}

/// Ждёт исхода запуска, не держа соединение между опросами. Если строка
/// истории исчезла (уборка успела после финала), итог берётся из долговечной
/// записи общего ключа: она пишется в той же транзакции, что и итог.
async fn await_winner_run(
    pool: &PgPool,
    owner_id: Uuid,
    run_id: Uuid,
    key: &str,
) -> Result<ScheduleRun, ScheduleError> {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(600);
    loop {
        let mut conn = pool.acquire().await?;
        let Some(current) = super::get_run(&mut conn, owner_id, run_id).await? else {
            return durable_run(&mut conn, owner_id, run_id, key)
                .await?
                .ok_or(ScheduleError::NotFound);
        };
        drop(conn);
        if !matches!(current.state, RunState::Claimed | RunState::Prechecking)
            || std::time::Instant::now() >= deadline
        {
            return Ok(current);
        }
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    }
}

/// Ответ Run Now из общего ключа идемпотентности, если он про этот запуск и
/// расписание ещё есть: после его удаления запись ключа не оживляет запуск,
/// которого каскад уже лишил строки (повтор получает `NotFound`).
async fn durable_run(
    conn: &mut PgConnection,
    owner_id: Uuid,
    run_id: Uuid,
    key: &str,
) -> Result<Option<ScheduleRun>, ScheduleError> {
    let stored: Option<serde_json::Value> = sqlx::query_scalar(
        "select response from idempotency_keys k
          where k.owner_id=$1 and k.key=$2 and k.operation='run_now' and k.response->>'id'=$3
            and exists (select 1 from schedules s
                         where s.id = (k.response->>'schedule_id')::uuid and s.owner_id=$1)",
    )
    .bind(owner_id)
    .bind(key)
    .bind(run_id.to_string())
    .fetch_optional(conn)
    .await?;
    stored
        .map(|value| {
            serde_json::from_value(value)
                .map_err(|e| ScheduleError::Db(sqlx::Error::Decode(Box::new(e))))
        })
        .transpose()
}

/// Итог резерва ручного запуска.
pub enum Reservation {
    /// Строка запуска и ключ заняты этим вызовом: приём за ним.
    Fresh {
        schedule: Box<Schedule>,
        run: ScheduleRun,
    },
    /// Ключ уже занят тем же запросом: запуск был заявлен раньше.
    Existing(ScheduleRun),
}

/// Резерв ручного запуска (3): общий ключ идемпотентности и строка запуска
/// занимаются одной транзакцией до приёма. Ключ живёт срок идемпотентности
/// API независимо от журнала запусков, а ответ дописывает итоговая транзакция
/// приёма или восстановления. Чужая операция с тем же ключом получает конфликт
/// сразу, а не после начатой сессии.
pub async fn reserve_manual(
    pool: &PgPool,
    owner_id: Uuid,
    schedule_id: Uuid,
    key: &str,
    run_anyway: bool,
) -> Result<Reservation, ScheduleError> {
    reserve_manual_for(pool, owner_id, schedule_id, key, run_anyway, None).await
}

/// То же, но повтор карточки отчёта (`report_conversation_id`) входит в личность запроса, а
/// цель сверяется на той версии расписания, которую заявка и записывает в запуск.
pub async fn reserve_manual_for(
    pool: &PgPool,
    owner_id: Uuid,
    schedule_id: Uuid,
    key: &str,
    run_anyway: bool,
    report_conversation_id: Option<Uuid>,
) -> Result<Reservation, ScheduleError> {
    // Проигранная гонка за общий ключ откатывает заявку целиком; победителя
    // разбирает следующий проход по ключу (повтор или конфликт).
    for _ in 0..3 {
        if let Some(reservation) = reserve_manual_once(
            pool,
            owner_id,
            schedule_id,
            key,
            run_anyway,
            report_conversation_id,
        )
        .await?
        {
            return Ok(reservation);
        }
    }
    Err(ScheduleError::Conflict("idempotency_conflict"))
}

/// Сохранённая ручная строка отвечает на тот же запрос: расписание, `run_anyway` и разговор
/// карточки отчёта (его нет у обычного запуска).
async fn same_manual_request(
    conn: &mut PgConnection,
    run: &ScheduleRun,
    schedule_id: Uuid,
    run_anyway: bool,
    report_conversation_id: Option<Uuid>,
) -> Result<bool, sqlx::Error> {
    let stored: Option<Uuid> =
        sqlx::query_scalar("select report_conversation_id from schedule_runs where id=$1")
            .bind(run.id)
            .fetch_one(&mut *conn)
            .await?;
    Ok(run.schedule_id == schedule_id
        && run.run_anyway == run_anyway
        && stored == report_conversation_id)
}

async fn reserve_manual_once(
    pool: &PgPool,
    owner_id: Uuid,
    schedule_id: Uuid,
    key: &str,
    run_anyway: bool,
    report_conversation_id: Option<Uuid>,
) -> Result<Option<Reservation>, ScheduleError> {
    let mut body = json!({"schedule_id": schedule_id, "run_anyway": run_anyway});
    if let Some(conversation_id) = report_conversation_id {
        body["report_conversation_id"] = json!(conversation_id);
    }
    let hash = crate::idempotency::request_hash("run_now", &body);
    let mut tx = crate::db::begin(pool).await?;
    lock_idempotency_key(&mut tx, owner_id, key).await?;
    match crate::idempotency::lookup(&mut tx, owner_id, key, "run_now", &hash).await? {
        crate::idempotency::Begin::Replay(value) => {
            let _ = tx.rollback().await;
            let run = serde_json::from_value(value)
                .map_err(|e| ScheduleError::Db(sqlx::Error::Decode(Box::new(e))))?;
            return Ok(Some(Reservation::Existing(run)));
        }
        crate::idempotency::Begin::Conflict => {
            let _ = tx.rollback().await;
            return Err(ScheduleError::Conflict("idempotency_conflict"));
        }
        crate::idempotency::Begin::New => {}
    }
    // Запись общего ключа могла уйти по сроку, а ручная строка истории остаться: тот же
    // запрос (расписание, `run_anyway`, разговор карточки) получает её обратно до любой
    // проверки цели, чужой запрос под этим ключом — конфликт.
    let retained: Option<super::RunRow> = sqlx::query_as(
        "select * from schedule_runs where owner_id=$1 and idempotency_key=$2 and manual",
    )
    .bind(owner_id)
    .bind(key)
    .fetch_optional(&mut *tx)
    .await?;
    if let Some(retained) = retained {
        let run = retained.into_run()?;
        let same = same_manual_request(
            &mut tx,
            &run,
            schedule_id,
            run_anyway,
            report_conversation_id,
        )
        .await?;
        let _ = tx.rollback().await;
        return if same {
            Ok(Some(Reservation::Existing(run)))
        } else {
            Err(ScheduleError::Conflict("idempotency_conflict"))
        };
    }
    let schedule = super::get(&mut tx, owner_id, schedule_id)
        .await?
        .ok_or(ScheduleError::NotFound)?;
    if let Some(conversation_id) = report_conversation_id
        && !matches!(&schedule.target,
            ScheduleTarget::SessionReport { conversation_id: target } if *target == conversation_id)
    {
        let _ = tx.rollback().await;
        return Err(ScheduleError::Invalid("report_target_changed"));
    }
    let reserved = super::reserve_run(
        &mut tx,
        Uuid::now_v7(),
        schedule_id,
        owner_id,
        Utc::now(),
        schedule.revision,
        key,
        run_anyway,
        json!({"manual": true, "run_anyway": run_anyway}),
    )
    .await?;
    if let (Some(run), Some(conversation_id)) = (&reserved, report_conversation_id) {
        sqlx::query("update schedule_runs set report_conversation_id=$2 where id=$1")
            .bind(run.id)
            .bind(conversation_id)
            .execute(&mut *tx)
            .await?;
    }
    let Some(run) = reserved else {
        // Запись общего ключа уже убрана по сроку, а ручная строка истории
        // осталась: тот же запрос (расписание и `run_anyway`) получает её
        // обратно, чужой запрос под этим ключом — конфликт.
        let retained: Option<super::RunRow> = sqlx::query_as(
            "select * from schedule_runs where owner_id=$1 and idempotency_key=$2 and manual",
        )
        .bind(owner_id)
        .bind(key)
        .fetch_optional(&mut *tx)
        .await?;
        let retained = retained.map(super::RunRow::into_run).transpose()?;
        let same = match &retained {
            Some(run) => {
                same_manual_request(
                    &mut tx,
                    run,
                    schedule_id,
                    run_anyway,
                    report_conversation_id,
                )
                .await?
            }
            None => false,
        };
        let _ = tx.rollback().await;
        return match retained {
            Some(run) if same => Ok(Some(Reservation::Existing(run))),
            _ => Err(ScheduleError::Conflict("idempotency_conflict")),
        };
    };
    let response = serde_json::to_value(&run)
        .map_err(|e| ScheduleError::Db(sqlx::Error::Encode(Box::new(e))))?;
    // Общий ключ арбитрирует гонку уникальным вставлением (композер делает так
    // же, не беря advisory-замок): без успешной вставки заявку коммитить нельзя.
    if !crate::idempotency::record(&mut tx, owner_id, key, "run_now", &hash, &response, None)
        .await?
    {
        let _ = tx.rollback().await;
        return Ok(None);
    }
    tx.commit().await?;
    Ok(Some(Reservation::Fresh {
        schedule: Box::new(schedule),
        run,
    }))
}

/// Повтор уже заявленного запуска: дожидаемся исхода или отдаём итог.
pub async fn settle_existing(
    pool: &PgPool,
    owner_id: Uuid,
    stored: ScheduleRun,
) -> Result<ScheduleRun, ScheduleError> {
    if matches!(stored.state, RunState::Claimed | RunState::Prechecking) {
        await_winner_run(pool, owner_id, stored.id, &stored.idempotency_key).await
    } else {
        Ok(stored)
    }
}

/// «Запустить сейчас»: тот же приём и dispatch, но под ключом клиента.
pub async fn run_now(
    state: &AppState,
    owner_id: Uuid,
    schedule_id: Uuid,
    key: &str,
    run_anyway: bool,
    report_conversation_id: Option<Uuid>,
    correlation_id: Uuid,
) -> Result<ScheduleRun, ScheduleError> {
    let (schedule, run) = match reserve_manual_for(
        &state.pool,
        owner_id,
        schedule_id,
        key,
        run_anyway,
        report_conversation_id,
    )
    .await?
    {
        Reservation::Fresh { schedule, run } => (*schedule, run),
        Reservation::Existing(stored) => {
            return settle_existing(&state.pool, owner_id, stored).await;
        }
    };
    let scheduler = state.scheduler.clone();
    let _guard = super::AdmittingGuard::insert(run.id);
    let result = admit_inner(&scheduler, &schedule, &run, run.run_anyway, run.manual).await;
    match result {
        // Dispatch закоммитил `started`, событие и ответ ключа сам.
        Ok(_) => {
            if super::fault::hit(schedule_id, super::fault::Fault::LostRunNowResponse) {
                return Err(ScheduleError::Db(sqlx::Error::PoolClosed));
            }
            let mut conn = state.pool.acquire().await?;
            super::get_run(&mut conn, owner_id, run.id)
                .await?
                .ok_or(ScheduleError::NotFound)
        }
        Err(AdmitEnd::Crashed) => Err(ScheduleError::Db(sqlx::Error::PoolClosed)),
        // Строку забрало восстановление: исход пишет тихий путь,
        // дожидаемся его вместо второго dispatch.
        Err(AdmitEnd::Superseded) => {
            await_winner_run(&state.pool, owner_id, run.id, &run.idempotency_key).await
        }
        Err(AdmitEnd::Stop(stop)) => {
            let mut detail = run.detail.clone();
            merge(&mut detail, stop.skip.detail);
            write_outcome_retrying(
                &state.pool,
                &schedule,
                &run,
                stop.from,
                stop.skip.state,
                &detail,
                correlation_id,
            )
            .await?;
            // Исход мог записать и другой владелец строки: отвечаем тем, что в базе.
            await_winner_run(&state.pool, owner_id, run.id, &run.idempotency_key).await
        }
    }
}
