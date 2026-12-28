//! Адаптация расписаний к именованным профилям OpenCode Go: постоянное
//! намерение, происхождение полномочия и вызов штатных точек размещения.

use std::sync::Arc;

use chrono::{DateTime, Utc};
use serde_json::{Value, json};
use sqlx::PgConnection;
use uuid::Uuid;

use super::{Schedule, ScheduleGoIntent, ScheduleRun, ScheduleTarget};
use crate::{
    config::LimitsConfig,
    conversations::NewConversation,
    delivery::{ContentBlock, submit::SubmittedInput},
    go_accounts::{
        self, GoAccountError, GoRouteQuery, InitialGoInput, PlaceGoChatRequest, PlacedGoChat,
        SubmitGoInputRequest,
    },
    go_declarations::{self, GoLaunchSet},
    go_named::{self, AuthorizedGoChoice, GoPricing, NamedAuthority, NamedValidationContext},
    go_policy::{NamedPolicyOrigin, NamedTurnContext},
    limit_settings,
    quota_lifecycle::GO_SUBSCRIPTION,
    scheduler::Scheduler,
    session::Registry,
    session_tools::go_selection::{AccountIntent, Actor},
    session_tools::routing::{self, RouteError, RouteRequest, ScheduleRules},
};

#[derive(Debug)]
pub(crate) enum GoScheduleError {
    WorkerOffline,
    InstallationMissing,
    Database,
    Route(RouteError),
    Named(String),
    Policy(String),
    PricingUnavailable,
    InvalidIntent,
    PinnedAccountMismatch,
    NamedChatRequired,
    NamedReportUnsupported,
    GoIntentRequiresRoute,
    DeclarationMissing,
    DeclarationChanged,
    MissingChatPolicy,
    MissingModel,
    PendingSettingsUnresolved,
    TargetUnavailable,
    SettingsUnavailable,
    Window(Value),
}

impl From<sqlx::Error> for GoScheduleError {
    fn from(_: sqlx::Error) -> Self {
        Self::Database
    }
}

fn map_account_error(error: GoAccountError) -> GoScheduleError {
    match error {
        GoAccountError::Route(error) => GoScheduleError::Route(error),
        GoAccountError::Policy(error) => GoScheduleError::Policy(error.to_string()),
        GoAccountError::Named(error) => GoScheduleError::Named(error.to_string()),
        GoAccountError::Invalid(reason) => GoScheduleError::Named(reason.to_owned()),
        GoAccountError::LegacySelected => GoScheduleError::Named("legacy_selected".to_owned()),
        GoAccountError::Db(_) => GoScheduleError::Database,
    }
}

fn map_named_error(error: go_named::NamedError) -> GoScheduleError {
    match error {
        go_named::NamedError::PricingUnavailable => GoScheduleError::PricingUnavailable,
        go_named::NamedError::Db(_) => GoScheduleError::Database,
        other => GoScheduleError::Named(other.to_string()),
    }
}

pub(crate) fn actor_for(agent_origin: bool) -> Actor {
    if agent_origin {
        Actor::Delegate {
            can_request_approval: false,
        }
    } else {
        Actor::Owner
    }
}

pub(crate) fn account_intent(intent: &ScheduleGoIntent) -> Result<AccountIntent, GoScheduleError> {
    match intent {
        ScheduleGoIntent::Absent | ScheduleGoIntent::NativeAuto => {
            Err(GoScheduleError::InvalidIntent)
        }
        ScheduleGoIntent::Explicit(account) => Ok(AccountIntent::Explicit(account.clone())),
        ScheduleGoIntent::Auto => Ok(AccountIntent::Auto),
    }
}

fn intent_label(intent: &AccountIntent) -> &'static str {
    match intent {
        AccountIntent::Absent => "absent",
        AccountIntent::Explicit(_) => "explicit",
        AccountIntent::Auto => "auto",
    }
}

pub(crate) fn go_detail(choice: &AuthorizedGoChoice, intent: &AccountIntent) -> Value {
    json!({
        "account": choice.account,
        "profile_id": choice.profile_id,
        "harness": choice.harness,
        "model": choice.model,
        "pricing": choice.pricing.as_str(),
        "intent": intent_label(intent),
    })
}

pub(crate) async fn load_intent(
    conn: &mut PgConnection,
    schedule_id: Uuid,
) -> Result<ScheduleGoIntent, sqlx::Error> {
    let row: Option<(Option<String>, Option<String>)> =
        sqlx::query_as("select go_intent,go_account from schedules where id=$1")
            .bind(schedule_id)
            .fetch_optional(&mut *conn)
            .await?;
    let Some((intent, account)) = row else {
        return Err(sqlx::Error::RowNotFound);
    };
    ScheduleGoIntent::from_columns(intent, account)
}

pub(crate) async fn is_agent_origin(
    conn: &mut PgConnection,
    schedule_id: Uuid,
) -> Result<bool, sqlx::Error> {
    super::agent::is_agent_origin(&mut *conn, schedule_id).await
}

/// Общий для всех путей расписания срез ресурсов: тот же реестр соединений,
/// пределы и настроенный владельческий источник прав, что у планировщика.
pub(crate) struct NamedRuntime<'a> {
    pub registry: &'a Registry,
    pub limits: &'a LimitsConfig,
    pub authority: Arc<dyn NamedAuthority>,
}

pub(crate) fn runtime_for(scheduler: &Scheduler) -> Result<NamedRuntime<'_>, GoScheduleError> {
    let registry = scheduler.registry().ok_or(GoScheduleError::WorkerOffline)?;
    Ok(NamedRuntime {
        registry,
        limits: scheduler.limits_config(),
        authority: scheduler.named_authority(),
    })
}

pub(crate) async fn named_context(
    conn: &mut PgConnection,
    runtime: &NamedRuntime<'_>,
    machine_id: Uuid,
) -> Result<NamedValidationContext, GoScheduleError> {
    let connection_id = runtime
        .registry
        .connection_id(machine_id)
        .ok_or(GoScheduleError::WorkerOffline)?;
    let restore: Option<Uuid> = sqlx::query_scalar("select restore_generation from installation")
        .fetch_optional(&mut *conn)
        .await?;
    let restore = restore.ok_or(GoScheduleError::InstallationMissing)?;
    Ok(NamedValidationContext::with_authority(
        connection_id,
        restore,
        runtime.limits.stale_after,
        runtime.authority.clone(),
    ))
}

pub(crate) async fn schedule_rules(
    conn: &mut PgConnection,
    owner_id: Uuid,
    limits: &LimitsConfig,
) -> Result<ScheduleRules, GoScheduleError> {
    let settings = limit_settings::effective(&mut *conn, owner_id, limits)
        .await
        .map_err(|_| GoScheduleError::SettingsUnavailable)?;
    Ok(ScheduleRules {
        danger_remaining_pct: f64::from(settings.danger_remaining_pct),
        fresh_for: limits.stale_after,
    })
}

fn schedule_mode(target: &ScheduleTarget) -> String {
    match target {
        ScheduleTarget::NewSession {
            permission_mode, ..
        } => permission_mode
            .clone()
            .unwrap_or_else(|| crate::conversations::DEFAULT_PERMISSION_MODE.to_owned()),
        ScheduleTarget::ExistingSession { .. } | ScheduleTarget::SessionReport { .. } => {
            crate::conversations::DEFAULT_PERMISSION_MODE.to_owned()
        }
    }
}

/// Намерение расписания повторяется для каждого кандидата маршрута намеренно:
/// кандидат без именованного запуска тогда не выбирается по старому пути под
/// правилом Go-аккаунта; маршрут не расширяется и не подменяется молча.
async fn load_candidate_intents(
    conn: &mut PgConnection,
    owner_id: Uuid,
    task_type: &str,
    intent: &ScheduleGoIntent,
) -> Result<Vec<AccountIntent>, GoScheduleError> {
    let (policy, _) = routing::load_policy(&mut *conn, owner_id).await?;
    let count = policy
        .task_types
        .get(task_type)
        .map_or(0, |task| task.candidates.len());
    let intent = account_intent(intent)?;
    Ok(vec![intent; count])
}

#[derive(Clone, Debug)]
pub(crate) struct NamedNewPreview {
    pub harness: String,
    pub model: String,
    pub effort: String,
    pub preset: String,
    pub mode: String,
}

pub(crate) async fn preview_new(
    conn: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    runtime: &NamedRuntime<'_>,
    schedule: &Schedule,
    intent: &ScheduleGoIntent,
    agent_origin: bool,
) -> Result<NamedNewPreview, GoScheduleError> {
    let ScheduleTarget::NewSession {
        machine_id,
        workdir,
        route,
        preset,
        ..
    } = &schedule.target
    else {
        return Err(GoScheduleError::TargetUnavailable);
    };
    let route = route
        .as_ref()
        .ok_or(GoScheduleError::GoIntentRequiresRoute)?;
    let mode = schedule_mode(&schedule.target);
    let context = named_context(conn, runtime, *machine_id).await?;
    let rules = schedule_rules(conn, schedule.owner_id, runtime.limits).await?;
    let intents = load_candidate_intents(conn, schedule.owner_id, &route.task_type, intent).await?;
    let query = GoRouteQuery {
        owner_id: schedule.owner_id,
        machine_id: *machine_id,
        request: RouteRequest {
            task_type: route.task_type.clone(),
            level: route.level.clone(),
            parent_harness: String::new(),
            parent_mode: String::new(),
            explicit_mode: Some(mode.clone()),
            workdir: workdir.clone(),
            remote: false,
        },
        intents,
        actor: actor_for(agent_origin),
        now: Utc::now(),
        stale: runtime.limits.stale_after,
        force_busy: Vec::new(),
        schedule_rules: Some(rules),
    };
    let preview = go_accounts::preview_go_route_in_tx(conn, &query, &context)
        .await
        .map_err(map_account_error)?;
    let decision = preview.decision.map_err(GoScheduleError::Route)?;
    let Some(choice) = preview.selected_choice.as_ref() else {
        return Err(GoScheduleError::Named("no_named_choice".to_owned()));
    };
    if let Some(detail) =
        schedule_window_skip(conn, schedule, choice, &context, runtime.limits).await?
    {
        return Err(GoScheduleError::Window(detail));
    }
    Ok(NamedNewPreview {
        harness: decision.harness,
        model: decision.model,
        effort: decision.effort,
        preset: preset.clone().unwrap_or_else(|| "clean".to_owned()),
        mode,
    })
}

pub(crate) struct NewPlacement<'a> {
    pub runtime: &'a NamedRuntime<'a>,
    pub schedule: &'a Schedule,
    pub run: &'a ScheduleRun,
    pub intent: &'a ScheduleGoIntent,
    pub agent_origin: bool,
    pub correlation_id: Uuid,
}

pub(crate) async fn place_new(
    conn: &mut PgConnection,
    request: NewPlacement<'_>,
) -> Result<PlacedGoChat, GoScheduleError> {
    let NewPlacement {
        runtime,
        schedule,
        run,
        intent,
        agent_origin,
        correlation_id,
    } = request;
    let ScheduleTarget::NewSession {
        machine_id,
        workdir,
        route,
        preset,
        group_id,
        ..
    } = &schedule.target
    else {
        return Err(GoScheduleError::TargetUnavailable);
    };
    let route = route
        .as_ref()
        .ok_or(GoScheduleError::GoIntentRequiresRoute)?;
    let mode = schedule_mode(&schedule.target);
    let context = named_context(&mut *conn, runtime, *machine_id).await?;
    let rules = schedule_rules(&mut *conn, schedule.owner_id, runtime.limits).await?;
    let intents =
        load_candidate_intents(&mut *conn, schedule.owner_id, &route.task_type, intent).await?;
    let query = GoRouteQuery {
        owner_id: schedule.owner_id,
        machine_id: *machine_id,
        request: RouteRequest {
            task_type: route.task_type.clone(),
            level: route.level.clone(),
            parent_harness: String::new(),
            parent_mode: String::new(),
            explicit_mode: Some(mode.clone()),
            workdir: workdir.clone(),
            remote: false,
        },
        intents,
        actor: actor_for(agent_origin),
        now: Utc::now(),
        stale: runtime.limits.stale_after,
        force_busy: Vec::new(),
        schedule_rules: Some(rules),
    };
    let title = super::render_title(&schedule.title_template, &schedule.name, run.scheduled_at);
    let template = NewConversation {
        owner_id: schedule.owner_id,
        machine_id: *machine_id,
        harness: String::new(),
        workdir: workdir.clone(),
        model: String::new(),
        effort: String::new(),
        permission_mode: Some(mode),
        instruction_profile: Some(preset.clone().unwrap_or_else(|| "clean".to_owned())),
        title: Some(title),
        color: None,
        group_ids: group_id.iter().copied().collect(),
        crunch: crate::conversations::CrunchSetting::default(),
        start: true,
        resume_native_id: None,
        parent: None,
        worktree_source: None,
        branch_from: None,
        canonical_workdir: agent_origin,
    };
    let initial = InitialGoInput {
        idempotency_key: format!("scheduled-input:{}", run.id),
        content: vec![ContentBlock::Text {
            text: schedule.prompt.clone(),
        }],
        received_at: run.scheduled_at,
        origin: None,
    };
    let placed = go_accounts::place_new_chat_in_tx(
        &mut *conn,
        PlaceGoChatRequest {
            query,
            origin: NamedPolicyOrigin::Schedule,
            approval: None,
            template,
            initial,
            limits: runtime.limits.clone(),
            registry: runtime.registry,
            correlation_id,
            context: &context,
        },
    )
    .await
    .map_err(map_account_error)?;
    if let Some(detail) = schedule_window_skip(
        &mut *conn,
        schedule,
        &placed.choice,
        &context,
        runtime.limits,
    )
    .await?
    {
        return Err(GoScheduleError::Window(detail));
    }
    Ok(placed)
}

#[derive(Clone, Debug)]
pub(crate) struct ExistingNamedPlan {
    pub choice: AuthorizedGoChoice,
    pub intent: AccountIntent,
}

fn has_unresolved_pending_settings(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Object(map) => map.values().any(|entry| match entry {
            Value::Null => false,
            Value::String(text) => !text.is_empty(),
            _ => true,
        }),
        _ => true,
    }
}

async fn accepted_chat_intent(
    conn: &mut PgConnection,
    owner_id: Uuid,
    conversation_id: Uuid,
    chat: &go_named::NamedChatBinding,
    model: &str,
    pricing: GoPricing,
) -> Result<AccountIntent, GoScheduleError> {
    let row: Option<(String, String, String)> = sqlx::query_as(
        "select p.intent, b.model, b.pricing
           from go_command_policies p
           join commands c on c.id=p.command_id and c.conversation_id=p.conversation_id
           join inputs i on i.command_id=c.id and i.conversation_id=p.conversation_id
           join go_command_bindings b
             on b.command_id=p.command_id and b.conversation_id=p.conversation_id
          where p.owner_id=$1 and p.conversation_id=$2
            and c.kind='go_input' and i.state='accepted'
            and b.kind='go_input'
            and b.machine_id=$3 and b.harness=$4 and b.account=$5
            and b.profile_id=$6 and b.binding_revision=$7
          order by i.input_seq desc, p.command_id desc
          limit 1",
    )
    .bind(owner_id)
    .bind(conversation_id)
    .bind(chat.machine_id)
    .bind(&chat.harness)
    .bind(&chat.account)
    .bind(chat.profile_id)
    .bind(chat.current_binding_revision)
    .fetch_optional(&mut *conn)
    .await?;
    let Some((intent, accepted_model, accepted_pricing)) = row else {
        return Err(GoScheduleError::MissingChatPolicy);
    };
    if accepted_model != model || accepted_pricing != pricing.as_str() {
        return Err(GoScheduleError::MissingChatPolicy);
    }
    match intent.as_str() {
        "explicit" => Ok(AccountIntent::Explicit(chat.account.clone())),
        "auto" => Ok(AccountIntent::Auto),
        _ => Err(GoScheduleError::MissingChatPolicy),
    }
}

pub(crate) async fn existing_plan(
    conn: &mut PgConnection,
    schedule: &Schedule,
    conversation_id: Uuid,
    schedule_intent: &ScheduleGoIntent,
    context: &NamedValidationContext,
) -> Result<ExistingNamedPlan, GoScheduleError> {
    let chat = go_named::chat_binding_in_tx(&mut *conn, conversation_id)
        .await?
        .ok_or(GoScheduleError::NamedChatRequired)?;
    if chat.owner_id != schedule.owner_id {
        return Err(GoScheduleError::TargetUnavailable);
    }
    let row: Option<(String, Option<Value>)> = sqlx::query_as(
        "select model,pending_settings from conversations
          where id=$1 and owner_id=$2 and trashed_at is null",
    )
    .bind(conversation_id)
    .bind(schedule.owner_id)
    .fetch_optional(&mut *conn)
    .await?;
    let Some((current_model, pending)) = row else {
        return Err(GoScheduleError::TargetUnavailable);
    };
    if pending
        .as_ref()
        .is_some_and(has_unresolved_pending_settings)
    {
        return Err(GoScheduleError::PendingSettingsUnresolved);
    }
    if current_model.is_empty() {
        return Err(GoScheduleError::MissingModel);
    }
    let launch: Option<GoLaunchSet> = go_declarations::load_launch_set_in_tx(
        &mut *conn,
        schedule.owner_id,
        chat.machine_id,
        context.connection_id,
        context.restore_generation,
        &chat.harness,
        &chat.account,
    )
    .await?;
    let Some(launch) = launch else {
        return Err(GoScheduleError::DeclarationMissing);
    };
    if launch.machine_id != chat.machine_id
        || launch.harness != chat.harness
        || launch.account != chat.account
        || launch.profile_id != chat.profile_id
        || launch.binding_revision != chat.current_binding_revision
    {
        return Err(GoScheduleError::DeclarationChanged);
    }
    let pricing = context
        .authority
        .resolve_price(&mut *conn, schedule.owner_id, &current_model)
        .await
        .map_err(map_named_error)?;
    let choice = AuthorizedGoChoice::new(
        schedule.owner_id,
        chat.machine_id,
        chat.harness.clone(),
        chat.account.clone(),
        chat.profile_id,
        chat.current_binding_revision,
        launch.account_revision,
        launch.catalog_generation,
        current_model.clone(),
        pricing,
    );
    let intent = match schedule_intent {
        ScheduleGoIntent::Absent => {
            accepted_chat_intent(
                &mut *conn,
                schedule.owner_id,
                conversation_id,
                &chat,
                &current_model,
                pricing,
            )
            .await?
        }
        ScheduleGoIntent::Explicit(account) => {
            if account != &chat.account {
                return Err(GoScheduleError::PinnedAccountMismatch);
            }
            AccountIntent::Explicit(account.clone())
        }
        ScheduleGoIntent::Auto => AccountIntent::Auto,
        ScheduleGoIntent::NativeAuto => return Err(GoScheduleError::InvalidIntent),
    };
    Ok(ExistingNamedPlan { choice, intent })
}

pub(crate) async fn check_existing_policy(
    conn: &mut PgConnection,
    conversation_id: Uuid,
    plan: &ExistingNamedPlan,
    agent_origin: bool,
    context: &NamedValidationContext,
) -> Result<(), GoScheduleError> {
    let turn = NamedTurnContext::placement(
        plan.choice.owner_id,
        actor_for(agent_origin),
        NamedPolicyOrigin::Schedule,
        &plan.intent,
        None,
    )
    .map_err(|error| GoScheduleError::Policy(error.to_string()))?;
    let context = context.clone().with_turn(Some(turn));
    go_named::recheck_policy_in_tx(conn, conversation_id, &plan.choice, &context)
        .await
        .map_err(map_named_error)
}

/// Ограничения расписания по свежему снимку пары: возраст считается от начала
/// опроса по часам хаба, а не от выборки воркера; обычные пороги маршрута и
/// месячное окно не участвуют.
pub(crate) async fn schedule_window_skip(
    conn: &mut PgConnection,
    schedule: &Schedule,
    choice: &AuthorizedGoChoice,
    context: &NamedValidationContext,
    limits: &LimitsConfig,
) -> Result<Option<Value>, GoScheduleError> {
    let now: DateTime<Utc> = sqlx::query_scalar("select clock_timestamp()")
        .fetch_one(&mut *conn)
        .await?;
    let (five, weekly) =
        go_accounts::schedule_window_facts_in_tx(&mut *conn, choice, context, now).await?;
    let rules = schedule_rules(&mut *conn, schedule.owner_id, limits).await?;
    let verdict =
        routing::schedule_window_verdict([("five_hour", five), ("weekly", weekly)], rules, now);
    if let Some((window, remaining)) = verdict.red {
        return Ok(Some(json!({
            "reason": "red_window",
            "window": window,
            "remaining_pct": remaining,
            "provider": GO_SUBSCRIPTION,
            "account": choice.account,
        })));
    }
    if choice.pricing != GoPricing::Free {
        let reserve: Option<bool> = sqlx::query_scalar(
            "select weekly_reserve_active from provider_limits
              where provider=$1 and account=$2",
        )
        .bind(GO_SUBSCRIPTION)
        .bind(&choice.account)
        .fetch_optional(&mut *conn)
        .await?;
        if reserve == Some(true) {
            return Ok(Some(json!({
                "reason": "queue_hold",
                "provider": GO_SUBSCRIPTION,
                "account": choice.account,
            })));
        }
    }
    Ok(None)
}

pub(crate) struct ExistingSubmitRequest<'a> {
    pub owner_id: Uuid,
    pub conversation_id: Uuid,
    pub key: String,
    pub content: Vec<ContentBlock>,
    pub received_at: DateTime<Utc>,
    pub correlation_id: Uuid,
    pub plan: &'a ExistingNamedPlan,
    pub agent_origin: bool,
    pub context: &'a NamedValidationContext,
}

pub(crate) async fn submit_existing(
    conn: &mut PgConnection,
    request: ExistingSubmitRequest<'_>,
) -> Result<SubmittedInput, GoScheduleError> {
    let ExistingSubmitRequest {
        owner_id,
        conversation_id,
        key,
        content,
        received_at,
        correlation_id,
        plan,
        agent_origin,
        context,
    } = request;
    if crate::executions::live(&mut *conn, conversation_id)
        .await?
        .is_none()
    {
        let now: DateTime<Utc> = sqlx::query_scalar("select clock_timestamp()")
            .fetch_one(&mut *conn)
            .await?;
        let turn = NamedTurnContext::placement(
            owner_id,
            actor_for(agent_origin),
            NamedPolicyOrigin::Schedule,
            &plan.intent,
            None,
        )
        .map_err(|error| GoScheduleError::Policy(error.to_string()))?;
        let start_context = context.clone().with_turn(Some(turn));
        go_named::start_execution_in_tx(
            &mut *conn,
            owner_id,
            conversation_id,
            &plan.choice,
            correlation_id,
            now,
            &start_context,
        )
        .await
        .map_err(map_named_error)?;
    }
    go_accounts::submit_go_input_in_tx(
        &mut *conn,
        SubmitGoInputRequest {
            input: crate::delivery::submit::SubmitInput {
                owner_id,
                conversation_id,
                idempotency_key: key,
                content,
                received_at,
                correlation_id,
                origin: None,
            },
            choice: &plan.choice,
            actor: actor_for(agent_origin),
            origin: NamedPolicyOrigin::Schedule,
            intent: plan.intent.clone(),
            approval: None,
            target_effort: None,
            context,
        },
    )
    .await
    .map_err(map_account_error)
}

impl std::fmt::Display for GoScheduleError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::WorkerOffline => f.write_str("worker_offline"),
            Self::InstallationMissing => f.write_str("installation_missing"),
            Self::Database => f.write_str("database_unavailable"),
            Self::Route(_) => f.write_str("route_error"),
            Self::Named(reason) => write!(f, "named: {reason}"),
            Self::Policy(reason) => write!(f, "policy: {reason}"),
            Self::PricingUnavailable => f.write_str("pricing_unavailable"),
            Self::InvalidIntent => f.write_str("invalid_go_intent"),
            Self::PinnedAccountMismatch => f.write_str("pinned_account_mismatch"),
            Self::NamedChatRequired => f.write_str("named_chat_required"),
            Self::NamedReportUnsupported => f.write_str("named_report_unsupported"),
            Self::GoIntentRequiresRoute => f.write_str("go_intent_requires_route"),
            Self::DeclarationMissing => f.write_str("declaration_missing"),
            Self::DeclarationChanged => f.write_str("declaration_changed"),
            Self::MissingChatPolicy => f.write_str("go_intent_missing"),
            Self::MissingModel => f.write_str("conversation_model_missing"),
            Self::PendingSettingsUnresolved => f.write_str("pending_settings_unresolved"),
            Self::TargetUnavailable => f.write_str("conversation_not_found"),
            Self::SettingsUnavailable => f.write_str("limit_settings_unavailable"),
            Self::Window(_) => f.write_str("limits"),
        }
    }
}
