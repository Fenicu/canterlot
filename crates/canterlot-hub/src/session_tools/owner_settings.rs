//! Настройки владельца, которые агент может прочитать и предложить изменить карточкой.
//!
//! Чтение и запись идут теми же функциями, что и у экранов PWA: новый вид настройки — это
//! только ещё одна ветка `SettingId`, проверка формы `canonical` и запись `write`. Значение
//! в карточке и в ответе `settings.read` — JSON-объект ровно той формы, которую принимает
//! `settings.propose` в `after`.

use std::collections::{BTreeMap, HashMap};
use std::sync::{LazyLock, Mutex};

use chrono::{DateTime, TimeDelta, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use sqlx::PgConnection;
use uuid::Uuid;

use super::{
    Caller, ToolContext, ToolError, ToolErrorCode, access, parse_arguments, settings_evidence,
    settings_evidence::EvidenceBinding,
};

pub(crate) mod go_conversion;
pub(crate) mod go_legacy_conversion;
pub(crate) mod go_native_pair;
pub(crate) mod go_permissions;
mod go_profiles;
pub(crate) mod go_registration;

use crate::{
    billing,
    cloud::{budget, windows},
    config::{LimitsConfig, SessionToolsConfig},
    dictation::{
        dictionary::{self, TermError, TermsBody},
        terms,
    },
    hibernate::{self, HibernateSettings},
    limit_display::{self, LimitDisplay, LimitDisplayUpdate},
    limit_settings,
    memory::auto_memory::{self, ClaudeAutoMemorySettings},
    message_snippets::{self, MessageSnippetError, NewSnippet, SnippetPatch},
    prompt_suggestions::{self, PromptSuggestionSettings},
    reminders::{self, AgentReminderSettings},
    schedules::{
        self,
        agent::{AgentScheduleContext, ScheduleValue},
    },
};

/// Предел уменьшения резерва владельца в одном предложении, процентные пункты.
pub const RESERVE_MAX_DECREASE: u16 = 5;
/// Предел бюджета: клиент PWA хранит копейки числом JavaScript и не должен терять точность.
pub const MAX_BUDGET_KOPECKS: i64 = 9_007_199_254_740_991;
/// Ревизия для значений без колонки: 53 бита безопасны для JavaScript.
const JS_SAFE_REVISION: i64 = (1 << 53) - 1;

/// Вид настройки в инструментах агента; строка — дискриминант `SettingsProposal`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SettingId {
    ProviderBilling,
    LimitDisplay,
    LimitThresholds,
    OwnerReserve,
    Hibernate,
    PromptSuggestions,
    AgentReminders,
    ClaudeAutoMemory,
    DictationTerms,
    Snippet,
    Schedule,
    CloudBudget,
    CloudBlock,
}

impl SettingId {
    pub const ALL: [Self; 13] = [
        Self::ProviderBilling,
        Self::LimitDisplay,
        Self::LimitThresholds,
        Self::OwnerReserve,
        Self::Hibernate,
        Self::PromptSuggestions,
        Self::AgentReminders,
        Self::ClaudeAutoMemory,
        Self::DictationTerms,
        Self::Snippet,
        Self::Schedule,
        Self::CloudBudget,
        Self::CloudBlock,
    ];

    pub fn parse(text: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|id| id.as_str() == text)
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::ProviderBilling => "provider_billing",
            Self::LimitDisplay => "limit_display",
            Self::LimitThresholds => "limit_thresholds",
            Self::OwnerReserve => "owner_reserve",
            Self::Hibernate => "hibernate",
            Self::PromptSuggestions => "prompt_suggestions",
            Self::AgentReminders => "agent_reminders",
            Self::ClaudeAutoMemory => "claude_auto_memory",
            Self::DictationTerms => "dictation_terms",
            Self::Snippet => "snippet",
            Self::Schedule => "schedule",
            Self::CloudBudget => "cloud_budget",
            Self::CloudBlock => "cloud_block",
        }
    }

    /// Название для карточки и пуша — то же, что на экране настроек PWA.
    pub fn title(self) -> &'static str {
        match self {
            Self::ProviderBilling => "Оплата подписок",
            Self::LimitDisplay => "Главный экран",
            Self::LimitThresholds => "Пороги предупреждений",
            Self::OwnerReserve => "Резерв владельца",
            Self::Hibernate => "Усыпление сессий",
            Self::PromptSuggestions => "Подсказки следующего сообщения",
            Self::AgentReminders => "Напоминания агентам",
            Self::ClaudeAutoMemory => "Встроенная память Claude",
            Self::DictationTerms => "Словарь диктовки",
            Self::Snippet => "Заготовка сообщения",
            Self::Schedule => "Расписание",
            Self::CloudBudget => "Облачный бюджет",
            Self::CloudBlock => "Блок облака",
        }
    }
}

/// Русское название по строке из payload карточки; `None` — неизвестный будущий вид.
pub fn title_of(setting: &str) -> Option<&'static str> {
    // У каталога OpenCode и нативной пары Go свои ветки: в `SettingId` их нет.
    if setting == "opencode_catalog" {
        return Some("Модели OpenCode");
    }
    if setting == go_native_pair::SETTING_ID {
        return Some("Связка профиля Go");
    }
    if setting == go_permissions::SETTING_ID {
        return Some(go_permissions::TITLE);
    }
    if setting == go_conversion::SETTING_ID {
        return Some(go_conversion::TITLE);
    }
    if setting == go_registration::SETTING_ID {
        return Some(go_registration::TITLE);
    }
    if setting == go_legacy_conversion::SETTING_ID {
        return Some(go_legacy_conversion::TITLE);
    }
    SettingId::parse(setting).map(SettingId::title)
}

/// Полное изменение одной настройки: «до», «после», причина и ревизия, к которой относится «до».
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SettingChange {
    pub before: Value,
    pub after: Value,
    pub reason: String,
    pub base_revision: i64,
    /// Только для `snippet`: правка существующей заготовки.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub snippet_id: Option<Uuid>,
    /// Только для `schedule`: правка существующего расписания.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub schedule_id: Option<Uuid>,
}

/// Действующее значение и его ревизия. Для новой заготовки — `null` и `0`.
#[derive(Clone, Debug)]
pub struct Current {
    pub value: Value,
    pub revision: i64,
}

/// Итог записи в транзакции применения карточки.
pub enum Applied {
    Done,
    /// Владелец изменил настройку, пока карточка ждала решения.
    SettingChanged {
        current: i64,
    },
    Expired,
    Invalid(String),
}

fn encoded(value: &Value) -> Vec<u8> {
    serde_json::to_vec(value).expect("a settings value is JSON")
}

/// Ревизия значения без колонки в базе: первые 8 байт SHA-256 от его JSON.
pub fn revision_of(value: &Value) -> i64 {
    let digest = Sha256::digest(encoded(value));
    let mut head = [0_u8; 8];
    head.copy_from_slice(&digest[..8]);
    i64::from_be_bytes(head)
}

/// Ревизия значения, которую клиент JavaScript не округлит.
pub fn js_safe_revision(value: &Value) -> i64 {
    revision_of(value) & JS_SAFE_REVISION
}

fn with_revision(value: Value) -> Current {
    Current {
        revision: revision_of(&value),
        value,
    }
}

fn json(value: impl Serialize) -> Value {
    serde_json::to_value(value).expect("a settings value is JSON")
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ThresholdValue {
    warn_remaining_pct: u16,
    danger_remaining_pct: u16,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ReserveValue {
    reserve_remaining_pct: u16,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct SnippetValue {
    title: String,
    body: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct CloudBudgetValue {
    monthly_budget_kopecks: i64,
    auto_mode: bool,
    /// Заполняет хаб для карточки: расход текущего месяца.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    spent_kopecks: Option<i64>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct CloudBlockValue {
    code: String,
    #[serde(with = "crate::activity::time")]
    at: chrono::DateTime<Utc>,
}

fn term_error(error: TermError) -> String {
    match error {
        TermError::TooMany => "at most 200 pairs".to_owned(),
        TermError::Empty => "pattern and replacement must not be empty".to_owned(),
        TermError::TooLong => "pattern and replacement are limited to 100 characters".to_owned(),
        TermError::Duplicate => "duplicate pattern".to_owned(),
    }
}

fn snippet_error(error: &MessageSnippetError) -> String {
    match error {
        MessageSnippetError::NotFound => "snippet_not_found".to_owned(),
        MessageSnippetError::TitleTaken => "another snippet already has this title".to_owned(),
        MessageSnippetError::LimitReached => "the owner already has 100 snippets".to_owned(),
        MessageSnippetError::Invalid { field } => format!("invalid field {field}"),
        MessageSnippetError::RevisionConflict { .. } => "the snippet changed".to_owned(),
        MessageSnippetError::IdempotencyConflict | MessageSnippetError::Db(_) => {
            "the snippet could not be saved".to_owned()
        }
    }
}

fn looks_like_secret(what: &str) -> String {
    format!(
        "{what}: looks_like_secret; ask the owner for secrets with secret_request instead of putting them in a setting"
    )
}

/// Проверка предложенного значения теми же функциями, что у экранов PWA. Возвращает
/// значение в той форме, которая ляжет в карточку и будет записана.
pub fn canonical(id: SettingId, after: &Value) -> Result<Value, String> {
    match id {
        SettingId::ProviderBilling => {
            let days: BTreeMap<String, Option<u8>> = serde_json::from_value(after.clone())
                .map_err(|error| {
                    format!("provider_billing: expected an object of provider → day 1..31 or null: {error}")
                })?;
            for (provider, day) in &days {
                if !billing::valid(provider, day.map(i32::from)) {
                    return Err(format!(
                        "provider_billing: unknown provider '{provider}' or a day outside 1..31"
                    ));
                }
            }
            for (provider, _) in billing::PROVIDERS {
                if !days.contains_key(provider) {
                    return Err(format!(
                        "provider_billing: after must list every provider; '{provider}' is missing"
                    ));
                }
            }
            Ok(json(days))
        }
        SettingId::LimitDisplay => {
            if after.get("names").is_none() {
                return Err(
                    "limit_display: after must include names; use {} to hide all own names"
                        .to_owned(),
                );
            }
            let display: LimitDisplay = serde_json::from_value(after.clone()).map_err(|error| {
                format!("limit_display: expected the full display settings: {error}")
            })?;
            let update = LimitDisplayUpdate {
                view: display.view,
                order: display.order,
                hidden: display.hidden,
                notes: display.notes,
                names: Some(display.names),
            };
            if let Some(field) = update.invalid_field() {
                return Err(format!("limit_display: invalid field {field}"));
            }
            let normalised = LimitDisplay {
                view: update.view,
                order: update.order,
                hidden: update.hidden,
                notes: update.notes,
                names: update.names.unwrap_or_default(),
            }
            .normalised();
            Ok(json(normalised))
        }
        SettingId::LimitThresholds => {
            let value: ThresholdValue = serde_json::from_value(after.clone()).map_err(|error| {
                format!(
                    "limit_thresholds: expected warn_remaining_pct and danger_remaining_pct: {error}"
                )
            })?;
            if !limit_settings::thresholds_valid(
                value.warn_remaining_pct,
                value.danger_remaining_pct,
            ) {
                return Err(
                    "limit_thresholds: each threshold is 0..99 and the red one is not above the yellow one"
                        .to_owned(),
                );
            }
            Ok(json(value))
        }
        SettingId::OwnerReserve => {
            let value: ReserveValue = serde_json::from_value(after.clone()).map_err(|error| {
                format!("owner_reserve: expected reserve_remaining_pct: {error}")
            })?;
            if !limit_settings::reserve_valid(value.reserve_remaining_pct) {
                return Err("owner_reserve: reserve_remaining_pct is 0..99".to_owned());
            }
            Ok(json(value))
        }
        SettingId::Hibernate => {
            if after.get("idle_minutes").is_none() {
                return Err(
                    "hibernate: after must include idle_minutes; null turns hibernation off"
                        .to_owned(),
                );
            }
            let value: HibernateSettings = serde_json::from_value(after.clone())
                .map_err(|error| format!("hibernate: expected idle_minutes: {error}"))?;
            if !hibernate::offered(value.idle_minutes) {
                return Err(
                    "hibernate: idle_minutes must be null, 15, 30, 60, 120 or 240".to_owned(),
                );
            }
            Ok(json(value))
        }
        SettingId::PromptSuggestions => {
            let value: PromptSuggestionSettings = serde_json::from_value(after.clone())
                .map_err(|error| format!("prompt_suggestions: expected enabled: {error}"))?;
            Ok(json(value))
        }
        SettingId::AgentReminders => {
            let value: AgentReminderSettings =
                serde_json::from_value(after.clone()).map_err(|error| {
                    format!("agent_reminders: expected plan_enabled and todo_enabled: {error}")
                })?;
            Ok(json(value))
        }
        SettingId::ClaudeAutoMemory => {
            let value: ClaudeAutoMemorySettings =
                serde_json::from_value(after.clone()).map_err(|error| {
                    format!("claude_auto_memory: expected claude_auto_memory on or off: {error}")
                })?;
            Ok(json(value))
        }
        SettingId::DictationTerms => {
            let body: TermsBody = serde_json::from_value(after.clone())
                .map_err(|error| format!("dictation_terms: expected terms: {error}"))?;
            let stored = dictionary::validate(body.terms)
                .map_err(|error| format!("dictation_terms: {}", term_error(error)))?;
            for term in &stored {
                if crate::memory::secrets::scan(&term.pattern).is_some()
                    || crate::memory::secrets::scan(&term.replacement).is_some()
                {
                    return Err(looks_like_secret("dictation_terms"));
                }
            }
            Ok(json(TermsBody { terms: stored }))
        }
        SettingId::Snippet => {
            let value: SnippetValue = serde_json::from_value(after.clone())
                .map_err(|error| format!("snippet: expected title and body: {error}"))?;
            message_snippets::validate_fields(&value.title, &value.body)
                .map_err(|error| format!("snippet: {}", snippet_error(&error)))?;
            if crate::memory::secrets::scan(&value.title).is_some()
                || crate::memory::secrets::scan(&value.body).is_some()
            {
                return Err(looks_like_secret("snippet"));
            }
            Ok(json(value))
        }
        SettingId::Schedule => {
            let value: ScheduleValue = serde_json::from_value(after.clone())
                .map_err(|error| format!("schedule: expected the full schedule value: {error}"))?;
            value
                .create_go_intent()
                .map_err(|error| format!("schedule: {error}"))?;
            Ok(json(value))
        }
        SettingId::CloudBudget => {
            let value: CloudBudgetValue =
                serde_json::from_value(after.clone()).map_err(|error| {
                    format!("cloud_budget: expected monthly_budget_kopecks and auto_mode: {error}")
                })?;
            if value.monthly_budget_kopecks < 0 {
                return Err("cloud_budget: monthly_budget_kopecks must not be negative".to_owned());
            }
            if value.monthly_budget_kopecks > MAX_BUDGET_KOPECKS {
                return Err(format!(
                    "cloud_budget: monthly_budget_kopecks must not exceed {MAX_BUDGET_KOPECKS}"
                ));
            }
            Ok(json(value))
        }
        SettingId::CloudBlock => {
            if !after.is_null() {
                return Err(
                    "cloud_block: the only proposal is null, which clears the provider block"
                        .to_owned(),
                );
            }
            Ok(Value::Null)
        }
    }
}

/// Действующее значение настройки; для новой заготовки или расписания — `null` и ревизия `0`.
pub async fn current(
    conn: &mut PgConnection,
    owner: Uuid,
    config: &LimitsConfig,
    id: SettingId,
    snippet_id: Option<Uuid>,
    schedule_id: Option<Uuid>,
    domain: Option<&str>,
) -> Result<Current, sqlx::Error> {
    Ok(match id {
        SettingId::ProviderBilling => {
            let view = billing::view(&mut *conn, owner, Utc::now()).await?;
            let days: BTreeMap<String, Option<u8>> = view
                .providers
                .into_iter()
                .map(|provider| (provider.provider, provider.pay_day))
                .collect();
            with_revision(json(days))
        }
        SettingId::LimitDisplay => {
            with_revision(json(limit_display::view(&mut *conn, owner).await?))
        }
        SettingId::LimitThresholds => {
            let settings = limit_settings::effective(&mut *conn, owner, config).await?;
            with_revision(json(ThresholdValue {
                warn_remaining_pct: settings.warn_remaining_pct,
                danger_remaining_pct: settings.danger_remaining_pct,
            }))
        }
        SettingId::OwnerReserve => {
            let settings = limit_settings::effective(&mut *conn, owner, config).await?;
            with_revision(json(ReserveValue {
                reserve_remaining_pct: settings.reserve_remaining_pct,
            }))
        }
        SettingId::Hibernate => with_revision(json(hibernate::settings(&mut *conn, owner).await?)),
        SettingId::PromptSuggestions => {
            with_revision(json(prompt_suggestions::settings(&mut *conn, owner).await?))
        }
        SettingId::AgentReminders => {
            with_revision(json(reminders::settings(&mut *conn, owner).await?))
        }
        SettingId::ClaudeAutoMemory => {
            with_revision(json(auto_memory::settings(&mut *conn, owner).await?))
        }
        SettingId::DictationTerms => {
            let terms = terms::load(&mut *conn, owner).await?;
            with_revision(json(TermsBody { terms }))
        }
        SettingId::Snippet => match snippet_id {
            None => Current {
                value: Value::Null,
                revision: 0,
            },
            Some(snippet_id) => {
                let snippet = message_snippets::get(&mut *conn, owner, snippet_id)
                    .await
                    .map_err(snippet_db)?;
                Current {
                    value: json(SnippetValue {
                        title: snippet.title,
                        body: snippet.body,
                    }),
                    revision: snippet.revision,
                }
            }
        },
        SettingId::Schedule => match schedule_id {
            None => Current {
                value: Value::Null,
                revision: 0,
            },
            Some(schedule_id) => {
                let schedule = schedules::get_scoped(&mut *conn, owner, schedule_id, domain)
                    .await?
                    .ok_or(sqlx::Error::RowNotFound)?;
                let value =
                    ScheduleValue::from_schedule(&mut *conn, owner, &schedule, Utc::now()).await?;
                Current {
                    value: json(value),
                    revision: schedule.revision,
                }
            }
        },
        SettingId::CloudBudget => {
            let value = budget::settings_value(&mut *conn).await?;
            Current {
                value: json(CloudBudgetValue {
                    monthly_budget_kopecks: value.monthly_budget_kopecks,
                    auto_mode: value.auto_mode,
                    spent_kopecks: Some(value.spent_kopecks),
                }),
                revision: value.revision,
            }
        }
        SettingId::CloudBlock => {
            let block = windows::provider_block(&mut *conn).await?;
            let value = block.map_or(Value::Null, |(code, at)| json(CloudBlockValue { code, at }));
            Current {
                revision: js_safe_revision(&value),
                value,
            }
        }
    })
}

fn snippet_db(error: MessageSnippetError) -> sqlx::Error {
    match error {
        MessageSnippetError::Db(error) => error,
        MessageSnippetError::NotFound => sqlx::Error::RowNotFound,
        other => sqlx::Error::InvalidArgument(format!("{other:?}")),
    }
}

/// Строка настройки под замком на время транзакции применения: после неё чтение видит
/// решение владельца, если оно уже зафиксировано.
async fn lock_setting(
    conn: &mut PgConnection,
    owner: Uuid,
    id: SettingId,
) -> Result<(), sqlx::Error> {
    if id == SettingId::PromptSuggestions {
        // PUT настройки подсказок держит один и тот же advisory-замок без строки.
        return prompt_suggestions::lock_for_update(&mut *conn).await;
    }
    let sql = match id {
        SettingId::LimitThresholds | SettingId::OwnerReserve => {
            "select 1 from limit_settings where owner_id=$1 for update"
        }
        SettingId::ProviderBilling => "select 1 from provider_billing where owner_id=$1 for update",
        SettingId::LimitDisplay => "select 1 from limit_display where owner_id=$1 for update",
        SettingId::Hibernate => "select 1 from hibernate_settings where owner_id=$1 for update",
        SettingId::PromptSuggestions => unreachable!("prompt suggestions lock the advisory first"),
        SettingId::AgentReminders => {
            "select 1 from agent_reminder_settings where owner_id=$1 for update"
        }
        SettingId::ClaudeAutoMemory => {
            "select 1 from claude_auto_memory_settings where owner_id=$1 for update"
        }
        // Замена словаря и так берёт строку владельца; берём её до чтения.
        SettingId::DictationTerms => "select id from owners where id=$1 for update",
        SettingId::Snippet => unreachable!("snippets lock their own row in update_in_tx"),
        SettingId::Schedule => unreachable!("schedules lock their row in update_in_tx"),
        SettingId::CloudBudget => unreachable!("cloud budget updates the singleton conditionally"),
        SettingId::CloudBlock => unreachable!("cloud block is cleared by its own branch"),
    };
    sqlx::query(sql).bind(owner).fetch_all(&mut *conn).await?;
    Ok(())
}

fn percents(value: &Value) -> Option<u16> {
    value.as_u64().and_then(|value| u16::try_from(value).ok())
}

/// Уменьшение резерва ограничено: агент не должен разом снять недельную страховку.
pub fn reserve_decrease_allowed(before: u16, after: u16) -> Result<(), String> {
    if after < before && before - after > RESERVE_MAX_DECREASE {
        return Err(format!(
            "owner_reserve: one proposal may lower the reserve by at most {RESERVE_MAX_DECREASE} percentage points; {before} → {after} is {}",
            before - after
        ));
    }
    Ok(())
}

/// Запись значения в транзакции применения. Форма уже проверена `canonical`.
async fn write(
    conn: &mut PgConnection,
    owner: Uuid,
    config: &LimitsConfig,
    id: SettingId,
    after: &Value,
    correlation: Uuid,
) -> Result<(), sqlx::Error> {
    match id {
        SettingId::ProviderBilling => {
            let days: BTreeMap<String, Option<u8>> = serde_json::from_value(after.clone())
                .map_err(|error| sqlx::Error::Decode(Box::new(error)))?;
            for (provider, day) in days {
                billing::replace_in_tx(&mut *conn, owner, &provider, day.map(i32::from)).await?;
            }
        }
        SettingId::LimitDisplay => {
            let display: LimitDisplay = serde_json::from_value(after.clone())
                .map_err(|error| sqlx::Error::Decode(Box::new(error)))?;
            limit_display::replace(
                &mut *conn,
                owner,
                LimitDisplayUpdate {
                    view: display.view,
                    order: display.order,
                    hidden: display.hidden,
                    notes: display.notes,
                    names: Some(display.names),
                },
            )
            .await?;
        }
        SettingId::LimitThresholds => {
            let value: ThresholdValue = serde_json::from_value(after.clone())
                .map_err(|error| sqlx::Error::Decode(Box::new(error)))?;
            let mut settings = limit_settings::effective(&mut *conn, owner, config).await?;
            settings.warn_remaining_pct = value.warn_remaining_pct;
            settings.danger_remaining_pct = value.danger_remaining_pct;
            limit_settings::save_in_tx(&mut *conn, owner, config, Some(settings), correlation)
                .await?;
        }
        SettingId::OwnerReserve => {
            let value: ReserveValue = serde_json::from_value(after.clone())
                .map_err(|error| sqlx::Error::Decode(Box::new(error)))?;
            let mut settings = limit_settings::effective(&mut *conn, owner, config).await?;
            settings.reserve_remaining_pct = value.reserve_remaining_pct;
            limit_settings::save_in_tx(&mut *conn, owner, config, Some(settings), correlation)
                .await?;
        }
        SettingId::Hibernate => {
            let value: HibernateSettings = serde_json::from_value(after.clone())
                .map_err(|error| sqlx::Error::Decode(Box::new(error)))?;
            hibernate::replace_settings_in_tx(&mut *conn, owner, &value).await?;
        }
        SettingId::PromptSuggestions => {
            let value: PromptSuggestionSettings = serde_json::from_value(after.clone())
                .map_err(|error| sqlx::Error::Decode(Box::new(error)))?;
            prompt_suggestions::replace_settings_in_tx(&mut *conn, owner, value, correlation)
                .await?;
        }
        SettingId::AgentReminders => {
            let value: AgentReminderSettings = serde_json::from_value(after.clone())
                .map_err(|error| sqlx::Error::Decode(Box::new(error)))?;
            reminders::replace_settings_in_tx(&mut *conn, owner, value).await?;
        }
        SettingId::ClaudeAutoMemory => {
            let value: ClaudeAutoMemorySettings = serde_json::from_value(after.clone())
                .map_err(|error| sqlx::Error::Decode(Box::new(error)))?;
            auto_memory::replace_settings_in_tx(&mut *conn, owner, value).await?;
        }
        SettingId::DictationTerms => {
            let body: TermsBody = serde_json::from_value(after.clone())
                .map_err(|error| sqlx::Error::Decode(Box::new(error)))?;
            terms::replace(&mut *conn, owner, &body.terms).await?;
        }
        SettingId::Snippet => unreachable!("snippets are written by their own branch"),
        SettingId::Schedule => unreachable!("schedules are written by their own branch"),
        SettingId::CloudBudget => unreachable!("cloud budget is written by its own branch"),
        SettingId::CloudBlock => unreachable!("cloud block is cleared by its own branch"),
    }
    Ok(())
}

fn snippet_invalid(error: MessageSnippetError) -> Applied {
    match error {
        MessageSnippetError::Db(_) => Applied::Invalid("the snippet could not be saved".to_owned()),
        other => Applied::Invalid(format!("snippet: {}", snippet_error(&other))),
    }
}

async fn request_expired_in_tx(
    conn: &mut PgConnection,
    request: Uuid,
) -> Result<bool, sqlx::Error> {
    let expired: bool = sqlx::query_scalar(
        "select coalesce((select expires_at <= clock_timestamp() from requests where id=$1), false)",
    )
    .bind(request)
    .fetch_one(&mut *conn)
    .await?;
    Ok(expired)
}

/// Применение карточки: под замком перечитывает значение, сверяет ревизию и пишет
/// тем же кодом, что экран PWA.
#[allow(clippy::too_many_arguments)]
pub async fn apply(
    conn: &mut PgConnection,
    owner: Uuid,
    config: &LimitsConfig,
    conversation_id: Uuid,
    cloud_configured: bool,
    id: SettingId,
    change: &SettingChange,
    request: Uuid,
    correlation: Uuid,
    session_tools: &SessionToolsConfig,
    registry: Option<&crate::session::Registry>,
) -> Result<Applied, sqlx::Error> {
    let Some(stored_basis) = settings_evidence::load_proposal_basis(&mut *conn, request).await?
    else {
        return Ok(Applied::Invalid(
            "the proposal basis is unavailable; read the setting again".to_owned(),
        ));
    };
    if stored_basis.basis_hash != settings_evidence::hash_json(&stored_basis.basis.0) {
        return Ok(Applied::Invalid(
            "the proposal basis is invalid; read the setting again".to_owned(),
        ));
    }
    let expected_kind = match id {
        SettingId::Snippet => "snippet".to_owned(),
        SettingId::Schedule => "schedule".to_owned(),
        _ => format!("setting:{}", id.as_str()),
    };
    let expected_resource = match id {
        SettingId::Snippet => change.snippet_id,
        SettingId::Schedule => change.schedule_id,
        _ => None,
    };
    if stored_basis.setting_kind != expected_kind || stored_basis.resource_id != expected_resource {
        return Ok(Applied::Invalid(
            "the proposal basis does not match this setting".to_owned(),
        ));
    }
    if id == SettingId::Schedule {
        return apply_schedule(
            &mut *conn,
            owner,
            conversation_id,
            change,
            request,
            correlation,
            session_tools,
            registry,
            &stored_basis,
        )
        .await;
    }
    if id == SettingId::CloudBudget {
        if request_expired_in_tx(&mut *conn, request).await? {
            return Ok(Applied::Expired);
        }
        return apply_cloud_budget(&mut *conn, cloud_configured, change).await;
    }
    if id == SettingId::CloudBlock {
        return apply_cloud_block(&mut *conn, cloud_configured, request, change).await;
    }
    let after = match canonical(id, &change.after) {
        Ok(after) => after,
        Err(message) => return Ok(Applied::Invalid(message)),
    };
    if id == SettingId::Snippet {
        let value: SnippetValue =
            serde_json::from_value(after).map_err(|error| sqlx::Error::Decode(Box::new(error)))?;
        return Ok(match change.snippet_id {
            None => {
                if change.base_revision != 0 {
                    return Ok(Applied::Invalid(
                        "snippet: base_revision must be 0 for a new snippet".to_owned(),
                    ));
                }
                sqlx::query("select id from owners where id=$1 for update")
                    .bind(owner)
                    .fetch_one(&mut *conn)
                    .await?;
                let mut live = json!({"new_object": "snippet"});
                let keys = vec![role_dependency_key(conversation_id)];
                settings_evidence::attach_dependencies(&mut *conn, &mut live, &keys).await?;
                if stored_basis.basis.0 != live
                    || stored_basis.visible_revision != 0
                    || change.base_revision != 0
                {
                    return Ok(Applied::SettingChanged { current: 0 });
                }
                if request_expired_in_tx(&mut *conn, request).await? {
                    return Ok(Applied::Expired);
                }
                match message_snippets::create_in_tx(
                    &mut *conn,
                    owner,
                    NewSnippet {
                        scope: message_snippets::SCOPE_GLOBAL.to_owned(),
                        project_key: String::new(),
                        title: value.title,
                        body: value.body,
                        position: None,
                    },
                    correlation,
                )
                .await
                {
                    Ok(_) => Applied::Done,
                    Err(error) => snippet_invalid(error),
                }
            }
            Some(snippet_id) => {
                let row: Option<(String, String, String, String, i64)> = sqlx::query_as(
                    "select scope,project_key,title,body,revision from message_snippets
                      where owner_id=$1 and id=$2 and deleted_at is null for update",
                )
                .bind(owner)
                .bind(snippet_id)
                .fetch_optional(&mut *conn)
                .await?;
                let Some((scope, project_key, title, body, revision)) = row else {
                    return Ok(Applied::Invalid("snippet_not_found".to_owned()));
                };
                let mut live = json!({
                    "scope": scope,
                    "project_key": project_key,
                    "title": title,
                    "body": body,
                    "revision": revision,
                    "safe": true,
                });
                let keys = vec![
                    role_dependency_key(conversation_id),
                    format!("value:snippet:{snippet_id}"),
                ];
                settings_evidence::attach_dependencies(&mut *conn, &mut live, &keys).await?;
                if stored_basis.basis.0 != live
                    || stored_basis.visible_revision != change.base_revision
                    || revision != change.base_revision
                {
                    return Ok(Applied::SettingChanged { current: revision });
                }
                if request_expired_in_tx(&mut *conn, request).await? {
                    return Ok(Applied::Expired);
                }
                match message_snippets::update_in_tx(
                    &mut *conn,
                    owner,
                    snippet_id,
                    SnippetPatch {
                        title: Some(value.title),
                        body: Some(value.body),
                        position: None,
                        base_revision: change.base_revision,
                    },
                    correlation,
                )
                .await
                {
                    Ok(_) => Applied::Done,
                    Err(MessageSnippetError::RevisionConflict { current }) => {
                        Applied::SettingChanged { current }
                    }
                    Err(error) => snippet_invalid(error),
                }
            }
        });
    }
    if id == SettingId::DictationTerms {
        let raw = current(&mut *conn, owner, config, id, None, None, None).await?;
        let projected = project_dictation(raw.clone());
        let mut live = json!({
            "raw_value": raw.value,
            "raw_revision": raw.revision,
            "hidden": projected.hidden,
        });
        let keys = vec![
            role_dependency_key(conversation_id),
            simple_setting_dependency_key(SettingId::DictationTerms, owner),
        ];
        settings_evidence::attach_dependencies(&mut *conn, &mut live, &keys).await?;
        if stored_basis.basis.0 != live
            || stored_basis.visible_revision != projected.current.revision
            || change.base_revision != projected.current.revision
        {
            return Ok(Applied::SettingChanged {
                current: projected.current.revision,
            });
        }
        if projected.hidden {
            return Ok(Applied::Invalid(
                "this setting can only be changed in the app right now".to_owned(),
            ));
        }
    }
    lock_setting(&mut *conn, owner, id).await?;
    let current = current(&mut *conn, owner, config, id, None, None, None).await?;
    if current.revision != change.base_revision {
        return Ok(Applied::SettingChanged {
            current: current.revision,
        });
    }
    if id == SettingId::DictationTerms {
        let projected = project_dictation(current.clone());
        let mut live = json!({
            "raw_value": &current.value,
            "raw_revision": current.revision,
            "hidden": projected.hidden,
        });
        let keys = vec![
            role_dependency_key(conversation_id),
            simple_setting_dependency_key(SettingId::DictationTerms, owner),
        ];
        settings_evidence::attach_dependencies(&mut *conn, &mut live, &keys).await?;
        if stored_basis.basis.0 != live
            || stored_basis.visible_revision != projected.current.revision
            || change.base_revision != projected.current.revision
        {
            return Ok(Applied::SettingChanged {
                current: projected.current.revision,
            });
        }
        if projected.hidden {
            return Ok(Applied::Invalid(
                "this setting can only be changed in the app right now".to_owned(),
            ));
        }
    } else {
        let (source, saved) =
            source_and_saved(&mut *conn, owner, id, None, None, cloud_configured).await?;
        let mut live = json!({
            "value": &current.value,
            "revision": current.revision,
            "source": &source,
            "saved": saved,
        });
        let keys = vec![
            role_dependency_key(conversation_id),
            simple_setting_dependency_key(id, owner),
        ];
        settings_evidence::attach_dependencies(&mut *conn, &mut live, &keys).await?;
        if stored_basis.basis.0 != live {
            return Ok(Applied::SettingChanged {
                current: current.revision,
            });
        }
    }
    if id == SettingId::OwnerReserve {
        let before = percents(&current.value["reserve_remaining_pct"]);
        let after = percents(&after["reserve_remaining_pct"]);
        if let (Some(before), Some(after)) = (before, after)
            && let Err(message) = reserve_decrease_allowed(before, after)
        {
            return Ok(Applied::Invalid(message));
        }
    }
    if request_expired_in_tx(&mut *conn, request).await? {
        return Ok(Applied::Expired);
    }
    write(&mut *conn, owner, config, id, &after, correlation).await?;
    Ok(Applied::Done)
}

/// Вызывающая сессия для ограничений расписания: харнесс, действующий режим, машина и домен.
pub struct AgentCaller {
    pub harness: String,
    pub mode: String,
    pub machine_id: Uuid,
    pub domain: Option<String>,
    pub delegated: bool,
}

impl AgentCaller {
    pub fn context<'a>(
        &'a self,
        owner: Uuid,
        caller: Uuid,
        config: &'a SessionToolsConfig,
        registry: Option<&'a crate::session::Registry>,
    ) -> AgentScheduleContext<'a> {
        AgentScheduleContext {
            owner,
            harness: &self.harness,
            mode: &self.mode,
            machine_id: self.machine_id,
            domain: self.domain.as_deref(),
            root: !self.delegated,
            caller,
            config,
            registry,
        }
    }
}

type CallerRow = (String, String, Option<String>, Uuid, Option<String>, bool);

pub async fn agent_caller(
    conn: &mut PgConnection,
    owner: Uuid,
    conversation_id: Uuid,
) -> Result<Option<AgentCaller>, sqlx::Error> {
    let row: Option<CallerRow> = sqlx::query_as(
        "select harness,permission_mode,pending_settings->>'permission_mode',machine_id,
                memory_domain,
                parent_conversation_id is not null or spawn_depth > 0
           from conversations where id=$1 and owner_id=$2 and trashed_at is null",
    )
    .bind(conversation_id)
    .bind(owner)
    .fetch_optional(&mut *conn)
    .await?;
    Ok(row.map(
        |(harness, mode, pending, machine_id, domain, delegated)| AgentCaller {
            mode: crate::session_tools::spawn::parent_mode(&mode, pending.as_deref()).to_owned(),
            harness,
            machine_id,
            domain,
            delegated,
        },
    ))
}

async fn apply_cloud_budget(
    conn: &mut PgConnection,
    cloud_configured: bool,
    change: &SettingChange,
) -> Result<Applied, sqlx::Error> {
    if !cloud_configured {
        return Ok(Applied::Invalid(
            "cloud_budget: the cloud is not configured on this hub".to_owned(),
        ));
    }
    let value: CloudBudgetValue = match serde_json::from_value(change.after.clone()) {
        Ok(value) => value,
        Err(error) => {
            return Ok(Applied::Invalid(format!(
                "cloud_budget: expected monthly_budget_kopecks and auto_mode: {error}"
            )));
        }
    };
    if value.monthly_budget_kopecks < 0 {
        return Ok(Applied::Invalid(
            "cloud_budget: monthly_budget_kopecks must not be negative".to_owned(),
        ));
    }
    if value.monthly_budget_kopecks > MAX_BUDGET_KOPECKS {
        return Ok(Applied::Invalid(format!(
            "cloud_budget: monthly_budget_kopecks must not exceed {MAX_BUDGET_KOPECKS}"
        )));
    }
    match budget::update_in_tx(
        conn,
        &budget::Update {
            monthly_budget_kopecks: value.monthly_budget_kopecks,
            auto_mode: value.auto_mode,
            base_revision: change.base_revision,
        },
    )
    .await
    {
        Ok(_) => Ok(Applied::Done),
        Err(budget::UpdateError::Stale) => {
            let current = budget::settings_value(&mut *conn).await?.revision;
            Ok(Applied::SettingChanged { current })
        }
        Err(budget::UpdateError::Invalid(field)) => {
            Ok(Applied::Invalid(format!("cloud_budget: invalid {field}")))
        }
        Err(budget::UpdateError::Db(error)) => Err(error),
    }
}

async fn apply_cloud_block(
    conn: &mut PgConnection,
    cloud_configured: bool,
    request: Uuid,
    change: &SettingChange,
) -> Result<Applied, sqlx::Error> {
    if !cloud_configured {
        return Ok(Applied::Invalid(
            "cloud_block: the cloud is not configured on this hub".to_owned(),
        ));
    }
    if !change.after.is_null() {
        return Ok(Applied::Invalid(
            "cloud_block: the only proposal is null, which clears the provider block".to_owned(),
        ));
    }
    // Замок той же строки, что у PUT бюджета и снятия блока.
    sqlx::query("select 1 from cloud_budget where singleton for update")
        .execute(&mut *conn)
        .await?;
    let block = windows::provider_block(&mut *conn).await?;
    let value = block.map_or(Value::Null, |(code, at)| json(CloudBlockValue { code, at }));
    let current = js_safe_revision(&value);
    if current != change.base_revision {
        return Ok(Applied::SettingChanged { current });
    }
    if value.is_null() {
        return Ok(Applied::Invalid(
            "cloud_block: there is no provider block to clear".to_owned(),
        ));
    }
    if request_expired_in_tx(&mut *conn, request).await? {
        return Ok(Applied::Expired);
    }
    windows::clear_provider_block(&mut *conn).await?;
    Ok(Applied::Done)
}

fn schedule_refusal(error: schedules::ScheduleError) -> String {
    match error {
        schedules::ScheduleError::AgentRefused(message) => message,
        schedules::ScheduleError::Invalid(code) => format!("schedule: {code}"),
        schedules::ScheduleError::NotFound => "schedule_not_found".to_owned(),
        schedules::ScheduleError::StaleRevision => "the schedule changed".to_owned(),
        other => format!("schedule: {other}"),
    }
}

/// Отказ живой проверки цели расписания важнее устаревшего поколения доступа:
/// владелец, отозвавший доступ без возврата, получает прежний `invalid_value`.
pub(crate) async fn schedule_target_currently_blocked(
    conn: &mut PgConnection,
    owner: Uuid,
    conversation_id: Uuid,
    target: &crate::schedules::ScheduleTarget,
) -> Result<bool, sqlx::Error> {
    let Some(caller) = agent_caller(&mut *conn, owner, conversation_id).await? else {
        return Ok(true);
    };
    match target {
        crate::schedules::ScheduleTarget::ExistingSession { .. } => Ok(true),
        crate::schedules::ScheduleTarget::NewSession {
            machine_id,
            workdir,
            ..
        } => {
            if *machine_id != caller.machine_id
                && !crate::machines::accepts_remote_work_for_share(&mut *conn, *machine_id).await?
            {
                return Ok(true);
            }
            let row: Option<(String, Value)> = sqlx::query_as(
                "select role,allowed_roots from machines where id=$1 and owner_id=$2",
            )
            .bind(machine_id)
            .bind(owner)
            .fetch_optional(&mut *conn)
            .await?;
            let Some((role, roots)) = row else {
                return Ok(true);
            };
            if role == "runner" || !crate::conversations::workdir_allowed(workdir, &roots) {
                return Ok(true);
            }
            let domain = crate::memory::path_domain(&mut *conn, *machine_id, workdir).await?;
            Ok(domain.map(crate::memory::MemoryDomain::as_str) != caller.domain.as_deref())
        }
        crate::schedules::ScheduleTarget::SessionReport { conversation_id } => {
            let row: Option<(Option<DateTime<Utc>>, Option<String>)> = sqlx::query_as(
                "select trashed_at,memory_domain from conversations where id=$1 and owner_id=$2",
            )
            .bind(conversation_id)
            .bind(owner)
            .fetch_optional(&mut *conn)
            .await?;
            let Some((trashed, domain)) = row else {
                return Ok(true);
            };
            Ok(trashed.is_some() || domain != caller.domain)
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn apply_schedule(
    conn: &mut PgConnection,
    owner: Uuid,
    conversation_id: Uuid,
    change: &SettingChange,
    request: Uuid,
    correlation: Uuid,
    session_tools: &SessionToolsConfig,
    registry: Option<&crate::session::Registry>,
    stored_basis: &settings_evidence::StoredProposalBasis,
) -> Result<Applied, sqlx::Error> {
    let Some(caller) = agent_caller(&mut *conn, owner, conversation_id).await? else {
        return Ok(Applied::Invalid("conversation_closed".to_owned()));
    };
    let value = match schedules::agent::canonical_value(
        &mut *conn,
        owner,
        change.after.clone(),
        Utc::now(),
    )
    .await
    {
        Ok(value) => value,
        Err(message) => return Ok(Applied::Invalid(message)),
    };
    let create_intent = match value.create_go_intent() {
        Ok(intent) => intent,
        Err(error) => return Ok(Applied::Invalid(format!("schedule: {error}"))),
    };
    let update_intent = match value.update_go_intent() {
        Ok(intent) => intent,
        Err(error) => return Ok(Applied::Invalid(format!("schedule: {error}"))),
    };
    let timezone = value.timezone.clone().unwrap_or_default();
    let context = caller.context(owner, conversation_id, session_tools, registry);
    if let Some(schedule_id) = change.schedule_id
        && schedules::get_scoped(&mut *conn, owner, schedule_id, caller.domain.as_deref())
            .await?
            .is_none()
    {
        return Ok(Applied::Invalid(
            "schedule_not_found or the schedule is in another memory domain".to_owned(),
        ));
    }
    let now = Utc::now();
    let proposed_target_keys = schedule_target_dependency_keys(&value.target);
    match change.schedule_id {
        None => {
            if change.base_revision != 0 {
                return Ok(Applied::Invalid(
                    "schedule: base_revision must be 0 for a new schedule".to_owned(),
                ));
            }
            let mut live_basis = json!({
                "new_object": "schedule",
                "memory_domain": &caller.domain,
            });
            let mut keys = vec![role_dependency_key(conversation_id)];
            keys.extend(proposed_target_keys.clone());
            settings_evidence::attach_dependencies(&mut *conn, &mut live_basis, &keys).await?;
            if stored_basis.basis.0 != live_basis || stored_basis.visible_revision != 0 {
                return Ok(Applied::SettingChanged { current: 0 });
            }
            match schedules::create_in_tx_with_go_intent(
                &mut *conn,
                owner,
                schedules::NewScheduleWrite {
                    request: value.to_new(timezone.clone()),
                    timezone,
                    enabled: value.enabled,
                    go_intent: create_intent,
                    now,
                    correlation_id: correlation,
                },
                Some((&context, request)),
                registry,
            )
            .await
            {
                Ok(_) => Ok(Applied::Done),
                Err(schedules::ScheduleError::Expired) => Ok(Applied::Expired),
                Err(schedules::ScheduleError::StaleDependencies) => {
                    Ok(Applied::SettingChanged { current: 0 })
                }
                Err(schedules::ScheduleError::Invalid("go_permission_revoked")) => {
                    Ok(Applied::Invalid("go_permission_revoked".to_owned()))
                }
                Err(schedules::ScheduleError::Invalid("target_blocked")) => {
                    Ok(Applied::Invalid("target_blocked".to_owned()))
                }
                Err(error) => Ok(Applied::Invalid(schedule_refusal(error))),
            }
        }
        Some(schedule_id) => {
            let Some(live) =
                schedules::get_scoped(&mut *conn, owner, schedule_id, caller.domain.as_deref())
                    .await?
            else {
                return Ok(Applied::Invalid(
                    "schedule_not_found or the schedule is in another memory domain".to_owned(),
                ));
            };
            let visible_live: Option<i64> = sqlx::query_scalar(
                "select visible_revision from schedules where id=$1 and owner_id=$2",
            )
            .bind(schedule_id)
            .bind(owner)
            .fetch_optional(&mut *conn)
            .await?;
            let Some(visible_live) = visible_live else {
                return Ok(Applied::Invalid("schedule_not_found".to_owned()));
            };
            let mut live_basis =
                schedule_basis(&mut *conn, &live, visible_live, caller.domain.as_deref()).await?;
            let mut keys = schedule_dependency_keys(conversation_id, schedule_id, &live.target);
            keys.extend(proposed_target_keys.clone());
            settings_evidence::attach_dependencies(&mut *conn, &mut live_basis, &keys).await?;
            let raw_revision = stored_basis.basis.0["raw_revision"].as_i64();
            if stored_basis.basis.0 != live_basis
                || stored_basis.visible_revision != visible_live
                || raw_revision.is_none()
            {
                return Ok(Applied::SettingChanged {
                    current: visible_live,
                });
            }
            let raw_revision = raw_revision.unwrap_or_default();
            let patch = value.to_patch(raw_revision, timezone);
            match schedules::update_in_tx_with_go_intent(
                &mut *conn,
                owner,
                schedules::UpdateScheduleWrite {
                    id: schedule_id,
                    patch,
                    enabled: Some(value.enabled),
                    go_intent: update_intent,
                    now,
                    correlation_id: correlation,
                },
                Some((&context, request)),
                registry,
            )
            .await
            {
                Ok(_) => Ok(Applied::Done),
                Err(schedules::ScheduleError::Expired) => Ok(Applied::Expired),
                Err(schedules::ScheduleError::StaleDependencies) => Ok(Applied::SettingChanged {
                    current: visible_live,
                }),
                Err(schedules::ScheduleError::Invalid("go_permission_revoked")) => {
                    Ok(Applied::Invalid("go_permission_revoked".to_owned()))
                }
                Err(schedules::ScheduleError::Invalid("target_blocked")) => {
                    Ok(Applied::Invalid("target_blocked".to_owned()))
                }
                Err(schedules::ScheduleError::StaleRevision) => {
                    let revision: Option<i64> = sqlx::query_scalar(
                        "select visible_revision from schedules where id=$1 and owner_id=$2",
                    )
                    .bind(schedule_id)
                    .bind(owner)
                    .fetch_optional(&mut *conn)
                    .await?;
                    Ok(revision.map_or(
                        Applied::Invalid("schedule_not_found".to_owned()),
                        |current| Applied::SettingChanged { current },
                    ))
                }
                Err(error) => Ok(Applied::Invalid(schedule_refusal(error))),
            }
        }
    }
}

// ---------------------------------------------------------------------------------------
// Ограниченное чтение настроек: опись по роли, происхождение значений, страницы списков
// и непрерывных текстов. Курсоры живут в памяти процесса и привязаны к живому читателю,
// предмету, видимому срезу и правам; после смены прав или видимых данных курсор
// отклоняется с refresh_selection.

pub(crate) const DEFAULT_SETTINGS_PAGE: usize = 20;
pub(crate) const MAX_SETTINGS_PAGE: usize = 50;
pub(crate) const MAX_SETTINGS_PAGE_BYTES: usize = 32 * 1024;
const CONTINUATION_TTL: TimeDelta = TimeDelta::hours(24);
const MAX_CONTINUATIONS: usize = 4096;
const TEXT_CONTENT_JSON_BUDGET: usize = 4_000;
const MAX_AGENT_CALL_BYTES: usize = canterlot_proto::limits::MAX_AGENT_CALL_BYTES;

/// Права и область читателя, выведенные из живой строки разговора, а не из аргументов.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct RoleProjection {
    pub(crate) can_propose: bool,
    pub(crate) delegated: bool,
    pub(crate) mode: String,
    pub(crate) domain: Option<String>,
    pub(crate) workdir: String,
    pub(crate) harness: String,
}

impl RoleProjection {
    pub(crate) fn actions(&self) -> Value {
        if self.can_propose {
            json!(["read", "propose"])
        } else {
            json!(["read"])
        }
    }

    pub(crate) fn rights_fingerprint(&self, owner: Uuid, conversation: Uuid) -> String {
        format!(
            "{owner}:{conversation}:{}:{}:{}:{}:{}:{}",
            self.can_propose,
            self.delegated,
            self.mode,
            self.harness,
            self.workdir,
            self.domain.as_deref().unwrap_or("")
        )
    }
}

type RoleRow = (String, String, Option<String>, Option<String>, bool, String);

pub(crate) async fn current_role(
    conn: &mut PgConnection,
    caller: &Caller,
) -> Result<RoleProjection, ToolError> {
    let row: Option<RoleRow> = sqlx::query_as(
        "select harness,permission_mode,pending_settings->>'permission_mode',
                memory_domain,parent_conversation_id is not null or spawn_depth > 0,
                workdir
           from conversations where id=$1 and owner_id=$2 and trashed_at is null",
    )
    .bind(caller.conversation_id)
    .bind(caller.owner_id)
    .fetch_optional(&mut *conn)
    .await?;
    let Some((harness, permission_mode, pending, domain, delegated, workdir)) = row else {
        return Err(ToolError::new(ToolErrorCode::SessionNotFound));
    };
    let mode =
        crate::session_tools::spawn::parent_mode(&permission_mode, pending.as_deref()).to_owned();
    let can_propose = !delegated && matches!(mode.as_str(), "ask" | "bypass" | "owner");
    Ok(RoleProjection {
        can_propose,
        delegated,
        mode,
        domain,
        workdir,
        harness,
    })
}

struct SettingMeta {
    id: &'static str,
    title: &'static str,
    description: &'static str,
    family: &'static str,
    family_title: &'static str,
    scope: &'static str,
    effect: &'static str,
}

fn meta(id: SettingId) -> SettingMeta {
    let (description, family, family_title, scope, effect) = match id {
        SettingId::ProviderBilling => (
            "Дни оплаты подписок по провайдерам",
            "billing",
            "Оплата подписок",
            "owner",
            "saved_on_hub",
        ),
        SettingId::LimitDisplay => (
            "Вид, порядок, скрытые подписки и подписи главного экрана",
            "limits",
            "Лимиты",
            "owner",
            "saved_on_hub",
        ),
        SettingId::LimitThresholds => (
            "Пороги окраски остатка лимитов",
            "limits",
            "Лимиты",
            "owner",
            "saved_on_hub",
        ),
        SettingId::OwnerReserve => (
            "Недельный резерв остатка владельца",
            "limits",
            "Лимиты",
            "owner",
            "saved_on_hub",
        ),
        SettingId::Hibernate => (
            "Усыпление простаивающих сессий",
            "automation",
            "Автоматизация",
            "owner",
            "next_use",
        ),
        SettingId::PromptSuggestions => (
            "Подсказки следующего сообщения Claude",
            "automation",
            "Автоматизация",
            "owner",
            "next_use",
        ),
        SettingId::AgentReminders => (
            "Напоминания агенту о плане и списке дел",
            "automation",
            "Автоматизация",
            "owner",
            "next_use",
        ),
        SettingId::ClaudeAutoMemory => (
            "Встроенная память Claude Code",
            "automation",
            "Автоматизация",
            "owner",
            "next_start",
        ),
        SettingId::DictationTerms => (
            "Словарь замен терминов диктовки",
            "text",
            "Тексты",
            "owner",
            "saved_on_hub",
        ),
        SettingId::Snippet => (
            "Заготовка сообщения",
            "text",
            "Тексты",
            "owner_scope",
            "saved_on_hub",
        ),
        SettingId::Schedule => (
            "Расписание",
            "schedule",
            "Расписания",
            "owner_memory_domain",
            "saved_on_hub",
        ),
        SettingId::CloudBudget => (
            "Месячный бюджет облака и автоматический режим",
            "cloud",
            "Облако",
            "installation",
            "saved_on_hub",
        ),
        SettingId::CloudBlock => (
            "Снятие блокировки облака у провайдера",
            "cloud",
            "Облако",
            "installation",
            "provider_state",
        ),
    };
    SettingMeta {
        id: id.as_str(),
        title: id.title(),
        description,
        family,
        family_title,
        scope,
        effect,
    }
}

fn catalog_entries(role: &RoleProjection) -> Vec<Value> {
    let actions = role.actions();
    SettingId::ALL
        .iter()
        .map(|&id| {
            let meta = meta(id);
            json!({
                "id": meta.id,
                "title": meta.title,
                "description": meta.description,
                "family": meta.family,
                "family_title": meta.family_title,
                "scope": meta.scope,
                "effect": meta.effect,
                "actions": actions.clone(),
            })
        })
        .collect()
}

fn catalog_families() -> Value {
    json!({
        "billing": "Оплата подписок",
        "limits": "Лимиты",
        "automation": "Автоматизация",
        "text": "Тексты",
        "schedule": "Расписания",
        "cloud": "Облако",
    })
}

fn catalog_references(role: &RoleProjection) -> Value {
    let actions = role.actions();
    let can_propose = role.can_propose;
    let item = |id: &str,
                title: &str,
                read_tool: &str,
                read_rpc: &str,
                propose: Option<(&str, &str)>,
                note: &str| {
        let mut entry = json!({
            "id": id,
            "title": title,
            "read_tool": read_tool,
            "read_rpc": read_rpc,
            "actions": actions.clone(),
            "note": note,
        });
        if can_propose && let Some((propose_rpc, propose_tool)) = propose {
            entry["propose_rpc"] = json!(propose_rpc);
            entry["propose_tool"] = json!(propose_tool);
        }
        if !can_propose {
            entry["actions"] = json!(["read"]);
        }
        entry
    };
    let mut references = vec![
        item(
            "routing_policy",
            "Политика маршрутизации",
            "canterlot_routing_policy",
            "settings.routing",
            Some(("settings.propose_routing", "settings_propose_routing")),
            "Весь аккаунт; недоступные пути скрыты.",
        ),
        item(
            "spawn_whitelist",
            "Список делегирования",
            "canterlot_spawn_whitelist",
            "settings.whitelist",
            Some(("settings.propose_whitelist", "settings_propose_whitelist")),
            "Весь аккаунт; страницы записей.",
        ),
        item(
            "instruction_presets",
            "Пользовательские пресеты инструкций",
            "canterlot_presets_list",
            "presets.list",
            Some(("settings.propose_preset", "settings_propose_preset")),
            "Пользовательский пресет; встроенные только для чтения.",
        ),
        item(
            "opencode_catalog",
            "Модели OpenCode",
            "canterlot_opencode_catalog",
            "settings.opencode",
            Some(("settings.propose_opencode", "settings_propose_opencode")),
            "Каталог машины; счётчики только по видимым строкам, без входа и операций Go.",
        ),
    ];
    if can_propose {
        references.push(json!({
            "id": "go_profiles",
            "title": "Профили и выбор Go",
            "read_tool": "canterlot_settings",
            "read_rpc": "settings.read",
            "actions": ["read"],
            "note": "Профили, лимиты и права. Только чтение.",
        }));
        references.push(json!({
            "id": "go_native_pair",
            "title": "Связка профиля Go",
            "read_tool": "canterlot_settings",
            "read_rpc": "settings.read",
            "propose_rpc": "settings.propose",
            "propose_tool": "settings_propose",
            "actions": ["read", "propose"],
            "note": "Владелец подтверждает go_pair и смену прав через go_action.",
        }));
        references.push(json!({
            "id": "go_permissions",
            "title": go_permissions::TITLE,
            "read_tool": "canterlot_settings",
            "read_rpc": "settings.read",
            "propose_tool": "settings_propose",
            "propose_rpc": "settings.propose",
            "actions": ["read", "propose"],
            "note": "Права Авто и делегатов одного аккаунта Go.",
        }));
        references.push(json!({
            "id": "go_conversion",
            "title": go_conversion::TITLE,
            "read_tool": "canterlot_settings",
            "read_rpc": "settings.read",
            "actions": ["read"],
            "note": "Только просмотр fresh, conversion и recovery.",
        }));
        references.push(json!({
            "id": "go_registration",
            "title": go_registration::TITLE,
            "read_tool": "canterlot_settings",
            "read_rpc": "settings.read",
            "propose_tool": "settings_propose",
            "propose_rpc": "settings.propose",
            "actions": ["read", "propose"],
            "note": "fresh → register с согласия владельца. Без выдачи прав.",
        }));
        references.push(json!({
            "id": "go_legacy_conversion",
            "title": go_legacy_conversion::TITLE,
            "read_tool": "canterlot_settings",
            "read_rpc": "settings.read",
            "propose_tool": "settings_propose",
            "propose_rpc": "settings.propose",
            "actions": ["read", "propose"],
            "note": "conversion → convert. Владелец одобряет перевод и приостановку расписаний.",
        }));
    }
    json!(references)
}

fn catalog_exclusions() -> Value {
    json!([
        {"id": "prompt_suggestion_consent", "title": "Личное согласие на подсказки Pi, Codex и OpenCode", "reason": "Личное согласие CLI; только владелец в PWA."},
        {"id": "continuation_settings", "title": "Продолжение после временной ошибки API", "reason": "Только владелец в PWA."},
        {"id": "limit_sources", "title": "Источники лимитов", "reason": "Правила источников лимитов — только владелец в PWA."},
        {"id": "device_login", "title": "Устройство, вход и ключи", "reason": "Только владелец в PWA; секреты и вход не читаются."},
        {"id": "local_preferences", "title": "Внешний вид, Enter и рассуждения", "reason": "Хранятся в браузере на устройстве, не на хабе."},
        {"id": "machine_app", "title": "Машины, установка, обновления и история лимитов", "reason": "Собственные разделы вне каталога."}
    ])
}

fn schedule_form_schema() -> Value {
    json!({
        "type": "object",
        "description": "Форма предложения расписания агентом: новая сессия по маршруту или отчёт из видимой сессии.",
        "properties": {
            "name": {"type": "string", "minLength": 1, "maxLength": 200},
            "enabled": {"type": "boolean", "default": true},
            "cron": {"type": "string", "minLength": 1},
            "timezone": {"type": ["string", "null"]},
            "target": {
                "oneOf": [
                    {
                        "type": "object",
                        "description": "Новая сессия: машина, каталог, маршрут и явный режим ask или read_only.",
                        "properties": {
                            "kind": {"type": "string", "const": "new_session"},
                            "machine_id": {"type": "string", "format": "uuid"},
                            "workdir": {"type": "string", "description": "Каталог внутри разрешённых корней машины."},
                            "route": {
                                "type": "object",
                                "properties": {
                                    "task_type": {"type": "string"},
                                    "level": {"type": "string", "enum": ["low", "medium", "high", "xhigh"]}
                                },
                                "required": ["task_type"],
                                "additionalProperties": false
                            },
                            "permission_mode": {"type": "string", "enum": ["ask", "read_only"]},
                            "preset": {"type": "string"},
                            "group_id": {"type": "string"}
                        },
                        "required": ["kind", "machine_id", "workdir", "route", "permission_mode"],
                        "additionalProperties": false
                    },
                    {
                        "type": "object",
                        "description": "Отчёт из сессии: видимый разговор своего домена памяти.",
                        "properties": {
                            "kind": {"type": "string", "const": "session_report"},
                            "conversation_id": {"type": "string", "format": "uuid"}
                        },
                        "required": ["kind", "conversation_id"],
                        "additionalProperties": false
                    }
                ]
            },
            "prompt": {"type": "string", "minLength": 1, "maxLength": 262144},
            "precheck": {"type": "null", "description": "Личная предпроверка владельца: форма агента оставляет поле пустым."},
            "precheck_timeout_seconds": {"type": "integer", "minimum": 1, "maximum": 300, "default": 60},
            "catch_up_minutes": {"type": "integer", "minimum": 0, "maximum": 1440, "default": 30},
            "overlap": {"type": "string", "enum": ["skip", "allow"], "default": "skip"},
            "title_template": {"type": "string", "minLength": 1, "maxLength": 800, "default": "{name} · {date}"},
            "go_intent": {
                "anyOf": [
                    {
                        "type": "object",
                        "properties": {
                            "kind": {"type": "string", "const": "explicit"},
                            "account": {"type": "string"}
                        },
                        "required": ["kind", "account"],
                        "additionalProperties": false
                    },
                    {
                        "type": "object",
                        "properties": {"kind": {"type": "string", "const": "auto"}},
                        "required": ["kind"],
                        "additionalProperties": false
                    },
                    {
                        "type": "object",
                        "properties": {"kind": {"type": "string", "const": "native_auto"}},
                        "required": ["kind"],
                        "additionalProperties": false
                    },
                    {"type": "null"}
                ]
            }
        },
        "required": ["name", "enabled", "cron", "target", "prompt"],
        "additionalProperties": false
    })
}

fn schedule_display_schema() -> Value {
    json!({
        "type": "object",
        "description": "Значение расписания при чтении; поля machine_name, workdir, next_fires, parent_title, group_name и go_account заполняет хаб.",
        "properties": {
            "name": {"type": "string"},
            "enabled": {"type": "boolean"},
            "cron": {"type": "string"},
            "timezone": {"type": ["string", "null"]},
            "target": {
                "type": "object",
                "properties": {
                    "kind": {"type": "string", "enum": ["new_session", "existing_session", "session_report"]},
                    "machine_id": {"type": "string"},
                    "workdir": {"type": "string"},
                    "route": {"type": "object"},
                    "executor": {"type": "object"},
                    "preset": {"type": "string"},
                    "permission_mode": {"type": "string"},
                    "group_id": {"type": "string"},
                    "conversation_id": {"type": "string"}
                },
                "required": ["kind"],
                "additionalProperties": false
            },
            "prompt": {"type": "string"},
            "precheck_timeout_seconds": {"type": "integer"},
            "catch_up_minutes": {"type": "integer"},
            "overlap": {"type": "string", "enum": ["skip", "allow"]},
            "title_template": {"type": "string"},
            "go_intent": {"type": ["object", "null"]},
            "go_account": {"type": ["string", "null"]},
            "machine_name": {"type": ["string", "null"]},
            "workdir": {"type": ["string", "null"]},
            "next_fires": {"type": "array", "items": {"type": "string"}},
            "parent_title": {"type": ["string", "null"]},
            "group_name": {"type": ["string", "null"]}
        },
        "required": ["name", "cron", "target", "prompt"],
        "additionalProperties": false
    })
}

fn display_schema(id: SettingId) -> Value {
    match id {
        SettingId::Schedule => schedule_display_schema(),
        _ => schema(id),
    }
}

fn schema(id: SettingId) -> Value {
    match id {
        SettingId::ProviderBilling => {
            let mut properties = Map::new();
            let mut required = Vec::new();
            for (provider, _) in crate::billing::PROVIDERS {
                properties.insert(
                    provider.to_owned(),
                    json!({
                        "type": ["integer", "null"],
                        "minimum": 1,
                        "maximum": 31,
                        "description": "День месяца 1..31 или null — очистить",
                    }),
                );
                required.push(json!(provider));
            }
            json!({
                "type": "object",
                "description": "Дни оплаты всех провайдеров; отсутствующее поле не стирает день.",
                "properties": properties,
                "required": required,
                "additionalProperties": false,
            })
        }
        SettingId::LimitDisplay => json!({
            "type": "object",
            "description": "Полное представление главного экрана.",
            "properties": {
                "view": {"type": "string", "enum": ["icons", "line", "cards", "hidden"]},
                "order": {"type": "array", "items": {"type": "string"}},
                "hidden": {"type": "array", "items": {"type": "string"}},
                "notes": {
                    "type": "object",
                    "properties": {
                        "payment": {"type": "object", "properties": {"enabled": {"type": "boolean"}, "days": {"type": "integer", "minimum": 1, "maximum": 31}}, "required": ["enabled", "days"], "additionalProperties": false},
                        "login": {"type": "object", "properties": {"enabled": {"type": "boolean"}, "days": {"type": "integer", "minimum": 1, "maximum": 30}}, "required": ["enabled", "days"], "additionalProperties": false},
                        "credits": {"type": "object", "properties": {"enabled": {"type": "boolean"}}, "required": ["enabled"], "additionalProperties": false}
                    },
                    "required": ["payment", "login", "credits"],
                    "additionalProperties": false
                },
                "names": {"type": "object", "additionalProperties": {"type": "string", "minLength": 1, "maxLength": 40}, "description": "Свои названия подписок; {} убирает все."}
            },
            "required": ["view", "order", "hidden", "notes", "names"],
            "additionalProperties": false,
        }),
        SettingId::LimitThresholds => json!({
            "type": "object",
            "description": "Пороги остатка в процентах; красный не выше жёлтого.",
            "properties": {
                "warn_remaining_pct": {"type": "integer", "minimum": 0, "maximum": 99},
                "danger_remaining_pct": {"type": "integer", "minimum": 0, "maximum": 99},
            },
            "required": ["warn_remaining_pct", "danger_remaining_pct"],
            "additionalProperties": false,
        }),
        SettingId::OwnerReserve => json!({
            "type": "object",
            "description": "Недельный резерв остатка в процентах.",
            "properties": {"reserve_remaining_pct": {"type": "integer", "minimum": 0, "maximum": 99}},
            "required": ["reserve_remaining_pct"],
            "additionalProperties": false,
        }),
        SettingId::Hibernate => json!({
            "type": "object",
            "description": "Минуты простоя до усыпления или null — выключено.",
            "properties": {"idle_minutes": {"anyOf": [{"type": "integer", "enum": [15, 30, 60, 120, 240]}, {"type": "null"}]}},
            "required": ["idle_minutes"],
            "additionalProperties": false,
        }),
        SettingId::PromptSuggestions => json!({
            "type": "object",
            "properties": {"enabled": {"type": "boolean"}},
            "required": ["enabled"],
            "additionalProperties": false,
        }),
        SettingId::AgentReminders => json!({
            "type": "object",
            "properties": {
                "plan_enabled": {"type": "boolean"},
                "todo_enabled": {"type": "boolean"},
            },
            "required": ["plan_enabled", "todo_enabled"],
            "additionalProperties": false,
        }),
        SettingId::ClaudeAutoMemory => json!({
            "type": "object",
            "properties": {"claude_auto_memory": {"type": "string", "enum": ["on", "off"]}},
            "required": ["claude_auto_memory"],
            "additionalProperties": false,
        }),
        SettingId::DictationTerms => json!({
            "type": "object",
            "description": "Полный список замен; до 200 пар, каждая до 100 знаков.",
            "properties": {
                "terms": {
                    "type": "array",
                    "maxItems": 200,
                    "items": {
                        "type": "object",
                        "properties": {
                            "pattern": {"type": "string", "minLength": 1, "maxLength": 100},
                            "replacement": {"type": "string", "minLength": 1, "maxLength": 100},
                        },
                        "required": ["pattern", "replacement"],
                        "additionalProperties": false,
                    },
                },
            },
            "required": ["terms"],
            "additionalProperties": false,
        }),
        SettingId::Snippet => json!({
            "type": "object",
            "description": "Заготовка сообщения; тело — одна целая замена.",
            "properties": {
                "title": {"type": "string", "minLength": 1, "maxLength": 80},
                "body": {"type": "string", "minLength": 1, "maxLength": 262144},
            },
            "required": ["title", "body"],
            "additionalProperties": false,
        }),
        SettingId::Schedule => schedule_form_schema(),
        SettingId::CloudBudget => json!({
            "type": "object",
            "description": "Месячный бюджет в копейках и автоматический режим.",
            "properties": {
                "monthly_budget_kopecks": {"type": "integer", "minimum": 0, "maximum": MAX_BUDGET_KOPECKS},
                "auto_mode": {"type": "boolean"},
                "spent_kopecks": {"type": "integer", "minimum": 0},
            },
            "required": ["monthly_budget_kopecks", "auto_mode"],
            "additionalProperties": false,
        }),
        SettingId::CloudBlock => json!({
            "type": "null",
            "description": "Единственное значение null снимает существующий блок провайдера.",
        }),
    }
}

fn options(id: SettingId) -> Value {
    match id {
        SettingId::ProviderBilling => {
            json!({"variants": {"pay_day": {"minimum": 1, "maximum": 31, "clear": "null"}}, "units": {"pay_day": "day_of_month"}, "resets": ["null clears the selected provider's day"], "examples": [{"claude": 5, "codex": null, "opencode": null, "kimi": null}]})
        }
        SettingId::LimitDisplay => {
            json!({"variants": {"view": ["icons", "line", "cards", "hidden"]}, "units": {"notes.payment.days": "days", "notes.login.days": "days"}, "resets": ["names: {} clears own subscription names"], "examples": [{"view": "icons", "order": ["claude"], "hidden": [], "notes": {"payment": {"enabled": true, "days": 3}, "login": {"enabled": true, "days": 7}, "credits": {"enabled": false}}, "names": {}}]})
        }
        SettingId::LimitThresholds => {
            json!({"variants": {"warn_remaining_pct": "0..99", "danger_remaining_pct": "0..99"}, "units": {"warn_remaining_pct": "percent_remaining", "danger_remaining_pct": "percent_remaining"}, "resets": ["direct owner reset clears the shared limit row"], "examples": [{"warn_remaining_pct": 20, "danger_remaining_pct": 5}]})
        }
        SettingId::OwnerReserve => {
            json!({"variants": {"reserve_remaining_pct": "0..99"}, "units": {"reserve_remaining_pct": "percent_remaining"}, "resets": ["direct owner reset clears the shared limit row"], "examples": [{"reserve_remaining_pct": 30}]})
        }
        SettingId::Hibernate => {
            json!({"variants": {"idle_minutes": [null, 15, 30, 60, 120, 240]}, "units": {"idle_minutes": "minutes"}, "resets": ["null turns hibernation off"], "examples": [{"idle_minutes": 60}]})
        }
        SettingId::PromptSuggestions => {
            json!({"variants": {"enabled": [true, false]}, "units": {}, "resets": [], "examples": [{"enabled": true}]})
        }
        SettingId::AgentReminders => {
            json!({"variants": {"plan_enabled": [true, false], "todo_enabled": [true, false]}, "units": {}, "resets": [], "examples": [{"plan_enabled": true, "todo_enabled": true}]})
        }
        SettingId::ClaudeAutoMemory => {
            json!({"variants": {"claude_auto_memory": ["on", "off"]}, "units": {}, "resets": [], "examples": [{"claude_auto_memory": "off"}]})
        }
        SettingId::DictationTerms => {
            json!({"variants": {}, "units": {"terms[].pattern": "characters", "terms[].replacement": "characters"}, "resets": ["terms: [] clears the dictionary"], "examples": [{"terms": [{"pattern": "термин", "replacement": "term"}]}]})
        }
        SettingId::Snippet => {
            json!({"variants": {}, "units": {"title": "characters", "body": "bytes_utf8"}, "resets": [], "examples": [{"title": "Заметка", "body": "Текст заготовки"}]})
        }
        SettingId::Schedule => {
            json!({"variants": {"enabled": [true, false], "overlap": ["skip", "allow"], "target.permission_mode": ["ask", "read_only"], "go_intent": ["explicit", "auto", "native_auto", null]}, "units": {"prompt": "bytes_utf8", "precheck_timeout_seconds": "seconds", "catch_up_minutes": "minutes"}, "resets": ["go_intent: null clears the named choice", "enabled: false pauses future runs"], "examples": [{"name": "Синтетическая проверка", "enabled": true, "cron": "0 3 * * *", "timezone": "UTC", "target": {"kind": "new_session", "machine_id": "00000000-0000-0000-0000-000000000001", "workdir": "/srv/project", "route": {"task_type": "bugfix"}, "permission_mode": "ask"}, "prompt": "Текст задания", "precheck": null, "precheck_timeout_seconds": 60, "catch_up_minutes": 30, "overlap": "skip", "title_template": "{name} · {date}"}]})
        }
        SettingId::CloudBudget => {
            json!({"variants": {"auto_mode": [true, false]}, "units": {"monthly_budget_kopecks": "kopecks", "spent_kopecks": "kopecks"}, "resets": [], "examples": [{"monthly_budget_kopecks": 100000, "auto_mode": false}]})
        }
        SettingId::CloudBlock => {
            json!({"variants": {}, "units": {}, "resets": ["null clears the provider block"], "examples": [null]})
        }
    }
}

fn detail_base(id: SettingId, role: &RoleProjection) -> Value {
    let meta = meta(id);
    let options = options(id);
    json!({
        "setting": meta.id,
        "title": meta.title,
        "description": meta.description,
        "family": meta.family,
        "family_title": meta.family_title,
        "scope": meta.scope,
        "effect": meta.effect,
        "actions": role.actions(),
        "form_version": 1,
        "schema": schema(id),
        "display_schema": display_schema(id),
        "variants": options["variants"].clone(),
        "units": options["units"].clone(),
        "resets": options["resets"].clone(),
        "examples": options["examples"].clone(),
    })
}

#[derive(Clone)]
pub(crate) struct NamedListState {
    pub(crate) owner_id: Uuid,
    pub(crate) conversation_id: Uuid,
    pub(crate) key: String,
    pub(crate) rights_fingerprint: String,
    pub(crate) fingerprint: String,
    pub(crate) offset: usize,
    pub(crate) limit: usize,
    pub(crate) expires_at: DateTime<Utc>,
}

#[derive(Clone)]
struct ListState {
    owner_id: Uuid,
    conversation_id: Uuid,
    setting: SettingId,
    domain: Option<String>,
    rights_fingerprint: String,
    fingerprint: String,
    offset: usize,
    limit: usize,
    expires_at: DateTime<Utc>,
}

#[derive(Clone)]
struct TextState {
    owner_id: Uuid,
    conversation_id: Uuid,
    setting: SettingId,
    object_id: Uuid,
    field: String,
    part: usize,
    offset: usize,
    total_parts: usize,
    total_bytes: usize,
    revision: i64,
    content_hash: String,
    domain: Option<String>,
    rights_fingerprint: String,
    restore_generation: Uuid,
    expires_at: DateTime<Utc>,
}

#[derive(Clone)]
pub(crate) struct PresetCatalogState {
    pub(crate) owner_id: Uuid,
    pub(crate) conversation_id: Uuid,
    pub(crate) execution_id: Uuid,
    pub(crate) machine_id: Uuid,
    pub(crate) rights_fingerprint: String,
    pub(crate) fingerprint: String,
    pub(crate) restore_generation: Uuid,
    pub(crate) offset: usize,
    pub(crate) limit: usize,
    pub(crate) expires_at: DateTime<Utc>,
}

#[derive(Clone)]
pub(crate) struct PresetTextState {
    pub(crate) owner_id: Uuid,
    pub(crate) conversation_id: Uuid,
    pub(crate) execution_id: Uuid,
    pub(crate) machine_id: Uuid,
    pub(crate) preset_id: Uuid,
    pub(crate) rights_fingerprint: String,
    pub(crate) binding_hash: String,
    pub(crate) revision: i64,
    pub(crate) content_hash: String,
    pub(crate) restore_generation: Uuid,
    pub(crate) part: usize,
    pub(crate) total_parts: usize,
    pub(crate) offset: usize,
    pub(crate) total_bytes: usize,
    pub(crate) budget: usize,
    pub(crate) expires_at: DateTime<Utc>,
}

/// Доверенный живой контекст Go из аутентифицированного вызова AgentCall.
#[derive(Clone, Copy, Debug)]
pub(crate) struct GoLiveReadContext {
    pub(crate) enabled: bool,
    pub(crate) direct_poll: bool,
    pub(crate) restore_generation: Uuid,
}

#[derive(Clone)]
struct GoProfilesState {
    owner_id: Uuid,
    conversation_id: Uuid,
    execution_id: Uuid,
    machine_id: Uuid,
    rights_fingerprint: String,
    restore_generation: Uuid,
    live_context: String,
    selection: Option<String>,
    fingerprint: String,
    offset: usize,
    limit: usize,
    expires_at: DateTime<Utc>,
}

#[derive(Clone)]
enum Continuation {
    List(ListState),
    NamedList(NamedListState),
    Text(TextState),
    GoProfiles(GoProfilesState),
    PresetCatalog(PresetCatalogState),
    PresetText(PresetTextState),
}

impl Continuation {
    fn expires_at(&self) -> DateTime<Utc> {
        match self {
            Self::List(state) => state.expires_at,
            Self::NamedList(state) => state.expires_at,
            Self::Text(state) => state.expires_at,
            Self::GoProfiles(state) => state.expires_at,
            Self::PresetCatalog(state) => state.expires_at,
            Self::PresetText(state) => state.expires_at,
        }
    }
}

static CONTINUATIONS: LazyLock<Mutex<HashMap<String, Continuation>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

fn random_token() -> String {
    let mut bytes = [0_u8; 16];
    getrandom::fill(&mut bytes).expect("OS random source");
    let mut out = String::with_capacity(32);
    for byte in bytes {
        use std::fmt::Write as _;
        let _ = write!(out, "{byte:02x}");
    }
    out
}

fn expiry() -> DateTime<Utc> {
    Utc::now() + CONTINUATION_TTL
}

fn store_continuation(state: Continuation) -> String {
    let token = random_token();
    let mut map = CONTINUATIONS.lock().expect("settings continuation lock");
    let now = Utc::now();
    map.retain(|_, item| item.expires_at() > now);
    while map.len() >= MAX_CONTINUATIONS {
        let Some(oldest) = map
            .iter()
            .min_by_key(|(_, item)| item.expires_at())
            .map(|(token, _)| token.clone())
        else {
            break;
        };
        map.remove(&oldest);
    }
    map.insert(token.clone(), state);
    token
}

fn load_continuation(token: &str) -> Option<Continuation> {
    let map = CONTINUATIONS.lock().expect("settings continuation lock");
    let now = Utc::now();
    map.get(token)
        .filter(|item| item.expires_at() > now)
        .cloned()
}

#[cfg(feature = "testkit")]
pub fn testkit_forget_settings_continuation(token: &str) {
    let mut map = CONTINUATIONS.lock().expect("settings continuation lock");
    map.remove(token);
}

#[cfg(feature = "testkit")]
pub fn testkit_clear_settings_continuations() {
    let mut map = CONTINUATIONS.lock().expect("settings continuation lock");
    map.clear();
}

pub(crate) fn make_named_list_cursor(state: NamedListState) -> String {
    store_continuation(Continuation::NamedList(state))
}

pub(crate) fn load_named_list_cursor(token: &str) -> Option<NamedListState> {
    match load_continuation(token)? {
        Continuation::NamedList(state) => Some(state),
        _ => None,
    }
}

pub(crate) fn store_preset_catalog_cursor(mut state: PresetCatalogState) -> String {
    state.expires_at = expiry();
    store_continuation(Continuation::PresetCatalog(state))
}

pub(crate) fn load_preset_catalog_cursor(token: &str) -> Option<PresetCatalogState> {
    match load_continuation(token)? {
        Continuation::PresetCatalog(state) => Some(state),
        _ => None,
    }
}

pub(crate) fn store_preset_text_cursor(mut state: PresetTextState) -> String {
    state.expires_at = expiry();
    store_continuation(Continuation::PresetText(state))
}

pub(crate) fn load_preset_text_cursor(token: &str) -> Option<PresetTextState> {
    match load_continuation(token)? {
        Continuation::PresetText(state) => Some(state),
        _ => None,
    }
}

fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(digest.len() * 2);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(out, "{byte:02x}");
    }
    out
}

pub(crate) fn items_fingerprint(items: &[Value]) -> String {
    let mut bytes = Vec::new();
    for item in items {
        bytes.extend_from_slice(item.to_string().as_bytes());
        bytes.push(0);
    }
    sha256_hex(&bytes)
}

pub(crate) fn text_is_scanner_hidden(text: &str) -> bool {
    // UUID — идентификатор, а не текст: сканер может принять его за токен.
    Uuid::parse_str(text).is_err() && crate::memory::secrets::scan(text).is_some()
}

fn invalid(message: impl Into<String>) -> ToolError {
    ToolError::with_message(ToolErrorCode::InvalidArguments, message)
}

fn not_found() -> ToolError {
    invalid("not_found")
}

fn refresh() -> ToolError {
    invalid("refresh_selection: read the setting again")
}

#[derive(Clone)]
struct Observation {
    saved: Value,
    effective: Value,
    source: String,
    default_name: Option<&'static str>,
    basis: String,
    effective_basis: String,
    observed_at: DateTime<Utc>,
}

impl Observation {
    fn time_text(&self) -> String {
        self.observed_at
            .to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
    }

    fn provenance(&self, scope: &str) -> Value {
        json!({
            "source": self.source,
            "saved": !self.saved.is_null(),
            "defaulted": self.saved.is_null() && self.source == "default",
            "scope": scope,
            "observed_at": self.time_text(),
            "basis": self.basis,
            "default_name": self.default_name,
            "effective_basis": self.effective_basis,
        })
    }
}

fn default_name(id: SettingId) -> Option<&'static str> {
    match id {
        SettingId::ProviderBilling => Some("all_days_unset"),
        SettingId::LimitDisplay => Some("owner_display_defaults"),
        SettingId::LimitThresholds => Some("hub_limit_thresholds_default"),
        SettingId::OwnerReserve => Some("hub_weekly_reserve_default"),
        SettingId::Hibernate => Some("default_idle_minutes_60"),
        SettingId::PromptSuggestions => Some("default_enabled_true"),
        SettingId::AgentReminders => Some("default_plan_and_todo_enabled"),
        SettingId::ClaudeAutoMemory => Some("default_on"),
        SettingId::DictationTerms => Some("empty_dictionary"),
        SettingId::CloudBlock => Some("no_provider_block"),
        SettingId::CloudBudget => Some("singleton_defaults"),
        SettingId::Snippet | SettingId::Schedule => None,
    }
}

async fn observed_at(conn: &mut PgConnection) -> Result<DateTime<Utc>, sqlx::Error> {
    sqlx::query_scalar("select transaction_timestamp()")
        .fetch_one(&mut *conn)
        .await
}

fn observation(
    observed_at: DateTime<Utc>,
    source: &str,
    saved: bool,
    owner_value: &Value,
    effective: Value,
    id: SettingId,
    effective_basis: String,
) -> Observation {
    let saved_value = if saved {
        owner_value.clone()
    } else {
        Value::Null
    };
    let name = if !saved && source == "default" {
        default_name(id)
    } else {
        None
    };
    let basis = match source {
        "default" => format!("default:{}", name.unwrap_or("owner_defaults")),
        "stored" => "stored_override".to_owned(),
        "unconfigured" => "hub_cloud_not_configured".to_owned(),
        "new_object" => "new_object".to_owned(),
        other => other.to_owned(),
    };
    Observation {
        saved: saved_value,
        effective,
        source: source.to_owned(),
        default_name: name,
        basis,
        effective_basis,
        observed_at,
    }
}

async fn observe(
    conn: &mut PgConnection,
    caller: &Caller,
    role: &RoleProjection,
    id: SettingId,
    owner_value: &Value,
    source: &str,
    saved: bool,
) -> Result<Observation, ToolError> {
    let observed_at = observed_at(conn).await.map_err(ToolError::from)?;
    let mut effective = owner_value.clone();
    let mut effective_basis = "owner_setting_applies".to_owned();
    if id == SettingId::PromptSuggestions {
        let owner_enabled = owner_value["enabled"].as_bool().unwrap_or(true);
        let applies = crate::prompt_suggestions::enabled_for_start(
            conn,
            caller.owner_id,
            &role.harness,
            role.delegated,
        )
        .await?;
        effective = json!({"enabled": applies});
        effective_basis = if applies {
            "session_enabled".to_owned()
        } else if !owner_enabled {
            "stored_disabled".to_owned()
        } else if role.delegated {
            "delegate_sessions_do_not_receive_suggestions".to_owned()
        } else {
            "harness_does_not_receive_suggestions".to_owned()
        };
    }
    Ok(observation(
        observed_at,
        source,
        saved,
        owner_value,
        effective,
        id,
        effective_basis,
    ))
}

fn apply_observation(answer: &mut Value, obs: &Observation, scope: &str, include_values: bool) {
    answer["source"] = json!(obs.source);
    answer["observed_at"] = json!(obs.time_text());
    answer["saved"] = if include_values {
        obs.saved.clone()
    } else {
        Value::Null
    };
    answer["effective"] = if include_values {
        obs.effective.clone()
    } else {
        Value::Null
    };
    answer["provenance"] = obs.provenance(scope);
}

fn manual_path(id: SettingId) -> &'static str {
    match id {
        SettingId::ProviderBilling
        | SettingId::LimitThresholds
        | SettingId::OwnerReserve
        | SettingId::Hibernate => "/settings?c=limits",
        SettingId::LimitDisplay => "/settings?c=home",
        SettingId::PromptSuggestions
        | SettingId::AgentReminders
        | SettingId::ClaudeAutoMemory
        | SettingId::DictationTerms
        | SettingId::Snippet => "/settings?c=input",
        SettingId::Schedule => "/settings?c=schedules",
        SettingId::CloudBudget | SettingId::CloudBlock => "/settings?c=cloud",
    }
}

fn proposal_fits(id: SettingId, value: &Value) -> bool {
    let wrapper = json!({
        "setting": id.as_str(),
        "after": value,
        "reason": "",
        "base_revision": 0,
    });
    serde_json::to_vec(&wrapper)
        .is_ok_and(|bytes| bytes.len() <= MAX_AGENT_CALL_BYTES.saturating_sub(256))
}

fn apply_manual_edit_flag(answer: &mut Value, id: SettingId, full_value: &Value) {
    if proposal_fits(id, full_value) {
        return;
    }
    let path = manual_path(id);
    answer["manual_path"] = json!(path);
    answer["manual_edit"] = json!({
        "path": path,
        "reason": "value_too_large_for_mcp_arguments",
        "mcp_arguments_limit_bytes": MAX_AGENT_CALL_BYTES,
    });
}

fn wire_len(value: &Value) -> Result<usize, ToolError> {
    serde_json::to_vec(value)
        .map(|bytes| bytes.len())
        .map_err(|_| ToolError::new(ToolErrorCode::Internal))
}

fn too_large_response(
    id: SettingId,
    role: &RoleProjection,
    revision: i64,
    obs: &Observation,
    selected: Value,
    serialized_bytes: usize,
) -> Value {
    let meta = meta(id);
    let path = manual_path(id);
    let mut answer = detail_base(id, role);
    answer["value"] = Value::Null;
    answer["value_complete"] = json!(false);
    answer["revision"] = json!(revision);
    apply_observation(&mut answer, obs, meta.scope, false);
    answer["selected"] = selected;
    answer["next_cursor"] = Value::Null;
    answer["read_proof"] = Value::Null;
    answer["manual_path"] = json!(path);
    answer["manual_edit"] = json!({
        "path": path,
        "reason": "value_too_large",
        "limit_bytes": MAX_SETTINGS_PAGE_BYTES,
    });
    answer["too_large"] = json!({
        "serialized_bytes": serialized_bytes,
        "page_limit_bytes": MAX_SETTINGS_PAGE_BYTES,
        "mcp_arguments_limit_bytes": MAX_AGENT_CALL_BYTES,
    });
    answer
}

async fn restore_generation(conn: &mut PgConnection) -> Result<Uuid, sqlx::Error> {
    sqlx::query_scalar::<_, Uuid>("select restore_generation from installation")
        .fetch_optional(&mut *conn)
        .await?
        .ok_or(sqlx::Error::RowNotFound)
}

async fn source_and_saved(
    conn: &mut PgConnection,
    owner: Uuid,
    id: SettingId,
    snippet: Option<Uuid>,
    schedule: Option<Uuid>,
    cloud_configured: bool,
) -> Result<(String, bool), sqlx::Error> {
    let (source, saved) = match id {
        SettingId::ProviderBilling => (
            "stored",
            sqlx::query_scalar::<_, bool>(
                "select exists(select 1 from provider_billing where owner_id=$1)",
            )
            .bind(owner)
            .fetch_one(&mut *conn)
            .await?,
        ),
        SettingId::LimitDisplay => (
            "stored",
            sqlx::query_scalar::<_, bool>(
                "select exists(select 1 from limit_display where owner_id=$1)",
            )
            .bind(owner)
            .fetch_one(&mut *conn)
            .await?,
        ),
        SettingId::LimitThresholds | SettingId::OwnerReserve => (
            "stored",
            sqlx::query_scalar::<_, bool>(
                "select exists(select 1 from limit_settings where owner_id=$1)",
            )
            .bind(owner)
            .fetch_one(&mut *conn)
            .await?,
        ),
        SettingId::Hibernate => (
            "stored",
            sqlx::query_scalar::<_, bool>(
                "select exists(select 1 from hibernate_settings where owner_id=$1)",
            )
            .bind(owner)
            .fetch_one(&mut *conn)
            .await?,
        ),
        SettingId::PromptSuggestions => (
            "stored",
            sqlx::query_scalar::<_, bool>(
                "select exists(select 1 from prompt_suggestion_settings where owner_id=$1)",
            )
            .bind(owner)
            .fetch_one(&mut *conn)
            .await?,
        ),
        SettingId::AgentReminders => (
            "stored",
            sqlx::query_scalar::<_, bool>(
                "select exists(select 1 from agent_reminder_settings where owner_id=$1)",
            )
            .bind(owner)
            .fetch_one(&mut *conn)
            .await?,
        ),
        SettingId::ClaudeAutoMemory => (
            "stored",
            sqlx::query_scalar::<_, bool>(
                "select exists(select 1 from claude_auto_memory_settings where owner_id=$1)",
            )
            .bind(owner)
            .fetch_one(&mut *conn)
            .await?,
        ),
        SettingId::DictationTerms => (
            "stored",
            sqlx::query_scalar::<_, bool>(
                "select exists(select 1 from dictation_terms where owner_id=$1)",
            )
            .bind(owner)
            .fetch_one(&mut *conn)
            .await?,
        ),
        SettingId::Snippet => match snippet {
            Some(_) => ("stored", true),
            None => ("new_object", false),
        },
        SettingId::Schedule => match schedule {
            Some(_) => ("stored", true),
            None => ("new_object", false),
        },
        SettingId::CloudBudget | SettingId::CloudBlock => {
            if cloud_configured {
                ("stored", true)
            } else {
                ("unconfigured", false)
            }
        }
    };
    if !saved
        && matches!(
            id,
            SettingId::ProviderBilling
                | SettingId::LimitDisplay
                | SettingId::LimitThresholds
                | SettingId::OwnerReserve
                | SettingId::Hibernate
                | SettingId::PromptSuggestions
                | SettingId::AgentReminders
                | SettingId::ClaudeAutoMemory
                | SettingId::DictationTerms
        )
    {
        return Ok(("default".to_owned(), false));
    }
    Ok((source.to_owned(), saved))
}

fn snippet_authorized(scope: &str, project_key: &str, role: &RoleProjection) -> bool {
    match scope {
        "global" => true,
        "project" => project_key == role.workdir,
        _ => false,
    }
}

fn snippet_safe(title: &str, body: &str) -> bool {
    crate::memory::secrets::scan(title).is_none() && crate::memory::secrets::scan(body).is_none()
}

struct VisibleSnippet {
    scope: String,
    project_key: String,
    title: String,
    body: String,
    revision: i64,
}

async fn visible_snippet(
    conn: &mut PgConnection,
    owner: Uuid,
    id: Uuid,
    role: &RoleProjection,
) -> Result<Option<VisibleSnippet>, sqlx::Error> {
    let row: Option<(String, String, String, String, i64)> = sqlx::query_as(
        "select scope, project_key, title, body, revision from message_snippets
          where owner_id=$1 and id=$2 and deleted_at is null",
    )
    .bind(owner)
    .bind(id)
    .fetch_optional(&mut *conn)
    .await?;
    Ok(row.and_then(|(scope, project_key, title, body, revision)| {
        (snippet_authorized(&scope, &project_key, role) && snippet_safe(&title, &body)).then_some(
            VisibleSnippet {
                scope,
                project_key,
                title,
                body,
                revision,
            },
        )
    }))
}

async fn snippet_items(
    conn: &mut PgConnection,
    owner: Uuid,
    role: &RoleProjection,
) -> Result<Vec<Value>, sqlx::Error> {
    let rows: Vec<(Uuid, String, String, String, String, i64)> = sqlx::query_as(
        "select id, scope, project_key, title, body, revision from message_snippets
          where owner_id=$1 and deleted_at is null
          order by scope, project_key, position, created_at, id",
    )
    .bind(owner)
    .fetch_all(&mut *conn)
    .await?;
    Ok(rows
        .into_iter()
        .filter(|(_, scope, project_key, title, body, _)| {
            snippet_authorized(scope, project_key, role) && snippet_safe(title, body)
        })
        .map(|(id, scope, project_key, title, _, revision)| {
            json!({
                "id": id,
                "scope": scope,
                "project_key": project_key,
                "title": title,
                "revision": revision,
            })
        })
        .collect())
}

fn json_has_scanner_hidden(value: &Value) -> bool {
    match value {
        Value::String(text) => text_is_scanner_hidden(text),
        Value::Array(items) => items.iter().any(json_has_scanner_hidden),
        Value::Object(map) => map.values().any(json_has_scanner_hidden),
        _ => false,
    }
}

fn schedule_text_safe(name: &str, prompt: &str, title_template: &str, target: &Value) -> bool {
    !text_is_scanner_hidden(name)
        && !text_is_scanner_hidden(prompt)
        && !text_is_scanner_hidden(title_template)
        && !json_has_scanner_hidden(target)
}

fn schedule_value_safe(value: &Value) -> bool {
    let string = |field: &str| value.get(field).and_then(Value::as_str).unwrap_or_default();
    schedule_text_safe(
        string("name"),
        string("prompt"),
        string("title_template"),
        &value["target"],
    )
}

fn sanitize_schedule_display(value: &mut Value) {
    if value
        .get("machine_name")
        .and_then(Value::as_str)
        .is_some_and(text_is_scanner_hidden)
    {
        let id = value["target"]["machine_id"]
            .as_str()
            .filter(|id| Uuid::parse_str(id).is_ok())
            .unwrap_or_default()
            .to_owned();
        value["machine_name"] = json!(id);
    }
    for field in ["parent_title", "group_name"] {
        if value
            .get(field)
            .and_then(Value::as_str)
            .is_some_and(text_is_scanner_hidden)
        {
            value[field] = Value::Null;
        }
    }
}

async fn schedule_target_visible(
    conn: &mut PgConnection,
    config: &SessionToolsConfig,
    caller: &Caller,
    owner: Uuid,
    target: &crate::schedules::ScheduleTarget,
) -> Result<bool, ToolError> {
    let conversation_id = match target {
        crate::schedules::ScheduleTarget::ExistingSession { conversation_id }
        | crate::schedules::ScheduleTarget::SessionReport { conversation_id } => *conversation_id,
        crate::schedules::ScheduleTarget::NewSession { .. } => return Ok(true),
    };
    let Some(session) = access::session_any_in_tx(conn, owner, caller.conversation_id).await?
    else {
        return Ok(false);
    };
    match access::target_in_tx(conn, config, &session, owner, conversation_id).await {
        Ok(_) => Ok(true),
        Err(error) if error.code == ToolErrorCode::SessionNotFound => Ok(false),
        Err(error) => Err(error),
    }
}

type ScheduleRow = (
    Uuid,
    String,
    bool,
    i64,
    Option<String>,
    Option<String>,
    Value,
    String,
    String,
    String,
    String,
);

async fn schedule_items(
    conn: &mut PgConnection,
    context: &ToolContext,
    caller: &Caller,
    role: &RoleProjection,
) -> Result<Vec<Value>, ToolError> {
    let rows: Vec<ScheduleRow> = sqlx::query_as(
        "select id,name,enabled,visible_revision,go_intent,go_account,target,prompt,
                title_template,cron,timezone
           from schedules
          where owner_id=$1 and memory_domain=$2 order by created_at desc,id desc",
    )
    .bind(caller.owner_id)
    .bind(role.domain.as_deref())
    .fetch_all(&mut *conn)
    .await?;
    let mut visible_rows = Vec::new();
    for (
        id,
        name,
        enabled,
        revision,
        go_intent,
        go_account,
        target,
        prompt,
        title_template,
        cron,
        timezone,
    ) in rows
    {
        if !schedule_text_safe(&name, &prompt, &title_template, &target) {
            continue;
        }
        let target: crate::schedules::ScheduleTarget =
            serde_json::from_value(target).map_err(|error| sqlx::Error::Decode(Box::new(error)))?;
        if !schedule_target_visible(conn, &context.config, caller, caller.owner_id, &target).await?
        {
            continue;
        }
        visible_rows.push((
            id, name, enabled, revision, go_intent, go_account, cron, timezone,
        ));
    }
    let mut out = Vec::with_capacity(visible_rows.len());
    for (id, name, enabled, revision, go_intent, go_account, cron, timezone) in visible_rows {
        let intent = crate::schedules::ScheduleGoIntent::from_columns(go_intent, go_account)?;
        let account = match &intent {
            crate::schedules::ScheduleGoIntent::Explicit(account) => Some(account.clone()),
            crate::schedules::ScheduleGoIntent::Absent
            | crate::schedules::ScheduleGoIntent::Auto
            | crate::schedules::ScheduleGoIntent::NativeAuto => None,
        };
        let go_intent = crate::schedules::ScheduleGoIntentValue::from_intent(&intent);
        out.push(json!({
            "id": id,
            "name": name,
            "enabled": enabled,
            "cron": cron,
            "timezone": timezone,
            "revision": revision,
            "go_intent": go_intent,
            "go_account": account,
        }));
    }
    Ok(out)
}

/// Проверенный вид настройки и выбранный объект: общая группа для чтения и доказательств.
#[derive(Clone, Copy)]
pub(crate) struct SettingTarget {
    pub(crate) id: SettingId,
    pub(crate) snippet: Option<Uuid>,
    pub(crate) schedule: Option<Uuid>,
}

async fn fetch_current_for_reader(
    limits: &LimitsConfig,
    config: &SessionToolsConfig,
    caller: &Caller,
    role: &RoleProjection,
    target: SettingTarget,
    conn: &mut PgConnection,
) -> Result<Current, ToolError> {
    let SettingTarget {
        id,
        snippet,
        schedule,
    } = target;
    match id {
        SettingId::Snippet => {
            let Some(snippet_id) = snippet else {
                return Ok(Current {
                    value: Value::Null,
                    revision: 0,
                });
            };
            let Some(snippet) = visible_snippet(conn, caller.owner_id, snippet_id, role).await?
            else {
                return Err(not_found());
            };
            Ok(Current {
                value: json!({"title": snippet.title, "body": snippet.body}),
                revision: snippet.revision,
            })
        }
        SettingId::Schedule => {
            let domain = if role.domain.is_some() {
                role.domain.as_deref()
            } else {
                None
            };
            let mut current = current(conn, caller.owner_id, limits, id, snippet, schedule, domain)
                .await
                .map_err(|error| match error {
                    sqlx::Error::RowNotFound => not_found(),
                    error => error.into(),
                })?;
            if let Some(schedule_id) = schedule {
                if !schedule_value_safe(&current.value) {
                    return Err(not_found());
                }
                sanitize_schedule_display(&mut current.value);
                let target: crate::schedules::ScheduleTarget =
                    serde_json::from_value(current.value["target"].clone())
                        .map_err(|_| not_found())?;
                if !schedule_target_visible(conn, config, caller, caller.owner_id, &target).await? {
                    return Err(not_found());
                }
                let visible_revision: Option<i64> = sqlx::query_scalar(
                    "select visible_revision from schedules where id=$1 and owner_id=$2",
                )
                .bind(schedule_id)
                .bind(caller.owner_id)
                .fetch_optional(&mut *conn)
                .await?;
                current.revision = visible_revision.ok_or_else(not_found)?;
            }
            Ok(current)
        }
        _ => {
            let domain = if id == SettingId::Schedule {
                role.domain.as_deref()
            } else {
                None
            };
            current(conn, caller.owner_id, limits, id, snippet, schedule, domain)
                .await
                .map_err(|error| match error {
                    sqlx::Error::RowNotFound => not_found(),
                    error => error.into(),
                })
        }
    }
}

/// Видимое значение и приватное полное основание одного предмета настройки.
#[derive(Clone, Debug)]
pub(crate) struct SettingEvidence {
    pub(crate) current: Current,
    pub(crate) basis: Value,
    pub(crate) projection_hash: String,
    pub(crate) access_fingerprint: String,
    pub(crate) hidden: bool,
    pub(crate) source: String,
    pub(crate) saved: bool,
}

pub(crate) fn setting_evidence_identity(
    id: SettingId,
    snippet: Option<Uuid>,
    schedule: Option<Uuid>,
) -> (String, Option<Uuid>) {
    match id {
        SettingId::Snippet => ("snippet".to_owned(), snippet),
        SettingId::Schedule => ("schedule".to_owned(), schedule),
        _ => (format!("setting:{}", id.as_str()), None),
    }
}

pub(crate) fn setting_evidence_binding(
    id: SettingId,
    snippet: Option<Uuid>,
    schedule: Option<Uuid>,
    evidence: &SettingEvidence,
) -> EvidenceBinding {
    let (kind, resource_id) = setting_evidence_identity(id, snippet, schedule);
    EvidenceBinding {
        kind,
        resource_id,
        projection_hash: evidence.projection_hash.clone(),
        visible_revision: evidence.current.revision,
        basis: evidence.basis.clone(),
        access_fingerprint: evidence.access_fingerprint.clone(),
    }
}

pub(crate) fn role_dependency_key(conversation: Uuid) -> String {
    format!("role:{conversation}")
}

pub(crate) fn machine_dependency_key(machine: Uuid) -> String {
    format!("machine:{machine}")
}

pub(crate) fn schedule_target_dependency_keys(
    target: &crate::schedules::ScheduleTarget,
) -> Vec<String> {
    match target {
        crate::schedules::ScheduleTarget::ExistingSession { conversation_id }
        | crate::schedules::ScheduleTarget::SessionReport { conversation_id } => {
            vec![role_dependency_key(*conversation_id)]
        }
        crate::schedules::ScheduleTarget::NewSession { machine_id, .. } => {
            vec![machine_dependency_key(*machine_id)]
        }
    }
}

pub(crate) fn schedule_dependency_keys(
    conversation: Uuid,
    schedule_id: Uuid,
    target: &crate::schedules::ScheduleTarget,
) -> Vec<String> {
    let mut keys = vec![
        role_dependency_key(conversation),
        format!("value:schedule:{schedule_id}"),
    ];
    keys.extend(schedule_target_dependency_keys(target));
    keys
}

fn simple_setting_dependency_key(id: SettingId, owner: Uuid) -> String {
    match id {
        SettingId::ProviderBilling => format!("value:provider_billing:{owner}"),
        SettingId::LimitDisplay => format!("value:limit_display:{owner}"),
        SettingId::LimitThresholds => format!("setting:limit_thresholds:{owner}"),
        SettingId::OwnerReserve => format!("setting:owner_reserve:{owner}"),
        SettingId::Hibernate => format!("value:hibernate_settings:{owner}"),
        SettingId::PromptSuggestions => format!("value:prompt_suggestion_settings:{owner}"),
        SettingId::AgentReminders => format!("value:agent_reminder_settings:{owner}"),
        SettingId::ClaudeAutoMemory => format!("value:claude_auto_memory_settings:{owner}"),
        SettingId::CloudBudget => "value:cloud_budget".to_owned(),
        SettingId::CloudBlock => "value:cloud_block".to_owned(),
        SettingId::DictationTerms => format!("setting:dictation_terms:{owner}"),
        SettingId::Snippet | SettingId::Schedule => String::new(),
    }
}

async fn schedule_basis(
    conn: &mut PgConnection,
    schedule: &crate::schedules::Schedule,
    visible_revision: i64,
    domain: Option<&str>,
) -> Result<Value, sqlx::Error> {
    let go_native_choice: Option<Value> =
        sqlx::query_scalar("select go_native_choice from schedules where id=$1 and owner_id=$2")
            .bind(schedule.id)
            .bind(schedule.owner_id)
            .fetch_one(&mut *conn)
            .await?;
    Ok(json!({
        "id": schedule.id,
        "name": &schedule.name,
        "enabled": schedule.enabled,
        "cron": &schedule.cron,
        "timezone": &schedule.timezone,
        "target": serde_json::to_value(&schedule.target).unwrap_or(Value::Null),
        "prompt": &schedule.prompt,
        "precheck": &schedule.precheck,
        "precheck_timeout_seconds": schedule.precheck_timeout_seconds,
        "catch_up_minutes": schedule.catch_up_minutes,
        "overlap": serde_json::to_value(schedule.overlap).unwrap_or(Value::Null),
        "title_template": &schedule.title_template,
        "go_intent": serde_json::to_value(&schedule.go_intent).unwrap_or(Value::Null),
        "go_account": &schedule.go_account,
        "go_native_choice": &go_native_choice,
        "raw_revision": schedule.revision,
        "visible_revision": visible_revision,
        "memory_domain": domain,
    }))
}

pub(crate) async fn setting_evidence(
    context: &ToolContext,
    caller: &Caller,
    role: &RoleProjection,
    id: SettingId,
    snippet: Option<Uuid>,
    schedule: Option<Uuid>,
    conn: &mut PgConnection,
) -> Result<SettingEvidence, ToolError> {
    setting_evidence_live(
        conn,
        caller,
        role,
        SettingTarget {
            id,
            snippet,
            schedule,
        },
        &context.limits,
        context.cloud.is_some(),
        &context.config,
    )
    .await
}

pub(crate) async fn setting_evidence_live(
    conn: &mut PgConnection,
    caller: &Caller,
    role: &RoleProjection,
    target: SettingTarget,
    limits: &LimitsConfig,
    cloud_configured: bool,
    config: &SessionToolsConfig,
) -> Result<SettingEvidence, ToolError> {
    let SettingTarget {
        id,
        snippet,
        schedule,
    } = target;
    match id {
        SettingId::DictationTerms => {
            let raw = current(conn, caller.owner_id, limits, id, None, None, None)
                .await
                .map_err(|error| match error {
                    sqlx::Error::RowNotFound => not_found(),
                    error => error.into(),
                })?;
            let projected = project_dictation(raw.clone());
            let visible = projected.current;
            let (source, saved) = if projected.hidden {
                let nonempty = visible
                    .value
                    .get("terms")
                    .and_then(Value::as_array)
                    .is_some_and(|terms| !terms.is_empty());
                if nonempty {
                    ("stored".to_owned(), true)
                } else {
                    ("default".to_owned(), false)
                }
            } else {
                source_and_saved(conn, caller.owner_id, id, None, None, cloud_configured).await?
            };
            let mut basis = json!({
                "raw_value": &raw.value,
                "raw_revision": raw.revision,
                "hidden": projected.hidden,
            });
            let keys = vec![
                role_dependency_key(caller.conversation_id),
                simple_setting_dependency_key(id, caller.owner_id),
            ];
            settings_evidence::attach_dependencies(conn, &mut basis, &keys).await?;
            let access_fingerprint = settings_evidence::access_hash(
                json!({"owner": caller.owner_id, "kind": "dictation_terms"}),
            );
            let projection_hash =
                settings_evidence::projection_hash(&visible.value, visible.revision);
            Ok(SettingEvidence {
                current: visible,
                basis,
                projection_hash,
                access_fingerprint,
                hidden: projected.hidden,
                source,
                saved,
            })
        }
        SettingId::Snippet => match snippet {
            None => {
                let visible = Current {
                    value: Value::Null,
                    revision: 0,
                };
                let mut basis = json!({"new_object": "snippet"});
                let keys = vec![role_dependency_key(caller.conversation_id)];
                settings_evidence::attach_dependencies(conn, &mut basis, &keys).await?;
                let access_fingerprint = settings_evidence::access_hash(
                    json!({"owner": caller.owner_id, "kind": "snippet", "new_object": true}),
                );
                let projection_hash =
                    settings_evidence::projection_hash(&visible.value, visible.revision);
                Ok(SettingEvidence {
                    current: visible,
                    basis,
                    projection_hash,
                    access_fingerprint,
                    hidden: false,
                    source: "new_object".to_owned(),
                    saved: false,
                })
            }
            Some(snippet_id) => {
                let Some(raw) = visible_snippet(conn, caller.owner_id, snippet_id, role).await?
                else {
                    return Err(not_found());
                };
                let visible = Current {
                    value: json!({"title": &raw.title, "body": &raw.body}),
                    revision: raw.revision,
                };
                let mut basis = json!({
                    "scope": &raw.scope,
                    "project_key": &raw.project_key,
                    "title": &raw.title,
                    "body": &raw.body,
                    "revision": raw.revision,
                    "safe": true,
                });
                let keys = vec![
                    role_dependency_key(caller.conversation_id),
                    format!("value:snippet:{snippet_id}"),
                ];
                settings_evidence::attach_dependencies(conn, &mut basis, &keys).await?;
                let access_fingerprint = settings_evidence::access_hash(json!({
                    "owner": caller.owner_id,
                    "snippet": snippet_id,
                    "scope": &raw.scope,
                    "project_key": &raw.project_key,
                    "workdir": &role.workdir,
                    "domain": &role.domain,
                }));
                let projection_hash =
                    settings_evidence::projection_hash(&visible.value, visible.revision);
                Ok(SettingEvidence {
                    current: visible,
                    basis,
                    projection_hash,
                    access_fingerprint,
                    hidden: false,
                    source: "stored".to_owned(),
                    saved: true,
                })
            }
        },
        SettingId::Schedule => match schedule {
            None => {
                let visible = Current {
                    value: Value::Null,
                    revision: 0,
                };
                let mut basis = json!({
                    "new_object": "schedule",
                    "memory_domain": &role.domain,
                });
                let keys = vec![role_dependency_key(caller.conversation_id)];
                settings_evidence::attach_dependencies(conn, &mut basis, &keys).await?;
                let access_fingerprint = settings_evidence::access_hash(json!({
                    "owner": caller.owner_id,
                    "kind": "schedule",
                    "new_object": true,
                    "domain": &role.domain,
                }));
                let projection_hash =
                    settings_evidence::projection_hash(&visible.value, visible.revision);
                Ok(SettingEvidence {
                    current: visible,
                    basis,
                    projection_hash,
                    access_fingerprint,
                    hidden: false,
                    source: "new_object".to_owned(),
                    saved: false,
                })
            }
            Some(schedule_id) => {
                let visible = fetch_current_for_reader(
                    limits,
                    config,
                    caller,
                    role,
                    SettingTarget {
                        id,
                        snippet: None,
                        schedule: Some(schedule_id),
                    },
                    conn,
                )
                .await?;
                let raw = schedules::get_scoped(
                    conn,
                    caller.owner_id,
                    schedule_id,
                    role.domain.as_deref(),
                )
                .await?
                .ok_or_else(not_found)?;
                let hidden = raw
                    .precheck
                    .as_deref()
                    .is_some_and(|text| !text.trim().is_empty());
                let mut basis =
                    schedule_basis(conn, &raw, visible.revision, role.domain.as_deref()).await?;
                let keys =
                    schedule_dependency_keys(caller.conversation_id, schedule_id, &raw.target);
                settings_evidence::attach_dependencies(conn, &mut basis, &keys).await?;
                let access_fingerprint = settings_evidence::access_hash(json!({
                    "owner": caller.owner_id,
                    "schedule": schedule_id,
                    "domain": &role.domain,
                    "target_visible": true,
                }));
                let projection_hash =
                    settings_evidence::projection_hash(&visible.value, visible.revision);
                Ok(SettingEvidence {
                    current: visible,
                    basis,
                    projection_hash,
                    access_fingerprint,
                    hidden,
                    source: "stored".to_owned(),
                    saved: true,
                })
            }
        },
        _ => {
            let visible = fetch_current_for_reader(
                limits,
                config,
                caller,
                role,
                SettingTarget {
                    id,
                    snippet,
                    schedule,
                },
                conn,
            )
            .await?;
            let (source, saved) = source_and_saved(
                conn,
                caller.owner_id,
                id,
                snippet,
                schedule,
                cloud_configured,
            )
            .await?;
            let mut basis = json!({
                "value": &visible.value,
                "revision": visible.revision,
                "source": &source,
                "saved": saved,
            });
            let keys = vec![
                role_dependency_key(caller.conversation_id),
                simple_setting_dependency_key(id, caller.owner_id),
            ];
            settings_evidence::attach_dependencies(conn, &mut basis, &keys).await?;
            let access_fingerprint = settings_evidence::access_hash(json!({
                "owner": caller.owner_id,
                "setting": id.as_str(),
                "cloud_configured": cloud_configured,
            }));
            let projection_hash =
                settings_evidence::projection_hash(&visible.value, visible.revision);
            Ok(SettingEvidence {
                current: visible,
                basis,
                projection_hash,
                access_fingerprint,
                hidden: false,
                source,
                saved,
            })
        }
    }
}

pub(crate) async fn mark_setting_read_incomplete(
    conn: &mut PgConnection,
    caller: &Caller,
    id: SettingId,
    snippet: Option<Uuid>,
    schedule: Option<Uuid>,
) -> Result<(), sqlx::Error> {
    let (kind, resource_id) = setting_evidence_identity(id, snippet, schedule);
    settings_evidence::mark_read_incomplete(conn, caller, &kind, resource_id).await
}

async fn attach_setting_proof(
    conn: &mut PgConnection,
    caller: &Caller,
    role: &RoleProjection,
    target: SettingTarget,
    evidence: &SettingEvidence,
    answer: &mut Value,
) -> Result<(), ToolError> {
    let SettingTarget {
        id,
        snippet,
        schedule,
    } = target;
    if wire_len(answer)? + 96 > MAX_SETTINGS_PAGE_BYTES {
        mark_setting_read_incomplete(conn, caller, id, snippet, schedule).await?;
        answer["read_proof"] = Value::Null;
        return Ok(());
    }
    let binding = setting_evidence_binding(id, snippet, schedule, evidence);
    let role_fingerprint = role.rights_fingerprint(caller.owner_id, caller.conversation_id);
    let token =
        settings_evidence::issue_read_proof(conn, caller, &role_fingerprint, &binding).await?;
    answer["read_proof"] = json!(token);
    Ok(())
}

struct DictationProjection {
    current: Current,
    hidden: bool,
}

fn project_dictation(current: Current) -> DictationProjection {
    let terms = current
        .value
        .get("terms")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let mut visible = Vec::with_capacity(terms.len());
    let mut hidden = false;
    for term in terms {
        let safe = term
            .get("pattern")
            .and_then(Value::as_str)
            .is_some_and(|text| crate::memory::secrets::scan(text).is_none())
            && term
                .get("replacement")
                .and_then(Value::as_str)
                .is_some_and(|text| crate::memory::secrets::scan(text).is_none());
        if safe {
            visible.push(term);
        } else {
            hidden = true;
        }
    }
    let value = if hidden {
        json!({"terms": visible})
    } else {
        current.value
    };
    let revision = if hidden {
        revision_of(&value)
    } else {
        current.revision
    };
    DictationProjection {
        current: Current { value, revision },
        hidden,
    }
}

async fn serve_list(
    context: &ToolContext,
    caller: &Caller,
    id: SettingId,
    role: &RoleProjection,
    conn: &mut PgConnection,
    requested_limit: Option<usize>,
    cursor: Option<(&str, &ListState)>,
) -> Result<Value, ToolError> {
    let items = match id {
        SettingId::Snippet => snippet_items(conn, caller.owner_id, role).await?,
        SettingId::Schedule => schedule_items(conn, context, caller, role).await?,
        _ => return Err(invalid("not a list setting")),
    };
    let fingerprint = items_fingerprint(&items);
    let rights_fingerprint = role.rights_fingerprint(caller.owner_id, caller.conversation_id);
    let domain = role.domain.clone();
    let (offset, limit) = if let Some((token, state)) = cursor {
        if token.is_empty()
            || state.owner_id != caller.owner_id
            || state.conversation_id != caller.conversation_id
            || state.setting != id
            || state.domain != domain
            || state.rights_fingerprint != rights_fingerprint
            || state.fingerprint != fingerprint
        {
            return Err(refresh());
        }
        if let Some(limit) = requested_limit
            && limit != state.limit
        {
            return Err(invalid("limit does not match the continuation"));
        }
        (state.offset, state.limit)
    } else {
        (0, requested_limit.unwrap_or(DEFAULT_SETTINGS_PAGE))
    };
    let total = items.len();
    let start = offset.min(total);
    let remaining = total - start;
    let mut take = remaining.min(limit);
    if take == 0 {
        return Ok(list_answer(id, role, &[], limit, total, false, Value::Null));
    }
    loop {
        let has_more = start + take < total;
        let placeholder = if has_more {
            json!("x".repeat(32))
        } else {
            Value::Null
        };
        let mut answer = list_answer(
            id,
            role,
            &items[start..start + take],
            limit,
            total,
            has_more,
            placeholder,
        );
        let bytes = wire_len(&answer)?;
        if bytes <= MAX_SETTINGS_PAGE_BYTES {
            if has_more {
                let token = store_continuation(Continuation::List(ListState {
                    owner_id: caller.owner_id,
                    conversation_id: caller.conversation_id,
                    setting: id,
                    domain,
                    rights_fingerprint: rights_fingerprint.clone(),
                    fingerprint: fingerprint.clone(),
                    offset: start + take,
                    limit,
                    expires_at: expiry(),
                }));
                answer["next_cursor"] = json!(token);
                answer["page"]["next_cursor"] = json!(token);
            }
            return Ok(answer);
        }
        if take == 1 {
            let observed_at = observed_at(conn).await?;
            let obs = observation(
                observed_at,
                "list",
                false,
                &Value::Null,
                Value::Null,
                id,
                "list_reference".to_owned(),
            );
            return Ok(too_large_response(
                id,
                role,
                items[start]["revision"].as_i64().unwrap_or(0),
                &obs,
                Value::Null,
                bytes,
            ));
        }
        take -= 1;
    }
}

fn list_answer(
    id: SettingId,
    role: &RoleProjection,
    items: &[Value],
    limit: usize,
    total: usize,
    has_more: bool,
    next_cursor: Value,
) -> Value {
    let meta = meta(id);
    let mut answer = detail_base(id, role);
    answer["value"] = Value::Null;
    answer["revision"] = json!(0);
    answer["source"] = json!("list");
    answer["saved"] = Value::Null;
    answer["effective"] = Value::Null;
    answer["provenance"] = json!({
        "source": "list",
        "saved": false,
        "defaulted": false,
        "scope": meta.scope,
        "basis": "owner_list",
        "default_name": null,
        "effective_basis": "list_reference",
    });
    answer["selected"] = Value::Null;
    answer["value_complete"] = json!(true);
    answer["next_cursor"] = next_cursor.clone();
    answer["page"] = json!({
        "limit": limit,
        "count": items.len(),
        "total": total,
        "has_more": has_more,
        "next_cursor": next_cursor,
    });
    match id {
        SettingId::Snippet => answer["snippets"] = json!(items),
        SettingId::Schedule => answer["schedules"] = json!(items),
        _ => {}
    }
    answer
}

fn json_char_len(ch: char) -> usize {
    match ch {
        '"' | '\\' | '\u{8}' | '\u{c}' | '\n' | '\r' | '\t' => 2,
        ch if (ch as u32) < 0x20 => 6,
        ch => ch.len_utf8(),
    }
}

fn next_text_end(text: &str, start: usize, budget: usize) -> usize {
    let mut escaped = 0_usize;
    let mut end = start;
    for (offset, ch) in text[start..].char_indices() {
        let size = json_char_len(ch);
        if end > start && escaped + size > budget {
            break;
        }
        escaped += size;
        end = start + offset + ch.len_utf8();
    }
    if end == start && start < text.len() {
        end = start + text[start..].chars().next().map_or(0, char::len_utf8);
    }
    end
}

fn text_parts(text: &str, budget: usize) -> usize {
    let mut parts = 0;
    let mut offset = 0;
    while offset < text.len() {
        let end = next_text_end(text, offset, budget);
        offset = end;
        parts += 1;
    }
    parts.max(1)
}

#[allow(clippy::too_many_arguments)]
fn text_read_json(
    field: &str,
    part: usize,
    parts: usize,
    offset: usize,
    end: usize,
    total_bytes: usize,
    content_hash: &str,
    revision: i64,
    complete: bool,
    content: &str,
    next_cursor: &Option<String>,
) -> Value {
    json!({
        "field": field,
        "part": part,
        "parts": parts,
        "offset": offset,
        "end": end,
        "total_bytes": total_bytes,
        "sha256": content_hash,
        "revision": revision,
        "complete": complete,
        "content": content,
        "next_cursor": next_cursor,
    })
}

async fn render_terms(
    context: &ToolContext,
    caller: &Caller,
    role: &RoleProjection,
    current: Current,
    observation: &Observation,
    requested_limit: Option<usize>,
    cursor: Option<&NamedListState>,
) -> Result<Value, ToolError> {
    let _ = context;
    let meta = meta(SettingId::DictationTerms);
    if !proposal_fits(SettingId::DictationTerms, &current.value) {
        let bytes = wire_len(&current.value)?;
        return Ok(too_large_response(
            SettingId::DictationTerms,
            role,
            current.revision,
            observation,
            Value::Null,
            bytes,
        ));
    }
    let terms = current.value["terms"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    // Отпечаток видимых терминов включает их порядок и значения, а ревизия словаря —
    // дайджест того же значения: скрытые термины его не меняют, видимые меняют.
    let fingerprint = items_fingerprint(&terms);
    let rights_fingerprint = role.rights_fingerprint(caller.owner_id, caller.conversation_id);
    let (offset, limit) = if let Some(state) = cursor {
        if state.owner_id != caller.owner_id
            || state.conversation_id != caller.conversation_id
            || state.key != "dictation_terms"
            || state.rights_fingerprint != rights_fingerprint
            || state.fingerprint != fingerprint
        {
            return Err(refresh());
        }
        if let Some(limit) = requested_limit
            && limit != state.limit
        {
            return Err(invalid("limit does not match the continuation"));
        }
        (state.offset, state.limit)
    } else {
        (0, requested_limit.unwrap_or(DEFAULT_SETTINGS_PAGE))
    };
    let total = terms.len();
    let start = offset.min(total);
    let remaining = total - start;
    let paged_initially = total > limit || cursor.is_some() || start > 0;
    let mut take = remaining.min(limit);
    if total > 0 && take == 0 {
        // Повтор уже пройденного последнего курсора возвращает пустой хвост, не новую страницу.
        let mut answer = detail_base(SettingId::DictationTerms, role);
        answer["value"] = json!({"terms": []});
        answer["value_complete"] = json!(true);
        answer["revision"] = json!(current.revision);
        apply_observation(&mut answer, observation, meta.scope, false);
        answer["selected"] = Value::Null;
        answer["next_cursor"] = Value::Null;
        answer["terms_read"] = json!({
            "offset": start,
            "end": start,
            "total_items": total,
            "complete": true,
            "next_cursor": Value::Null,
        });
        return Ok(answer);
    }
    loop {
        let has_more = start + take < total;
        let placeholder = if has_more {
            json!("x".repeat(32))
        } else {
            Value::Null
        };
        let page_terms = if start + take <= total {
            terms[start..start + take].to_vec()
        } else {
            Vec::new()
        };
        let paged = paged_initially || take < total || start > 0;
        let mut answer = detail_base(SettingId::DictationTerms, role);
        answer["value"] = json!({"terms": page_terms});
        answer["value_complete"] = json!(!has_more);
        answer["revision"] = json!(current.revision);
        apply_observation(&mut answer, observation, meta.scope, !paged);
        answer["selected"] = Value::Null;
        answer["next_cursor"] = placeholder.clone();
        answer["terms_read"] = json!({
            "offset": start,
            "end": start + take,
            "total_items": total,
            "complete": !has_more,
            "next_cursor": placeholder,
        });
        let bytes = wire_len(&answer)?;
        if bytes <= MAX_SETTINGS_PAGE_BYTES {
            if has_more {
                let token = store_continuation(Continuation::NamedList(NamedListState {
                    owner_id: caller.owner_id,
                    conversation_id: caller.conversation_id,
                    key: "dictation_terms".to_owned(),
                    rights_fingerprint: rights_fingerprint.clone(),
                    fingerprint: fingerprint.clone(),
                    offset: start + take,
                    limit,
                    expires_at: expiry(),
                }));
                answer["next_cursor"] = json!(token);
                answer["terms_read"]["next_cursor"] = json!(token);
            } else {
                answer["next_cursor"] = Value::Null;
                answer["terms_read"]["next_cursor"] = Value::Null;
            }
            return Ok(answer);
        }
        if take <= 1 {
            return Ok(too_large_response(
                SettingId::DictationTerms,
                role,
                current.revision,
                observation,
                Value::Null,
                bytes,
            ));
        }
        take -= 1;
    }
}

async fn finish_dictation_answer(
    conn: &mut PgConnection,
    caller: &Caller,
    role: &RoleProjection,
    evidence: &SettingEvidence,
    mut answer: Value,
) -> Result<Value, ToolError> {
    let complete = answer["value_complete"].as_bool() == Some(true)
        && answer["terms_read"]["complete"].as_bool() == Some(true)
        && answer.get("too_large").is_none();
    let empty_tail = answer["terms_read"]["total_items"]
        .as_u64()
        .is_some_and(|total| total > 0)
        && answer["terms_read"]["offset"] == answer["terms_read"]["end"];
    if complete && !empty_tail {
        attach_setting_proof(
            conn,
            caller,
            role,
            SettingTarget {
                id: SettingId::DictationTerms,
                snippet: None,
                schedule: None,
            },
            evidence,
            &mut answer,
        )
        .await?;
    } else {
        if !complete && !empty_tail {
            mark_setting_read_incomplete(conn, caller, SettingId::DictationTerms, None, None)
                .await?;
        }
        answer["read_proof"] = Value::Null;
    }
    Ok(answer)
}

async fn read_one(
    context: &ToolContext,
    caller: &Caller,
    selection: SettingSelection,
    role: &RoleProjection,
    conn: &mut PgConnection,
) -> Result<Value, ToolError> {
    let SettingSelection {
        id,
        snippet,
        schedule,
        limit: requested_limit,
    } = selection;
    let meta = meta(id);
    let cloud_configured = context.cloud.is_some();
    if matches!(id, SettingId::CloudBudget | SettingId::CloudBlock) && !cloud_configured {
        let obs = observe(conn, caller, role, id, &Value::Null, "unconfigured", false).await?;
        let mut answer = detail_base(id, role);
        answer["value"] = Value::Null;
        answer["value_complete"] = json!(true);
        answer["revision"] = json!(0);
        apply_observation(&mut answer, &obs, meta.scope, true);
        answer["configured"] = json!(false);
        answer["hint"] = json!("the cloud is not configured on this hub");
        answer["selected"] = Value::Null;
        answer["next_cursor"] = Value::Null;
        answer["read_proof"] = Value::Null;
        return Ok(answer);
    }
    let evidence = setting_evidence(context, caller, role, id, snippet, schedule, conn).await?;
    let current = evidence.current.clone();
    let source = evidence.source.clone();
    let saved = evidence.saved;
    let observation = observe(conn, caller, role, id, &current.value, &source, saved).await?;
    let selected = match (id, snippet, schedule) {
        (SettingId::Snippet, Some(object_id), _) => Some(json!({
            "kind": "snippet",
            "id": object_id,
            "label": current.value.get("title").and_then(Value::as_str).unwrap_or_default(),
            "revision": current.revision,
        })),
        (SettingId::Schedule, _, Some(object_id)) => Some(json!({
            "kind": "schedule",
            "id": object_id,
            "label": current.value.get("name").and_then(Value::as_str).unwrap_or_default(),
            "revision": current.revision,
        })),
        _ => None,
    };
    if id == SettingId::DictationTerms {
        let answer = render_terms(
            context,
            caller,
            role,
            current,
            &observation,
            requested_limit,
            None,
        )
        .await?;
        return finish_dictation_answer(conn, caller, role, &evidence, answer).await;
    }
    let (text_field, text) = match (id, snippet, schedule) {
        (SettingId::Snippet, Some(_), _) => (
            Some("body"),
            current.value.get("body").and_then(Value::as_str),
        ),
        (SettingId::Schedule, _, Some(_)) => (
            Some("prompt"),
            current.value.get("prompt").and_then(Value::as_str),
        ),
        _ => (None, None),
    };
    if let (Some(field), Some(text)) = (text_field, text) {
        let object_id = snippet.or(schedule).expect("selected text object");
        let content_hash = sha256_hex(text.as_bytes());
        let total_parts = text_parts(text, TEXT_CONTENT_JSON_BUDGET);
        let end = next_text_end(text, 0, TEXT_CONTENT_JSON_BUDGET);
        let complete = total_parts == 1;
        let rights_fingerprint = role.rights_fingerprint(caller.owner_id, caller.conversation_id);
        let restore = restore_generation(conn)
            .await
            .map_err(|error| match error {
                sqlx::Error::RowNotFound => not_found(),
                error => error.into(),
            })?;
        let domain = role.domain.clone();
        let next_cursor = if complete {
            None
        } else {
            Some(store_continuation(Continuation::Text(TextState {
                owner_id: caller.owner_id,
                conversation_id: caller.conversation_id,
                setting: id,
                object_id,
                field: field.to_owned(),
                part: 2,
                offset: end,
                total_parts,
                total_bytes: text.len(),
                revision: current.revision,
                content_hash: content_hash.clone(),
                domain,
                rights_fingerprint,
                restore_generation: restore,
                expires_at: expiry(),
            })))
        };
        let mut answer = detail_base(id, role);
        let mut value = current.value.clone();
        if complete {
            answer["value_complete"] = json!(true);
        } else {
            if let Some(object) = value.as_object_mut() {
                object.remove(field);
            }
            answer["value_complete"] = json!(false);
        }
        answer["value"] = value;
        answer["revision"] = json!(current.revision);
        apply_observation(&mut answer, &observation, meta.scope, complete);
        answer["selected"] = selected.clone().unwrap_or(Value::Null);
        answer["next_cursor"] = next_cursor.clone().map_or(Value::Null, Value::String);
        answer["text_read"] = text_read_json(
            field,
            1,
            total_parts,
            0,
            end,
            text.len(),
            &content_hash,
            current.revision,
            complete,
            &text[..end],
            &next_cursor,
        );
        apply_manual_edit_flag(&mut answer, id, &current.value);
        let bytes = wire_len(&answer)?;
        if bytes > MAX_SETTINGS_PAGE_BYTES {
            mark_setting_read_incomplete(conn, caller, id, snippet, schedule).await?;
            return Ok(too_large_response(
                id,
                role,
                current.revision,
                &observation,
                selected.unwrap_or(Value::Null),
                bytes,
            ));
        }
        if complete {
            attach_setting_proof(
                conn,
                caller,
                role,
                SettingTarget {
                    id,
                    snippet,
                    schedule,
                },
                &evidence,
                &mut answer,
            )
            .await?;
        } else {
            mark_setting_read_incomplete(conn, caller, id, snippet, schedule).await?;
            answer["read_proof"] = Value::Null;
        }
        return Ok(answer);
    }

    let mut answer = detail_base(id, role);
    answer["value"] = current.value.clone();
    answer["value_complete"] = json!(true);
    answer["revision"] = json!(current.revision);
    apply_observation(&mut answer, &observation, meta.scope, true);
    answer["selected"] = selected.clone().unwrap_or(Value::Null);
    answer["next_cursor"] = Value::Null;
    apply_manual_edit_flag(&mut answer, id, &current.value);
    let bytes = wire_len(&answer)?;
    if bytes > MAX_SETTINGS_PAGE_BYTES {
        mark_setting_read_incomplete(conn, caller, id, snippet, schedule).await?;
        return Ok(too_large_response(
            id,
            role,
            current.revision,
            &observation,
            selected.unwrap_or(Value::Null),
            bytes,
        ));
    }
    attach_setting_proof(
        conn,
        caller,
        role,
        SettingTarget {
            id,
            snippet,
            schedule,
        },
        &evidence,
        &mut answer,
    )
    .await?;
    Ok(answer)
}
fn validate_text_owner_args(
    id: SettingId,
    snippet: Option<Uuid>,
    schedule: Option<Uuid>,
    state: &TextState,
) -> Result<(), ToolError> {
    if state.setting != id {
        return Err(refresh());
    }
    match id {
        SettingId::Snippet if snippet == Some(state.object_id) => Ok(()),
        SettingId::Schedule if schedule == Some(state.object_id) => Ok(()),
        _ => Err(refresh()),
    }
}

async fn resume_text(
    context: &ToolContext,
    caller: &Caller,
    selection: SettingSelection,
    state: TextState,
    conn: &mut PgConnection,
) -> Result<Value, ToolError> {
    let SettingSelection {
        id,
        snippet,
        schedule,
        limit,
    } = selection;
    validate_text_owner_args(id, snippet, schedule, &state)?;
    if limit.is_some() {
        return Err(invalid("limit is only for list reads"));
    }
    let role = current_role(conn, caller).await?;
    let rights_fingerprint = role.rights_fingerprint(caller.owner_id, caller.conversation_id);
    if state.owner_id != caller.owner_id
        || state.conversation_id != caller.conversation_id
        || state.rights_fingerprint != rights_fingerprint
        || state.domain != role.domain
    {
        return Err(refresh());
    }
    let evidence = setting_evidence(context, caller, &role, id, snippet, schedule, conn).await?;
    let current = evidence.current.clone();
    let restore = restore_generation(conn)
        .await
        .map_err(|error| match error {
            sqlx::Error::RowNotFound => not_found(),
            error => error.into(),
        })?;
    if restore != state.restore_generation {
        return Err(refresh());
    }
    let (field, text) = match id {
        SettingId::Snippet => ("body", current.value.get("body").and_then(Value::as_str)),
        SettingId::Schedule => (
            "prompt",
            current.value.get("prompt").and_then(Value::as_str),
        ),
        _ => return Err(refresh()),
    };
    let Some(text) = text else {
        return Err(refresh());
    };
    if state.field != field
        || state.revision != current.revision
        || state.content_hash != sha256_hex(text.as_bytes())
        || state.offset >= text.len()
        || state.part == 0
        || state.part > state.total_parts
    {
        return Err(refresh());
    }
    let end = next_text_end(text, state.offset, TEXT_CONTENT_JSON_BUDGET);
    let complete = end == text.len();
    if complete != (state.part == state.total_parts) {
        return Err(refresh());
    }
    let next_cursor = if complete {
        None
    } else {
        Some(store_continuation(Continuation::Text(TextState {
            owner_id: caller.owner_id,
            conversation_id: caller.conversation_id,
            setting: state.setting,
            object_id: state.object_id,
            field: state.field.clone(),
            part: state.part + 1,
            offset: end,
            total_parts: state.total_parts,
            total_bytes: state.total_bytes,
            revision: state.revision,
            content_hash: state.content_hash.clone(),
            domain: state.domain,
            rights_fingerprint,
            restore_generation: state.restore_generation,
            expires_at: expiry(),
        })))
    };
    let meta = meta(id);
    let observation = observe(conn, caller, &role, id, &current.value, "stored", true).await?;
    let mut without = current.value.clone();
    if let Some(object) = without.as_object_mut() {
        object.remove(field);
    }
    let selected = match id {
        SettingId::Snippet => Some(json!({
            "kind": "snippet",
            "id": state.object_id,
            "label": current.value.get("title").and_then(Value::as_str).unwrap_or_default(),
            "revision": current.revision,
        })),
        SettingId::Schedule => Some(json!({
            "kind": "schedule",
            "id": state.object_id,
            "label": current.value.get("name").and_then(Value::as_str).unwrap_or_default(),
            "revision": current.revision,
        })),
        _ => None,
    };
    let mut answer = detail_base(id, &role);
    answer["value"] = without;
    answer["value_complete"] = json!(complete);
    answer["revision"] = json!(current.revision);
    apply_observation(&mut answer, &observation, meta.scope, false);
    answer["selected"] = selected.clone().unwrap_or(Value::Null);
    answer["next_cursor"] = next_cursor.clone().map_or(Value::Null, Value::String);
    answer["text_read"] = text_read_json(
        field,
        state.part,
        state.total_parts,
        state.offset,
        end,
        state.total_bytes,
        &state.content_hash,
        current.revision,
        complete,
        &text[state.offset..end],
        &next_cursor,
    );
    apply_manual_edit_flag(&mut answer, id, &current.value);
    let bytes = wire_len(&answer)?;
    if bytes > MAX_SETTINGS_PAGE_BYTES {
        mark_setting_read_incomplete(conn, caller, id, snippet, schedule).await?;
        return Ok(too_large_response(
            id,
            &role,
            current.revision,
            &observation,
            selected.unwrap_or(Value::Null),
            bytes,
        ));
    }
    if complete {
        attach_setting_proof(
            conn,
            caller,
            &role,
            SettingTarget {
                id,
                snippet,
                schedule,
            },
            &evidence,
            &mut answer,
        )
        .await?;
    } else {
        mark_setting_read_incomplete(conn, caller, id, snippet, schedule).await?;
        answer["read_proof"] = Value::Null;
    }
    Ok(answer)
}

async fn resume_cursor(
    context: &ToolContext,
    caller: &Caller,
    selection: SettingSelection,
    token: &str,
    conn: &mut PgConnection,
) -> Result<Value, ToolError> {
    let SettingSelection {
        id,
        snippet,
        schedule,
        limit,
    } = selection;
    let Some(state) = load_continuation(token) else {
        return Err(refresh());
    };
    match state {
        Continuation::List(state) => {
            if snippet.is_some() || schedule.is_some() || id != state.setting {
                return Err(refresh());
            }
            let role = current_role(conn, caller).await?;
            serve_list(
                context,
                caller,
                id,
                &role,
                conn,
                limit,
                Some((token, &state)),
            )
            .await
        }
        Continuation::NamedList(state) => {
            if state.key != "dictation_terms"
                || id != SettingId::DictationTerms
                || snippet.is_some()
                || schedule.is_some()
            {
                return Err(refresh());
            }
            let role = current_role(conn, caller).await?;
            let evidence = setting_evidence(context, caller, &role, id, None, None, conn).await?;
            let current = evidence.current.clone();
            let observation = observe(
                conn,
                caller,
                &role,
                id,
                &current.value,
                &evidence.source,
                evidence.saved,
            )
            .await?;
            let answer = render_terms(
                context,
                caller,
                &role,
                current,
                &observation,
                limit,
                Some(&state),
            )
            .await?;
            finish_dictation_answer(conn, caller, &role, &evidence, answer).await
        }
        Continuation::Text(state) => resume_text(context, caller, selection, state, conn).await,
        Continuation::GoProfiles(_) => Err(refresh()),
        Continuation::PresetCatalog(_) | Continuation::PresetText(_) => Err(refresh()),
    }
}

fn parse_setting(raw: &str) -> Result<SettingId, ToolError> {
    SettingId::parse(raw).ok_or_else(|| {
        invalid(format!(
            "unknown setting '{raw}'; call settings.read without `setting` to list the ids"
        ))
    })
}

fn parse_snippet_id(id: SettingId, raw: Option<&str>) -> Result<Option<Uuid>, ToolError> {
    if id != SettingId::Snippet {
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

fn parse_schedule_id(id: SettingId, raw: Option<&str>) -> Result<Option<Uuid>, ToolError> {
    if id != SettingId::Schedule {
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

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct SettingReadArgs {
    setting: Option<String>,
    snippet_id: Option<String>,
    schedule_id: Option<String>,
    go_account: Option<String>,
    go_pair: Option<go_native_pair::GoPairSelectorArgs>,
    go_action: Option<go_native_pair::GoPairAction>,
    go_conversion: Option<go_conversion::GoConversionSelectorArgs>,
    go_registration: Option<go_registration::GoRegistrationSelectorArgs>,
    go_legacy_conversion: Option<go_legacy_conversion::GoLegacyConversionSelectorArgs>,
    limit: Option<i64>,
    cursor: Option<String>,
}

/// Проверенный выбор настройки: вид, выбранный объект и допустимый предел страницы.
#[derive(Clone, Copy)]
struct SettingSelection {
    id: SettingId,
    snippet: Option<Uuid>,
    schedule: Option<Uuid>,
    limit: Option<usize>,
}

async fn read_catalog(caller: &Caller, conn: &mut PgConnection) -> Result<Value, ToolError> {
    let role = current_role(conn, caller).await?;
    Ok(json!({
        "catalog_version": 1,
        "families": catalog_families(),
        "settings": catalog_entries(&role),
        "references": catalog_references(&role),
        "exclusions": catalog_exclusions(),
    }))
}

async fn read_setting_in_tx(
    context: &ToolContext,
    caller: &Caller,
    args: SettingReadArgs,
    conn: &mut PgConnection,
    go_live: Option<GoLiveReadContext>,
) -> Result<Value, ToolError> {
    let Some(raw) = args.setting.as_deref() else {
        if args.snippet_id.is_some() {
            return Err(invalid("snippet_id needs setting 'snippet'"));
        }
        if args.schedule_id.is_some() {
            return Err(invalid("schedule_id needs setting 'schedule'"));
        }
        if args.go_account.is_some() {
            return Err(invalid(
                "go_account needs setting 'go_profiles' or 'go_permissions'",
            ));
        }
        if args.go_pair.is_some() {
            return Err(invalid("go_pair needs setting 'go_native_pair'"));
        }
        if args.go_action.is_some() {
            return Err(invalid("go_action needs setting 'go_native_pair'"));
        }
        if args.go_conversion.is_some() {
            return Err(invalid("go_conversion needs setting 'go_conversion'"));
        }
        if args.go_registration.is_some() {
            return Err(invalid("go_registration needs setting 'go_registration'"));
        }
        if args.go_legacy_conversion.is_some() {
            return Err(invalid(
                "go_legacy_conversion needs setting 'go_legacy_conversion'",
            ));
        }
        if args.limit.is_some() || args.cursor.is_some() {
            return Err(invalid("limit and cursor need a setting"));
        }
        return read_catalog(caller, conn).await;
    };
    if raw != go_legacy_conversion::SETTING_ID && args.go_legacy_conversion.is_some() {
        return Err(invalid(
            "go_legacy_conversion is only for the go_legacy_conversion setting",
        ));
    }
    if raw == go_native_pair::SETTING_ID {
        if args.go_conversion.is_some() {
            return Err(invalid(
                "go_conversion is only for the go_conversion setting",
            ));
        }
        if args.go_registration.is_some() {
            return Err(invalid(
                "go_registration is only for the go_registration setting",
            ));
        }
        return go_native_pair::read_go_native_pair(context, caller, args, conn, go_live).await;
    }
    if raw == go_conversion::SETTING_ID {
        if args.go_registration.is_some() {
            return Err(invalid(
                "go_registration is only for the go_registration setting",
            ));
        }
        return go_conversion::read_go_conversion(context, caller, args, conn, go_live).await;
    }
    if raw == go_registration::SETTING_ID {
        return go_registration::read_go_registration(context, caller, args, conn, go_live).await;
    }
    if raw == go_legacy_conversion::SETTING_ID {
        return go_legacy_conversion::read_go_legacy_conversion(
            context, caller, args, conn, go_live,
        )
        .await;
    }
    if args.go_pair.is_some() {
        return Err(invalid("go_pair is only for the go_native_pair setting"));
    }
    if args.go_action.is_some() {
        return Err(invalid("go_action is only for the go_native_pair setting"));
    }
    if args.go_conversion.is_some() {
        return Err(invalid(
            "go_conversion is only for the go_conversion setting",
        ));
    }
    if args.go_registration.is_some() {
        return Err(invalid(
            "go_registration is only for the go_registration setting",
        ));
    }
    if raw == go_permissions::SETTING_ID {
        return go_permissions::read_go_permissions(context, caller, args, conn, go_live).await;
    }
    if raw == "go_profiles" {
        return go_profiles::read_go_profiles(context, caller, args, conn, go_live).await;
    }
    if args.go_account.is_some() {
        return Err(invalid(
            "go_account is only for the go_profiles or go_permissions setting",
        ));
    }
    let id = parse_setting(raw)?;
    let snippet = parse_snippet_id(id, args.snippet_id.as_deref())?;
    let schedule = parse_schedule_id(id, args.schedule_id.as_deref())?;
    let requested_limit = match args.limit {
        Some(value) if (1..=MAX_SETTINGS_PAGE as i64).contains(&value) => Some(value as usize),
        Some(_) => return Err(invalid("limit must be between 1 and 50")),
        None => None,
    };
    let selection = SettingSelection {
        id,
        snippet,
        schedule,
        limit: requested_limit,
    };
    if let Some(token) = args.cursor.as_deref() {
        return resume_cursor(context, caller, selection, token, conn).await;
    }
    let role = current_role(conn, caller).await?;
    if (selection.id == SettingId::Snippet && selection.snippet.is_none())
        || (selection.id == SettingId::Schedule && selection.schedule.is_none())
    {
        return serve_list(
            context,
            caller,
            selection.id,
            &role,
            conn,
            selection.limit,
            None,
        )
        .await;
    }
    if selection.limit.is_some() && selection.id != SettingId::DictationTerms {
        return Err(invalid("limit is only for list reads"));
    }
    read_one(context, caller, selection, &role, conn).await
}

/// Чтение настроек владельца для `canterlot_settings` (`settings.read`): опись видов,
/// выбранное значение с происхождением, списки и непрерывные тексты после фильтрации.
pub async fn read_settings_tool(
    context: &ToolContext,
    caller: &Caller,
    arguments: Value,
) -> Result<Value, ToolError> {
    read_settings_tool_with_go_live(context, caller, arguments, None).await
}

pub(crate) async fn read_settings_tool_with_go_live(
    context: &ToolContext,
    caller: &Caller,
    arguments: Value,
    go_live: Option<GoLiveReadContext>,
) -> Result<Value, ToolError> {
    let args: SettingReadArgs = parse_arguments("settings.read", arguments)?;
    let mut tx =
        crate::db::begin_with(&context.pool, "begin isolation level repeatable read").await?;
    let result = read_setting_in_tx(context, caller, args, &mut tx, go_live).await;
    match result {
        Ok(value) => {
            tx.commit().await?;
            Ok(value)
        }
        Err(error) => {
            let _ = tx.rollback().await;
            Err(error)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn revision_is_stable_and_depends_on_the_value() {
        let value = serde_json::json!({"enabled": true});
        assert_eq!(revision_of(&value), revision_of(&value));
        assert_ne!(
            revision_of(&value),
            revision_of(&serde_json::json!({"enabled": false}))
        );
    }

    #[test]
    fn every_setting_has_a_unique_id_and_a_russian_title() {
        for (index, id) in SettingId::ALL.into_iter().enumerate() {
            assert_eq!(SettingId::parse(id.as_str()), Some(id));
            assert!(!id.title().is_empty());
            assert_eq!(
                SettingId::ALL
                    .iter()
                    .filter(|other| other.as_str() == id.as_str())
                    .count(),
                1
            );
            assert_eq!(title_of(id.as_str()), Some(id.title()), "case {index}");
        }
    }

    #[test]
    fn reserve_may_grow_freely_and_fall_by_five_points() {
        assert!(reserve_decrease_allowed(20, 20).is_ok());
        assert!(reserve_decrease_allowed(20, 25).is_ok());
        assert!(reserve_decrease_allowed(20, 15).is_ok());
        assert!(reserve_decrease_allowed(20, 14).is_err());
        assert!(reserve_decrease_allowed(0, 0).is_ok());
        assert!(reserve_decrease_allowed(5, 0).is_ok());
    }
}
