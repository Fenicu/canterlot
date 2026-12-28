//! Настройки владельца, которые агент может прочитать и предложить изменить карточкой.
//!
//! Чтение и запись идут теми же функциями, что и у экранов PWA: новый вид настройки — это
//! только ещё одна ветка `SettingId`, проверка формы `canonical` и запись `write`. Значение
//! в карточке и в ответе `settings.read` — JSON-объект ровно той формы, которую принимает
//! `settings.propose` в `after`.

use std::collections::BTreeMap;

use chrono::Utc;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use sqlx::PgConnection;
use uuid::Uuid;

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
    // У каталога OpenCode свои инструменты: в `SettingId` его нет.
    if setting == "opencode_catalog" {
        return Some("Модели OpenCode");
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
        )
        .await;
    }
    if id == SettingId::CloudBudget {
        return apply_cloud_budget(&mut *conn, cloud_configured, change).await;
    }
    if id == SettingId::CloudBlock {
        return apply_cloud_block(&mut *conn, cloud_configured, change).await;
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
            Some(snippet_id) => match message_snippets::update_in_tx(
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
            },
        });
    }
    lock_setting(&mut *conn, owner, id).await?;
    let current = current(&mut *conn, owner, config, id, None, None, None).await?;
    if current.revision != change.base_revision {
        return Ok(Applied::SettingChanged {
            current: current.revision,
        });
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
    match change.schedule_id {
        None => {
            if change.base_revision != 0 {
                return Ok(Applied::Invalid(
                    "schedule: base_revision must be 0 for a new schedule".to_owned(),
                ));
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
                Err(error) => Ok(Applied::Invalid(schedule_refusal(error))),
            }
        }
        Some(schedule_id) => {
            let patch = value.to_patch(change.base_revision, timezone);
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
                Err(schedules::ScheduleError::StaleRevision) => {
                    let revision: Option<i64> = sqlx::query_scalar(
                        "select revision from schedules where id=$1 and owner_id=$2",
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
