//! Предложения агента изменить настройки владельца. Агент читает текущее значение и ревизию,
//! предлагает новое значение, а применяет только владелец через HTTP-решение. До применения
//! значение проверяется теми же функциями, что и экран настроек; ревизия защищает от потери
//! правки, сделанной владельцем, пока карточка была открыта.

use canterlot_proto::requests::{DecisionPayload, PermissionBehavior};
use chrono::{DateTime, Duration as TimeDelta, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sqlx::PgConnection;
use utoipa::ToSchema;
use uuid::Uuid;

use crate::{
    config::SessionToolsConfig,
    crunch::JobOutcome,
    delivery::SubmitError,
    events::{self, NewEvent, Scope},
    opencode_catalog::{self, OpenCodeSetting},
    presets::{self, PresetPatch, PresetPurpose, PresetRef},
    requests::{self, RequestKind, RequestState},
    scheduler::ClaimedJob,
};

use super::{
    Caller, ToolContext, ToolError, ToolErrorCode, origin, owner_settings, routing, send, subs,
    whitelist,
};

/// Карточка живёт сутки; просроченное предложение закрывается без применения.
pub const EXPIRY: TimeDelta = TimeDelta::hours(24);
const HINT_PENDING: &str = "The owner decides in the app; wait for the outcome message.";
/// Предел карточек настроек одного разговора за окно, решённые тоже в счёте.
const PROPOSALS_PER_WINDOW: i64 = 5;
const PROPOSAL_WINDOW: TimeDelta = TimeDelta::hours(1);

/// Всё, что нужно карточке «до → после»: вид настройки, причина и base revision.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "setting", rename_all = "snake_case")]
pub enum SettingsProposal {
    Routing {
        before: Option<routing::Policy>,
        after: Option<routing::Policy>,
        reason: String,
        base_revision: i64,
    },
    Whitelist {
        before: Option<Vec<whitelist::WhitelistEntry>>,
        after: Option<Vec<whitelist::WhitelistEntry>>,
        reason: String,
        base_revision: i64,
    },
    Preset {
        preset_id: Uuid,
        title: String,
        before: String,
        after: String,
        reason: String,
        base_revision: i64,
    },
    ProviderBilling(owner_settings::SettingChange),
    LimitDisplay(owner_settings::SettingChange),
    LimitThresholds(owner_settings::SettingChange),
    OwnerReserve(owner_settings::SettingChange),
    Hibernate(owner_settings::SettingChange),
    PromptSuggestions(owner_settings::SettingChange),
    AgentReminders(owner_settings::SettingChange),
    ClaudeAutoMemory(owner_settings::SettingChange),
    DictationTerms(owner_settings::SettingChange),
    Snippet(owner_settings::SettingChange),
    Schedule(owner_settings::SettingChange),
    CloudBudget(owner_settings::SettingChange),
    CloudBlock(owner_settings::SettingChange),
    OpencodeCatalog {
        machine_id: Uuid,
        machine_name: String,
        /// Настройка из приложения; `None` — действуют значения worker.toml.
        before: Option<OpenCodeSetting>,
        after: Option<OpenCodeSetting>,
        /// Значения worker.toml, если машина была на связи.
        local: Option<OpenCodeSetting>,
        models_before: Option<u32>,
        models_after: Option<u32>,
        reason: String,
        base_revision: i64,
    },
}

/// Описание payload для OpenAPI: точный JSON-контракт карточке #200 задаёт `SettingsProposal`.
#[derive(Debug, ToSchema)]
pub struct SettingsChangePayload {
    /// `routing`, `whitelist`, `preset`, `provider_billing`, `limit_display`,
    /// `limit_thresholds`, `owner_reserve`, `hibernate`, `prompt_suggestions`,
    /// `agent_reminders`, `claude_auto_memory`, `dictation_terms`, `snippet`, `schedule`,
    /// `cloud_budget`, `cloud_block` или `opencode_catalog` — дискриминант
    /// `SettingsProposal`.
    pub setting: String,
    pub reason: String,
    pub base_revision: i64,
    /// Текущее значение; у пресета — старый текст, у новой заготовки или расписания — `null`.
    pub before: Value,
    /// Предлагаемое значение; у пресета — новый текст. Форма — как у `canterlot_settings`.
    pub after: Value,
    /// Только для `preset`.
    pub preset_id: Option<Uuid>,
    /// Только для `preset`: название, под которым владелец узнает пресет.
    pub title: Option<String>,
    /// Только для `snippet`: правка этой заготовки; без поля создаётся новая.
    pub snippet_id: Option<Uuid>,
    /// Только для `schedule`: правка этого расписания; без поля создаётся новое.
    pub schedule_id: Option<Uuid>,
    /// Только для `opencode_catalog`: машина и её имя.
    pub machine_id: Option<Uuid>,
    pub machine_name: Option<String>,
    /// Только для `opencode_catalog`: значения worker.toml, когда машина их сообщила.
    pub local: Option<Value>,
    /// Только для `opencode_catalog`: сколько моделей в каталоге сейчас и станет.
    pub models_before: Option<u32>,
    pub models_after: Option<u32>,
}

impl SettingsProposal {
    /// Новая карточка простой настройки: вид задаёт дискриминант payload.
    fn setting(id: owner_settings::SettingId, change: owner_settings::SettingChange) -> Self {
        use owner_settings::SettingId as Id;
        match id {
            Id::ProviderBilling => Self::ProviderBilling(change),
            Id::LimitDisplay => Self::LimitDisplay(change),
            Id::LimitThresholds => Self::LimitThresholds(change),
            Id::OwnerReserve => Self::OwnerReserve(change),
            Id::Hibernate => Self::Hibernate(change),
            Id::PromptSuggestions => Self::PromptSuggestions(change),
            Id::AgentReminders => Self::AgentReminders(change),
            Id::ClaudeAutoMemory => Self::ClaudeAutoMemory(change),
            Id::DictationTerms => Self::DictationTerms(change),
            Id::Snippet => Self::Snippet(change),
            Id::Schedule => Self::Schedule(change),
            Id::CloudBudget => Self::CloudBudget(change),
            Id::CloudBlock => Self::CloudBlock(change),
        }
    }

    fn base_revision(&self) -> i64 {
        match self {
            Self::Routing { base_revision, .. }
            | Self::Whitelist { base_revision, .. }
            | Self::Preset { base_revision, .. }
            | Self::OpencodeCatalog { base_revision, .. } => *base_revision,
            Self::ProviderBilling(change)
            | Self::LimitDisplay(change)
            | Self::LimitThresholds(change)
            | Self::OwnerReserve(change)
            | Self::Hibernate(change)
            | Self::PromptSuggestions(change)
            | Self::AgentReminders(change)
            | Self::ClaudeAutoMemory(change)
            | Self::DictationTerms(change)
            | Self::Snippet(change)
            | Self::Schedule(change)
            | Self::CloudBudget(change)
            | Self::CloudBlock(change) => change.base_revision,
        }
    }
}

fn invalid(message: impl Into<String>) -> ToolError {
    ToolError::with_message(ToolErrorCode::InvalidArguments, message)
}

fn identical() -> ToolError {
    invalid("the proposed value is identical to the current value; nothing to propose")
}

fn pending(id: Uuid) -> Value {
    json!({"request_id": id, "status": "pending_approval", "hint": HINT_PENDING})
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RoutingArgs {
    policy: Option<routing::Policy>,
    reason: String,
    base_revision: i64,
}

/// `null` — сброс ко встроенному списку; пропущенное поле не сбрасывает молча.
fn required_nullable<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<Vec<whitelist::WhitelistEntry>>, D::Error> {
    Option::deserialize(deserializer)
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct WhitelistArgs {
    #[serde(deserialize_with = "required_nullable")]
    entries: Option<Vec<whitelist::WhitelistEntry>>,
    reason: String,
    base_revision: i64,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct PresetArgs {
    id: String,
    text: String,
    reason: String,
    base_revision: i64,
}

/// Создать карточку, событие в ленте, push владельцу и задание на суточный срок.
async fn open_proposal(
    context: &ToolContext,
    caller: &Caller,
    proposal: SettingsProposal,
) -> Result<Value, ToolError> {
    let mut tx = crate::db::begin(&context.pool).await?;
    send::lock_queue(&mut tx, caller.conversation_id).await?;
    let generation: Option<i64> = sqlx::query_scalar(
        "select generation from executions
          where id=$1 and conversation_id=$2 and state not in ('stopped','failed','owner_lost')",
    )
    .bind(caller.execution_id)
    .bind(caller.conversation_id)
    .fetch_optional(&mut *tx)
    .await?;
    if generation.is_none() {
        return Err(ToolError::new(ToolErrorCode::ConversationClosed));
    }
    let id = Uuid::now_v7();
    let deadline = Utc::now() + EXPIRY;
    let payload =
        serde_json::to_value(&proposal).map_err(|_| ToolError::new(ToolErrorCode::Internal))?;
    // Каждая карточка — запрос, суточное задание и пуш владельцу на телефон. Агент, который
    // зациклился и слегка меняет значение, не должен заводить их без счёта: по одной открытой
    // карточке на настройку и разговор и общий часовой предел, как у карточек запуска.
    // Очередь разговора уже под замком, поэтому два вызова проверку вместе не пройдут.
    let (recent, open): (i64, Option<Uuid>) = sqlx::query_as(
        "select count(*) filter (where created_at > clock_timestamp() - $2::interval),
                (array_agg(id) filter (where state in ('open','decision_saved')
                    and request_payload->>'setting' = $3
                    and coalesce(request_payload->>'preset_id',
                                 request_payload->>'snippet_id',
                                 request_payload->>'schedule_id',
                                 request_payload->>'machine_id') is not distinct from $4))[1]
           from requests where conversation_id=$1 and kind='settings_change'",
    )
    .bind(caller.conversation_id)
    .bind(format!("{} seconds", PROPOSAL_WINDOW.num_seconds()))
    .bind(payload["setting"].as_str())
    .bind(
        payload["preset_id"]
            .as_str()
            .or_else(|| payload["snippet_id"].as_str())
            .or_else(|| payload["schedule_id"].as_str())
            .or_else(|| payload["machine_id"].as_str()),
    )
    .fetch_one(&mut *tx)
    .await?;
    if let Some(open) = open {
        return Err(ToolError::with_message(
            ToolErrorCode::RateLimited,
            format!(
                "a proposal for this setting is already waiting for the owner (request {open}); \
                 wait for the outcome message"
            ),
        ));
    }
    if recent >= PROPOSALS_PER_WINDOW {
        return Err(ToolError::with_message(
            ToolErrorCode::RateLimited,
            format!("{recent} settings proposals in the last hour; try again later"),
        ));
    }
    requests::create_request_in_tx(
        &mut tx,
        &requests::NewRequest {
            id,
            conversation_id: caller.conversation_id,
            execution_id: caller.execution_id,
            generation: generation.unwrap_or_default(),
            kind: RequestKind::SettingsChange,
            native_request_id: format!("settings:{}", id),
            request_payload: payload.clone(),
            expires_at: Some(deadline),
        },
    )
    .await?;
    if let SettingsProposal::Schedule(change) = &proposal {
        crate::go_policy::pin_schedule_request_permissions_in_tx(
            &mut tx,
            caller.owner_id,
            id,
            &change.after,
        )
        .await?;
        let value: crate::schedules::agent::ScheduleValue =
            serde_json::from_value(change.after.clone())
                .map_err(|_| invalid("invalid schedule"))?;
        let intent = value.create_go_intent().map_err(schedule_tool_error)?;
        if intent == crate::schedules::ScheduleGoIntent::NativeAuto && !context.routing_enabled {
            return Err(invalid("routing disabled"));
        }
        if let Some(choice) = crate::go_native_approval::schedule::select(
            &mut tx,
            Some(&context.registry),
            caller.owner_id,
            &value.target,
            &intent,
            true,
        )
        .await
        .map_err(schedule_tool_error)?
        {
            // Карточка «Авто → Авто» не показывает замену профилей или
            // разрешений. Такую замену владелец подтверждает в редакторе.
            if intent == crate::schedules::ScheduleGoIntent::NativeAuto
                && let Some(schedule) = change.schedule_id
                && change.before["go_intent"]["kind"] == "native_auto"
                && crate::go_native_approval::schedule::saved(&mut tx, caller.owner_id, schedule)
                    .await?
                    .as_ref()
                    != Some(&choice)
            {
                return Err(invalid(
                    "schedule: native_go_choice_changed; the owner must reselect native Auto in the schedule editor",
                ));
            }
            sqlx::query(
                "insert into go_request_permission_pins(request_id,owner_id,go_native_choice)
                 values ($1,$2,$3) on conflict(request_id) do update set go_native_choice=excluded.go_native_choice",
            )
            .bind(id)
            .bind(caller.owner_id)
            .bind(choice)
            .execute(&mut *tx)
            .await?;
        }
    }
    let event = events::append(
        &mut tx,
        NewEvent {
            scope: Scope::Conversation {
                id: caller.conversation_id,
            },
            kind: "request_opened",
            conversation_id: Some(caller.conversation_id),
            execution_id: Some(caller.execution_id),
            payload: json!({
                "request_id": id,
                "kind": RequestKind::SettingsChange.as_str(),
                "payload": payload,
            }),
            correlation_id: caller.call_id,
        },
    )
    .await?;
    sqlx::query("update requests set created_seq=$2 where id=$1")
        .bind(id)
        .bind(event.scope_seq)
        .execute(&mut *tx)
        .await?;
    crate::notify::on_request_opened_in_tx(&mut tx, caller.conversation_id, id).await?;
    subs::insert_job(
        &mut tx,
        caller.owner_id,
        caller.conversation_id,
        deadline,
        &json!({"action": "settings_expire", "request_id": id}),
    )
    .await?;
    tx.commit().await?;
    Ok(pending(id))
}

/// Текущая политика владельца и её ревизия — тот же чтение, что у экрана настроек.
pub async fn routing_policy(
    context: &ToolContext,
    _caller: &Caller,
    _arguments: Value,
) -> Result<Value, ToolError> {
    let mut conn = context.pool.acquire().await?;
    let (policy, revision) = routing::policy_view(&mut conn, _caller.owner_id).await?;
    Ok(json!({"policy": policy, "revision": revision, "builtin": routing::builtin()}))
}

/// Текущий список делегирования и его ревизия — тот же чтение, что у экрана настроек.
pub async fn whitelist(
    context: &ToolContext,
    caller: &Caller,
    _arguments: Value,
) -> Result<Value, ToolError> {
    let mut conn = context.pool.acquire().await?;
    let (view, revision) = whitelist::view_with_revision(&mut conn, caller.owner_id).await?;
    Ok(json!({
        "entries": view.entries,
        "is_default": view.is_default,
        "default_entries": view.default_entries,
        "revision": revision,
    }))
}

pub async fn propose_routing(
    context: &ToolContext,
    caller: &Caller,
    arguments: Value,
) -> Result<Value, ToolError> {
    let args: RoutingArgs = super::parse_arguments("settings.propose_routing", arguments)?;
    if let Some(policy) = args.policy.as_ref()
        && let Err(message) = routing::validate(policy)
    {
        return Err(invalid(format!("routing_policy_invalid: {message}")));
    }
    let mut conn = context.pool.acquire().await?;
    let (before, revision) = routing::policy_view(&mut conn, caller.owner_id).await?;
    drop(conn);
    if args.base_revision != revision {
        return Err(invalid(
            "the routing policy changed; read settings.routing again",
        ));
    }
    if args.policy == before {
        return Err(identical());
    }
    open_proposal(
        context,
        caller,
        SettingsProposal::Routing {
            before,
            after: args.policy,
            reason: args.reason,
            base_revision: args.base_revision,
        },
    )
    .await
}

pub async fn propose_whitelist(
    context: &ToolContext,
    caller: &Caller,
    arguments: Value,
) -> Result<Value, ToolError> {
    let args: WhitelistArgs = super::parse_arguments("settings.propose_whitelist", arguments)?;
    if args
        .entries
        .as_deref()
        .is_some_and(|entries| !whitelist::valid(entries))
    {
        return Err(invalid("spawn_whitelist_invalid: invalid entries"));
    }
    let mut conn = context.pool.acquire().await?;
    let (view, revision) = whitelist::view_with_revision(&mut conn, caller.owner_id).await?;
    drop(conn);
    if args.base_revision != revision {
        return Err(invalid(
            "the spawn whitelist changed; read settings.whitelist again",
        ));
    }
    let before = (!view.is_default).then_some(view.entries);
    if args.entries == before {
        return Err(identical());
    }
    open_proposal(
        context,
        caller,
        SettingsProposal::Whitelist {
            before,
            after: args.entries,
            reason: args.reason,
            base_revision: args.base_revision,
        },
    )
    .await
}

pub async fn propose_preset(
    context: &ToolContext,
    caller: &Caller,
    arguments: Value,
) -> Result<Value, ToolError> {
    let args: PresetArgs = super::parse_arguments("settings.propose_preset", arguments)?;
    let reference = PresetRef::parse(&args.id).map_err(|_| invalid("preset_not_found"))?;
    let PresetRef::Custom(id) = reference else {
        return Err(invalid("a builtin preset cannot be changed"));
    };
    presets::validate_text(&args.text, PresetPurpose::Instructions)
        .map_err(|error| invalid(format!("preset_invalid: {error}")))?;
    // Пресет читают сессии обоих доменов: текст от агента проходит детектор секретов памяти
    // ещё до карточки, чтобы пароль не ушёл владельцу в пуше и не лёг в запрос.
    if crate::memory::secrets::scan(&args.text).is_some() {
        return Err(invalid(format!(
            "preset_invalid: {}; ask the owner for secrets with secret_request",
            presets::FIELD_LOOKS_LIKE_SECRET
        )));
    }
    let mut conn = context.pool.acquire().await?;
    let preset = presets::get_for(
        &mut conn,
        caller.owner_id,
        &reference,
        PresetPurpose::Instructions,
    )
    .await
    .map_err(|_| invalid("preset_not_found"))?;
    let revision = preset.summary.revision.unwrap_or(1);
    drop(conn);
    if args.base_revision != revision {
        return Err(invalid(
            "the preset changed; read canterlot_presets_list again",
        ));
    }
    let before = preset.text.unwrap_or_default();
    if args.text == before {
        return Err(identical());
    }
    open_proposal(
        context,
        caller,
        SettingsProposal::Preset {
            preset_id: id,
            title: preset.summary.title,
            before,
            after: args.text,
            reason: args.reason,
            base_revision: args.base_revision,
        },
    )
    .await
}

/// Сколько ждать воркер: инструмент агента не должен висеть из-за молчащей машины.
const OPENCODE_WAIT: std::time::Duration = std::time::Duration::from_secs(5);

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct OpenCodeReadArgs {
    machine_id: Option<String>,
    limit: Option<i64>,
    cursor: Option<String>,
}

/// `null` — сброс к worker.toml; пропущенное поле не сбрасывает молча.
fn required_setting<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<OpenCodeSetting>, D::Error> {
    Option::deserialize(deserializer)
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct OpenCodeProposeArgs {
    machine_id: Option<String>,
    #[serde(deserialize_with = "required_setting")]
    setting: Option<OpenCodeSetting>,
    reason: String,
    base_revision: i64,
}

struct OpenCodeMachine {
    id: Uuid,
    name: String,
    setting: Option<OpenCodeSetting>,
}

/// Машина владельца и её настройка; без `machine_id` — машина самой сессии.
async fn opencode_machine(
    context: &ToolContext,
    caller: &Caller,
    machine_id: Option<&str>,
) -> Result<OpenCodeMachine, ToolError> {
    let id = match machine_id {
        Some(raw) => Uuid::parse_str(raw).map_err(|_| invalid("machine_id must be a UUID"))?,
        None => caller.machine_id,
    };
    let mut conn = context.pool.acquire().await?;
    let name: Option<String> =
        sqlx::query_scalar("select name from machines where id=$1 and owner_id=$2")
            .bind(id)
            .bind(caller.owner_id)
            .fetch_optional(&mut *conn)
            .await?;
    let name = name.ok_or_else(|| invalid("machine_not_found"))?;
    let setting = opencode_catalog::load(&mut conn, id).await?;
    Ok(OpenCodeMachine { id, name, setting })
}

/// Каталог машины при таком значении настройки; `None` — по worker.toml.
async fn opencode_preview(
    context: &ToolContext,
    machine: Uuid,
    setting: Option<&OpenCodeSetting>,
) -> Result<canterlot_proto::worker::v1::OpenCodeCatalogOverview, crate::session::OwnerReadError> {
    context
        .registry
        .machine_opencode_catalog(
            machine,
            setting.map(OpenCodeSetting::to_message),
            setting.is_none(),
            OPENCODE_WAIT,
        )
        .await
}

fn opencode_json_char_len(ch: char) -> usize {
    match ch {
        '"' | '\\' | '\u{8}' | '\u{c}' | '\n' | '\r' | '\t' => 2,
        ch if (ch as u32) < 0x20 => 6,
        ch => ch.len_utf8(),
    }
}

fn opencode_partial(
    original: &OpenCodeSetting,
    provider_ids: &[String],
    patterns: &[(String, String)],
) -> Value {
    let mut provider_models: std::collections::BTreeMap<String, Vec<String>> =
        std::collections::BTreeMap::new();
    for (provider, pattern) in patterns {
        provider_models
            .entry(provider.clone())
            .or_default()
            .push(pattern.clone());
    }
    json!({
        "providers": provider_ids,
        "provider_models": provider_models,
        "only_free": original.only_free,
        "default_model": original.default_model.clone(),
    })
}

fn project_opencode_setting(raw: Option<&OpenCodeSetting>) -> (Option<OpenCodeSetting>, bool) {
    let Some(raw) = raw else {
        return (None, false);
    };
    let mut incomplete = false;
    let mut providers = Vec::new();
    for id in &raw.providers {
        if owner_settings::text_is_scanner_hidden(id) {
            incomplete = true;
        } else {
            providers.push(id.clone());
        }
    }
    let mut provider_models = std::collections::BTreeMap::new();
    for (provider, patterns) in &raw.provider_models {
        if owner_settings::text_is_scanner_hidden(provider) {
            incomplete = true;
            continue;
        }
        let mut kept = Vec::new();
        for pattern in patterns {
            if owner_settings::text_is_scanner_hidden(pattern) {
                incomplete = true;
            } else {
                kept.push(pattern.clone());
            }
        }
        if kept.is_empty() {
            incomplete = true;
        } else {
            provider_models.insert(provider.clone(), kept);
        }
    }
    let mut default_model = raw.default_model.clone();
    if let Some(model) = default_model.as_deref() {
        let provider = model.split_once('/').map(|(provider, _)| provider);
        if owner_settings::text_is_scanner_hidden(model)
            || provider.is_some_and(owner_settings::text_is_scanner_hidden)
        {
            incomplete = true;
            default_model = None;
        }
    }
    (
        Some(OpenCodeSetting {
            providers,
            provider_models,
            only_free: raw.only_free,
            default_model,
        }),
        incomplete,
    )
}

fn project_machine_display(machine_id: Uuid, name: &str) -> String {
    if owner_settings::text_is_scanner_hidden(name) {
        machine_id.to_string()
    } else {
        name.to_owned()
    }
}

struct OpenCodeProjection {
    machine_name: String,
    setting: Option<OpenCodeSetting>,
    revision: i64,
    providers: Vec<Value>,
    local: Option<OpenCodeSetting>,
    selected_models: Option<u32>,
    unavailable_reason: Option<String>,
}

fn opencode_visible_models_count(
    overview: &canterlot_proto::worker::v1::OpenCodeCatalogOverview,
) -> u32 {
    u32::try_from(
        overview
            .models
            .iter()
            .filter(|model| !owner_settings::text_is_scanner_hidden(model))
            .count(),
    )
    .unwrap_or(u32::MAX)
}

fn opencode_agent_providers(
    overview: &canterlot_proto::worker::v1::OpenCodeCatalogOverview,
) -> Vec<Value> {
    let raw = opencode_catalog::providers(overview);
    if let Some(evidence) = overview.agent_catalog.as_ref() {
        let mut counts: std::collections::BTreeMap<String, (u32, u32)> =
            std::collections::BTreeMap::new();
        for row in &evidence.models {
            if owner_settings::text_is_scanner_hidden(&row.id) {
                continue;
            }
            let Some((provider, _)) = row.id.split_once('/') else {
                continue;
            };
            if !opencode_catalog::provider_id(provider)
                || owner_settings::text_is_scanner_hidden(provider)
            {
                continue;
            }
            let entry = counts.entry(provider.to_owned()).or_default();
            entry.0 = entry.0.saturating_add(1);
            if row.free == Some(true) {
                entry.1 = entry.1.saturating_add(1);
            }
        }
        return counts
            .into_iter()
            .map(|(id, (models, free))| json!({"id": id, "models": models, "free": free}))
            .collect();
    }
    raw.into_iter()
        .filter(|provider| !owner_settings::text_is_scanner_hidden(&provider.id))
        .map(|provider| json!({"id": provider.id, "models": null, "free": null}))
        .collect()
}

fn project_opencode_observation(
    machine_id: Uuid,
    machine_name: &str,
    raw_setting: Option<&OpenCodeSetting>,
    reply: &Result<
        canterlot_proto::worker::v1::OpenCodeCatalogOverview,
        crate::session::OwnerReadError,
    >,
) -> OpenCodeProjection {
    let unavailable_reason = crate::http::opencode_catalog::unavailable_reason(reply);
    let (providers, local, selected_models) = match reply.as_ref() {
        Ok(overview) => {
            let local_raw = overview.local.as_ref().map(OpenCodeSetting::from_message);
            let (local, _) = project_opencode_setting(local_raw.as_ref());
            (
                opencode_agent_providers(overview),
                local,
                if overview.error.is_empty() {
                    Some(opencode_visible_models_count(overview))
                } else {
                    None
                },
            )
        }
        Err(_) => (Vec::new(), None, None),
    };
    let (setting, _) = project_opencode_setting(raw_setting);
    let revision = opencode_catalog::revision(setting.as_ref());
    OpenCodeProjection {
        machine_name: project_machine_display(machine_id, machine_name),
        setting,
        revision,
        providers,
        local,
        selected_models,
        unavailable_reason,
    }
}

fn opencode_proposal_bytes(
    setting: &Option<OpenCodeSetting>,
    revision: i64,
    include_machine_id: bool,
    machine_id: Uuid,
) -> usize {
    let mut args = json!({
        "setting": setting,
        "base_revision": revision,
        "reason": "",
    });
    if include_machine_id {
        args["machine_id"] = json!(machine_id.to_string());
    }
    serde_json::to_vec(&args).map_or(usize::MAX, |bytes| bytes.len())
}

fn attach_opencode_call_guidance(answer: &mut Value, editor: &str, wrapper_bytes: usize) {
    answer["manual_path"] = json!(editor);
    answer["manual_edit"] = json!({
        "path": editor,
        "reason": "agent_call_too_large",
        "call_limit_bytes": canterlot_proto::limits::MAX_AGENT_CALL_BYTES,
        "page_limit_bytes": owner_settings::MAX_SETTINGS_PAGE_BYTES,
    });
    answer["too_large"] = json!({
        "serialized_bytes": wrapper_bytes,
        "call_limit_bytes": canterlot_proto::limits::MAX_AGENT_CALL_BYTES,
        "page_limit_bytes": owner_settings::MAX_SETTINGS_PAGE_BYTES,
    });
}

fn bound_opencode_machine_name(mut answer: Value) -> Value {
    let Some(name) = answer["machine_name"].as_str().map(str::to_owned) else {
        return answer;
    };
    let mut probe = answer.clone();
    probe["machine_name"] = json!("");
    let Ok(bytes) = serde_json::to_vec(&probe) else {
        return answer;
    };
    if bytes.len() >= owner_settings::MAX_SETTINGS_PAGE_BYTES {
        answer["machine_name"] = json!("");
        return answer;
    }
    let budget = owner_settings::MAX_SETTINGS_PAGE_BYTES - bytes.len();
    let full_len: usize = name.chars().map(opencode_json_char_len).sum();
    if full_len <= budget {
        answer["machine_name"] = json!(name);
        return answer;
    }
    if budget <= 3 {
        answer["machine_name"] = json!("");
        return answer;
    }
    let avail = budget - 3;
    let mut out = String::new();
    let mut used = 0_usize;
    for ch in name.chars() {
        let size = opencode_json_char_len(ch);
        if used + size > avail {
            break;
        }
        used += size;
        out.push(ch);
    }
    out.push('…');
    answer["machine_name"] = json!(out);
    answer
}

fn opencode_manual(
    base: &Value,
    providers: &[Value],
    serialized_bytes: usize,
    machine_id: Uuid,
) -> Value {
    let mut answer = base.clone();
    answer["setting"] = Value::Null;
    answer["local"] = Value::Null;
    answer["providers"] = json!(providers);
    answer["value_complete"] = json!(false);
    answer["next_cursor"] = Value::Null;
    let editor = format!("/machines?machine={machine_id}");
    answer["manual_path"] = json!(editor);
    answer["manual_edit"] = json!({
        "path": editor,
        "reason": "value_too_large",
        "limit_bytes": owner_settings::MAX_SETTINGS_PAGE_BYTES,
        "call_limit_bytes": canterlot_proto::limits::MAX_AGENT_CALL_BYTES,
    });
    answer["too_large"] = json!({
        "serialized_bytes": serialized_bytes,
        "page_limit_bytes": owner_settings::MAX_SETTINGS_PAGE_BYTES,
        "call_limit_bytes": canterlot_proto::limits::MAX_AGENT_CALL_BYTES,
    });
    bound_opencode_machine_name(answer)
}

#[derive(Clone)]
enum OpenCodeUnit {
    ConfiguredProvider {
        local: bool,
        id: String,
    },
    Pattern {
        local: bool,
        provider: String,
        pattern: String,
    },
    LiveProvider(Value),
}

pub async fn read_opencode(
    context: &ToolContext,
    caller: &Caller,
    arguments: Value,
) -> Result<Value, ToolError> {
    let args: OpenCodeReadArgs = super::parse_arguments("settings.opencode", arguments)?;
    let requested_limit = match args.limit {
        Some(value) if (1..=owner_settings::MAX_SETTINGS_PAGE as i64).contains(&value) => {
            Some(value as usize)
        }
        Some(_) => return Err(invalid("limit must be between 1 and 50")),
        None => None,
    };
    let mut conn = context.pool.acquire().await?;
    let role = owner_settings::current_role(&mut conn, caller).await?;
    drop(conn);
    let machine = opencode_machine(context, caller, args.machine_id.as_deref()).await?;
    let reply = opencode_preview(context, machine.id, machine.setting.as_ref()).await;
    let projected =
        project_opencode_observation(machine.id, &machine.name, machine.setting.as_ref(), &reply);
    let OpenCodeProjection {
        machine_name,
        setting,
        revision,
        providers,
        local,
        selected_models,
        unavailable_reason,
    } = projected;
    let base = json!({
        "machine_id": machine.id,
        "machine_name": machine_name,
        "setting": setting.clone(),
        "revision": revision,
        "unavailable_reason": unavailable_reason.clone(),
        "providers": providers.clone(),
        "local": local.clone(),
        "models": selected_models,
    });
    let fingerprint = owner_settings::items_fingerprint(std::slice::from_ref(&base));
    let rights_fingerprint = role.rights_fingerprint(caller.owner_id, caller.conversation_id);
    let (offset, limit) = if let Some(token) = args.cursor.as_deref() {
        let Some(state) = owner_settings::load_named_list_cursor(token) else {
            return Err(invalid("refresh_selection: read the setting again"));
        };
        if state.owner_id != caller.owner_id
            || state.conversation_id != caller.conversation_id
            || state.key != "opencode_patterns"
            || state.rights_fingerprint != rights_fingerprint
            || state.fingerprint != fingerprint
        {
            return Err(invalid("refresh_selection: read the setting again"));
        }
        if let Some(limit) = requested_limit
            && limit != state.limit
        {
            return Err(invalid("limit does not match the continuation"));
        }
        (state.offset, state.limit)
    } else {
        (
            0,
            requested_limit.unwrap_or(owner_settings::DEFAULT_SETTINGS_PAGE),
        )
    };
    let mut units: Vec<OpenCodeUnit> = Vec::new();
    for (field_local, value) in [(false, setting.as_ref()), (true, local.as_ref())] {
        if let Some(value) = value {
            for id in &value.providers {
                units.push(OpenCodeUnit::ConfiguredProvider {
                    local: field_local,
                    id: id.clone(),
                });
            }
            for (provider, patterns) in &value.provider_models {
                for pattern in patterns {
                    units.push(OpenCodeUnit::Pattern {
                        local: field_local,
                        provider: provider.clone(),
                        pattern: pattern.clone(),
                    });
                }
            }
        }
    }
    for provider in providers {
        units.push(OpenCodeUnit::LiveProvider(provider));
    }
    let total = units.len();
    if args.cursor.is_none()
        && total <= limit
        && serde_json::to_vec(&base).map_or(usize::MAX, |bytes| bytes.len())
            <= owner_settings::MAX_SETTINGS_PAGE_BYTES
    {
        return Ok(base);
    }
    let editor = format!("/machines?machine={}", machine.id);
    let replacement_bytes = opencode_proposal_bytes(
        &setting,
        revision,
        machine.id != caller.machine_id,
        machine.id,
    );
    let call_guidance = (replacement_bytes > canterlot_proto::limits::MAX_AGENT_CALL_BYTES)
        .then_some(replacement_bytes);
    let start = offset.min(total);
    let base_bytes = serde_json::to_vec(&base).map_or(usize::MAX, |bytes| bytes.len());
    if total == 0 || start >= total {
        return Ok(opencode_manual(&base, &[], base_bytes, machine.id));
    }
    let remaining = total - start;
    let mut take = remaining.min(limit).max(1);
    loop {
        let has_more = start + take < total;
        let placeholder = if has_more {
            json!("x".repeat(32))
        } else {
            Value::Null
        };
        let slice = &units[start..start + take];
        let live_providers: Vec<Value> = slice
            .iter()
            .filter_map(|unit| match unit {
                OpenCodeUnit::LiveProvider(provider) => Some(provider.clone()),
                _ => None,
            })
            .collect();
        let setting_provider_ids: Vec<String> = slice
            .iter()
            .filter_map(|unit| match unit {
                OpenCodeUnit::ConfiguredProvider { local: false, id } => Some(id.clone()),
                _ => None,
            })
            .collect();
        let local_provider_ids: Vec<String> = slice
            .iter()
            .filter_map(|unit| match unit {
                OpenCodeUnit::ConfiguredProvider { local: true, id } => Some(id.clone()),
                _ => None,
            })
            .collect();
        let setting_patterns: Vec<(String, String)> = slice
            .iter()
            .filter_map(|unit| match unit {
                OpenCodeUnit::Pattern {
                    local: false,
                    provider,
                    pattern,
                } => Some((provider.clone(), pattern.clone())),
                _ => None,
            })
            .collect();
        let local_patterns: Vec<(String, String)> = slice
            .iter()
            .filter_map(|unit| match unit {
                OpenCodeUnit::Pattern {
                    local: true,
                    provider,
                    pattern,
                } => Some((provider.clone(), pattern.clone())),
                _ => None,
            })
            .collect();
        let partial_setting = setting
            .as_ref()
            .map(|original| opencode_partial(original, &setting_provider_ids, &setting_patterns))
            .unwrap_or(Value::Null);
        let partial_local = local
            .as_ref()
            .map(|original| opencode_partial(original, &local_provider_ids, &local_patterns))
            .unwrap_or(Value::Null);
        let mut answer = json!({
            "machine_id": machine.id,
            "machine_name": machine_name.clone(),
            "setting": partial_setting,
            "revision": revision,
            "unavailable_reason": unavailable_reason.clone(),
            "providers": live_providers.clone(),
            "local": partial_local,
            "models": selected_models,
            "value_complete": !has_more,
            "next_cursor": placeholder,
            "page": {"limit": limit, "count": take, "total": total,
                     "has_more": has_more, "next_cursor": placeholder},
        });
        if let Some(wrapper_bytes) = call_guidance {
            attach_opencode_call_guidance(&mut answer, &editor, wrapper_bytes);
        }
        let bytes = serde_json::to_vec(&answer).map_or(usize::MAX, |bytes| bytes.len());
        if bytes <= owner_settings::MAX_SETTINGS_PAGE_BYTES {
            if has_more {
                let token =
                    owner_settings::make_named_list_cursor(owner_settings::NamedListState {
                        owner_id: caller.owner_id,
                        conversation_id: caller.conversation_id,
                        key: "opencode_patterns".to_owned(),
                        rights_fingerprint: rights_fingerprint.clone(),
                        fingerprint: fingerprint.clone(),
                        offset: start + take,
                        limit,
                        expires_at: chrono::Utc::now() + chrono::TimeDelta::hours(24),
                    });
                answer["next_cursor"] = json!(token);
                answer["page"]["next_cursor"] = json!(token);
            }
            return Ok(answer);
        }
        if take == 1 {
            let mut manual = opencode_manual(&base, &live_providers, bytes, machine.id);
            if serde_json::to_vec(&manual).map_or(usize::MAX, |bytes| bytes.len())
                > owner_settings::MAX_SETTINGS_PAGE_BYTES
            {
                manual["providers"] = json!([]);
            }
            if serde_json::to_vec(&manual).map_or(usize::MAX, |bytes| bytes.len())
                > owner_settings::MAX_SETTINGS_PAGE_BYTES
            {
                manual["machine_name"] = json!("");
            }
            return Ok(manual);
        }
        take -= 1;
    }
}

pub async fn propose_opencode(
    context: &ToolContext,
    caller: &Caller,
    arguments: Value,
) -> Result<Value, ToolError> {
    let args: OpenCodeProposeArgs = super::parse_arguments("settings.propose_opencode", arguments)?;
    let after = args
        .setting
        .map(OpenCodeSetting::canonical)
        .transpose()
        .map_err(|field| invalid(format!("opencode_catalog_invalid: {field}")))?;
    // Причина ложится в событие `request_opened` и в пуш владельцу: секрет туда нельзя.
    if crate::memory::secrets::scan(&args.reason).is_some() {
        return Err(invalid(
            "reason looks_like_secret; ask the owner for secrets with secret_request instead of putting them in a proposal",
        ));
    }
    let machine = opencode_machine(context, caller, args.machine_id.as_deref()).await?;
    let revision = opencode_catalog::revision(machine.setting.as_ref());
    if args.base_revision != revision {
        return Err(invalid(
            "the setting changed; read canterlot_opencode_catalog again",
        ));
    }
    if after == machine.setting {
        return Err(identical());
    }
    let before_reply = opencode_preview(context, machine.id, machine.setting.as_ref()).await;
    let after_reply = opencode_preview(context, machine.id, after.as_ref()).await;
    // Машине не на связи предложить можно, а старому воркеру и машине без OpenCode — нет.
    match crate::http::opencode_catalog::unavailable_reason(&after_reply).as_deref() {
        Some("capability_missing") => {
            return Err(invalid(
                "capability_missing: the worker of this machine is too old for this setting",
            ));
        }
        Some("not_configured") => {
            return Err(invalid("not_configured: this machine has no OpenCode"));
        }
        _ => {}
    }
    let count = |reply: &Result<canterlot_proto::worker::v1::OpenCodeCatalogOverview, _>| {
        reply
            .as_ref()
            .ok()
            .filter(|overview| overview.error.is_empty())
            .and_then(|overview| u32::try_from(overview.models.len()).ok())
    };
    let local = after_reply
        .as_ref()
        .ok()
        .and_then(|overview| overview.local.as_ref())
        .map(OpenCodeSetting::from_message);
    open_proposal(
        context,
        caller,
        SettingsProposal::OpencodeCatalog {
            machine_id: machine.id,
            machine_name: machine.name,
            before: machine.setting,
            models_before: count(&before_reply),
            models_after: count(&after_reply),
            after,
            local,
            reason: args.reason,
            base_revision: args.base_revision,
        },
    )
    .await
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct SettingProposeArgs {
    setting: String,
    after: Value,
    reason: String,
    base_revision: i64,
    snippet_id: Option<String>,
    schedule_id: Option<String>,
}

fn setting_id(raw: &str) -> Result<owner_settings::SettingId, ToolError> {
    owner_settings::SettingId::parse(raw).ok_or_else(|| {
        invalid(format!(
            "unknown setting '{raw}'; call settings.read without `setting` to list the ids"
        ))
    })
}

/// `snippet_id` есть только у настройки `snippet`.
fn snippet_id(id: owner_settings::SettingId, raw: Option<&str>) -> Result<Option<Uuid>, ToolError> {
    if id != owner_settings::SettingId::Snippet {
        return match raw {
            Some(_) => Err(invalid("snippet_id is only for the snippet setting")),
            None => Ok(None),
        };
    }
    raw.map(|raw| {
        Uuid::parse_str(raw).map_err(|_| invalid("snippet_id must be a UUID from settings.read"))
    })
    .transpose()
}

/// `schedule_id` есть только у настройки `schedule`.
fn schedule_id(
    id: owner_settings::SettingId,
    raw: Option<&str>,
) -> Result<Option<Uuid>, ToolError> {
    if id != owner_settings::SettingId::Schedule {
        return match raw {
            Some(_) => Err(invalid("schedule_id is only for the schedule setting")),
            None => Ok(None),
        };
    }
    raw.map(|raw| {
        Uuid::parse_str(raw).map_err(|_| invalid("schedule_id must be a UUID from settings.read"))
    })
    .transpose()
}

fn unknown_setting(error: sqlx::Error) -> ToolError {
    match error {
        sqlx::Error::RowNotFound => invalid("not_found"),
        error => error.into(),
    }
}

fn schedule_tool_error(error: crate::schedules::ScheduleError) -> ToolError {
    match error {
        crate::schedules::ScheduleError::Db(error) => error.into(),
        other => invalid(format!("schedule: {other}")),
    }
}

/// Текущее значение настройки и его ревизия; без `setting` — опись видов по роли.
pub async fn read_setting(
    context: &ToolContext,
    caller: &Caller,
    arguments: Value,
) -> Result<Value, ToolError> {
    owner_settings::read_settings_tool(context, caller, arguments).await
}

pub async fn propose_setting(
    context: &ToolContext,
    caller: &Caller,
    arguments: Value,
) -> Result<Value, ToolError> {
    let args: SettingProposeArgs = super::parse_arguments("settings.propose", arguments)?;
    let id = setting_id(&args.setting)?;
    let snippet = snippet_id(id, args.snippet_id.as_deref())?;
    let schedule = schedule_id(id, args.schedule_id.as_deref())?;
    if id == owner_settings::SettingId::Snippet && snippet.is_none() && args.base_revision != 0 {
        return Err(invalid(
            "base_revision must be 0 when creating a snippet; read settings.read without snippet_id",
        ));
    }
    if id == owner_settings::SettingId::Schedule && schedule.is_none() && args.base_revision != 0 {
        return Err(invalid(
            "base_revision must be 0 when creating a schedule; read settings.read without schedule_id",
        ));
    }
    if matches!(
        id,
        owner_settings::SettingId::CloudBudget | owner_settings::SettingId::CloudBlock
    ) && context.cloud.is_none()
    {
        return Err(invalid(
            "the cloud is not configured on this hub; ask the owner to enable it in hub.toml",
        ));
    }
    // Причина ложится в событие `request_opened` и в пуш владельцу: секрет туда нельзя.
    if crate::memory::secrets::scan(&args.reason).is_some() {
        return Err(invalid(
            "reason looks_like_secret; ask the owner for secrets with secret_request instead of putting them in a proposal",
        ));
    }
    let mut conn = context.pool.acquire().await?;
    let agent_session =
        owner_settings::agent_caller(&mut conn, caller.owner_id, caller.conversation_id).await?;
    let domain = if id == owner_settings::SettingId::Schedule {
        agent_session
            .as_ref()
            .and_then(|caller| caller.domain.as_deref())
    } else {
        None
    };
    let mut schedule_value_opt: Option<crate::schedules::agent::ScheduleValue> = None;
    let mut after = if id == owner_settings::SettingId::Schedule {
        let value = crate::schedules::agent::canonical_value(
            &mut conn,
            caller.owner_id,
            args.after.clone(),
            Utc::now(),
        )
        .await
        .map_err(invalid)?;
        let encoded =
            serde_json::to_value(&value).map_err(|_| ToolError::new(ToolErrorCode::Internal))?;
        schedule_value_opt = Some(value);
        encoded
    } else {
        owner_settings::canonical(id, &args.after).map_err(invalid)?
    };
    let current = owner_settings::current(
        &mut conn,
        caller.owner_id,
        &context.limits,
        id,
        snippet,
        schedule,
        domain,
    )
    .await
    .map_err(unknown_setting)?;
    if id == owner_settings::SettingId::Schedule {
        let agent_session = agent_session.ok_or_else(|| invalid("conversation_closed"))?;
        let schedule_context = agent_session.context(
            caller.owner_id,
            caller.conversation_id,
            &context.config,
            Some(&context.registry),
        );
        let mut value = schedule_value_opt
            .take()
            .ok_or_else(|| ToolError::new(ToolErrorCode::Internal))?;
        match schedule {
            Some(id) => {
                // Значение карточки скрывает предпроверку, поэтому ограничение проверяем
                // по настоящей строке расписания.
                let before = crate::schedules::get_scoped(
                    &mut conn,
                    caller.owner_id,
                    id,
                    schedule_context.domain,
                )
                .await?
                .ok_or_else(|| invalid("not_found"))?;
                // Пропущенное поле в правке сохраняет прежний выбор и остаётся
                // видимым владельцу в карточке «до → после».
                if value.go_intent.is_none() {
                    value.go_intent = before.go_intent.clone().map(Some);
                    value.go_account = before.go_account.clone();
                    after = serde_json::to_value(&value)
                        .map_err(|_| ToolError::new(ToolErrorCode::Internal))?;
                }
                let effective = match value.go_intent.as_ref() {
                    None | Some(None) => crate::schedules::ScheduleGoIntent::Absent,
                    Some(Some(wire)) => crate::schedules::ScheduleGoIntent::try_from(wire.clone())
                        .map_err(schedule_tool_error)?,
                };
                crate::schedules::validate_agent_go_intent_proposal(
                    &mut conn,
                    caller.owner_id,
                    &value.target,
                    &effective,
                    &context.registry,
                )
                .await
                .map_err(schedule_tool_error)?;
                let proposed = crate::schedules::agent::ScheduleDraft::from_value(&value);
                let before = crate::schedules::agent::ScheduleDraft::from_schedule(&before);
                crate::schedules::agent::check_edit(
                    &mut conn,
                    &before,
                    &proposed,
                    Utc::now(),
                    &schedule_context,
                )
                .await
                .map_err(schedule_tool_error)?;
            }
            None => {
                let effective = match value.go_intent.as_ref() {
                    None | Some(None) => crate::schedules::ScheduleGoIntent::Absent,
                    Some(Some(wire)) => crate::schedules::ScheduleGoIntent::try_from(wire.clone())
                        .map_err(schedule_tool_error)?,
                };
                crate::schedules::validate_agent_go_intent_proposal(
                    &mut conn,
                    caller.owner_id,
                    &value.target,
                    &effective,
                    &context.registry,
                )
                .await
                .map_err(schedule_tool_error)?;
                let proposed = crate::schedules::agent::ScheduleDraft::from_value(&value);
                crate::schedules::agent::check_new(
                    &mut conn,
                    &proposed,
                    Utc::now(),
                    &schedule_context,
                )
                .await
                .map_err(schedule_tool_error)?;
            }
        }
    }
    if id == owner_settings::SettingId::CloudBudget {
        after["spent_kopecks"] = current.value["spent_kopecks"].clone();
    }
    drop(conn);
    if args.base_revision != current.revision {
        return Err(invalid(format!(
            "the setting changed (base revision {}, current {}); read canterlot_settings again",
            args.base_revision, current.revision
        )));
    }
    if id == owner_settings::SettingId::OwnerReserve {
        let before = current.value["reserve_remaining_pct"]
            .as_u64()
            .and_then(|value| u16::try_from(value).ok());
        let next = after["reserve_remaining_pct"]
            .as_u64()
            .and_then(|value| u16::try_from(value).ok());
        if let (Some(before), Some(next)) = (before, next)
            && let Err(message) = owner_settings::reserve_decrease_allowed(before, next)
        {
            return Err(invalid(message));
        }
    }
    let same = if id == owner_settings::SettingId::Schedule {
        crate::schedules::agent::without_display(&current.value)
            == crate::schedules::agent::without_display(&after)
    } else {
        current.value == after
    };
    if same {
        return Err(identical());
    }
    open_proposal(
        context,
        caller,
        SettingsProposal::setting(
            id,
            owner_settings::SettingChange {
                before: current.value,
                after,
                reason: args.reason,
                base_revision: args.base_revision,
                snippet_id: snippet,
                schedule_id: schedule,
            },
        ),
    )
    .await
}

/// Вместо команды машине: решение выполнит задание хаба.
pub(crate) async fn queue_decision_in_tx(
    conn: &mut PgConnection,
    owner: Uuid,
    parent: Uuid,
    request: Uuid,
) -> Result<Uuid, sqlx::Error> {
    subs::insert_job(
        conn,
        owner,
        parent,
        Utc::now(),
        &json!({"action": "settings_change", "request_id": request}),
    )
    .await
}

#[derive(Deserialize)]
struct ChangeJob {
    request_id: Uuid,
}

struct Resolution {
    state: RequestState,
    reason: &'static str,
    text: String,
}

fn outcome_text(request: Uuid, outcome: &str, detail: &str) -> String {
    format!(
        "[canterlot] Your settings_change request {request} was {outcome}. {detail} Wait for the owner or start a new proposal."
    )
}

fn note_job(request: Uuid, resolution: &Resolution) -> Value {
    json!({
        "action": "note",
        "text": resolution.text,
        "origin": origin::with_event(
            origin::note_origin(0),
            origin::HubEvent::approval(resolution.reason, request, None, None),
        ),
        "dedupe_key": format!("settings_change:{request}"),
    })
}

#[allow(clippy::too_many_arguments)]
async fn apply(
    conn: &mut PgConnection,
    owner: Uuid,
    parent: Uuid,
    request: Uuid,
    proposal: SettingsProposal,
    correlation: Uuid,
    limits: &crate::config::LimitsConfig,
    cloud_configured: bool,
    config: &SessionToolsConfig,
    registry: Option<&crate::session::Registry>,
) -> Result<Resolution, SubmitError> {
    let base = proposal.base_revision();
    let changed = |current: i64| Resolution {
        state: RequestState::SettingChanged,
        reason: "setting_changed",
        text: outcome_text(
            request,
            "not applied",
            &format!(
                "The setting changed while the card was open (base revision {base}, current {current}). Read it again and propose the change again."
            ),
        ),
    };
    let invalid = |message: String| Resolution {
        state: RequestState::DecisionNotApplied,
        reason: "invalid_value",
        text: outcome_text(request, "not applied", &message),
    };
    if !crate::go_policy::request_permission_pin_valid_in_tx(conn, owner, request).await? {
        return Ok(invalid("go_permission_revoked".to_owned()));
    }
    let applied = match proposal {
        SettingsProposal::Routing { after, .. } => {
            let revision = match routing::save_policy(conn, owner, after.as_ref(), Some(base)).await
            {
                Ok(revision) => revision,
                Err(routing::SavePolicyError::Conflict(current)) => return Ok(changed(current)),
                Err(routing::SavePolicyError::Invalid(message)) => return Ok(invalid(message)),
                Err(routing::SavePolicyError::Db(error)) => return Err(error.into()),
            };
            events::append(
                conn,
                NewEvent {
                    scope: Scope::Conversations { owner_id: owner },
                    kind: "routing_policy_changed",
                    conversation_id: None,
                    execution_id: None,
                    payload: json!({"revision": revision}),
                    correlation_id: correlation,
                },
            )
            .await?;
            "the routing policy was updated"
        }
        SettingsProposal::Whitelist { after, .. } => {
            match whitelist::replace(conn, owner, after.as_deref(), Some(base), correlation).await {
                Ok(_) => {}
                Err(whitelist::WhitelistError::Conflict(current)) => return Ok(changed(current)),
                Err(whitelist::WhitelistError::Invalid) => {
                    return Ok(invalid("the whitelist is invalid".to_owned()));
                }
                Err(whitelist::WhitelistError::Db(error)) => return Err(error.into()),
            }
            "the spawn whitelist was updated"
        }
        SettingsProposal::Preset {
            preset_id, after, ..
        } => {
            let update = presets::update_in_tx(
                conn,
                owner,
                preset_id,
                PresetPatch {
                    title: None,
                    description: None,
                    text: Some(after),
                    base_revision: base,
                },
                presets::Actor::Agent {
                    conversation_id: parent,
                },
                correlation,
                PresetPurpose::Instructions,
            )
            .await;
            match update {
                Ok(_) => {}
                Err(presets::PresetError::RevisionConflict { .. }) => {
                    return Ok(Resolution {
                        state: RequestState::SettingChanged,
                        reason: "setting_changed",
                        text: outcome_text(
                            request,
                            "not applied",
                            "The preset changed while the card was open. Read it again.",
                        ),
                    });
                }
                Err(error) => {
                    return Ok(Resolution {
                        state: RequestState::DecisionNotApplied,
                        reason: "invalid_value",
                        text: outcome_text(request, "not applied", &error.to_string()),
                    });
                }
            }
            "the instruction preset was updated"
        }
        SettingsProposal::ProviderBilling(change) => {
            return apply_owner_setting(
                conn,
                owner,
                parent,
                limits,
                cloud_configured,
                config,
                registry,
                owner_settings::SettingId::ProviderBilling,
                change,
                request,
                correlation,
            )
            .await;
        }
        SettingsProposal::LimitDisplay(change) => {
            return apply_owner_setting(
                conn,
                owner,
                parent,
                limits,
                cloud_configured,
                config,
                registry,
                owner_settings::SettingId::LimitDisplay,
                change,
                request,
                correlation,
            )
            .await;
        }
        SettingsProposal::LimitThresholds(change) => {
            return apply_owner_setting(
                conn,
                owner,
                parent,
                limits,
                cloud_configured,
                config,
                registry,
                owner_settings::SettingId::LimitThresholds,
                change,
                request,
                correlation,
            )
            .await;
        }
        SettingsProposal::OwnerReserve(change) => {
            return apply_owner_setting(
                conn,
                owner,
                parent,
                limits,
                cloud_configured,
                config,
                registry,
                owner_settings::SettingId::OwnerReserve,
                change,
                request,
                correlation,
            )
            .await;
        }
        SettingsProposal::Hibernate(change) => {
            return apply_owner_setting(
                conn,
                owner,
                parent,
                limits,
                cloud_configured,
                config,
                registry,
                owner_settings::SettingId::Hibernate,
                change,
                request,
                correlation,
            )
            .await;
        }
        SettingsProposal::PromptSuggestions(change) => {
            return apply_owner_setting(
                conn,
                owner,
                parent,
                limits,
                cloud_configured,
                config,
                registry,
                owner_settings::SettingId::PromptSuggestions,
                change,
                request,
                correlation,
            )
            .await;
        }
        SettingsProposal::AgentReminders(change) => {
            return apply_owner_setting(
                conn,
                owner,
                parent,
                limits,
                cloud_configured,
                config,
                registry,
                owner_settings::SettingId::AgentReminders,
                change,
                request,
                correlation,
            )
            .await;
        }
        SettingsProposal::ClaudeAutoMemory(change) => {
            return apply_owner_setting(
                conn,
                owner,
                parent,
                limits,
                cloud_configured,
                config,
                registry,
                owner_settings::SettingId::ClaudeAutoMemory,
                change,
                request,
                correlation,
            )
            .await;
        }
        SettingsProposal::DictationTerms(change) => {
            return apply_owner_setting(
                conn,
                owner,
                parent,
                limits,
                cloud_configured,
                config,
                registry,
                owner_settings::SettingId::DictationTerms,
                change,
                request,
                correlation,
            )
            .await;
        }
        SettingsProposal::Snippet(change) => {
            return apply_owner_setting(
                conn,
                owner,
                parent,
                limits,
                cloud_configured,
                config,
                registry,
                owner_settings::SettingId::Snippet,
                change,
                request,
                correlation,
            )
            .await;
        }
        SettingsProposal::Schedule(change) => {
            return apply_owner_setting(
                conn,
                owner,
                parent,
                limits,
                cloud_configured,
                config,
                registry,
                owner_settings::SettingId::Schedule,
                change,
                request,
                correlation,
            )
            .await;
        }
        SettingsProposal::CloudBudget(change) => {
            return apply_owner_setting(
                conn,
                owner,
                parent,
                limits,
                cloud_configured,
                config,
                registry,
                owner_settings::SettingId::CloudBudget,
                change,
                request,
                correlation,
            )
            .await;
        }
        SettingsProposal::OpencodeCatalog {
            machine_id, after, ..
        } => {
            // Тот же замок строки машины, что у проверки ревизии параллельного решения.
            let owned: Option<Uuid> = sqlx::query_scalar(
                "select id from machines where id=$1 and owner_id=$2 for update",
            )
            .bind(machine_id)
            .bind(owner)
            .fetch_optional(&mut *conn)
            .await?;
            if owned.is_none() {
                return Ok(invalid("the machine no longer exists".to_owned()));
            }
            let current = opencode_catalog::revision(
                opencode_catalog::load(conn, machine_id).await?.as_ref(),
            );
            if current != base {
                return Ok(changed(current));
            }
            let after = match after.map(OpenCodeSetting::canonical).transpose() {
                Ok(after) => after,
                Err(field) => return Ok(invalid(format!("opencode_catalog_invalid: {field}"))),
            };
            opencode_catalog::save(conn, machine_id, after.as_ref()).await?;
            "the OpenCode models of the machine were updated"
        }
        SettingsProposal::CloudBlock(change) => {
            return apply_owner_setting(
                conn,
                owner,
                parent,
                limits,
                cloud_configured,
                config,
                registry,
                owner_settings::SettingId::CloudBlock,
                change,
                request,
                correlation,
            )
            .await;
        }
    };
    Ok(Resolution {
        state: RequestState::DecisionApplied,
        reason: "allowed",
        text: outcome_text(request, "allowed", applied),
    })
}

/// Общий исход простой настройки: применение, устаревшая ревизия или отказ проверки.
#[allow(clippy::too_many_arguments)]
async fn apply_owner_setting(
    conn: &mut PgConnection,
    owner: Uuid,
    parent: Uuid,
    limits: &crate::config::LimitsConfig,
    cloud_configured: bool,
    config: &SessionToolsConfig,
    registry: Option<&crate::session::Registry>,
    id: owner_settings::SettingId,
    change: owner_settings::SettingChange,
    request: Uuid,
    correlation: Uuid,
) -> Result<Resolution, SubmitError> {
    let base = change.base_revision;
    Ok(
        match owner_settings::apply(
            conn,
            owner,
            limits,
            parent,
            cloud_configured,
            id,
            &change,
            request,
            correlation,
            config,
            registry,
        )
        .await?
        {
            owner_settings::Applied::Done => Resolution {
                state: RequestState::DecisionApplied,
                reason: "allowed",
                text: outcome_text(
                    request,
                    "allowed",
                    &format!("the {} setting was updated", id.as_str()),
                ),
            },
            owner_settings::Applied::SettingChanged { current } => Resolution {
                state: RequestState::SettingChanged,
                reason: "setting_changed",
                text: outcome_text(
                    request,
                    "not applied",
                    &format!(
                        "The setting changed while the card was open (base revision {base}, current {current}). Read it again and propose the change again."
                    ),
                ),
            },
            owner_settings::Applied::Invalid(message) => Resolution {
                state: RequestState::DecisionNotApplied,
                reason: "invalid_value",
                text: outcome_text(request, "not applied", &message),
            },
        },
    )
}

/// Только ожидаемое состояние закрывается: открытый запрос ждёт своего срока.
async fn close_request_in_tx(
    conn: &mut PgConnection,
    parent: Uuid,
    request: Uuid,
    expected: RequestState,
    next: RequestState,
    reason: &str,
    correlation: Uuid,
) -> Result<bool, sqlx::Error> {
    send::lock_queue(conn, parent).await?;
    let row: Option<(RequestState, Uuid)> = sqlx::query_as(
        "select state,execution_id from requests where id=$1 and conversation_id=$2 for update",
    )
    .bind(request)
    .bind(parent)
    .fetch_optional(&mut *conn)
    .await?;
    let Some((state, execution_id)) = row.filter(|(state, _)| *state == expected) else {
        return Ok(false);
    };
    let _ = state;
    sqlx::query("update requests set state=$2,updated_at=clock_timestamp() where id=$1")
        .bind(request)
        .bind(next.as_str())
        .execute(&mut *conn)
        .await?;
    events::append(
        conn,
        NewEvent {
            scope: Scope::Conversation { id: parent },
            kind: "request_closed",
            conversation_id: Some(parent),
            execution_id: Some(execution_id),
            payload: json!({"request_id": request, "reason": reason}),
            correlation_id: correlation,
        },
    )
    .await?;
    Ok(true)
}

/// Корзина закрывает предложения разговора под уже взятой блокировкой очереди:
/// сообщение агенту не нужно — его сессию удалили вместе с карточкой.
pub(crate) async fn on_conversation_trashed_in_tx(
    conn: &mut PgConnection,
    conversation: Uuid,
    correlation: Uuid,
) -> Result<(), sqlx::Error> {
    let rows: Vec<(Uuid, Uuid)> = sqlx::query_as(
        "select id,execution_id from requests where conversation_id=$1
          and kind in ('settings_change','cloud_window','release_change') and state in ('open','decision_saved') for update",
    )
    .bind(conversation)
    .fetch_all(&mut *conn)
    .await?;
    for (id, execution_id) in rows {
        sqlx::query(
            "update requests set state='closed_without_decision',updated_at=clock_timestamp()
              where id=$1",
        )
        .bind(id)
        .execute(&mut *conn)
        .await?;
        events::append(
            conn,
            NewEvent {
                scope: Scope::Conversation { id: conversation },
                kind: "request_closed",
                conversation_id: Some(conversation),
                execution_id: Some(execution_id),
                payload: json!({"request_id": id, "reason": "conversation_trashed"}),
                correlation_id: correlation,
            },
        )
        .await?;
    }
    Ok(())
}

/// Решение владельца: применить с проверкой ревизии или закрыть отказом, затем уведомить.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn run_job(
    conn: &mut PgConnection,
    job: &ClaimedJob,
    parent: Uuid,
    now: DateTime<Utc>,
    correlation: Uuid,
    limits: &crate::config::LimitsConfig,
    cloud_configured: bool,
    config: Option<&SessionToolsConfig>,
    registry: Option<&crate::session::Registry>,
) -> Result<JobOutcome, SubmitError> {
    let fallback = SessionToolsConfig::default();
    let config = config.unwrap_or(&fallback);
    let Ok(ChangeJob { request_id }) = serde_json::from_value(job.payload.clone()) else {
        return Ok(JobOutcome::Cancelled("invalid_payload"));
    };
    crate::conversations::lock_owner(conn, job.owner_id).await?;
    let reserve_change: bool = sqlx::query_scalar(
        "select exists(
            select 1 from requests
             where id=$1 and conversation_id=$2 and kind='settings_change'
               and state='decision_saved'
               and request_payload->>'setting'='owner_reserve')",
    )
    .bind(request_id)
    .bind(parent)
    .fetch_one(&mut *conn)
    .await?;
    if reserve_change {
        // Строки пар резерва и per-pair advisory раньше очереди: решение владельца
        // о резерве не ждёт их под ней и не пропускает первое наблюдение.
        crate::crunch::prelock_owner_reserve_providers_in_tx(conn, job.owner_id).await?;
    }
    // Тот же порядок, что у HTTP-решения: очередь, затем строка запроса.
    send::lock_queue(conn, parent).await?;
    let row: Option<(RequestState, Value, Option<Value>)> = sqlx::query_as(
        "select state,request_payload,decision_payload from requests
          where id=$1 and conversation_id=$2 and kind='settings_change' for update",
    )
    .bind(request_id)
    .bind(parent)
    .fetch_optional(&mut *conn)
    .await?;
    let Some((RequestState::DecisionSaved, payload, decision)) = row else {
        return Ok(JobOutcome::Done(json!({"skipped": true})));
    };
    let trashed: bool =
        sqlx::query_scalar("select trashed_at is not null from conversations where id=$1")
            .bind(parent)
            .fetch_one(&mut *conn)
            .await?;
    if trashed {
        return Ok(JobOutcome::Done(json!({"skipped": true})));
    }
    let Ok(proposal) = serde_json::from_value::<SettingsProposal>(payload) else {
        return Ok(JobOutcome::Cancelled("invalid_payload"));
    };
    let resolution = match decision
        .and_then(|value| serde_json::from_value::<DecisionPayload>(value).ok())
    {
        Some(DecisionPayload::Permission {
            behavior: PermissionBehavior::Deny,
            message,
        }) => {
            let remark = message
                .filter(|text| !text.trim().is_empty())
                .map_or(String::new(), |text| format!(" The owner said: {text}"));
            Resolution {
                state: RequestState::Declined,
                reason: "declined",
                text: format!(
                    "[canterlot] The owner declined your settings_change request {request_id}. Nothing was changed.{remark}"
                ),
            }
        }
        Some(DecisionPayload::Permission {
            behavior: PermissionBehavior::Allow,
            ..
        }) => match apply(
            conn,
            job.owner_id,
            parent,
            request_id,
            proposal,
            correlation,
            limits,
            cloud_configured,
            config,
            registry,
        )
        .await
        {
            Ok(resolution) => resolution,
            Err(SubmitError::Db(sqlx::Error::Protocol(message)))
                if message.as_str() == crate::limit_settings::RESERVE_LOCK_BUSY =>
            {
                // Настройка откатилась внутри savepoint, запрос остался decision_saved.
                return Ok(JobOutcome::Retry {
                    at: now,
                    poll: false,
                });
            }
            Err(error) => return Err(error),
        },
        _ => Resolution {
            state: RequestState::DecisionNotApplied,
            reason: "invalid_payload",
            text: outcome_text(request_id, "not applied", "The decision was malformed."),
        },
    };
    close_request_in_tx(
        conn,
        parent,
        request_id,
        RequestState::DecisionSaved,
        resolution.state,
        resolution.reason,
        correlation,
    )
    .await?;
    subs::insert_job(
        conn,
        job.owner_id,
        parent,
        now,
        &note_job(request_id, &resolution),
    )
    .await?;
    Ok(JobOutcome::Done(
        json!({"request_id": request_id, "outcome": resolution.reason}),
    ))
}

/// Срок карточки истёк: решение не пришло, настройка не тронута.
pub(crate) async fn expire_job(
    conn: &mut PgConnection,
    job: &ClaimedJob,
    parent: Uuid,
    correlation: Uuid,
) -> Result<JobOutcome, SubmitError> {
    let Ok(ChangeJob { request_id }) = serde_json::from_value(job.payload.clone()) else {
        return Ok(JobOutcome::Cancelled("invalid_payload"));
    };
    crate::conversations::lock_owner(conn, job.owner_id).await?;
    if !close_request_in_tx(
        conn,
        parent,
        request_id,
        RequestState::Open,
        RequestState::Expired,
        "expired",
        correlation,
    )
    .await?
    {
        return Ok(JobOutcome::Done(json!({"skipped": true})));
    }
    let resolution = Resolution {
        state: RequestState::Expired,
        reason: "expired",
        text: outcome_text(
            request_id,
            "expired",
            "The 24-hour deadline passed without an owner decision; nothing was changed.",
        ),
    };
    subs::insert_job(
        conn,
        job.owner_id,
        parent,
        Utc::now(),
        &note_job(request_id, &resolution),
    )
    .await?;
    Ok(JobOutcome::Done(
        json!({"request_id": request_id, "outcome": "expired"}),
    ))
}

/// Задание исчерпало попытки: карточку нельзя оставлять в `decision_saved`.
pub(crate) async fn abandon_in_tx(
    conn: &mut PgConnection,
    conversation: Uuid,
    payload: &Value,
    correlation: Uuid,
) -> Result<(), sqlx::Error> {
    let Ok(ChangeJob { request_id }) = serde_json::from_value(payload.clone()) else {
        return Ok(());
    };
    let owner: Uuid = sqlx::query_scalar("select owner_id from conversations where id=$1")
        .bind(conversation)
        .fetch_one(&mut *conn)
        .await?;
    let outcome = if close_request_in_tx(
        conn,
        conversation,
        request_id,
        RequestState::DecisionSaved,
        RequestState::DecisionNotApplied,
        "job_failed",
        correlation,
    )
    .await?
    {
        "not applied"
    } else if close_request_in_tx(
        conn,
        conversation,
        request_id,
        RequestState::Open,
        RequestState::Expired,
        "expired",
        correlation,
    )
    .await?
    {
        "expired"
    } else {
        return Ok(());
    };
    let resolution = Resolution {
        state: RequestState::DecisionNotApplied,
        reason: "job_failed",
        text: outcome_text(request_id, outcome, "The hub could not finish the change."),
    };
    subs::insert_job(
        conn,
        owner,
        conversation,
        Utc::now(),
        &note_job(request_id, &resolution),
    )
    .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::str::FromStr;

    use super::*;

    #[test]
    fn proposal_kind_and_revision_round_trip() {
        let proposal = SettingsProposal::Routing {
            before: None,
            after: Some(routing::Policy::default()),
            reason: "reason".into(),
            base_revision: 4,
        };
        let json = serde_json::to_value(&proposal).unwrap();
        assert_eq!(json["setting"], "routing");
        let back: SettingsProposal = serde_json::from_value(json).unwrap();
        assert_eq!(back, proposal);
        assert_eq!(back.base_revision(), 4);
    }

    #[test]
    fn request_kind_and_states_round_trip() {
        assert_eq!(RequestKind::SettingsChange.as_str(), "settings_change");
        assert_eq!(
            RequestKind::from_str("settings_change").unwrap(),
            RequestKind::SettingsChange
        );
        for state in [
            RequestState::SettingChanged,
            RequestState::Declined,
            RequestState::Expired,
        ] {
            assert_eq!(RequestState::from_str(state.as_str()).unwrap(), state);
        }
    }
}
