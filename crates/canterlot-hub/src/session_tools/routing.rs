//! Маршрутизация: выбор исполнителя по политике владельца и текущим лимитам (C1).
//!
//! Чистая функция `route` идёт по кандидатам типа задачи по порядку и возвращает
//! первого прошедшего все фильтры (§5.2): уровень, канонизация через каталог машины
//! родителя, белый список, совместимость режима, `exclude_workdirs`, лимиты
//! провайдера (с резервом, паузой и несвежими показаниями), параллельность.
//! Никто не прошёл — ошибка `no_executor_available` с причинами по каждому
//! кандидату. Очередь запусков — C2: шов `queue_reason` уже здесь, но C1 всегда
//! отвечает ошибкой.

use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    time::Duration,
};

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sqlx::PgConnection;
use utoipa::ToSchema;
use uuid::Uuid;

use super::{
    Caller, ToolContext, ToolError, ToolErrorCode,
    go_selection::Actor,
    whitelist::{self, WhitelistEntry},
};
use crate::{
    free_tier::FreeTierExhaustion,
    go_accounts,
    limits::Window,
    limits_forecast::Forecast,
    provider_status::Status,
    quota_identity::{
        AutoSubscription, BindingIdentity, BindingTarget, ConflictReason, LegacyReason,
        ModelEvidence, QuotaIdentity, QuotaPair, QuotaSnapshot, ReadingState, ResolveQuery,
        auto_subscription, resolve,
    },
    quota_snapshot::{load_snapshot_guarded_in_tx, snapshot_still_current_in_tx},
    subscription_registry,
};

/// Имя встроенного пресета исполнителя: ищется по названию среди пресетов
/// владельца с назначением `instructions` (если нет — без пресета).
pub const EXECUTOR_PRESET_TITLE: &str = "Исполнитель (английский)";

const MAX_TASK_TYPES: usize = 32;
const MAX_CANDIDATES: usize = 8;
const MAX_KEY_CHARS: usize = 32;
const MAX_EXCLUDE_WORKDIRS: usize = 16;
pub(crate) const LEVELS: [&str; 4] = ["low", "medium", "high", "xhigh"];

fn valid_key(key: &str) -> bool {
    !key.is_empty()
        && key.len() <= MAX_KEY_CHARS
        && key
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'_')
}

// ---------------------------------------------------------------------------
// Политика
// ---------------------------------------------------------------------------

/// Пороги провайдера в процентах расхода.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields, default)]
pub struct ProviderThresholds {
    pub max_weekly_percent: Option<f64>,
    pub max_five_hour_percent: Option<f64>,
    pub max_monthly_percent: Option<f64>,
    /// Недельная квота Fable у Claude; без значения действует `max_weekly_percent`.
    pub max_weekly_fable_percent: Option<f64>,
}

/// Кандидат типа задачи.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct Candidate {
    pub harness: String,
    pub model: String,
    pub effort: Option<String>,
    pub levels: Option<Vec<String>>,
    pub preset: Option<String>,
    pub nudge: Option<Value>,
    #[serde(default)]
    pub exclude_workdirs: Vec<String>,
    pub watchdog_minutes: Option<i64>,
    /// Выбор подписки Go для этого кандидата; пусто — прежний путь, не Авто.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub go_intent: Option<crate::go_intent::GoIntentInput>,
}

pub const MIN_EXPECTED_MINUTES: i64 = 5;
pub const MAX_EXPECTED_MINUTES: i64 = 1440;
pub const DEFAULT_EXPECTED_MINUTES: i64 = 60;

fn default_expected_minutes() -> i64 {
    DEFAULT_EXPECTED_MINUTES
}

/// Тип задачи: русское название для PWA и упорядоченные кандидаты.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct TaskType {
    pub title: String,
    pub candidates: Vec<Candidate>,
    pub preset: Option<String>,
    pub isolated: Option<bool>,
    /// Ожидаемая длительность задачи в минутах: по ней прогноз решает, хватит ли лимита.
    #[serde(default = "default_expected_minutes")]
    pub expected_minutes: i64,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum UnknownLimits {
    #[default]
    Allow,
    Skip,
}

/// Политика маршрутизации владельца. `None` в базе — встроенная политика.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields, default)]
pub struct Policy {
    pub task_types: BTreeMap<String, TaskType>,
    pub providers: BTreeMap<String, ProviderThresholds>,
    pub unlimited_models: Vec<String>,
    pub max_parallel: BTreeMap<String, i64>,
    pub unknown_limits: UnknownLimits,
}

fn harness_known(harness: &str) -> bool {
    canterlot_proto::harness::provider_of(harness).is_some()
}

fn check_percent(value: Option<f64>, what: &str) -> Result<(), String> {
    if let Some(percent) = value
        && !(0.0..=100.0).contains(&percent)
    {
        return Err(format!("{what} is out of range 0..=100"));
    }
    Ok(())
}

/// Проверка политики при сохранении (§5.6): известные харнессы, до 32 типов,
/// до 8 кандидатов, ключи `[a-z0-9_]{1,32}`. Пары вне белого списка сохраняются:
/// маршрут их пропустит.
pub fn validate(policy: &Policy) -> Result<(), String> {
    if policy.task_types.is_empty() {
        return Err("at least one task type is required".to_owned());
    }
    if policy.task_types.len() > MAX_TASK_TYPES {
        return Err(format!(
            "too many task types: {} > {MAX_TASK_TYPES}",
            policy.task_types.len()
        ));
    }
    for (key, task) in &policy.task_types {
        if !valid_key(key) {
            return Err(format!("bad task type key: {key:?}"));
        }
        if task.title.trim().is_empty() {
            return Err(format!("task type {key:?} needs a title"));
        }
        if !(MIN_EXPECTED_MINUTES..=MAX_EXPECTED_MINUTES).contains(&task.expected_minutes) {
            return Err(format!(
                "task type {key:?}: expected_minutes is out of range {MIN_EXPECTED_MINUTES}..={MAX_EXPECTED_MINUTES}"
            ));
        }
        if task.candidates.is_empty() || task.candidates.len() > MAX_CANDIDATES {
            return Err(format!(
                "task type {key:?} needs 1..={MAX_CANDIDATES} candidates"
            ));
        }
        for candidate in &task.candidates {
            validate_candidate(key, candidate)?;
        }
    }
    for (provider, thresholds) in &policy.providers {
        // `pi` — прежний ключ сохранённых политик: принимается и не применяется.
        if subscription_registry::by_id(provider).is_none()
            && canterlot_proto::harness::harnesses_of(provider).is_empty()
        {
            return Err(format!("unknown provider: {provider:?}"));
        }
        check_percent(
            thresholds.max_weekly_percent,
            &format!("providers.{provider}.max_weekly_percent"),
        )?;
        check_percent(
            thresholds.max_five_hour_percent,
            &format!("providers.{provider}.max_five_hour_percent"),
        )?;
        check_percent(
            thresholds.max_monthly_percent,
            &format!("providers.{provider}.max_monthly_percent"),
        )?;
        check_percent(
            thresholds.max_weekly_fable_percent,
            &format!("providers.{provider}.max_weekly_fable_percent"),
        )?;
    }
    for (pair, limit) in &policy.max_parallel {
        if *limit < 1 {
            return Err(format!("max_parallel[{pair:?}] must be at least 1"));
        }
    }
    Ok(())
}

fn validate_candidate(task_key: &str, candidate: &Candidate) -> Result<(), String> {
    let what = format!("task type {task_key:?} candidate");
    if !harness_known(&candidate.harness) {
        return Err(format!("{what}: unknown harness {:?}", candidate.harness));
    }
    if candidate.model.trim().is_empty() || candidate.model.contains('\0') {
        return Err(format!("{what}: bad model"));
    }
    if let Some(effort) = &candidate.effort
        && (effort.trim().is_empty() || effort.contains('\0'))
    {
        return Err(format!("{what}: bad effort"));
    }
    if let Some(levels) = &candidate.levels {
        if levels.is_empty() {
            return Err(format!("{what}: empty levels"));
        }
        for level in levels {
            if !LEVELS.contains(&level.as_str()) {
                return Err(format!("{what}: bad level {level:?}"));
            }
        }
    }
    if let Some(preset) = &candidate.preset
        && (preset.trim().is_empty() || preset.contains('\0'))
    {
        return Err(format!("{what}: bad preset"));
    }
    if let Some(watchdog) = candidate.watchdog_minutes
        && !(5..=1440).contains(&watchdog)
    {
        return Err(format!("{what}: watchdog_minutes is out of range 5..=1440"));
    }
    if let Some(intent) = &candidate.go_intent
        && let Err(reason) = intent.validate_for(&candidate.harness, &candidate.model)
    {
        return Err(format!("{what}: {reason}"));
    }
    if candidate.exclude_workdirs.len() > MAX_EXCLUDE_WORKDIRS {
        return Err(format!(
            "{what}: too many exclude_workdirs (max {MAX_EXCLUDE_WORKDIRS})"
        ));
    }
    for prefix in &candidate.exclude_workdirs {
        if !prefix.starts_with('/') || prefix.contains('\0') {
            return Err(format!("{what}: bad exclude_workdirs entry {prefix:?}"));
        }
    }
    super::nudge::validate_spawn_arg(&candidate.nudge).map_err(|_| format!("{what}: bad nudge"))?;
    Ok(())
}

/// Постоянные намерения кандидатов маршрута. Верхнеуровневое намерение
/// запроса применяется только к кандидатам Go и не расширяет права; у
/// не-Go кандидата оно должно отсутствовать.
pub fn candidate_intents(
    policy: &Policy,
    task_type: &str,
    intent_override: Option<&crate::go_intent::GoIntentInput>,
) -> Result<Vec<super::go_selection::AccountIntent>, &'static str> {
    let Some(task) = policy.task_types.get(task_type) else {
        return Ok(Vec::new());
    };
    if let Some(over) = intent_override {
        over.validate_shape()?;
    }
    let mut any_go = false;
    let mut intents = Vec::with_capacity(task.candidates.len());
    for candidate in &task.candidates {
        let is_go = matches!(candidate.harness.as_str(), "pi" | "opencode")
            && candidate.model.starts_with("opencode-go/");
        if is_go {
            any_go = true;
            let intent = if let Some(over) = intent_override {
                over.validate_for(&candidate.harness, &candidate.model)?;
                over.to_intent()
            } else if let Some(stored) = &candidate.go_intent {
                stored.validate_for(&candidate.harness, &candidate.model)?;
                stored.to_intent()
            } else {
                super::go_selection::AccountIntent::Absent
            };
            intents.push(intent);
        } else {
            intents.push(super::go_selection::AccountIntent::Absent);
        }
    }
    if intent_override.is_some() && !any_go {
        return Err("go_intent_non_go");
    }
    Ok(intents)
}

/// Есть ли у типа задачи кандидат с явным намерением Go или переопределением.
pub fn task_uses_named_intent(
    policy: &Policy,
    task_type: &str,
    intent_override: Option<&crate::go_intent::GoIntentInput>,
) -> bool {
    if intent_override.is_some() {
        return true;
    }
    policy.task_types.get(task_type).is_some_and(|task| {
        task.candidates
            .iter()
            .any(|candidate| candidate.go_intent.is_some())
    })
}

// ---------------------------------------------------------------------------
// Встроенная политика
// ---------------------------------------------------------------------------

fn candidate(
    harness: &str,
    model: &str,
    effort: Option<&str>,
    nudge: Value,
    watchdog_minutes: Option<i64>,
    exclude_work: bool,
) -> Candidate {
    Candidate {
        go_intent: None,
        harness: harness.to_owned(),
        model: model.to_owned(),
        effort: effort.map(str::to_owned),
        levels: None,
        preset: None,
        nudge: Some(nudge),
        exclude_workdirs: if exclude_work {
            vec!["/home/fenicu/work".to_owned()]
        } else {
            Vec::new()
        },
        watchdog_minutes,
    }
}

/// Встроенные пороги Kimi: недельного окна у подписки нет.
fn kimi_thresholds() -> ProviderThresholds {
    ProviderThresholds {
        max_five_hour_percent: Some(95.0),
        max_monthly_percent: Some(95.0),
        ..ProviderThresholds::default()
    }
}

/// Встроенная политика (§C1 п. 4): раскладка из опыта 02.11, модели как сегодня.
pub fn builtin() -> Policy {
    use serde_json::json;
    let deepseek_high_90 = || {
        candidate(
            "opencode",
            "opencode-go/deepseek-v4.1-flash",
            Some("high"),
            json!({"max_nudges": 2}),
            Some(90),
            false,
        )
    };
    let deepseek_high_120 = || {
        candidate(
            "opencode",
            "opencode-go/deepseek-v4.1-flash",
            Some("high"),
            json!({"max_nudges": 2}),
            Some(120),
            false,
        )
    };
    let muse_nudge = |max_nudges: i64, watchdog: i64| {
        candidate(
            "opencode",
            "opencode-go/muse-spark-1.3-contributor",
            None,
            json!({"max_nudges": max_nudges}),
            Some(watchdog),
            true,
        )
    };
    let muse_true = candidate(
        "opencode",
        "opencode-go/muse-spark-1.3-contributor",
        None,
        Value::Bool(true),
        Some(120),
        true,
    );
    let opus_high = candidate(
        "claude_code",
        "opus[1m]",
        Some("high"),
        Value::Bool(false),
        None,
        false,
    );
    let codex_high = candidate(
        "codex",
        "gpt-6.1-sol",
        Some("high"),
        Value::Bool(false),
        None,
        false,
    );
    let beam = Candidate {
        go_intent: None,
        nudge: Some(Value::Bool(false)),
        watchdog_minutes: None,
        ..candidate(
            "opencode",
            "opencode-go/beam-free",
            None,
            Value::Bool(false),
            None,
            true,
        )
    };
    let mut task_types = BTreeMap::new();
    let mut task = |key: &str, title: &str, candidates: Vec<Candidate>, isolated: bool| {
        task_types.insert(
            key.to_owned(),
            TaskType {
                title: title.to_owned(),
                candidates,
                preset: None,
                isolated: Some(isolated),
                expected_minutes: DEFAULT_EXPECTED_MINUTES,
            },
        );
    };
    task(
        "bugfix",
        "Исправление по ясному брифу",
        vec![deepseek_high_90(), muse_true.clone(), opus_high.clone()],
        true,
    );
    task(
        "feature",
        "Реализация по брифу",
        vec![deepseek_high_120(), muse_true.clone(), opus_high.clone()],
        true,
    );
    task(
        "research",
        "Разбор неочевидной причины",
        vec![muse_nudge(3, 120), deepseek_high_120(), opus_high.clone()],
        true,
    );
    task(
        "mechanical",
        "Механика, тесты, мелкий интерфейс",
        vec![beam, deepseek_high_120()],
        true,
    );
    task(
        "review",
        "Взгляд со стороны",
        vec![codex_high, opus_high.clone()],
        false,
    );
    task(
        "ops",
        "Выкатка и скрипты прода",
        vec![deepseek_high_90(), opus_high],
        false,
    );
    Policy {
        task_types,
        providers: BTreeMap::from([
            (
                "claude".to_owned(),
                ProviderThresholds {
                    max_weekly_percent: Some(90.0),
                    max_five_hour_percent: Some(95.0),
                    max_monthly_percent: None,
                    max_weekly_fable_percent: None,
                },
            ),
            (
                "codex".to_owned(),
                ProviderThresholds {
                    max_weekly_percent: Some(80.0),
                    max_five_hour_percent: Some(80.0),
                    max_monthly_percent: None,
                    max_weekly_fable_percent: None,
                },
            ),
            (
                "opencode".to_owned(),
                ProviderThresholds {
                    max_weekly_percent: Some(95.0),
                    max_five_hour_percent: Some(95.0),
                    max_monthly_percent: Some(95.0),
                    max_weekly_fable_percent: None,
                },
            ),
            ("kimi".to_owned(), kimi_thresholds()),
        ]),
        unlimited_models: vec!["opencode-go/beam-free".to_owned()],
        max_parallel: BTreeMap::from([
            ("opencode/opencode-go/deepseek-v4.1-flash".to_owned(), 4),
            (
                "opencode/opencode-go/muse-spark-1.3-contributor".to_owned(),
                2,
            ),
            ("codex/default".to_owned(), 1),
            ("codex/gpt-6.1-sol".to_owned(), 1),
            ("claude_code/opus".to_owned(), 2),
            ("claude_code/opus[1m]".to_owned(), 2),
        ]),
        unknown_limits: UnknownLimits::Allow,
    }
}

// ---------------------------------------------------------------------------
// Каталог машины родителя
// ---------------------------------------------------------------------------

/// Модель каталога: идентификатор, название и усилия, которые она знает.
#[derive(Clone, Debug)]
pub struct CatalogModel {
    pub id: String,
    pub title: Option<String>,
    pub efforts: Vec<String>,
    /// Метка «бесплатная» из каталога машины; нет значения — харнесс этого не знает.
    pub free: Option<bool>,
}

/// Каталог одного харнесса на машине родителя.
#[derive(Clone, Debug, Default)]
pub struct HarnessCatalog {
    pub models: Vec<CatalogModel>,
    pub modes: Vec<String>,
    /// Провайдеры с потерянным входом по пометке воркера и имя машины для подсказки.
    pub auth_required: std::collections::BTreeMap<String, String>,
    pub machine_name: String,
}

impl HarnessCatalog {
    pub fn first_model(&self) -> Option<&str> {
        self.models.first().map(|model| model.id.as_str())
    }

    /// Канонизация модели тем же разбором, что у `session_spawn`: точный
    /// идентификатор, `default` → первая, затем название, семейство и префикс.
    /// Неразрешимая или неоднозначная запись политики просто не находится.
    pub fn resolve_model(&self, requested: &str) -> Option<&CatalogModel> {
        let models: Vec<super::catalog::ModelRef<'_>> = self
            .models
            .iter()
            .map(|model| super::catalog::ModelRef {
                id: &model.id,
                title: model.title.as_deref(),
            })
            .collect();
        let index = super::catalog::resolve_model(Some(requested), &models).ok()?;
        self.models.get(index)
    }

    pub fn has_mode(&self, mode: &str) -> bool {
        self.modes.iter().any(|known| known == mode)
    }
}

/// Все харнессы машины родителя.
pub async fn load_catalogs(
    conn: &mut PgConnection,
    machine: Uuid,
) -> Result<HashMap<String, HarnessCatalog>, sqlx::Error> {
    let rows: Vec<(String, Value, Value, Value, String)> = sqlx::query_as(
        "select h.harness,h.models,h.permission_modes,h.auth_required,m.name
           from machine_harnesses h join machines m on m.id=h.machine_id
          where h.machine_id=$1",
    )
    .bind(machine)
    .fetch_all(conn)
    .await?;
    let mut out = HashMap::new();
    for (harness, models, modes, auth, machine_name) in rows {
        let models = models
            .as_array()
            .map(|items| {
                items
                    .iter()
                    .filter_map(|item| {
                        Some(CatalogModel {
                            id: item["id"].as_str()?.to_owned(),
                            title: item["title"].as_str().map(str::to_owned),
                            free: item["free"].as_bool(),
                            efforts: item["efforts"]
                                .as_array()
                                .map(|efforts| {
                                    efforts
                                        .iter()
                                        .filter_map(Value::as_str)
                                        .map(str::to_owned)
                                        .collect()
                                })
                                .unwrap_or_default(),
                        })
                    })
                    .collect()
            })
            .unwrap_or_default();
        let modes = modes
            .as_array()
            .map(|items| {
                items
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default();
        let auth_required = auth
            .as_array()
            .map(|items| {
                items
                    .iter()
                    .filter_map(|item| {
                        Some((
                            item["provider"].as_str()?.to_owned(),
                            item["reason"].as_str().unwrap_or_default().to_owned(),
                        ))
                    })
                    .collect()
            })
            .unwrap_or_default();
        out.insert(
            harness,
            HarnessCatalog {
                models,
                modes,
                auth_required,
                machine_name,
            },
        );
    }
    Ok(out)
}

// ---------------------------------------------------------------------------
// Вход и решение
// ---------------------------------------------------------------------------

/// Запрос маршрута: тип, уровень и контекст родителя.
#[derive(Clone, Debug)]
pub struct RouteRequest {
    pub task_type: String,
    pub level: Option<String>,
    pub parent_harness: String,
    pub parent_mode: String,
    pub explicit_mode: Option<String>,
    pub workdir: String,
    /// Сессия пойдёт на другую машину: режим `owner` родителя там не наследуется.
    pub remote: bool,
}

/// Запрос маршрута для сессии без родителя: режим разрешений называет владелец (без него —
/// режим по умолчанию), поэтому наследовать его не от кого.
pub fn root_request(
    task_type: &str,
    level: Option<&str>,
    workdir: &str,
    permission_mode: Option<&str>,
) -> RouteRequest {
    let mode = permission_mode
        .filter(|mode| !mode.is_empty())
        .unwrap_or(crate::conversations::DEFAULT_PERMISSION_MODE)
        .to_owned();
    RouteRequest {
        task_type: task_type.to_owned(),
        level: level.map(str::to_owned),
        parent_harness: String::new(),
        parent_mode: mode.clone(),
        explicit_mode: Some(mode),
        workdir: workdir.to_owned(),
        remote: false,
    }
}

/// Выбор по тому, что хаб знает о машине сейчас: каталоги, белый список владельца, лимиты её
/// учётных записей и занятость. Общий для предпросмотра владельца и создания его сессии.
#[allow(clippy::too_many_arguments)]
pub async fn route_on_machine(
    conn: &mut PgConnection,
    owner: Uuid,
    machine: Uuid,
    policy: &Policy,
    revision: i64,
    request: &RouteRequest,
    stale: Duration,
    now: DateTime<Utc>,
) -> Result<Result<Decision, RouteError>, sqlx::Error> {
    let catalogs = load_catalogs(conn, machine).await?;
    let list = whitelist::view(conn, owner).await?;
    let quota = load_quota_read(conn, owner, now).await?;
    let live = load_live_sessions(conn, owner, true, &quota.snapshot).await?;
    let exhausted = crate::free_tier::active_in_tx(conn, machine, now).await?;
    Ok(route_quota(QuotaRouteInputs {
        policy,
        revision,
        whitelist: &list.entries,
        catalogs: &catalogs,
        quota: &quota,
        live: &live,
        force_busy: &[],
        owner_id: owner,
        machine_id: machine,
        stale,
        now,
        request,
        bypass_limits: false,
        exhausted: &exhausted,
        schedule_rules: None,
    }))
}

/// Показание окна лимита для маршрута.
#[derive(Clone, Debug)]
pub struct WindowReading {
    pub used_percent: f64,
    pub observed_at: DateTime<Utc>,
    pub resets_at: Option<DateTime<Utc>>,
    pub forecast: Option<Forecast>,
}

/// Лимиты провайдера для маршрута.
#[derive(Clone, Debug, Default)]
pub struct ProviderView {
    pub weekly: Option<WindowReading>,
    pub five_hour: Option<WindowReading>,
    pub monthly: Option<WindowReading>,
    pub weekly_fable: Option<WindowReading>,
    pub reserve_active: bool,
    pub reserve_resets_at: Option<DateTime<Utc>>,
    /// Публичный статус провайдера: сбой уводит к другому кандидату, но не запрещает.
    pub status: Option<crate::provider_status::Status>,
    /// Учётная запись харнесса целевой машины, чьи цифры лежат выше; пусто, если машина этого
    /// провайдера не заявляла.
    pub account: Option<String>,
    /// У провайдера больше одной учётной записи у владельца: объяснение тогда называет её.
    pub multi_account: bool,
}

/// Название провайдера в объяснении маршрута: с учётной записью для удалённого запуска и
/// провайдера с несколькими записями (`opencode@b-opencode`), иначе голое имя, как всегда.
fn provider_label(provider: &str, view: Option<&ProviderView>, remote: bool) -> String {
    match view.and_then(|view| view.account.as_deref().map(|a| (a, view.multi_account))) {
        Some((account, multi)) if remote || multi => format!("{provider}@{account}"),
        _ => provider.to_owned(),
    }
}

/// Снимок квоты и прочитанные по нему окна владельца. Показания хранятся по
/// паре подписка + учётная запись, а публичный статус провайдера — отдельно, по
/// физическому провайдеру харнесса.
#[derive(Clone, Debug, Default)]
pub struct QuotaRead {
    pub snapshot: QuotaSnapshot,
    pub views: BTreeMap<QuotaPair, ProviderView>,
    pub statuses: BTreeMap<String, Status>,
    pub multi_account: BTreeMap<String, bool>,
}

impl QuotaRead {
    pub fn pair_view(&self, pair: &QuotaPair) -> ProviderView {
        self.views
            .get(pair)
            .cloned()
            .unwrap_or_else(|| ProviderView {
                account: Some(pair.account.clone()),
                ..ProviderView::default()
            })
    }
}

/// Итог разрешения цели по снимку: оплачиваемая пара, явное «вне подписки»,
/// старая резервная форма правила харнесса или неразрешённый конфликт.
#[derive(Clone, Debug)]
pub enum TargetQuota {
    Subscription {
        pair: QuotaPair,
        view: ProviderView,
        identity: BindingIdentity,
        readings: ReadingState,
        multi_account: bool,
    },
    Outside {
        identity: BindingIdentity,
    },
    Fallback {
        pair: QuotaPair,
        view: ProviderView,
        multi_account: bool,
        reason: LegacyReason,
    },
    Conflict {
        reason: String,
        identity: Option<BindingIdentity>,
        evidence: ModelEvidence,
    },
}

fn physical_account(snapshot: &QuotaSnapshot, machine_id: Uuid, harness: &str) -> String {
    snapshot
        .harness(machine_id, harness)
        .filter(|harness| canterlot_proto::limits::valid_account(&harness.account))
        .map(|harness| harness.account.clone())
        .unwrap_or_else(|| canterlot_proto::limits::OWNER_ACCOUNT.to_owned())
}

fn target_label(target: &BindingTarget) -> String {
    match target {
        BindingTarget::Pair(pair) => format!("{}@{}", pair.subscription, pair.account),
        BindingTarget::Outside => "outside".to_owned(),
    }
}

fn legacy_reason_text(reason: LegacyReason) -> &'static str {
    match reason {
        LegacyReason::UnknownHarness => "unknown harness",
        LegacyReason::MissingModel => "missing model",
        LegacyReason::LegacyModelId => "model id lacks a non-empty provider prefix",
        LegacyReason::UnconfirmedModel => "pending model is not in the catalog",
    }
}

fn conflict_reason_text(reason: &ConflictReason, harness: &str, model: &str) -> String {
    match reason {
        ConflictReason::ForeignOwner => {
            format!("quota binding conflict for {harness}/{model}: foreign owner")
        }
        ConflictReason::UnknownTargetMachine => {
            format!("quota binding conflict for {harness}/{model}: target machine is missing")
        }
        ConflictReason::ConflictingLocalLabels { accounts } => format!(
            "quota binding conflict for {harness}/{model}: multiple local accounts {} on the target machine; choose a binding",
            accounts.join(",")
        ),
        ConflictReason::LocalSourceLabelMismatch { auto, local } => format!(
            "quota binding conflict for {harness}/{model}: target account {auto} differs from local source {}; choose a binding",
            local.join(",")
        ),
        ConflictReason::ManualTargetUnavailable { pair } => format!(
            "quota binding conflict for {harness}/{model}: manual target {}@{} is unavailable; fix the binding",
            pair.subscription, pair.account
        ),
        ConflictReason::InvalidNativeOverride { target, .. } => format!(
            "quota binding conflict for {harness}/{model}: native source cannot be redirected to {}",
            target_label(target)
        ),
        ConflictReason::InvalidStoredRule => {
            format!("quota binding conflict for {harness}/{model}: stored binding rule is invalid")
        }
    }
}

/// Чистое разрешение цели по снимку с отдельным чтением окон её пары.
pub fn resolve_target_quota(
    quota: &QuotaRead,
    owner_id: Uuid,
    machine_id: Uuid,
    harness: &str,
    model: &str,
    evidence: ModelEvidence,
) -> TargetQuota {
    let identity = resolve(
        &quota.snapshot,
        &ResolveQuery {
            owner_id,
            machine_id,
            harness,
            model,
            evidence,
        },
    );
    match identity {
        QuotaIdentity::Subscription {
            pair,
            identity,
            readings,
            ..
        } => {
            let multi_account = quota
                .multi_account
                .get(&pair.subscription)
                .copied()
                .unwrap_or(false);
            let mut view = quota.pair_view(&pair);
            view.account = Some(pair.account.clone());
            view.multi_account = multi_account;
            view.status = None;
            TargetQuota::Subscription {
                pair,
                view,
                identity,
                readings,
                multi_account,
            }
        }
        QuotaIdentity::Outside { identity, .. } => TargetQuota::Outside { identity },
        QuotaIdentity::Conflict {
            reason,
            identity,
            evidence,
        } => TargetQuota::Conflict {
            reason: conflict_reason_text(&reason, harness, model),
            identity,
            evidence,
        },
        QuotaIdentity::LegacyUnknown { reason, evidence } => {
            let physical_provider =
                canterlot_proto::harness::provider_of(harness).unwrap_or_default();
            let account = physical_account(&quota.snapshot, machine_id, harness);
            if subscription_registry::by_id(physical_provider).is_some()
                && let Ok(pair) = QuotaPair::new(physical_provider, account)
            {
                let multi_account = quota
                    .multi_account
                    .get(&pair.subscription)
                    .copied()
                    .unwrap_or(false);
                let mut view = quota.pair_view(&pair);
                view.account = Some(pair.account.clone());
                view.multi_account = multi_account;
                view.status = None;
                TargetQuota::Fallback {
                    pair,
                    view,
                    multi_account,
                    reason,
                }
            } else {
                TargetQuota::Conflict {
                    reason: format!(
                        "quota identity unresolved for {harness}/{model}: {}",
                        legacy_reason_text(reason)
                    ),
                    identity: None,
                    evidence,
                }
            }
        }
    }
}

/// Доказательство модели для маршрута или очереди: подтверждённая модель не
/// требует каталога, ожидающая проверяется по каталогу целевой машины.
pub fn model_evidence(
    quota: &QuotaRead,
    machine_id: Uuid,
    harness: &str,
    model: &str,
    pending: bool,
) -> ModelEvidence {
    if pending {
        let listed = quota
            .snapshot
            .harness(machine_id, harness)
            .is_some_and(|harness| harness.lists_model(model));
        ModelEvidence::from_delivery(false, listed)
    } else {
        ModelEvidence::Confirmed
    }
}

/// Ключи блокировок строк `provider_limits` для цели: физический провайдер
/// харнесса и эффективная пара подписки.
pub fn harness_lock_key(
    quota: &QuotaRead,
    machine_id: Uuid,
    harness: &str,
) -> Option<(String, String)> {
    let provider = canterlot_proto::harness::provider_of(harness)?;
    Some((
        provider.to_owned(),
        physical_account(&quota.snapshot, machine_id, harness),
    ))
}

pub fn target_lock_keys(target: &TargetQuota) -> Vec<(String, String)> {
    match target {
        TargetQuota::Subscription { pair, .. } | TargetQuota::Fallback { pair, .. } => {
            vec![(pair.subscription.clone(), pair.account.clone())]
        }
        TargetQuota::Outside { .. } | TargetQuota::Conflict { .. } => Vec::new(),
    }
}

fn provider_view_from_limits(provider: &crate::limits::ProviderLimits) -> ProviderView {
    let window = |state: Option<&crate::limits::WindowState>| {
        state.map(|reading| WindowReading {
            used_percent: f64::from(reading.used_permille) / 10.0,
            observed_at: reading.observed_at,
            resets_at: reading.resets_at,
            forecast: reading.forecast.clone(),
        })
    };
    ProviderView {
        weekly: window(provider.weekly.as_ref()),
        five_hour: window(provider.five_hour.as_ref()),
        monthly: window(provider.monthly.as_ref()),
        weekly_fable: window(provider.weekly_fable.as_ref()),
        reserve_active: provider.weekly_reserve_active,
        reserve_resets_at: provider.weekly_reserve_resets_at,
        status: provider.status.clone(),
        account: None,
        multi_account: false,
    }
}

/// Когерентное чтение снимка владельца и его окон. Повторяет чтение, если
/// ревизия привязок, поколение правил или поколение ключей изменились между
/// чтением снимка и показаний.
pub async fn load_quota_read(
    conn: &mut PgConnection,
    owner_id: Uuid,
    now: DateTime<Utc>,
) -> Result<QuotaRead, sqlx::Error> {
    for _ in 0..8 {
        let Some(snapshot) = load_snapshot_guarded_in_tx(&mut *conn, owner_id).await? else {
            continue;
        };
        let rows = crate::limits::current(&mut *conn).await?;
        let statuses: BTreeMap<String, Status> = crate::provider_status::load_all(&mut *conn, now)
            .await?
            .into_iter()
            .collect();
        if !snapshot_still_current_in_tx(&mut *conn, &snapshot).await? {
            continue;
        }
        let mut accounts: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        for pair in snapshot.sources.keys() {
            accounts
                .entry(pair.subscription.clone())
                .or_default()
                .insert(pair.account.clone());
        }
        for harness in snapshot.harnesses.values() {
            for model in &harness.models {
                if let AutoSubscription::Subscription(subscription) =
                    auto_subscription(&harness.harness, model)
                {
                    accounts
                        .entry(subscription.to_owned())
                        .or_default()
                        .insert(harness.account.clone());
                }
            }
        }
        let multi_account: BTreeMap<String, bool> = accounts
            .into_iter()
            .map(|(subscription, accounts)| (subscription, accounts.len() > 1))
            .collect();
        let mut views = BTreeMap::new();
        for pair in snapshot.sources.keys() {
            let row = rows
                .iter()
                .find(|row| row.provider == pair.subscription && row.account == pair.account);
            let mut view = row.map(provider_view_from_limits).unwrap_or_default();
            view.account = Some(pair.account.clone());
            view.multi_account = multi_account
                .get(&pair.subscription)
                .copied()
                .unwrap_or(false);
            view.status = None;
            views.insert(pair.clone(), view);
        }
        return Ok(QuotaRead {
            snapshot,
            views,
            statuses,
            multi_account,
        });
    }
    Err(sqlx::Error::Protocol(
        "quota snapshot changed while reading".into(),
    ))
}

/// Живые сеансы для подсчёта параллельности: ключ квоты записи сравнивается с
/// ключом кандидата, а потолок остаётся по фактической паре харнесс + модель.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LiveQuotaKey {
    pub pair: Option<QuotaPair>,
    pub physical_account: String,
}

impl LiveQuotaKey {
    fn matches(&self, other: &LiveQuotaKey) -> bool {
        match (&self.pair, &other.pair) {
            (Some(left), Some(right)) => left == right,
            (None, None) => self.physical_account == other.physical_account,
            _ => false,
        }
    }
}

#[derive(Clone, Debug)]
pub struct LiveSession {
    pub harness: String,
    pub model: String,
    pub count: i64,
    pub key: LiveQuotaKey,
}

fn target_live_key(target: &TargetQuota) -> Option<LiveQuotaKey> {
    match target {
        TargetQuota::Subscription { pair, identity, .. } => Some(LiveQuotaKey {
            pair: Some(pair.clone()),
            physical_account: identity.physical_account.clone(),
        }),
        TargetQuota::Fallback { pair, .. } => Some(LiveQuotaKey {
            pair: Some(pair.clone()),
            physical_account: pair.account.clone(),
        }),
        TargetQuota::Outside { identity } => Some(LiveQuotaKey {
            pair: None,
            physical_account: identity.physical_account.clone(),
        }),
        TargetQuota::Conflict { .. } => None,
    }
}

pub async fn load_live_sessions(
    conn: &mut PgConnection,
    owner: Uuid,
    children_only: bool,
    snapshot: &QuotaSnapshot,
) -> Result<Vec<LiveSession>, sqlx::Error> {
    let rows: Vec<(Uuid, String, String, i64)> = sqlx::query_as(
        "select c.machine_id,c.harness,c.model,count(*) from conversations c
          join conversation_derived d on d.conversation_id=c.id
          where c.owner_id=$1 and c.trashed_at is null
            and (not $2 or c.parent_conversation_id is not null)
            and (d.activity_state in ('working','stalled')
              or (d.activity_state='idle' and d.queue_queued > 0)
              or exists(select 1 from nudge_rules r
                        where r.conversation_id=c.id and r.state='pending')
              or (exists(select 1 from executions e
                         where e.conversation_id=c.id
                           and e.state not in ('stopped','failed','owner_lost'))
                  and (exists(select 1 from inputs i
                              where i.conversation_id=c.id and i.feed_seq is null
                                and i.state in ('queued','dispatched','on_machine'))
                       or exists(select 1 from queue_state q
                                 where q.conversation_id=c.id and q.run_slot <> 'free'))))
          group by c.machine_id,c.harness,c.model",
    )
    .bind(owner)
    .bind(children_only)
    .fetch_all(conn)
    .await?;
    Ok(rows
        .into_iter()
        .map(|(machine_id, harness, model, count)| {
            let resolved = resolve(
                snapshot,
                &ResolveQuery {
                    owner_id: owner,
                    machine_id,
                    harness: &harness,
                    model: &model,
                    evidence: ModelEvidence::Confirmed,
                },
            );
            let key = match resolved {
                QuotaIdentity::Subscription { pair, .. } => LiveQuotaKey {
                    pair: Some(pair),
                    physical_account: physical_account(snapshot, machine_id, &harness),
                },
                QuotaIdentity::Outside { identity, .. } => LiveQuotaKey {
                    pair: None,
                    physical_account: identity.physical_account,
                },
                _ => LiveQuotaKey {
                    pair: None,
                    physical_account: physical_account(snapshot, machine_id, &harness),
                },
            };
            LiveSession {
                harness,
                model,
                count,
                key,
            }
        })
        .collect())
}

pub fn busy_for_target(
    live: &[LiveSession],
    harness: &str,
    model: &str,
    target: &TargetQuota,
) -> i64 {
    let Some(needle) = target_live_key(target) else {
        return 0;
    };
    live.iter()
        .filter(|session| {
            session.harness == harness && session.model == model && session.key.matches(&needle)
        })
        .map(|session| session.count)
        .sum()
}

/// Число живых сеансов, занимающих тот же слот параллельности, что и цель.
pub async fn live_busy_for(
    conn: &mut PgConnection,
    owner: Uuid,
    target_machine: Uuid,
    children_only: bool,
    harness: &str,
    model: &str,
) -> Result<i64, sqlx::Error> {
    let now = Utc::now();
    let quota = load_quota_read(&mut *conn, owner, now).await?;
    let live = load_live_sessions(&mut *conn, owner, children_only, &quota.snapshot).await?;
    let evidence = model_evidence(&quota, target_machine, harness, model, true);
    let target = resolve_target_quota(&quota, owner, target_machine, harness, model, evidence);
    Ok(busy_for_target(&live, harness, model, &target))
}

/// Кандидат в ответе: пара, вердикт и короткая английская причина.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct Considered {
    pub harness: String,
    pub model: String,
    pub verdict: String,
    pub reason: String,
}

/// Решение маршрута: выбранная пара и полный разбор кандидатов.
#[derive(Clone, Debug, Serialize, Deserialize, ToSchema)]
pub struct Decision {
    pub policy_revision: i64,
    pub task_type: String,
    pub level: Option<String>,
    pub harness: String,
    pub model: String,
    pub effort: String,
    pub preset: Option<String>,
    pub nudge: Value,
    pub watchdog_minutes: Option<i64>,
    /// Ожидаемая длительность задачи, по которой считался прогноз лимита.
    #[serde(default = "default_expected_minutes")]
    pub expected_minutes: i64,
    /// Назначенная подписка Go (публичное имя); у прежнего пути пусто.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub go_account: Option<String>,
    /// Вид тарификации выбранной пары Go: `paid` или `free`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub go_pricing: Option<String>,
    /// Основание выбора пары Go: `explicit`, `auto_paid` или `auto_free`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub go_basis: Option<String>,
    /// Намерение выбранной пары Go: `explicit` или `auto`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub go_intent: Option<String>,
    pub considered: Vec<Considered>,
}

// ---------------------------------------------------------------------------
// Канонизация путей для `exclude_workdirs`
// ---------------------------------------------------------------------------

/// Нормализация пути без обращения к файловой системе: `.`, `..`, повторы `/`,
/// висячий `/` в конце. Пустая нормализация — корень.
fn normalize_workdir(path: &str) -> String {
    let mut parts: Vec<&str> = Vec::new();
    for part in path.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            _ => parts.push(part),
        }
    }
    if parts.is_empty() {
        return "/".to_owned();
    }
    let mut out = String::from("/");
    out.push_str(&parts.join("/"));
    out
}

/// Первый префикс, под которым лежит рабочий каталог (сравнение по компонентам).
pub(crate) fn excluded_prefix<'a>(prefixes: &'a [String], workdir: &str) -> Option<&'a str> {
    let path = normalize_workdir(workdir);
    let here: Vec<&str> = path.split('/').filter(|part| !part.is_empty()).collect();
    prefixes.iter().find_map(|prefix| {
        let normalized = normalize_workdir(prefix);
        let want: Vec<&str> = normalized
            .split('/')
            .filter(|part| !part.is_empty())
            .collect();
        if !want.is_empty() && here.starts_with(&want) {
            Some(prefix.as_str())
        } else {
            None
        }
    })
}

// ---------------------------------------------------------------------------
// Выбор
// ---------------------------------------------------------------------------

/// Ошибка маршрута: неизвестный тип или пустой выбор с причинами.
#[derive(Clone, Debug)]
pub enum RouteError {
    UnknownTask {
        available: Vec<String>,
    },
    NoExecutor {
        considered: Vec<Considered>,
        reset: Option<DateTime<Utc>>,
    },
}

/// Вход чистой функции выбора: политика, окружение и запрос одним значением.
pub struct RouteInputs<'a> {
    pub policy: &'a Policy,
    pub revision: i64,
    pub whitelist: &'a [WhitelistEntry],
    pub catalogs: &'a HashMap<String, HarnessCatalog>,
    pub limits: &'a HashMap<String, ProviderView>,
    pub live: &'a HashMap<(String, String), i64>,
    pub stale: Duration,
    pub now: DateTime<Utc>,
    pub request: &'a RouteRequest,
    /// «Запустить сейчас»: лимиты провайдеров не оцениваются вовсе.
    pub bypass_limits: bool,
    /// Исчерпанные бесплатные лимиты провайдеров моделей на целевой машине. Действуют и на `unlimited_models`.
    pub exhausted: &'a [FreeTierExhaustion],
    /// Правила расписаний (спека §39): только окна 5ч/неделя по свежим
    /// показаниям, неизвестность не пропускает, месячное не смотрим.
    /// Пороги и прогнозы дочерней политики не применяются: красным окно
    /// считает тот же предикат, что и приём (`schedule_window_verdict`).
    pub schedule_rules: Option<ScheduleRules>,
}

/// Параметры правил расписаний: остаток, ниже которого окно красное.
#[derive(Clone, Copy, Debug)]
pub struct ScheduleRules {
    pub danger_remaining_pct: f64,
    /// Возраст, после которого показание не свежее (как `limits.stale_after`).
    pub fresh_for: Duration,
}

/// Вердикт окон по правилам расписаний.
#[derive(Debug, PartialEq)]
pub struct WindowVerdict {
    /// Первое красное окно и его остаток в процентах.
    pub red: Option<(&'static str, f64)>,
    /// Была ли хоть одна свежая и известная оценка.
    pub known: bool,
}

/// Одна истина для приёма и маршрутизации (спека §39): окно с прошедшим
/// сбросом или несвежим показанием не считается; красное — строгое
/// сравнение остатка с порогом, как в PWA. Свежесть проверяется раньше
/// красного: давнее высокое показание со сбросом в будущем не отказывает.
pub fn schedule_window_verdict(
    windows: impl IntoIterator<
        Item = (
            &'static str,
            Option<(f64, DateTime<Utc>, Option<DateTime<Utc>>)>,
        ),
    >,
    rules: ScheduleRules,
    now: DateTime<Utc>,
) -> WindowVerdict {
    let fresh = chrono::TimeDelta::from_std(rules.fresh_for).unwrap_or(chrono::TimeDelta::hours(1));
    let mut known = false;
    for (name, window) in windows {
        let Some((used_percent, observed_at, resets_at)) = window else {
            continue;
        };
        if resets_at.is_some_and(|reset| reset <= now) || now - observed_at > fresh {
            continue;
        }
        known = true;
        let remaining = 100.0 - used_percent;
        if remaining < rules.danger_remaining_pct {
            return WindowVerdict {
                red: Some((name, remaining)),
                known,
            };
        }
    }
    WindowVerdict { red: None, known }
}

enum CandidateQuota {
    Metered {
        subscription: String,
        view: Box<ProviderView>,
        live_key: Option<LiveQuotaKey>,
    },
    Outside {
        live_key: Option<LiveQuotaKey>,
    },
    Conflict {
        reason: String,
    },
}

trait QuotaOracle {
    fn resolve_candidate(&self, harness: &str, model: &str) -> CandidateQuota;
    fn status(&self, physical_provider: &str) -> Option<Status>;
    fn busy(&self, harness: &str, model: &str, quota: &CandidateQuota) -> i64;
}

struct LegacyOracle<'a> {
    limits: &'a HashMap<String, ProviderView>,
    live: &'a HashMap<(String, String), i64>,
}

impl QuotaOracle for LegacyOracle<'_> {
    fn resolve_candidate(&self, harness: &str, model: &str) -> CandidateQuota {
        match subscription_registry::subscription_of(harness, model) {
            Some(subscription) => {
                let view = self
                    .limits
                    .get(subscription.id)
                    .cloned()
                    .unwrap_or_default();
                CandidateQuota::Metered {
                    subscription: subscription.id.to_owned(),
                    view: Box::new(view),
                    live_key: None,
                }
            }
            None => CandidateQuota::Outside { live_key: None },
        }
    }

    fn status(&self, physical_provider: &str) -> Option<Status> {
        self.limits
            .get(physical_provider)
            .and_then(|view| view.status.clone())
    }

    fn busy(&self, harness: &str, model: &str, _quota: &CandidateQuota) -> i64 {
        self.live
            .get(&(harness.to_owned(), model.to_owned()))
            .copied()
            .unwrap_or(0)
    }
}

struct SnapshotOracle<'a> {
    quota: &'a QuotaRead,
    live: &'a [LiveSession],
    owner_id: Uuid,
    machine_id: Uuid,
}

impl QuotaOracle for SnapshotOracle<'_> {
    fn resolve_candidate(&self, harness: &str, model: &str) -> CandidateQuota {
        let ev = model_evidence(self.quota, self.machine_id, harness, model, true);
        match resolve_target_quota(
            self.quota,
            self.owner_id,
            self.machine_id,
            harness,
            model,
            ev,
        ) {
            TargetQuota::Subscription {
                pair,
                view,
                identity,
                ..
            } => CandidateQuota::Metered {
                subscription: pair.subscription.clone(),
                view: Box::new(view),
                live_key: Some(LiveQuotaKey {
                    pair: Some(pair),
                    physical_account: identity.physical_account,
                }),
            },
            TargetQuota::Fallback { pair, view, .. } => CandidateQuota::Metered {
                subscription: pair.subscription.clone(),
                view: Box::new(view),
                live_key: Some(LiveQuotaKey {
                    pair: Some(pair.clone()),
                    physical_account: pair.account,
                }),
            },
            TargetQuota::Outside { identity } => CandidateQuota::Outside {
                live_key: Some(LiveQuotaKey {
                    pair: None,
                    physical_account: identity.physical_account,
                }),
            },
            TargetQuota::Conflict { reason, .. } => CandidateQuota::Conflict { reason },
        }
    }

    fn status(&self, physical_provider: &str) -> Option<Status> {
        self.quota.statuses.get(physical_provider).cloned()
    }

    fn busy(&self, harness: &str, model: &str, quota: &CandidateQuota) -> i64 {
        let key = match quota {
            CandidateQuota::Metered { live_key, .. } | CandidateQuota::Outside { live_key } => {
                live_key.as_ref()
            }
            CandidateQuota::Conflict { .. } => None,
        };
        let Some(key) = key else {
            return 0;
        };
        self.live
            .iter()
            .filter(|session| {
                session.harness == harness && session.model == model && session.key.matches(key)
            })
            .map(|session| session.count)
            .sum()
    }
}

struct RouteCoreInputs<'a> {
    policy: &'a Policy,
    revision: i64,
    whitelist: &'a [WhitelistEntry],
    catalogs: &'a HashMap<String, HarnessCatalog>,
    stale: Duration,
    now: DateTime<Utc>,
    request: &'a RouteRequest,
    bypass_limits: bool,
    exhausted: &'a [FreeTierExhaustion],
    schedule_rules: Option<ScheduleRules>,
    force_busy: &'a [(String, String)],
    named: Option<&'a NamedRouteSelections>,
}

/// Готовый вариант именованного аккаунта для уже выбранного кандидата.
#[derive(Clone, Debug)]
pub struct NamedAccountOption {
    pub input: super::go_selection::AccountInput,
    pub choice: Option<crate::go_named::AuthorizedGoChoice>,
    pub price: crate::go_named::GoPricing,
    pub profile_id: Option<Uuid>,
    pub binding_revision: Option<Uuid>,
    pub efforts: Vec<String>,
    pub default_effort: String,
    pub unavailable_reason: Option<String>,
    pub schedule_five: Option<(f64, DateTime<Utc>, Option<DateTime<Utc>>)>,
    pub schedule_weekly: Option<(f64, DateTime<Utc>, Option<DateTime<Utc>>)>,
}

/// Решение выбора аккаунтов для одного кандидата.
#[derive(Clone, Debug)]
pub struct NamedCandidateSelection {
    pub intent: super::go_selection::AccountIntent,
    pub resolved_model: Option<String>,
    pub model_price: Option<crate::go_named::GoPricing>,
    pub actor: super::go_selection::Actor,
    pub turn_cost: super::go_selection::TurnCost,
    pub decision: super::go_selection::SelectionDecision,
    pub options: Vec<NamedAccountOption>,
}

/// Все кандидаты с явным намерением аккаунта; индекс совпадает с порядком политики.
#[derive(Clone, Debug, Default)]
pub struct NamedRouteSelections {
    pub candidates: Vec<Option<NamedCandidateSelection>>,
}

/// Выбранный именованный аккаунт вместе с точной неизменяемой привязкой.
#[derive(Clone, Debug)]
pub struct NamedSelectedChoice {
    pub choice: crate::go_named::AuthorizedGoChoice,
    pub basis: super::go_selection::SelectionBasis,
    pub price: crate::go_named::GoPricing,
    pub intent: super::go_selection::AccountIntent,
    pub account: String,
    /// Индекс фактически выбранного кандидата в политике; не угадывается по паре.
    pub candidate_index: usize,
}

/// Вход чистой функции выбора по снимку общей квоты.
pub struct QuotaRouteInputs<'a> {
    pub policy: &'a Policy,
    pub revision: i64,
    pub whitelist: &'a [WhitelistEntry],
    pub catalogs: &'a HashMap<String, HarnessCatalog>,
    pub quota: &'a QuotaRead,
    pub live: &'a [LiveSession],
    pub force_busy: &'a [(String, String)],
    pub owner_id: Uuid,
    pub machine_id: Uuid,
    pub stale: Duration,
    pub now: DateTime<Utc>,
    pub request: &'a RouteRequest,
    pub bypass_limits: bool,
    pub exhausted: &'a [FreeTierExhaustion],
    pub schedule_rules: Option<ScheduleRules>,
}

/// Чистая функция выбора (§5.2 + §C1 пп. 5–7): уровень, канонизация через каталог,
/// белый список, совместимость режима, `exclude_workdirs`, лимиты, параллельность.
/// Первый прошедший кандидат выбран.
pub fn route(inputs: RouteInputs<'_>) -> Result<Decision, RouteError> {
    let oracle = LegacyOracle {
        limits: inputs.limits,
        live: inputs.live,
    };
    route_core(
        RouteCoreInputs {
            policy: inputs.policy,
            revision: inputs.revision,
            whitelist: inputs.whitelist,
            catalogs: inputs.catalogs,
            stale: inputs.stale,
            now: inputs.now,
            request: inputs.request,
            bypass_limits: inputs.bypass_limits,
            exhausted: inputs.exhausted,
            schedule_rules: inputs.schedule_rules,
            force_busy: &[],
            named: None,
        },
        &oracle,
    )
    .map(|(decision, _)| decision)
}

/// Выбор по владельческому снимку общей квоты: та же логика, что у [`route`],
/// но пара подписки и её окна определяются чистым резолвером.
pub fn route_quota(inputs: QuotaRouteInputs<'_>) -> Result<Decision, RouteError> {
    let oracle = SnapshotOracle {
        quota: inputs.quota,
        live: inputs.live,
        owner_id: inputs.owner_id,
        machine_id: inputs.machine_id,
    };
    route_core(
        RouteCoreInputs {
            policy: inputs.policy,
            revision: inputs.revision,
            whitelist: inputs.whitelist,
            catalogs: inputs.catalogs,
            stale: inputs.stale,
            now: inputs.now,
            request: inputs.request,
            bypass_limits: inputs.bypass_limits,
            exhausted: inputs.exhausted,
            schedule_rules: inputs.schedule_rules,
            force_busy: inputs.force_busy,
            named: None,
        },
        &oracle,
    )
    .map(|(decision, _)| decision)
}

/// Выбор с явными намерениями аккаунта; возвращает и точную выбранную привязку.
pub fn route_quota_with_named(
    inputs: QuotaRouteInputs<'_>,
    named: &NamedRouteSelections,
) -> Result<(Decision, Option<NamedSelectedChoice>), RouteError> {
    let oracle = SnapshotOracle {
        quota: inputs.quota,
        live: inputs.live,
        owner_id: inputs.owner_id,
        machine_id: inputs.machine_id,
    };
    route_core(
        RouteCoreInputs {
            policy: inputs.policy,
            revision: inputs.revision,
            whitelist: inputs.whitelist,
            catalogs: inputs.catalogs,
            stale: inputs.stale,
            now: inputs.now,
            request: inputs.request,
            bypass_limits: inputs.bypass_limits,
            exhausted: inputs.exhausted,
            schedule_rules: inputs.schedule_rules,
            force_busy: inputs.force_busy,
            named: Some(named),
        },
        &oracle,
    )
}

fn route_core<O: QuotaOracle>(
    inputs: RouteCoreInputs<'_>,
    oracle: &O,
) -> Result<(Decision, Option<NamedSelectedChoice>), RouteError> {
    let RouteCoreInputs {
        policy,
        revision,
        whitelist,
        catalogs,
        stale,
        now,
        request,
        bypass_limits,
        exhausted,
        schedule_rules,
        force_busy,
        named,
    } = inputs;
    let task = policy.task_types.get(&request.task_type).ok_or_else(|| {
        let mut available: Vec<String> = policy.task_types.keys().cloned().collect();
        available.sort();
        RouteError::UnknownTask { available }
    })?;
    let mut considered = Vec::with_capacity(task.candidates.len());
    let mut nearest_reset: Option<DateTime<Utc>> = None;
    // Первый кандидат, прошедший всё, кроме статуса провайдера: выбор, если других нет.
    let mut outage_fallback: Option<(usize, Decision, Option<NamedSelectedChoice>)> = None;
    for (index, candidate) in task.candidates.iter().enumerate() {
        // 1. Уровень.
        if let Some(level) = request.level.as_deref()
            && let Some(levels) = candidate.levels.as_deref()
            && !levels.iter().any(|known| known == level)
        {
            considered.push(skip(
                candidate,
                "level",
                format!("level {level} not in candidate levels"),
            ));
            continue;
        }
        // 2. Каталог харнесса нужен для режима и усилий; именованный профиль
        // сам называет точную модель и подтверждает вход, не завися от
        // прежнего каталога default-аккаунта и его метки потерянного входа.
        let Some(catalog) = catalogs.get(&candidate.harness) else {
            considered.push(skip(candidate, "skipped", "not available on this machine"));
            continue;
        };
        let named_selection = named
            .and_then(|named| named.candidates.get(index))
            .and_then(|entry| entry.as_ref());
        let (model_id, model_free, mut effort) = if let Some(selection) = named_selection {
            let exact_model = selection
                .resolved_model
                .clone()
                .unwrap_or_else(|| candidate.model.clone());
            (exact_model, false, String::new())
        } else {
            // 2. Канонизация через каталог машины родителя.
            if candidate.harness == "opencode"
                && candidate.model.contains('/')
                && !catalog.models.is_empty()
                && !catalog
                    .models
                    .iter()
                    .any(|model| model.id == candidate.model)
            {
                considered.push(skip(
                    candidate,
                    "not_in_catalog",
                    format!("model {} is not in the machine catalog", candidate.model),
                ));
                continue;
            }
            let resolved = match catalog.resolve_model(&candidate.model) {
                Some(model) => model,
                None => {
                    considered.push(skip(candidate, "skipped", "not available on this machine"));
                    continue;
                }
            };
            let model_provider = resolved
                .id
                .split_once('/')
                .map(|(provider, _)| provider)
                .unwrap_or_else(|| {
                    canterlot_proto::harness::provider_of(&candidate.harness).unwrap_or_default()
                });
            if catalog.auth_required.contains_key(model_provider) {
                considered.push(skip(
                    candidate,
                    "skipped",
                    format!("OpenCode на машине {} потерял вход", catalog.machine_name),
                ));
                continue;
            }
            let effort = match candidate.effort.as_deref() {
                Some(effort) if resolved.efforts.iter().any(|known| known == effort) => {
                    effort.to_owned()
                }
                Some(_) => {
                    considered.push(skip(
                        candidate,
                        "skipped",
                        format!(
                            "effort {:?} not available for model {}",
                            candidate.effort, resolved.id
                        ),
                    ));
                    continue;
                }
                None => request
                    .level
                    .clone()
                    .filter(|level| resolved.efforts.iter().any(|known| known == level))
                    .unwrap_or_else(|| default_effort(&resolved.efforts)),
            };
            (resolved.id.clone(), resolved.free.unwrap_or(false), effort)
        };
        let first_model = catalog.first_model().unwrap_or_default();
        // 3. Белый список.
        if !whitelist::allows(whitelist, &candidate.harness, &model_id, first_model) {
            considered.push(skip(candidate, "skipped", "not in the owner's list"));
            continue;
        }
        // 4. Совместимость режима с харнессом.
        let mode = match request.explicit_mode.as_deref() {
            Some(mode) => mode.to_owned(),
            None => super::spawn::resolve_default_mode(
                &request.parent_harness,
                &request.parent_mode,
                &candidate.harness,
                request.remote,
            ),
        };
        if !catalog.has_mode(&mode) {
            considered.push(skip(
                candidate,
                "skipped",
                format!(
                    "permission mode {mode} not available for {}",
                    candidate.harness
                ),
            ));
            continue;
        }
        // 5. Исключённые рабочие каталоги: постоянный отказ, ждать его бессмысленно.
        if let Some(prefix) = excluded_prefix(&candidate.exclude_workdirs, &request.workdir) {
            considered.push(skip(
                candidate,
                "excluded_workdir",
                format!("excluded for workdir {prefix}"),
            ));
            continue;
        }
        let harness_provider =
            canterlot_proto::harness::provider_of(&candidate.harness).unwrap_or_default();
        let mut named_prebuilt: Option<(Decision, Option<NamedSelectedChoice>)> = None;
        if let Some(selected) = named_selection {
            let pair = format!("{}/{}", candidate.harness, model_id);
            if policy.max_parallel.contains_key(&pair)
                && force_busy
                    .iter()
                    .any(|(harness, model)| harness == &candidate.harness && model == &model_id)
            {
                considered.push(skip(
                    candidate,
                    "parallel_busy",
                    format!("{model_id} is forced busy"),
                ));
                continue;
            }
            let schedule_blocked: Vec<bool> = selected
                .options
                .iter()
                .map(|option| {
                    schedule_rules.is_some_and(|rules| {
                        schedule_window_verdict(
                            [
                                ("five_hour", option.schedule_five),
                                ("weekly", option.schedule_weekly),
                            ],
                            rules,
                            now,
                        )
                        .red
                        .is_some()
                    })
                })
                .collect();
            let scheduled_decision = if schedule_blocked.iter().any(|blocked| *blocked) {
                let inputs: Vec<super::go_selection::AccountInput> = selected
                    .options
                    .iter()
                    .zip(schedule_blocked.iter())
                    .filter(|(_, blocked)| !**blocked)
                    .map(|(option, _)| option.input.clone())
                    .collect();
                let selection_input = super::go_selection::SelectionInput {
                    candidate: super::go_selection::CandidateIdentity {
                        harness: candidate.harness.clone(),
                        model: model_id.clone(),
                    },
                    intent: selected.intent.clone(),
                    actor: selected.actor,
                    turn_cost: selected.turn_cost,
                    general_block: None,
                    bypass_soft_threshold: false,
                    accounts: &inputs,
                };
                Some(super::go_selection::select(&selection_input))
            } else {
                None
            };
            let effective_decision = scheduled_decision.as_ref().unwrap_or(&selected.decision);
            match &effective_decision.outcome {
                super::go_selection::SelectionOutcome::Selected(chosen) => {
                    let option = selected.options.iter().find(|option| {
                        option.choice.is_some()
                            && option.input.identity.harness == chosen.identity.harness
                            && option.input.identity.model == chosen.identity.model
                            && option.input.identity.account == chosen.identity.account
                    });
                    let Some(option) = option else {
                        considered.push(skip(
                            candidate,
                            "account_unavailable",
                            "selected account has no launch",
                        ));
                        continue;
                    };
                    let Some(choice) = option.choice.clone() else {
                        considered.push(skip(
                            candidate,
                            "account_unavailable",
                            "selected account has no launch",
                        ));
                        continue;
                    };
                    if choice.model != model_id {
                        considered.push(skip(
                            candidate,
                            "account_unavailable",
                            "selected launch model differs",
                        ));
                        continue;
                    }
                    match resolve_named_effort(
                        &model_id,
                        &option.efforts,
                        &option.default_effort,
                        candidate.effort.as_deref(),
                        request.level.as_deref(),
                    ) {
                        Ok(value) => effort = value,
                        Err(reason) => {
                            considered.push(skip(candidate, "skipped", reason));
                            continue;
                        }
                    }
                    let decision = Decision {
                        policy_revision: revision,
                        task_type: request.task_type.clone(),
                        level: request.level.clone(),
                        harness: candidate.harness.clone(),
                        model: choice.model.clone(),
                        effort: effort.clone(),
                        preset: candidate.preset.clone().or_else(|| task.preset.clone()),
                        nudge: candidate.nudge.clone().unwrap_or(Value::Bool(false)),
                        watchdog_minutes: candidate.watchdog_minutes,
                        expected_minutes: task.expected_minutes,
                        go_account: Some(choice.account.clone()),
                        go_pricing: Some(choice.pricing.as_str().to_owned()),
                        go_basis: Some(
                            match &chosen.basis {
                                super::go_selection::SelectionBasis::Explicit => "explicit",
                                super::go_selection::SelectionBasis::AutoPaid(_) => "auto_paid",
                                super::go_selection::SelectionBasis::AutoFree { .. } => "auto_free",
                            }
                            .to_owned(),
                        ),
                        go_intent: Some(
                            match &selected.intent {
                                super::go_selection::AccountIntent::Explicit(_) => "explicit",
                                super::go_selection::AccountIntent::Auto => "auto",
                                super::go_selection::AccountIntent::Absent => "absent",
                            }
                            .to_owned(),
                        ),
                        considered: Vec::new(),
                    };
                    named_prebuilt = Some((
                        decision,
                        Some(NamedSelectedChoice {
                            choice,
                            basis: chosen.basis.clone(),
                            price: option.price,
                            intent: selected.intent.clone(),
                            account: chosen.identity.account.clone(),
                            candidate_index: index,
                        }),
                    ));
                }
                other => {
                    let reason = match other {
                        super::go_selection::SelectionOutcome::NoMatch(reason) => {
                            format!("account selection refused: {reason:?}")
                        }
                        super::go_selection::SelectionOutcome::Legacy => {
                            "legacy account intent".to_owned()
                        }
                        super::go_selection::SelectionOutcome::Selected(_) => unreachable!(),
                    };
                    let verdict = if schedule_blocked.iter().any(|blocked| *blocked) {
                        "limits_over"
                    } else if effective_decision.accounts.iter().any(|entry| {
                        matches!(
                            entry.result,
                            super::go_selection::AccountResult::Refused(
                                super::go_selection::Refusal::ParallelBusy { .. }
                            )
                        )
                    }) {
                        "parallel_busy"
                    } else if effective_decision.accounts.iter().any(|entry| {
                        matches!(
                            entry.result,
                            super::go_selection::AccountResult::Refused(
                                super::go_selection::Refusal::ReserveActive
                            )
                        )
                    }) {
                        "quota_paused"
                    } else if effective_decision.accounts.iter().any(|entry| {
                        matches!(
                            entry.result,
                            super::go_selection::AccountResult::Refused(
                                super::go_selection::Refusal::NotAutoEligible
                                    | super::go_selection::Refusal::DelegatesNotAllowed
                                    | super::go_selection::Refusal::ApprovalRequired
                                    | super::go_selection::Refusal::ApprovalDisallowed
                            )
                        )
                    }) {
                        "policy_refused"
                    } else {
                        "account_refused"
                    };
                    considered.push(skip(candidate, verdict, reason));
                    continue;
                }
            }
        }
        if named_prebuilt.is_none() {
            // 5а. Бесплатный лимит харнесса (OpenCode): общий для всех его бесплатных моделей на
            // машине. Подписка жива и платные модели работают, поэтому это не окно: пропуск идёт и
            // для `unlimited_models`.
            if !bypass_limits
                && let Some(entry) = exhausted
                    .iter()
                    .filter(|entry| entry.resets_at > now)
                    .filter(|entry| entry.covers(&candidate.harness, &model_id, Some(model_free)))
                    .max_by_key(|entry| entry.resets_at)
            {
                let until = entry.resets_at;
                if nearest_reset.is_none_or(|known| until < known) {
                    nearest_reset = Some(until);
                }
                considered.push(skip(
                    candidate,
                    "model_exhausted",
                    format!(
                        "free limit of {} until {}",
                        if entry.provider.is_empty() {
                            candidate.harness.as_str()
                        } else {
                            entry.provider.as_str()
                        },
                        until.format("%H:%M UTC")
                    ),
                ));
                continue;
            }
            // 6. Лимиты подписки: квоту определяет разрешённая пара харнесс + модель.
            // Публичный статус провайдера по-прежнему идёт за физическим харнессом.
            let quota_choice = oracle.resolve_candidate(&candidate.harness, &model_id);
            if let CandidateQuota::Conflict { reason } = &quota_choice
                && !bypass_limits
            {
                considered.push(skip(candidate, "quota_conflict", reason.clone()));
                continue;
            }
            if let CandidateQuota::Metered {
                subscription, view, ..
            } = &quota_choice
            {
                let fable = subscription.as_str() == "claude" && is_fable_model(&model_id);
                let unlimited = policy.unlimited_models.iter().any(|entry| {
                    entry == &model_id || *entry == format!("{}/{}", candidate.harness, model_id)
                });
                let label = provider_label(subscription, Some(view.as_ref()), request.remote);
                // Правила расписаний (окна приёма) действуют и на `unlimited_models`:
                // исключение — про пороги дочерней политики, а не про красное окно.
                if !bypass_limits
                    && (!unlimited || schedule_rules.is_some())
                    && let Some((verdict, reason)) = limits_verdict(
                        policy,
                        subscription,
                        &label,
                        Some(view.as_ref()),
                        stale,
                        now,
                        task.expected_minutes,
                        &mut nearest_reset,
                        fable,
                        schedule_rules,
                    )
                {
                    considered.push(skip(candidate, verdict, reason));
                    continue;
                }
            }
            // 7. Параллельность: потолок задан фактической парой харнесс + модель.
            let pair = format!("{}/{}", candidate.harness, model_id);
            if let Some(limit) = policy.max_parallel.get(&pair) {
                let mut busy = oracle.busy(&candidate.harness, &model_id, &quota_choice);
                if force_busy
                    .iter()
                    .any(|(harness, model)| harness == &candidate.harness && model == &model_id)
                {
                    busy = i64::MAX / 2;
                }
                if busy >= *limit {
                    considered.push(skip(
                        candidate,
                        "parallel_busy",
                        format!("{busy} of {limit} {model_id} sessions busy"),
                    ));
                    continue;
                }
            }
        }
        let (decision, named_selected) = match named_prebuilt {
            Some(prebuilt) => prebuilt,
            None => (
                Decision {
                    policy_revision: revision,
                    task_type: request.task_type.clone(),
                    level: request.level.clone(),
                    harness: candidate.harness.clone(),
                    model: model_id.clone(),
                    effort,
                    preset: candidate.preset.clone().or_else(|| task.preset.clone()),
                    nudge: candidate.nudge.clone().unwrap_or(Value::Bool(false)),
                    watchdog_minutes: candidate.watchdog_minutes,
                    expected_minutes: task.expected_minutes,
                    go_account: None,
                    go_pricing: None,
                    go_basis: None,
                    go_intent: None,
                    considered: Vec::new(),
                },
                None,
            ),
        };
        // 8. Публичный статус провайдера: сбой — к следующему кандидату, остальное — заметка.
        let status = oracle
            .status(harness_provider)
            .filter(|status| status.level.is_notable());
        if let Some(status) = status.as_ref().filter(|status| status.level.is_outage()) {
            considered.push(Considered {
                harness: candidate.harness.clone(),
                model: model_id.clone(),
                verdict: "provider_outage".to_owned(),
                reason: format!("provider {}", status.summary()),
            });
            if outage_fallback.is_none() {
                outage_fallback = Some((considered.len() - 1, decision, named_selected));
            }
            continue;
        }
        considered.push(Considered {
            harness: candidate.harness.clone(),
            model: model_id.clone(),
            verdict: "chosen".to_owned(),
            reason: status
                .map(|status| format!("provider {}", status.summary()))
                .unwrap_or_default(),
        });
        return Ok((
            Decision {
                considered,
                ..decision
            },
            named_selected,
        ));
    }
    // Статус только советует: если прошёл лишь кандидат со сбой провайдера, он и выбран.
    if let Some((index, decision, named_selected)) = outage_fallback {
        let entry = &mut considered[index];
        entry.verdict = "chosen".to_owned();
        entry.reason = format!(
            "{}; chosen anyway: no other candidate available",
            entry.reason
        );
        return Ok((
            Decision {
                considered,
                ..decision
            },
            named_selected,
        ));
    }
    Err(RouteError::NoExecutor {
        considered,
        reset: nearest_reset,
    })
}

fn skip(candidate: &Candidate, verdict: &str, reason: impl Into<String>) -> Considered {
    Considered {
        harness: candidate.harness.clone(),
        model: candidate.model.clone(),
        verdict: verdict.to_owned(),
        reason: reason.into(),
    }
}

pub(crate) fn resolve_named_effort(
    model: &str,
    efforts: &[String],
    default_effort: &str,
    requested: Option<&str>,
    level: Option<&str>,
) -> Result<String, String> {
    if efforts.is_empty() || !efforts.iter().any(|known| known.as_str() == default_effort) {
        return Err(format!(
            "effort metadata unavailable for named model {model}"
        ));
    }
    match requested {
        Some(effort) if efforts.iter().any(|known| known.as_str() == effort) => {
            Ok(effort.to_owned())
        }
        Some(effort) => Err(format!(
            "effort {:?} not available for model {model}",
            effort
        )),
        None => Ok(level
            .filter(|level| efforts.iter().any(|known| known.as_str() == *level))
            .unwrap_or(default_effort)
            .to_owned()),
    }
}

fn default_effort(efforts: &[String]) -> String {
    efforts
        .iter()
        .find(|effort| effort.as_str() == "medium")
        .or_else(|| efforts.first())
        .cloned()
        .unwrap_or_default()
}

fn window_name(key: &str) -> &str {
    key
}

#[allow(clippy::too_many_arguments)]
fn check_window(
    provider: &str,
    window: &str,
    threshold: Option<f64>,
    reading: Option<&WindowReading>,
    unknown: UnknownLimits,
    stale: Duration,
    now: DateTime<Utc>,
    expected_minutes: i64,
    nearest_reset: &mut Option<DateTime<Utc>>,
) -> Option<(&'static str, String)> {
    let threshold = threshold?;
    let Some(reading) = reading else {
        return match unknown {
            UnknownLimits::Allow => None,
            UnknownLimits::Skip => Some((
                "limits_unknown",
                format!("{provider} {window} limits unknown"),
            )),
        };
    };
    // Расход внутри окна не падает: превышение с известным будущим сбросом остаётся
    // превышением и после того, как показание перестало быть свежим.
    if reading.resets_at.is_some_and(|reset| reset > now) && reading.used_percent > threshold {
        note_reset(nearest_reset, reading, now);
        return Some((
            "limits_over",
            format!(
                "{provider} {} {}% > {}%",
                window_name(window),
                percent(reading.used_percent),
                percent(threshold)
            ),
        ));
    }
    let age = now.signed_duration_since(reading.observed_at);
    let reset_passed = reading.resets_at.is_some_and(|reset| reset <= now);
    if reset_passed || age.to_std().is_ok_and(|age| age > stale) {
        return match unknown {
            UnknownLimits::Allow => None,
            UnknownLimits::Skip => {
                note_reset(nearest_reset, reading, now);
                Some((
                    "limits_unknown",
                    if reset_passed {
                        format!(
                            "{} {} limits unknown (reset passed)",
                            provider,
                            window_name(window)
                        )
                    } else {
                        format!(
                            "{} {} limits unknown (observed {})",
                            provider,
                            window_name(window),
                            ago(age)
                        )
                    },
                ))
            }
        };
    }
    if reading.used_percent > threshold {
        return Some((
            "limits_over",
            format!(
                "{provider} {} {}% > {}%",
                window_name(window),
                percent(reading.used_percent),
                percent(threshold)
            ),
        ));
    }
    // Прогноз: окно не успеет сброситься до конца задачи, а темп пересечёт порог.
    if let Some(forecast) = reading.forecast.as_ref() {
        let task_end = now + chrono::TimeDelta::minutes(expected_minutes);
        let resets_before_end = reading.resets_at.is_some_and(|reset| reset <= task_end);
        if !resets_before_end {
            let pace = forecast.pace_permille_per_hour() / 10.0;
            let projected = reading.used_percent + pace * expected_minutes as f64 / 60.0;
            if projected > threshold {
                note_reset(nearest_reset, reading, now);
                return Some((
                    "projected_over_threshold",
                    format!(
                        "{} {}% now, projected {}% in {} min > {}%",
                        projected_window_name(window),
                        whole_percent(reading.used_percent),
                        whole_percent(projected),
                        expected_minutes,
                        whole_percent(threshold),
                    ),
                ));
            }
        }
    }
    None
}

/// Ближайший сброс среди окон, которые действительно блокируют кандидата: окно,
/// прошедшее порог, а не любое просмотренное.
fn note_reset(
    nearest_reset: &mut Option<DateTime<Utc>>,
    reading: &WindowReading,
    now: DateTime<Utc>,
) {
    if let Some(reset) = reading.resets_at
        && reset > now
        && nearest_reset.is_none_or(|known| reset < known)
    {
        *nearest_reset = Some(reset);
    }
}

/// Имя окна в причине прогноза: у пятичасового окна дефис, как в контракте PWA.
fn projected_window_name(window: &str) -> &str {
    match window {
        "five_hour" => "five-hour",
        other => other,
    }
}

fn whole_percent(value: f64) -> i64 {
    value.round() as i64
}

/// Проверка лимитов: пороги, резерв и пауза. Возвращает вердикт и причину пропуска.
pub(crate) fn is_fable_model(model: &str) -> bool {
    model.to_lowercase().contains("fable")
}

#[allow(clippy::too_many_arguments)]
fn limits_verdict(
    policy: &Policy,
    provider: &str,
    label: &str,
    view: Option<&ProviderView>,
    stale: Duration,
    now: DateTime<Utc>,
    expected_minutes: i64,
    nearest_reset: &mut Option<DateTime<Utc>>,
    fable: bool,
    schedule_rules: Option<ScheduleRules>,
) -> Option<(&'static str, String)> {
    // Политики, сохранённые до Kimi, его не называют: действуют встроенные пороги.
    // Снять их можно пустой записью `providers.kimi`.
    let fallback = (provider == "kimi").then(kimi_thresholds);
    let thresholds = policy.providers.get(provider).or(fallback.as_ref());
    // Окна, которого у подписки нет, не проверяется и неизвестным не считается.
    let subscription = subscription_registry::by_id(provider);
    let has = |window: Window| subscription.is_none_or(|s| s.windows.contains(&window));
    let view = view.cloned().unwrap_or_default();
    if view.reserve_active {
        if let Some(reset) = view.reserve_resets_at
            && reset > now
            && nearest_reset.is_none_or(|known| reset < known)
        {
            *nearest_reset = Some(reset);
        }
        let when = view
            .reserve_resets_at
            .map(|reset| format!(" until {}", reset.format("%H:%M UTC")))
            .unwrap_or_default();
        // Учётная запись называется, только когда подпись провайдера её несёт.
        let who = if label == provider {
            String::new()
        } else {
            format!("{label} ")
        };
        return Some(("quota_paused", format!("{who}quota paused{when}")));
    }
    // Правила расписаний (спека §39): только 5-часовое и недельное окна (и
    // Fable для моделей Fable) по свежим показаниям, порог — остаток приёма,
    // неизвестность не пропускает, месячное и прогнозы не смотрим.
    if let Some(rules) = schedule_rules {
        let reading = |window: Option<&WindowReading>| {
            window.map(|w| (w.used_percent, w.observed_at, w.resets_at))
        };
        let mut windows = vec![
            ("five_hour", reading(view.five_hour.as_ref())),
            ("weekly", reading(view.weekly.as_ref())),
        ];
        if fable {
            windows.push(("weekly_fable", reading(view.weekly_fable.as_ref())));
        }
        let verdict = schedule_window_verdict(windows.iter().cloned(), rules, now);
        if let Some((name, remaining)) = verdict.red {
            let source = match name {
                "five_hour" => view.five_hour.as_ref(),
                "weekly" => view.weekly.as_ref(),
                _ => view.weekly_fable.as_ref(),
            };
            if let Some(reading) = source {
                note_reset(nearest_reset, reading, now);
            }
            return Some((
                "limits_over",
                format!(
                    "{label} {name} {}% remaining < {}%",
                    percent(remaining),
                    percent(rules.danger_remaining_pct)
                ),
            ));
        }
        return None;
    }
    let unknown = policy.unknown_limits;
    if let Some(reason) = check_window(
        label,
        "weekly",
        thresholds
            .and_then(|limits| limits.max_weekly_percent)
            .filter(|_| has(Window::Weekly)),
        view.weekly.as_ref(),
        unknown,
        stale,
        now,
        expected_minutes,
        nearest_reset,
    ) {
        return Some(reason);
    }
    if fable
        && let Some(reason) = check_window(
            label,
            "weekly_fable",
            thresholds.and_then(|limits| {
                limits
                    .max_weekly_fable_percent
                    .or(limits.max_weekly_percent)
            }),
            view.weekly_fable.as_ref(),
            unknown,
            stale,
            now,
            expected_minutes,
            nearest_reset,
        )
    {
        return Some(reason);
    }
    if let Some(reason) = check_window(
        label,
        "five_hour",
        thresholds
            .and_then(|limits| limits.max_five_hour_percent)
            .filter(|_| has(Window::FiveHour)),
        view.five_hour.as_ref(),
        unknown,
        stale,
        now,
        expected_minutes,
        nearest_reset,
    ) {
        return Some(reason);
    }
    if let Some(reason) = check_window(
        label,
        "monthly",
        thresholds
            .and_then(|limits| limits.max_monthly_percent)
            .filter(|_| has(Window::Monthly)),
        view.monthly.as_ref(),
        unknown,
        stale,
        now,
        expected_minutes,
        nearest_reset,
    ) {
        return Some(reason);
    }
    None
}

fn percent(value: f64) -> String {
    if value.fract() == 0.0 {
        format!("{}", value as i64)
    } else {
        format!("{value:.1}")
    }
}

fn ago(age: chrono::TimeDelta) -> String {
    let minutes = age.num_minutes().max(0);
    if minutes < 60 {
        format!("{minutes} min ago")
    } else if minutes < 60 * 24 {
        format!("{} h ago", minutes / 60)
    } else {
        format!("{} d ago", minutes / (60 * 24))
    }
}

/// Шов очереди (C2): причина постановки — параллельность или лимиты со сбросом
/// не позже горизонта. Пара вне белого списка и неизвестный харнесс очередью не лечатся.
pub fn queue_reason(
    considered: &[Considered],
    reset: Option<DateTime<Utc>>,
    now: DateTime<Utc>,
    horizon: Duration,
) -> Option<&'static str> {
    let mut limits = false;
    for entry in considered {
        match entry.verdict.as_str() {
            "parallel_busy" => return Some("concurrency"),
            "limits_over" | "projected_over_threshold" | "quota_paused" | "model_exhausted" => {
                limits = true
            }
            _ => {}
        }
    }
    if limits
        && reset
            .is_some_and(|at| at <= now + chrono::TimeDelta::from_std(horizon).unwrap_or_default())
    {
        return Some("limits");
    }
    None
}

/// Вердикты, которые лечатся ожиданием: лимит, а не постоянная причина отказа.
pub fn blocked_by_limits(considered: &[Considered]) -> bool {
    considered.iter().any(|entry| {
        matches!(
            entry.verdict.as_str(),
            "limits_over"
                | "projected_over_threshold"
                | "quota_paused"
                | "model_exhausted"
                | "limits_unknown"
        )
    })
}

/// Неизвестные лимиты при политике skip лечатся повтором: срока сброса у них нет,
/// поэтому `queue_reason` сам очередь не назначает.
pub fn retry_blocked_by_unknown_limits(considered: &[Considered]) -> bool {
    considered
        .iter()
        .any(|entry| entry.verdict == "limits_unknown")
}

// ---------------------------------------------------------------------------
// База: политика владельца, лимиты, занятость, пресеты
// ---------------------------------------------------------------------------

/// Политика владельца и её ревизия; `null` — встроенная политика.
pub async fn load_policy(
    conn: &mut PgConnection,
    owner: Uuid,
) -> Result<(Policy, i64), sqlx::Error> {
    let (stored, revision) = policy_view(conn, owner).await?;
    let policy = match stored {
        Some(value) => value,
        None => builtin(),
    };
    Ok((policy, revision))
}

/// Настройка экрана и base revision: `None` — встроенная политика, а не пустая.
pub async fn policy_view(
    conn: &mut PgConnection,
    owner: Uuid,
) -> Result<(Option<Policy>, i64), sqlx::Error> {
    let row: Option<(Option<Value>, i64)> =
        sqlx::query_as("select routing_policy,routing_policy_revision from owners where id=$1")
            .bind(owner)
            .fetch_optional(&mut *conn)
            .await?;
    let (stored, revision) = row.unwrap_or((None, 0));
    // Как и раньше: нечитаемая политика в базе не валит чтение, а даёт пустую.
    let policy = stored.map(|value| serde_json::from_value(value).unwrap_or_default());
    Ok((policy, revision))
}

#[derive(Debug, thiserror::Error)]
pub enum SavePolicyError {
    #[error("{0}")]
    Invalid(String),
    #[error("policy revision conflict: {0}")]
    Conflict(i64),
    #[error("database error")]
    Db(#[from] sqlx::Error),
}

/// Единая точка записи политики: владелец и одобренное предложение берут одну и ту же
/// блокировку строки и сверяют base revision, поэтому чужая правка не теряется.
pub async fn save_policy(
    conn: &mut PgConnection,
    owner: Uuid,
    policy: Option<&Policy>,
    base_revision: Option<i64>,
) -> Result<i64, SavePolicyError> {
    if let Some(policy) = policy {
        validate(policy).map_err(SavePolicyError::Invalid)?;
    }
    // Пороги `providers.pi` — прежний ключ: старые политики читаются с ним, а первая же
    // запись через эту точку его теряет. Остальные ключи не трогаются.
    let stored: Option<Value> = policy.map(|policy| {
        let mut policy = policy.clone();
        policy.providers.remove("pi");
        serde_json::to_value(&policy).unwrap_or(Value::Null)
    });
    let current: i64 =
        sqlx::query_scalar("select routing_policy_revision from owners where id=$1 for update")
            .bind(owner)
            .fetch_one(&mut *conn)
            .await?;
    if base_revision.is_some_and(|base| base != current) {
        return Err(SavePolicyError::Conflict(current));
    }
    let revision: i64 = sqlx::query_scalar(
        "update owners set routing_policy=$2,routing_policy_revision=routing_policy_revision+1
          where id=$1 returning routing_policy_revision",
    )
    .bind(owner)
    .bind(stored)
    .fetch_one(&mut *conn)
    .await?;
    Ok(revision)
}

/// Только статус провайдеров: маршрут «Запустить сейчас» лимиты не смотрит, а статус — да.
pub async fn status_view(
    conn: &mut PgConnection,
) -> Result<HashMap<String, ProviderView>, sqlx::Error> {
    Ok(crate::provider_status::load_all(conn, Utc::now())
        .await?
        .into_iter()
        .map(|(provider, status)| {
            (
                provider,
                ProviderView {
                    status: Some(status),
                    ..ProviderView::default()
                },
            )
        })
        .collect())
}

/// Отпечаток занятых пар: живые делегированные сессии владельца с той же
/// разрешённой парой: `working`, `stalled`, `idle` с очередью, ожидающий толчок.
/// Потолок `max_parallel` бережёт подписку, поэтому считаются только сессии той же
/// учётной записи, что у харнесса машины `machine_id`, откуда идёт запуск.
pub async fn live_counts(
    conn: &mut PgConnection,
    owner: Uuid,
    machine_id: Uuid,
) -> Result<HashMap<(String, String), i64>, sqlx::Error> {
    live_counts_filtered(conn, owner, machine_id, true).await
}

/// Тот же отпечаток, но с корнями (F): запланированные сессии — корни, как
/// интерактивные. Маршрутизация расписаний видит занятую пару и выбирает
/// свободный запасной, а не упирается в отказ на dispatch.
pub async fn live_counts_with_roots(
    conn: &mut PgConnection,
    owner: Uuid,
    machine_id: Uuid,
) -> Result<HashMap<(String, String), i64>, sqlx::Error> {
    live_counts_filtered(conn, owner, machine_id, false).await
}

async fn live_counts_filtered(
    conn: &mut PgConnection,
    owner: Uuid,
    machine_id: Uuid,
    children_only: bool,
) -> Result<HashMap<(String, String), i64>, sqlx::Error> {
    let now = Utc::now();
    let quota = load_quota_read(&mut *conn, owner, now).await?;
    let live = load_live_sessions(&mut *conn, owner, children_only, &quota.snapshot).await?;
    let mut out = HashMap::new();
    for row in &live {
        let evidence = model_evidence(&quota, machine_id, &row.harness, &row.model, true);
        let target = resolve_target_quota(
            &quota,
            owner,
            machine_id,
            &row.harness,
            &row.model,
            evidence,
        );
        if let Some(needle) = target_live_key(&target)
            && row.key.matches(&needle)
        {
            *out.entry((row.harness.clone(), row.model.clone()))
                .or_insert(0) += row.count;
        }
    }
    Ok(out)
}

/// Пресет политики по ссылке (`clean`, UUID) или названию; иначе пресет
/// «Исполнитель (английский)» по названию; если и его нет — `clean`.
pub async fn resolve_policy_preset(
    conn: &mut PgConnection,
    owner: Uuid,
    raw: Option<&str>,
) -> Result<String, sqlx::Error> {
    if let Some(raw) = raw.filter(|value| !value.trim().is_empty()) {
        if crate::presets::PresetRef::parse(raw).is_ok() {
            return Ok(raw.to_owned());
        }
        if let Some(id) = find_preset_by_title(conn, owner, raw).await? {
            return Ok(id);
        }
    }
    if let Some(id) = find_preset_by_title(conn, owner, EXECUTOR_PRESET_TITLE).await? {
        return Ok(id);
    }
    Ok("clean".to_owned())
}

async fn find_preset_by_title(
    conn: &mut PgConnection,
    owner: Uuid,
    title: &str,
) -> Result<Option<String>, sqlx::Error> {
    sqlx::query_scalar(
        "select id::text from instruction_presets
          where owner_id=$1 and title=$2 and purpose='instructions' and deleted_at is null
          limit 1",
    )
    .bind(owner)
    .bind(title)
    .fetch_optional(conn)
    .await
}

/// Запас машины для предпросмотра: минимум свободного диска, нагрузка на ядро,
/// свободная память и свежесть метрик.
#[derive(Clone, Debug, Default, Serialize, ToSchema)]
pub struct MachineHeadroom {
    pub free_disk_gb: Option<f64>,
    pub load_per_core: Option<f64>,
    pub mem_available_gb: Option<f64>,
    pub observed_at: Option<DateTime<Utc>>,
    pub stale: bool,
}

pub async fn machine_headroom(
    conn: &mut PgConnection,
    machine: Uuid,
    stale_after: Duration,
) -> Result<MachineHeadroom, sqlx::Error> {
    const BYTES_PER_GB: f64 = 1024.0 * 1024.0 * 1024.0;
    let row: Option<(i32, i32, i64, Value, DateTime<Utc>)> = sqlx::query_as(
        "select cpu_cores,load1_centi,mem_available_bytes,disks,observed_at
          from machine_metrics where machine_id=$1 and observed_at is not null and not invalidated
            and observed_at <= least(received_at,statement_timestamp()) + $2::bigint * interval '1 second'",
    )
    .bind(machine)
    .bind(crate::machine_info::SAMPLE_TIME_MAX_AHEAD.num_seconds())
    .fetch_optional(conn)
    .await?;
    let Some((cores, load1, mem_available, disks, observed_at)) = row else {
        return Ok(MachineHeadroom {
            stale: true,
            ..MachineHeadroom::default()
        });
    };
    let free_disk_gb = disks
        .as_array()
        .map(|items| {
            items
                .iter()
                .filter_map(|disk| disk["free_bytes"].as_i64())
                .map(|free| free as f64 / BYTES_PER_GB)
                .reduce(f64::min)
        })
        .unwrap_or(None);
    let load_per_core = (cores > 0).then(|| f64::from(load1) / 100.0 / f64::from(cores));
    let stale = Utc::now()
        .signed_duration_since(observed_at)
        .to_std()
        .is_ok_and(|age| age > stale_after);
    Ok(MachineHeadroom {
        free_disk_gb,
        load_per_core,
        mem_available_gb: Some(mem_available as f64 / BYTES_PER_GB),
        observed_at: Some(observed_at),
        stale,
    })
}

/// Повторная проверка точной цели одобренного маршрута: статус остаётся
/// советующим, а квота, привязка и активный резерв проверяются заново без
/// подмены исполнителя.
#[allow(clippy::too_many_arguments)]
pub async fn recheck_exact_target(
    conn: &mut PgConnection,
    owner_id: Uuid,
    machine_id: Uuid,
    harness: &str,
    model: &str,
    policy: &Policy,
    expected_minutes: i64,
    stale: Duration,
    now: DateTime<Utc>,
    remote: bool,
) -> Result<(), String> {
    let quota = load_quota_read(conn, owner_id, now)
        .await
        .map_err(|_| "quota limits are unavailable".to_owned())?;
    let listed = quota
        .snapshot
        .harness(machine_id, harness)
        .is_some_and(|harness| harness.lists_model(model));
    let evidence = ModelEvidence::from_delivery(false, listed);
    let target = resolve_target_quota(&quota, owner_id, machine_id, harness, model, evidence);
    match target {
        TargetQuota::Conflict { reason, .. } => Err(reason),
        TargetQuota::Outside { .. } => Ok(()),
        TargetQuota::Subscription {
            pair,
            mut view,
            multi_account,
            ..
        }
        | TargetQuota::Fallback {
            pair,
            mut view,
            multi_account,
            ..
        } => {
            let unlimited = policy
                .unlimited_models
                .iter()
                .any(|entry| entry == model || *entry == format!("{harness}/{model}"));
            if unlimited {
                return Ok(());
            }
            view.account = Some(pair.account.clone());
            view.multi_account = multi_account;
            let label = provider_label(&pair.subscription, Some(&view), remote);
            let fable = pair.subscription == "claude" && is_fable_model(model);
            let mut nearest_reset = None;
            if let Some((verdict, reason)) = limits_verdict(
                policy,
                &pair.subscription,
                &label,
                Some(&view),
                stale,
                now,
                expected_minutes,
                &mut nearest_reset,
                fable,
                None,
            ) {
                return Err(format!("{verdict}: {reason}"));
            }
            Ok(())
        }
    }
}

// ---------------------------------------------------------------------------
// Инструмент `route_preview`
// ---------------------------------------------------------------------------

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct PreviewArgs {
    task_type: Option<String>,
    level: Option<String>,
    /// Машина запуска: имя или id; без неё или своя — как прежде.
    machine: Option<String>,
    /// Каталог будущей сессии: на другой машине обязателен, исключения считаются по нему.
    workdir: Option<String>,
    /// Необязательный выбор подписки Go для кандидата-модели Go.
    go_intent: Option<crate::go_intent::GoIntentInput>,
    /// Прямой предпросмотр конкретной модели без сохранённого типа задачи.
    harness: Option<String>,
    model: Option<String>,
}

/// `routing.preview`: список типов без `task_type`, иначе решение и запас машины.
/// Описание инструмента — на стороне воркера (`route_preview` в MCP).
pub async fn preview(
    context: &ToolContext,
    caller: &Caller,
    arguments: Value,
) -> Result<Value, ToolError> {
    let args: PreviewArgs = super::parse_arguments("route_preview", arguments)?;
    if !context.routing_enabled {
        return Err(ToolError::with_message(
            ToolErrorCode::InvalidArguments,
            "Routing is disabled on this hub",
        ));
    }
    if let Some(level) = args.level.as_deref()
        && !LEVELS.contains(&level)
    {
        return Err(ToolError::new(ToolErrorCode::InvalidArguments));
    }
    let direct = args.harness.is_some() || args.model.is_some();
    if direct && (args.harness.is_none() || args.model.is_none() || args.task_type.is_some()) {
        return Err(ToolError::new(ToolErrorCode::InvalidArguments));
    }
    if direct && args.go_intent.is_none() {
        return Err(ToolError::with_message(
            ToolErrorCode::InvalidArguments,
            "route_preview: direct model preview needs go_intent",
        ));
    }
    let mut tx = crate::db::begin(&context.pool).await?;
    let (policy, revision) = load_policy(&mut tx, caller.owner_id).await?;
    if !direct {
        let Some(task_type) = args.task_type.as_deref() else {
            let mut types: Vec<Value> = policy
                .task_types
                .iter()
                .map(|(key, task)| serde_json::json!({"key": key, "title": task.title}))
                .collect();
            types.sort_by(|left, right| left["key"].as_str().cmp(&right["key"].as_str()));
            tx.commit().await?;
            return Ok(serde_json::json!({"task_types": types, "policy_revision": revision}));
        };
        let _ = task_type;
    }
    let parent =
        super::access::caller_in_tx(&mut tx, caller.owner_id, caller.conversation_id).await?;
    // Предпросмотр видит то же, что запуск: каталоги, исключения и запас целевой машины.
    let target = super::spawn::resolve_machine(&mut tx, caller, args.machine.as_deref()).await?;
    super::spawn::refuse_runner(&mut tx, target).await?;
    let machine = target.unwrap_or(caller.machine_id);
    let workdir = match target {
        Some(target) => {
            super::spawn::remote_workdir(&mut tx, target, args.workdir.as_deref()).await?
        }
        None => match args.workdir.clone() {
            Some(workdir) => workdir,
            None => {
                sqlx::query_scalar("select workdir from conversations where id=$1")
                    .bind(caller.conversation_id)
                    .fetch_one(&mut *tx)
                    .await?
            }
        },
    };
    let now = Utc::now();
    let headroom = machine_headroom(&mut tx, machine, std::time::Duration::from_secs(120)).await?;
    let guard = crate::session_tools::guard::check_in_tx(
        &mut tx,
        caller.owner_id,
        machine,
        Some(caller.conversation_id),
        &context.guards,
        now,
    )
    .await?;
    let remote_note = match target {
        Some(target) => {
            let (name, accepts): (String, bool) =
                sqlx::query_as("select name,accepts_remote_work from machines where id=$1")
                    .bind(target)
                    .fetch_one(&mut *tx)
                    .await?;
            Some((name, accepts))
        }
        None => None,
    };
    let request = RouteRequest {
        task_type: if direct {
            "__direct".to_owned()
        } else {
            args.task_type.clone().unwrap_or_default()
        },
        level: args.level.clone(),
        parent_harness: parent.harness.clone(),
        parent_mode: super::spawn::parent_mode(
            &parent.permission_mode,
            parent.pending_mode.as_deref(),
        )
        .to_owned(),
        explicit_mode: None,
        workdir,
        remote: target.is_some(),
    };
    if direct {
        let harness = args.harness.clone().unwrap_or_default();
        let model = args.model.clone().unwrap_or_default();
        let intent_input = args
            .go_intent
            .clone()
            .unwrap_or_else(|| crate::go_intent::GoIntentInput::explicit(""));
        intent_input
            .validate_for(&harness, &model)
            .map_err(|_| ToolError::new(ToolErrorCode::InvalidArguments))?;
        let named_context = super::spawn::named_context_for_machine(
            &mut tx,
            &context.registry,
            machine,
            context.limits.stale_after,
        )
        .await?;
        let direct = go_accounts::GoDirectQuery {
            owner_id: caller.owner_id,
            machine_id: machine,
            harness,
            model,
            effort: None,
            intent: intent_input.to_intent(),
            actor: Actor::Delegate {
                can_request_approval: true,
            },
            now,
            stale: context.routing_stale,
            request,
        };
        let preview = go_accounts::preview_direct_go_route_in_tx(&mut tx, &direct, &named_context)
            .await
            .map_err(super::spawn::map_go_account_error)?;
        let decision = match preview.decision.clone() {
            Ok(decision) => decision,
            Err(RouteError::NoExecutor { considered, reset }) => {
                return Err(ToolError::with_message(
                    ToolErrorCode::NoExecutorAvailable,
                    no_executor_message(&considered, reset),
                ));
            }
            Err(RouteError::UnknownTask { available }) => {
                return Err(ToolError::with_message(
                    ToolErrorCode::TaskTypeUnknown,
                    format!("Unknown task type. Available: {}", available.join(", ")),
                ));
            }
        };
        tx.commit().await?;
        let mut answer = serde_json::json!({
            "decision": decision,
            "machine": headroom,
            "guard": guard.to_value(),
            "go": go_accounts::preview_json(&preview),
            "hint": "Read-only preview; to start the session, call session_spawn with route.",
        });
        if let Some((name, accepts)) = remote_note {
            answer["machine_name"] = serde_json::json!(name);
            answer["accepts_remote_work"] = serde_json::json!(accepts);
        }
        return Ok(answer);
    }
    let task_type = args.task_type.clone().unwrap_or_default();
    let intents = candidate_intents(&policy, &task_type, args.go_intent.as_ref())
        .map_err(|_| ToolError::new(ToolErrorCode::InvalidArguments))?;
    let any_named = intents
        .iter()
        .any(|intent| !matches!(intent, super::go_selection::AccountIntent::Absent));
    let existing = policy.task_types.contains_key(&task_type);
    if any_named {
        let named_context = super::spawn::named_context_for_machine(
            &mut tx,
            &context.registry,
            machine,
            context.limits.stale_after,
        )
        .await?;
        let query = go_accounts::GoRouteQuery {
            owner_id: caller.owner_id,
            machine_id: machine,
            request,
            intents,
            actor: Actor::Delegate {
                can_request_approval: true,
            },
            now,
            stale: context.routing_stale,
            force_busy: Vec::new(),
            schedule_rules: None,
        };
        let preview = go_accounts::preview_go_route_in_tx(&mut tx, &query, &named_context)
            .await
            .map_err(super::spawn::map_go_account_error)?;
        let decision = match preview.decision.clone() {
            Ok(decision) => decision,
            Err(RouteError::NoExecutor { considered, reset }) => {
                return Err(ToolError::with_message(
                    ToolErrorCode::NoExecutorAvailable,
                    no_executor_message(&considered, reset),
                ));
            }
            Err(RouteError::UnknownTask { available }) => {
                return Err(ToolError::with_message(
                    ToolErrorCode::TaskTypeUnknown,
                    format!(
                        "Unknown task type {task_type:?}. Available: {}",
                        available.join(", ")
                    ),
                ));
            }
        };
        tx.commit().await?;
        let mut answer = serde_json::json!({
            "decision": decision,
            "machine": headroom,
            "guard": guard.to_value(),
            "go": go_accounts::preview_json(&preview),
            "hint": "Read-only preview; to start the session, call session_spawn with route.",
        });
        if let Some((name, accepts)) = remote_note {
            answer["machine_name"] = serde_json::json!(name);
            answer["accepts_remote_work"] = serde_json::json!(accepts);
        }
        return Ok(answer);
    }
    let catalogs = load_catalogs(&mut tx, machine).await?;
    let list = whitelist::view(&mut tx, caller.owner_id).await?;
    let quota = load_quota_read(&mut tx, caller.owner_id, Utc::now()).await?;
    let live = load_live_sessions(&mut tx, caller.owner_id, true, &quota.snapshot).await?;
    let exhausted = crate::free_tier::active_in_tx(&mut tx, machine, now).await?;
    match route_quota(QuotaRouteInputs {
        policy: &policy,
        revision,
        whitelist: &list.entries,
        catalogs: &catalogs,
        quota: &quota,
        live: &live,
        force_busy: &[],
        owner_id: caller.owner_id,
        machine_id: machine,
        stale: context.routing_stale,
        now,
        request: &request,
        bypass_limits: false,
        exhausted: &exhausted,
        schedule_rules: None,
    }) {
        Ok(decision) => {
            tx.commit().await?;
            let mut answer = serde_json::json!({
                "decision": decision,
                "machine": headroom,
                "guard": guard.to_value(),
                "hint": "Read-only preview; to start the session, call session_spawn with route.",
            });
            if let Some((name, accepts)) = remote_note {
                answer["machine_name"] = serde_json::json!(name);
                answer["accepts_remote_work"] = serde_json::json!(accepts);
            }
            Ok(answer)
        }
        Err(RouteError::UnknownTask { available }) => {
            let _ = existing;
            Err(ToolError::with_message(
                ToolErrorCode::TaskTypeUnknown,
                format!(
                    "Unknown task type {task_type:?}. Available: {}",
                    available.join(", ")
                ),
            ))
        }
        Err(RouteError::NoExecutor { considered, reset }) => Err(ToolError::with_message(
            ToolErrorCode::NoExecutorAvailable,
            no_executor_message(&considered, reset),
        )),
    }
}

pub(crate) fn no_executor_message(
    considered: &[Considered],
    reset: Option<DateTime<Utc>>,
) -> String {
    let mut message = String::from("No executor available for this task type:");
    for entry in considered {
        message.push_str(&format!(" {}: {}; ", entry.harness, entry.reason));
    }
    if let Some(reset) = reset {
        message.push_str(&format!(
            "nearest limit reset at {}",
            reset.format("%H:%M UTC")
        ));
    }
    message.trim_end().to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn catalog(models: &[(&str, &[&str])], modes: &[&str]) -> HarnessCatalog {
        HarnessCatalog {
            models: models
                .iter()
                .map(|(id, efforts)| CatalogModel {
                    id: id.to_string(),
                    title: None,
                    free: None,
                    efforts: efforts.iter().map(|effort| effort.to_string()).collect(),
                })
                .collect(),
            modes: modes.iter().map(|mode| mode.to_string()).collect(),
            auth_required: Default::default(),
            machine_name: "synthetic".into(),
        }
    }

    fn catalogs() -> HashMap<String, HarnessCatalog> {
        HashMap::from([
            (
                "opencode".to_owned(),
                catalog(
                    &[
                        (
                            "opencode-go/deepseek-v4.1-flash",
                            &["low", "medium", "high"],
                        ),
                        (
                            "opencode-go/muse-spark-1.3-contributor",
                            &["low", "medium", "high"],
                        ),
                        ("opencode-go/beam-free", &["low", "medium"]),
                    ],
                    &["owner", "ask", "bypass", "read_only"],
                ),
            ),
            (
                "claude_code".to_owned(),
                catalog(
                    &[
                        ("opus[1m]", &["low", "medium", "high"]),
                        ("fable[1m]", &["low", "medium", "high"]),
                    ],
                    &["owner", "ask", "bypass", "read_only"],
                ),
            ),
            (
                "codex".to_owned(),
                catalog(
                    &[("gpt-6.1-sol", &["low", "medium", "high"])],
                    &["owner", "ask", "bypass", "read_only"],
                ),
            ),
            (
                "pi".to_owned(),
                catalog(
                    &[("mock/pi-1", &["low", "medium", "high"])],
                    &["owner", "ask", "bypass", "read_only"],
                ),
            ),
        ])
    }

    fn entries() -> Vec<WhitelistEntry> {
        [
            "opencode/opencode-go/deepseek-v4.1-flash",
            "opencode/opencode-go/muse-spark-1.3-contributor",
            "opencode/opencode-go/beam-free",
            "claude_code/opus[1m]",
            "claude_code/fable[1m]",
            "codex/gpt-6.1-sol",
            "pi/mock/pi-1",
        ]
        .iter()
        .map(|pair| {
            let (harness, model) = pair.split_once('/').unwrap();
            WhitelistEntry {
                harness: harness.to_owned(),
                model: model.to_owned(),
            }
        })
        .collect()
    }

    fn policy() -> Policy {
        let mut policy = builtin();
        // Тестовый белый список короче встроенного: первый кандидат каталога.
        policy.unlimited_models = vec!["opencode-go/beam-free".to_owned()];
        policy
    }

    fn request(task_type: &str) -> RouteRequest {
        RouteRequest {
            task_type: task_type.to_owned(),
            level: None,
            parent_harness: "opencode".to_owned(),
            parent_mode: "bypass".to_owned(),
            explicit_mode: None,
            workdir: "/tmp/w".to_owned(),
            remote: false,
        }
    }

    fn now() -> DateTime<Utc> {
        DateTime::parse_from_rfc3339("2026-11-05T12:00:00Z")
            .unwrap()
            .with_timezone(&Utc)
    }

    fn reading(percent: f64, age_minutes: i64) -> WindowReading {
        WindowReading {
            used_percent: percent,
            observed_at: now() - chrono::TimeDelta::minutes(age_minutes),
            resets_at: Some(now() + chrono::TimeDelta::hours(4)),
            forecast: None,
        }
    }

    fn limits_with(weekly: f64) -> HashMap<String, ProviderView> {
        HashMap::from([(
            "opencode".to_owned(),
            ProviderView {
                weekly: Some(reading(weekly, 5)),
                ..ProviderView::default()
            },
        )])
    }

    #[test]
    fn builtin_policy_passes_validation() {
        assert!(validate(&builtin()).is_ok());
    }

    #[test]
    fn bypass_limits_ignores_unknown_and_over_thresholds() {
        let mut policy = policy();
        policy.unknown_limits = UnknownLimits::Skip;
        let empty = HashMap::new();
        let empty_live: HashMap<(String, String), i64> = HashMap::new();
        let req = request("bugfix");
        assert!(
            matches!(
                route(RouteInputs {
                    policy: &policy,
                    revision: 1,
                    whitelist: &entries(),
                    catalogs: &catalogs(),
                    limits: &empty,
                    live: &empty_live,
                    stale: Duration::from_secs(1800),
                    now: now(),
                    request: &req,
                    bypass_limits: false,
                    exhausted: &[],
                    schedule_rules: None,
                }),
                Err(RouteError::NoExecutor { .. })
            ),
            "unknown limits skip the candidate without a bypass"
        );
        let decision = route(RouteInputs {
            policy: &policy,
            revision: 1,
            whitelist: &entries(),
            catalogs: &catalogs(),
            limits: &empty,
            live: &empty_live,
            stale: Duration::from_secs(1800),
            now: now(),
            request: &req,
            bypass_limits: true,
            exhausted: &[],
            schedule_rules: None,
        })
        .unwrap();
        assert_eq!(decision.model, "opencode-go/deepseek-v4.1-flash");
    }

    #[test]
    fn first_passing_candidate_wins() {
        let decision = route(RouteInputs {
            policy: &policy(),
            revision: 3,
            whitelist: &entries(),
            catalogs: &catalogs(),
            limits: &HashMap::new(),
            live: &HashMap::new(),
            stale: Duration::from_secs(1800),
            now: now(),
            request: &request("bugfix"),
            bypass_limits: false,
            exhausted: &[],
            schedule_rules: None,
        })
        .unwrap();
        assert_eq!(decision.harness, "opencode");
        assert_eq!(decision.model, "opencode-go/deepseek-v4.1-flash");
        assert_eq!(decision.effort, "high");
        assert_eq!(decision.policy_revision, 3);
        assert_eq!(decision.watchdog_minutes, Some(90));
        assert_eq!(decision.expected_minutes, DEFAULT_EXPECTED_MINUTES);
        assert_eq!(decision.considered.len(), 1);
        assert_eq!(decision.considered[0].verdict, "chosen");
    }

    #[test]
    fn candidate_outside_the_machine_catalog_is_skipped() {
        let mut catalogs = catalogs();
        catalogs
            .get_mut("opencode")
            .unwrap()
            .models
            .retain(|model| model.id != "opencode-go/deepseek-v4.1-flash");
        let decision = route(RouteInputs {
            policy: &policy(),
            revision: 3,
            whitelist: &entries(),
            catalogs: &catalogs,
            limits: &HashMap::new(),
            live: &HashMap::new(),
            stale: Duration::from_secs(1800),
            now: now(),
            request: &request("bugfix"),
            bypass_limits: false,
            exhausted: &[],
            schedule_rules: None,
        })
        .unwrap();
        assert_eq!(decision.considered[0].verdict, "not_in_catalog");
        assert_eq!(
            decision.considered[0].model,
            "opencode-go/deepseek-v4.1-flash"
        );
        assert_eq!(decision.model, "opencode-go/muse-spark-1.3-contributor");
        assert_eq!(decision.considered[1].verdict, "chosen");
    }

    #[test]
    fn an_empty_catalog_does_not_judge_a_candidate() {
        let mut catalogs = catalogs();
        catalogs.get_mut("opencode").unwrap().models.clear();
        let considered = match route(RouteInputs {
            policy: &policy(),
            revision: 3,
            whitelist: &entries(),
            catalogs: &catalogs,
            limits: &HashMap::new(),
            live: &HashMap::new(),
            stale: Duration::from_secs(1800),
            now: now(),
            request: &request("bugfix"),
            bypass_limits: false,
            exhausted: &[],
            schedule_rules: None,
        }) {
            Ok(decision) => decision.considered,
            Err(RouteError::NoExecutor { considered, .. }) => considered,
            Err(error) => panic!("unexpected route error: {error:?}"),
        };
        assert!(
            !considered
                .iter()
                .any(|entry| entry.verdict == "not_in_catalog")
        );
    }

    #[test]
    fn pi_is_a_known_provider_and_candidate() {
        let mut policy = policy();
        policy.providers.insert(
            "pi".to_owned(),
            ProviderThresholds {
                max_weekly_percent: Some(80.0),
                ..ProviderThresholds::default()
            },
        );
        policy
            .task_types
            .get_mut("bugfix")
            .unwrap()
            .candidates
            .insert(
                0,
                Candidate {
                    go_intent: None,
                    harness: "pi".to_owned(),
                    model: "mock/pi-1".to_owned(),
                    effort: Some("high".to_owned()),
                    levels: None,
                    preset: None,
                    nudge: Some(Value::Bool(false)),
                    exclude_workdirs: Vec::new(),
                    watchdog_minutes: None,
                },
            );
        assert!(validate(&policy).is_ok(), "a pi candidate must validate");
        let decision = route(RouteInputs {
            policy: &policy,
            revision: 4,
            whitelist: &entries(),
            catalogs: &catalogs(),
            limits: &HashMap::new(),
            live: &HashMap::new(),
            stale: Duration::from_secs(1800),
            now: now(),
            request: &request("bugfix"),
            bypass_limits: false,
            exhausted: &[],
            schedule_rules: None,
        })
        .unwrap();
        assert_eq!(decision.harness, "pi");
        assert_eq!(decision.model, "mock/pi-1");
        assert_eq!(decision.effort, "high");
        assert_eq!(decision.policy_revision, 4);
    }

    fn provider_status(
        provider: &str,
        level: crate::provider_status::ProviderStatusLevel,
    ) -> (String, ProviderView) {
        (
            provider.to_owned(),
            ProviderView {
                status: Some(crate::provider_status::Status {
                    provider: provider.to_owned(),
                    level,
                    description: "Partial System Outage".to_owned(),
                    components: vec!["Responses".to_owned()],
                    incidents: vec![crate::provider_status::ProviderIncident {
                        name: "Elevated errors".to_owned(),
                        url: None,
                    }],
                    console: None,
                    url: "https://status.example".to_owned(),
                    fetched_at: Some(now()),
                    changed_at: now(),
                    stale: false,
                }),
                ..ProviderView::default()
            },
        )
    }

    fn route_review(limits: &HashMap<String, ProviderView>, bypass: bool) -> Decision {
        route(RouteInputs {
            policy: &policy(),
            revision: 0,
            whitelist: &entries(),
            catalogs: &catalogs(),
            limits,
            live: &HashMap::new(),
            stale: Duration::from_secs(1800),
            now: now(),
            request: &request("review"),
            bypass_limits: bypass,
            exhausted: &[],
            schedule_rules: None,
        })
        .unwrap()
    }

    #[test]
    fn a_provider_outage_skips_to_the_next_candidate() {
        use crate::provider_status::ProviderStatusLevel::*;
        for level in [PartialOutage, MajorOutage] {
            let limits = HashMap::from([provider_status("codex", level)]);
            for bypass in [false, true] {
                let decision = route_review(&limits, bypass);
                assert_eq!(decision.harness, "claude_code", "{level:?}");
                assert_eq!(decision.considered[0].verdict, "provider_outage");
                assert!(
                    decision.considered[0].reason.starts_with(&format!(
                        "provider {} (Responses) — Elevated errors, since",
                        level.words()
                    )),
                    "{:?}",
                    decision.considered[0]
                );
                assert_eq!(decision.considered[1].verdict, "chosen");
                assert_eq!(decision.considered[1].reason, "");
                assert!(!blocked_by_limits(&decision.considered));
            }
        }
    }

    #[test]
    fn an_outage_everywhere_still_chooses_the_first_candidate() {
        use crate::provider_status::ProviderStatusLevel::*;
        let limits = HashMap::from([
            provider_status("codex", MajorOutage),
            provider_status("claude", PartialOutage),
        ]);
        let decision = route_review(&limits, false);
        assert_eq!(decision.harness, "codex");
        assert_eq!(decision.model, "gpt-6.1-sol");
        assert_eq!(decision.effort, "high");
        assert_eq!(decision.considered.len(), 2);
        assert_eq!(decision.considered[0].verdict, "chosen");
        assert!(
            decision.considered[0]
                .reason
                .ends_with("; chosen anyway: no other candidate available"),
            "{:?}",
            decision.considered[0]
        );
        assert_eq!(decision.considered[1].verdict, "provider_outage");
    }

    #[test]
    fn an_outage_candidate_wins_over_candidates_blocked_by_limits() {
        use crate::provider_status::ProviderStatusLevel::*;
        let mut limits = HashMap::from([provider_status("codex", PartialOutage)]);
        limits.insert(
            "claude".to_owned(),
            ProviderView {
                weekly: Some(reading(99.0, 5)),
                ..ProviderView::default()
            },
        );
        let decision = route_review(&limits, false);
        assert_eq!(
            decision.harness, "codex",
            "status is advisory, limits are not"
        );
        assert_eq!(decision.considered[1].verdict, "limits_over");
    }

    #[test]
    fn degraded_and_maintenance_only_add_a_note() {
        use crate::provider_status::ProviderStatusLevel::*;
        for level in [Degraded, Maintenance] {
            let limits = HashMap::from([provider_status("codex", level)]);
            let decision = route_review(&limits, false);
            assert_eq!(decision.harness, "codex");
            assert_eq!(decision.considered.len(), 1);
            assert_eq!(decision.considered[0].verdict, "chosen");
            assert!(
                decision.considered[0]
                    .reason
                    .starts_with(&format!("provider {}", level.words())),
                "{:?}",
                decision.considered[0]
            );
        }
        for level in [Ok, Unknown] {
            let limits = HashMap::from([provider_status("codex", level)]);
            let decision = route_review(&limits, false);
            assert_eq!(decision.harness, "codex");
            assert_eq!(decision.considered[0].reason, "", "{level:?}");
        }
    }

    #[test]
    fn level_filters_and_sets_effort() {
        let mut policy = policy();
        let task = policy.task_types.get_mut("mechanical").unwrap();
        task.candidates[0].levels = Some(vec!["low".to_owned()]);
        let mut with_level = request("mechanical");
        with_level.level = Some("high".to_owned());
        let decision = route(RouteInputs {
            policy: &policy,
            revision: 0,
            whitelist: &entries(),
            catalogs: &catalogs(),
            limits: &HashMap::new(),
            live: &HashMap::new(),
            stale: Duration::from_secs(1800),
            now: now(),
            request: &with_level,
            bypass_limits: false,
            exhausted: &[],
            schedule_rules: None,
        })
        .unwrap();
        // Beam пропущен по уровню; DeepSeek без effort берёт уровень как усилие.
        assert_eq!(decision.model, "opencode-go/deepseek-v4.1-flash");
        assert_eq!(decision.effort, "high");
        assert!(decision.considered[0].reason.contains("high"));
    }

    #[test]
    fn whitelist_skip_is_explained() {
        let decision = route(RouteInputs {
            policy: &policy(),
            revision: 0,
            whitelist: &[],
            catalogs: &catalogs(),
            limits: &HashMap::new(),
            live: &HashMap::new(),
            stale: Duration::from_secs(1800),
            now: now(),
            request: &request("bugfix"),
            bypass_limits: false,
            exhausted: &[],
            schedule_rules: None,
        });
        let error = decision.unwrap_err();
        let RouteError::NoExecutor { considered, .. } = error else {
            panic!("expected no executor");
        };
        assert!(considered.iter().all(|entry| entry.verdict == "skipped"));
        assert!(
            considered
                .iter()
                .all(|entry| entry.reason == "not in the owner's list")
        );
    }

    #[test]
    fn missing_harness_is_not_available() {
        let mut catalogs = catalogs();
        catalogs.remove("claude_code");
        let decision = route(RouteInputs {
            policy: &policy(),
            revision: 0,
            whitelist: &entries(),
            catalogs: &catalogs,
            limits: &HashMap::new(),
            live: &HashMap::new(),
            stale: Duration::from_secs(1800),
            now: now(),
            request: &request("review"),
            bypass_limits: false,
            exhausted: &[],
            schedule_rules: None,
        })
        .unwrap();
        // claude_code нет в каталоге: выбран codex, а не отсутствующий opus.
        assert_eq!(decision.harness, "codex");
        assert_eq!(decision.model, "gpt-6.1-sol");
    }

    #[test]
    fn default_model_resolves_to_first() {
        let mut policy = Policy::default();
        policy.task_types.insert(
            "probe".to_owned(),
            TaskType {
                title: "Проба".to_owned(),
                candidates: vec![Candidate {
                    go_intent: None,
                    harness: "opencode".to_owned(),
                    model: "default".to_owned(),
                    effort: None,
                    levels: None,
                    preset: None,
                    nudge: None,
                    exclude_workdirs: vec![],
                    watchdog_minutes: None,
                }],
                preset: None,
                isolated: None,
                expected_minutes: DEFAULT_EXPECTED_MINUTES,
            },
        );
        let decision = route(RouteInputs {
            policy: &policy,
            revision: 0,
            whitelist: &entries(),
            catalogs: &catalogs(),
            limits: &HashMap::new(),
            live: &HashMap::new(),
            stale: Duration::from_secs(1800),
            now: now(),
            request: &request("probe"),
            bypass_limits: false,
            exhausted: &[],
            schedule_rules: None,
        })
        .unwrap();
        assert_eq!(decision.model, "opencode-go/deepseek-v4.1-flash");
    }

    #[test]
    fn alias_resolves_both_ways() {
        let mut policy = Policy::default();
        policy.task_types.insert(
            "probe".to_owned(),
            TaskType {
                title: "Проба".to_owned(),
                candidates: vec![Candidate {
                    go_intent: None,
                    harness: "claude_code".to_owned(),
                    model: "opus".to_owned(),
                    effort: None,
                    levels: None,
                    preset: None,
                    nudge: None,
                    exclude_workdirs: vec![],
                    watchdog_minutes: None,
                }],
                preset: None,
                isolated: None,
                expected_minutes: DEFAULT_EXPECTED_MINUTES,
            },
        );
        let decision = route(RouteInputs {
            policy: &policy,
            revision: 0,
            whitelist: &entries(),
            catalogs: &catalogs(),
            limits: &HashMap::new(),
            live: &HashMap::new(),
            stale: Duration::from_secs(1800),
            now: now(),
            request: &request("probe"),
            bypass_limits: false,
            exhausted: &[],
            schedule_rules: None,
        })
        .unwrap();
        assert_eq!(decision.model, "opus[1m]");
    }

    #[test]
    fn human_model_name_resolves_in_the_owner_policy() {
        let mut policy = Policy::default();
        policy.task_types.insert(
            "probe".to_owned(),
            TaskType {
                title: "Проба".to_owned(),
                candidates: vec![Candidate {
                    go_intent: None,
                    harness: "claude_code".to_owned(),
                    model: "Fable 5.2".to_owned(),
                    effort: None,
                    levels: None,
                    preset: None,
                    nudge: None,
                    exclude_workdirs: vec![],
                    watchdog_minutes: None,
                }],
                preset: None,
                isolated: None,
                expected_minutes: DEFAULT_EXPECTED_MINUTES,
            },
        );
        let decision = route(RouteInputs {
            policy: &policy,
            revision: 0,
            whitelist: &entries(),
            catalogs: &catalogs(),
            limits: &HashMap::new(),
            live: &HashMap::new(),
            stale: Duration::from_secs(1800),
            now: now(),
            request: &request("probe"),
            bypass_limits: false,
            exhausted: &[],
            schedule_rules: None,
        })
        .unwrap();
        assert_eq!(decision.model, "fable[1m]");
    }

    #[test]
    fn unknown_effort_skips_candidate() {
        let mut policy = Policy::default();
        policy.task_types.insert(
            "probe".to_owned(),
            TaskType {
                title: "Проба".to_owned(),
                candidates: vec![Candidate {
                    go_intent: None,
                    harness: "opencode".to_owned(),
                    model: "opencode-go/beam-free".to_owned(),
                    effort: Some("high".to_owned()),
                    levels: None,
                    preset: None,
                    nudge: None,
                    exclude_workdirs: vec![],
                    watchdog_minutes: None,
                }],
                preset: None,
                isolated: None,
                expected_minutes: DEFAULT_EXPECTED_MINUTES,
            },
        );
        // Beam свободен от лимитов, но усилие `high` он не знает.
        let error = route(RouteInputs {
            policy: &policy,
            revision: 0,
            whitelist: &entries(),
            catalogs: &catalogs(),
            limits: &HashMap::new(),
            live: &HashMap::new(),
            stale: Duration::from_secs(1800),
            now: now(),
            request: &request("probe"),
            bypass_limits: false,
            exhausted: &[],
            schedule_rules: None,
        })
        .unwrap_err();
        let RouteError::NoExecutor { considered, .. } = error else {
            panic!("expected no executor");
        };
        assert!(considered[0].reason.contains("high"));
    }

    #[test]
    fn over_threshold_skips_with_numbers() {
        let decision = route(RouteInputs {
            policy: &policy(),
            revision: 0,
            whitelist: &entries(),
            catalogs: &catalogs(),
            limits: &limits_with(97.0),
            live: &HashMap::new(),
            stale: Duration::from_secs(1800),
            now: now(),
            request: &request("bugfix"),
            bypass_limits: false,
            exhausted: &[],
            schedule_rules: None,
        })
        .unwrap();
        // DeepSeek и Muse упёрлись в лимит opencode; у claude показаний нет —
        // unknown allow, поэтому выбран opus, а сброс недели известен.
        assert_eq!(decision.harness, "claude_code");
        assert_eq!(decision.considered.len(), 3);
        assert!(
            decision
                .considered
                .iter()
                .any(|entry| entry.reason == "opencode weekly 97% > 95%")
        );
    }

    /// Причина пропуска кандидата opencode при показании 97% из `limits_with`, с учётной
    /// записью и без.
    fn over_reason(account: Option<&str>, multi_account: bool, remote: bool) -> String {
        let mut limits = limits_with(97.0);
        let view = limits.get_mut("opencode").unwrap();
        view.account = account.map(str::to_owned);
        view.multi_account = multi_account;
        let mut request = request("bugfix");
        request.remote = remote;
        let decision = route(RouteInputs {
            policy: &policy(),
            revision: 0,
            whitelist: &entries(),
            catalogs: &catalogs(),
            limits: &limits,
            live: &HashMap::new(),
            stale: Duration::from_secs(1800),
            now: now(),
            request: &request,
            bypass_limits: false,
            exhausted: &[],
            schedule_rules: None,
        })
        .unwrap();
        decision
            .considered
            .iter()
            .find(|entry| entry.verdict == "limits_over")
            .expect("an over-limit candidate")
            .reason
            .clone()
    }

    #[test]
    fn the_explanation_names_the_account_for_remote_and_multi_account_providers() {
        // Одна учётная запись на своей машине: текст прежний, байт в байт.
        assert_eq!(
            over_reason(Some("owner"), false, false),
            "opencode weekly 97% > 95%"
        );
        assert_eq!(over_reason(None, false, false), "opencode weekly 97% > 95%");
        // Удалённый запуск и провайдер с несколькими записями называют ту, чьи цифры взяты.
        assert_eq!(
            over_reason(Some("b-opencode"), false, true),
            "opencode@b-opencode weekly 97% > 95%"
        );
        assert_eq!(
            over_reason(Some("owner"), true, false),
            "opencode@owner weekly 97% > 95%"
        );
    }

    fn with_forecast(percent: f64, resets_in: chrono::TimeDelta, rate: f64) -> WindowReading {
        WindowReading {
            used_percent: percent,
            observed_at: now() - chrono::TimeDelta::minutes(5),
            resets_at: Some(now() + resets_in),
            forecast: Some(Forecast {
                rate_permille_per_hour: rate,
                recent_rate_permille_per_hour: None,
                exhausts_at: Some(now() + chrono::TimeDelta::hours(1)),
                before_reset: true,
            }),
        }
    }

    fn projected_policy() -> Policy {
        let mut policy = policy();
        let thresholds = policy.providers.get_mut("opencode").unwrap();
        thresholds.max_weekly_percent = Some(80.0);
        thresholds.max_five_hour_percent = None;
        thresholds.max_monthly_percent = None;
        policy
    }

    #[test]
    fn projected_over_threshold_skips_with_the_contract_reason() {
        let limits: HashMap<String, ProviderView> = HashMap::from([(
            "opencode".to_owned(),
            ProviderView {
                weekly: Some(with_forecast(72.0, chrono::TimeDelta::hours(4), 120.0)),
                ..ProviderView::default()
            },
        )]);
        let decision = route(RouteInputs {
            policy: &projected_policy(),
            revision: 0,
            whitelist: &entries(),
            catalogs: &catalogs(),
            limits: &limits,
            live: &HashMap::new(),
            stale: Duration::from_secs(1800),
            now: now(),
            request: &request("bugfix"),
            bypass_limits: false,
            exhausted: &[],
            schedule_rules: None,
        })
        .unwrap();
        // Оба кандидата opencode пропущены прогнозом; выбран opus.
        assert_eq!(decision.harness, "claude_code");
        assert!(decision.considered.iter().any(|entry| {
            entry.verdict == "projected_over_threshold"
                && entry.reason == "weekly 72% now, projected 84% in 60 min > 80%"
        }));
    }

    #[test]
    fn a_reset_before_the_task_ends_does_not_skip() {
        let limits: HashMap<String, ProviderView> = HashMap::from([(
            "opencode".to_owned(),
            ProviderView {
                weekly: Some(with_forecast(72.0, chrono::TimeDelta::minutes(30), 120.0)),
                ..ProviderView::default()
            },
        )]);
        let decision = route(RouteInputs {
            policy: &projected_policy(),
            revision: 0,
            whitelist: &entries(),
            catalogs: &catalogs(),
            limits: &limits,
            live: &HashMap::new(),
            stale: Duration::from_secs(1800),
            now: now(),
            request: &request("bugfix"),
            bypass_limits: false,
            exhausted: &[],
            schedule_rules: None,
        })
        .unwrap();
        assert_eq!(decision.harness, "opencode");
        assert_eq!(decision.considered[0].verdict, "chosen");
    }

    #[test]
    fn without_forecast_only_the_current_percent_counts() {
        let limits: HashMap<String, ProviderView> = HashMap::from([(
            "opencode".to_owned(),
            ProviderView {
                weekly: Some(reading(72.0, 5)),
                ..ProviderView::default()
            },
        )]);
        let decision = route(RouteInputs {
            policy: &projected_policy(),
            revision: 0,
            whitelist: &entries(),
            catalogs: &catalogs(),
            limits: &limits,
            live: &HashMap::new(),
            stale: Duration::from_secs(1800),
            now: now(),
            request: &request("bugfix"),
            bypass_limits: false,
            exhausted: &[],
            schedule_rules: None,
        })
        .unwrap();
        assert_eq!(decision.harness, "opencode");
        assert_eq!(decision.considered[0].verdict, "chosen");
    }

    #[test]
    fn an_already_over_window_keeps_the_old_reason() {
        let limits: HashMap<String, ProviderView> = HashMap::from([(
            "opencode".to_owned(),
            ProviderView {
                weekly: Some(with_forecast(97.0, chrono::TimeDelta::hours(4), 120.0)),
                ..ProviderView::default()
            },
        )]);
        let decision = route(RouteInputs {
            policy: &policy(),
            revision: 0,
            whitelist: &entries(),
            catalogs: &catalogs(),
            limits: &limits,
            live: &HashMap::new(),
            stale: Duration::from_secs(1800),
            now: now(),
            request: &request("bugfix"),
            bypass_limits: false,
            exhausted: &[],
            schedule_rules: None,
        })
        .unwrap();
        assert!(decision.considered.iter().any(|entry| {
            entry.verdict == "limits_over" && entry.reason == "opencode weekly 97% > 95%"
        }));
    }

    #[test]
    fn expected_minutes_defaults_and_validates() {
        let task: TaskType =
            serde_json::from_value(json!({"title": "Проба", "candidates": []})).unwrap();
        assert_eq!(task.expected_minutes, DEFAULT_EXPECTED_MINUTES);
        let mut policy = builtin();
        assert!(
            policy
                .task_types
                .values()
                .all(|task| task.expected_minutes == DEFAULT_EXPECTED_MINUTES)
        );
        policy
            .task_types
            .get_mut("bugfix")
            .unwrap()
            .expected_minutes = MIN_EXPECTED_MINUTES - 1;
        assert!(validate(&policy).is_err());
        policy
            .task_types
            .get_mut("bugfix")
            .unwrap()
            .expected_minutes = MAX_EXPECTED_MINUTES + 1;
        assert!(validate(&policy).is_err());
        policy
            .task_types
            .get_mut("bugfix")
            .unwrap()
            .expected_minutes = MIN_EXPECTED_MINUTES;
        assert!(validate(&policy).is_ok());
    }

    #[test]
    fn all_filtered_reports_reasons_and_reset() {
        let limits: HashMap<String, ProviderView> = HashMap::from([
            (
                "opencode".to_owned(),
                ProviderView {
                    weekly: Some(reading(99.0, 5)),
                    five_hour: Some(reading(99.0, 5)),
                    monthly: Some(reading(99.0, 5)),
                    ..ProviderView::default()
                },
            ),
            (
                "claude".to_owned(),
                ProviderView {
                    weekly: Some(reading(99.0, 5)),
                    five_hour: Some(reading(99.0, 5)),
                    monthly: None,
                    ..ProviderView::default()
                },
            ),
        ]);
        let error = route(RouteInputs {
            policy: &policy(),
            revision: 0,
            whitelist: &entries(),
            catalogs: &catalogs(),
            limits: &limits,
            live: &HashMap::new(),
            stale: Duration::from_secs(1800),
            now: now(),
            request: &request("bugfix"),
            bypass_limits: false,
            exhausted: &[],
            schedule_rules: None,
        })
        .unwrap_err();
        let RouteError::NoExecutor { considered, reset } = error else {
            panic!("expected no executor");
        };
        assert_eq!(considered.len(), 3);
        assert!(
            considered
                .iter()
                .any(|entry| entry.reason.contains("weekly"))
        );
        assert!(reset.is_some());
        let message = no_executor_message(&considered, reset);
        assert!(message.contains("No executor available"));
    }

    #[test]
    fn unlimited_models_skip_limits() {
        let mut policy = Policy::default();
        policy.task_types.insert(
            "fast".to_owned(),
            TaskType {
                title: "Быстро".to_owned(),
                candidates: vec![Candidate {
                    go_intent: None,
                    harness: "opencode".to_owned(),
                    model: "opencode-go/beam-free".to_owned(),
                    effort: None,
                    levels: None,
                    preset: None,
                    nudge: None,
                    exclude_workdirs: vec![],
                    watchdog_minutes: None,
                }],
                preset: None,
                isolated: None,
                expected_minutes: DEFAULT_EXPECTED_MINUTES,
            },
        );
        policy.unlimited_models = vec!["opencode-go/beam-free".to_owned()];
        let decision = route(RouteInputs {
            policy: &policy,
            revision: 0,
            whitelist: &entries(),
            catalogs: &catalogs(),
            limits: &limits_with(99.0),
            live: &HashMap::new(),
            stale: Duration::from_secs(1800),
            now: now(),
            request: &request("fast"),
            bypass_limits: false,
            exhausted: &[],
            schedule_rules: None,
        })
        .unwrap();
        assert_eq!(decision.model, "opencode-go/beam-free");
    }

    const FREE_A: &str = "opencode/free-a-free";
    const FREE_B: &str = "opencode/free-b-free";
    const PAID: &str = "opencode-go/deepseek-v4.1-flash";
    /// Бесплатная модель подписки Go: у неё свой провайдер, лимит Zen её не касается.
    const GO_FREE: &str = "opencode-go/c-free";
    /// Бесплатная модель Zen, которую каталог не пометил: её выдаёт суффикс `-free`.
    const UNMARKED_FREE: &str = "opencode/unmarked-free";

    /// Две бесплатные модели Zen, платная Go и модель Zen без метки «бесплатная».
    fn free_tier_catalogs() -> HashMap<String, HarnessCatalog> {
        let model = |id: &str, free: Option<bool>| CatalogModel {
            id: id.to_owned(),
            title: None,
            free,
            efforts: vec!["low".to_owned()],
        };
        HashMap::from([(
            "opencode".to_owned(),
            HarnessCatalog {
                models: vec![
                    model(FREE_A, Some(true)),
                    model(FREE_B, Some(true)),
                    model("opencode/big-paid", Some(false)),
                    model(GO_FREE, Some(true)),
                    model(UNMARKED_FREE, None),
                    model(PAID, None),
                ],
                modes: vec!["bypass".to_owned()],
                auth_required: Default::default(),
                machine_name: "synthetic".into(),
            },
        )])
    }

    fn free_tier_entries() -> Vec<WhitelistEntry> {
        [
            FREE_A,
            FREE_B,
            "opencode/big-paid",
            GO_FREE,
            UNMARKED_FREE,
            PAID,
        ]
        .iter()
        .map(|model| WhitelistEntry {
            harness: "opencode".to_owned(),
            model: (*model).to_owned(),
        })
        .collect()
    }

    /// Свободные модели первыми, затем платные: так же владелец пишет политику.
    fn free_then_paid_policy() -> Policy {
        let candidate = |model: &str| Candidate {
            go_intent: None,
            harness: "opencode".to_owned(),
            model: model.to_owned(),
            effort: None,
            levels: None,
            preset: None,
            nudge: None,
            exclude_workdirs: vec![],
            watchdog_minutes: None,
        };
        let mut policy = Policy::default();
        policy.task_types.insert(
            "fast".to_owned(),
            TaskType {
                title: "Быстро".to_owned(),
                candidates: vec![
                    candidate(FREE_A),
                    candidate(FREE_B),
                    candidate("opencode/big-paid"),
                    candidate(GO_FREE),
                    candidate(UNMARKED_FREE),
                    candidate(PAID),
                ],
                preset: None,
                isolated: None,
                expected_minutes: DEFAULT_EXPECTED_MINUTES,
            },
        );
        policy.unlimited_models = vec![FREE_A.to_owned(), FREE_B.to_owned()];
        policy
    }

    fn route_exhausted(
        policy: &Policy,
        exhausted: &[FreeTierExhaustion],
        bypass_limits: bool,
        rules: Option<ScheduleRules>,
    ) -> Result<Decision, RouteError> {
        route(RouteInputs {
            policy,
            revision: 0,
            whitelist: &free_tier_entries(),
            catalogs: &free_tier_catalogs(),
            limits: &limits_with(10.0),
            live: &HashMap::new(),
            stale: Duration::from_secs(1800),
            now: now(),
            request: &request("fast"),
            bypass_limits,
            exhausted,
            schedule_rules: rules,
        })
    }

    fn exhaustion(model: &str, resets_in: chrono::TimeDelta) -> FreeTierExhaustion {
        FreeTierExhaustion {
            harness: "opencode".to_owned(),
            provider: crate::free_tier::provider_of(model).to_owned(),
            model: model.to_owned(),
            account: String::new(),
            resets_at: now() + resets_in,
        }
    }

    #[test]
    fn a_free_model_hitting_the_limit_skips_every_free_model_of_the_harness() {
        let active = [exhaustion(FREE_A, chrono::TimeDelta::hours(3))];
        let decision = route_exhausted(&free_then_paid_policy(), &active, false, None).unwrap();
        // Обе бесплатные модели пропущены, даже из `unlimited_models`; выбрана первая не бесплатная.
        assert_eq!(decision.model, "opencode/big-paid");
        let verdicts: Vec<_> = decision
            .considered
            .iter()
            .map(|entry| (entry.model.as_str(), entry.verdict.as_str()))
            .collect();
        assert_eq!(
            verdicts,
            [
                (FREE_A, "model_exhausted"),
                (FREE_B, "model_exhausted"),
                ("opencode/big-paid", "chosen"),
            ]
        );
        let reason = &decision.considered[1].reason;
        assert!(
            reason.starts_with("free limit of opencode until "),
            "{reason}"
        );
        assert!(reason.ends_with(" UTC"), "{reason}");
    }

    // Один харнесс ведёт нескольких провайдеров: лимит Zen не трогает бесплатные модели Go.
    #[test]
    fn a_free_suffix_marks_a_model_the_catalog_left_unmarked() {
        let mut policy = free_then_paid_policy();
        policy
            .task_types
            .get_mut("fast")
            .unwrap()
            .candidates
            .retain(|candidate| candidate.model == UNMARKED_FREE || candidate.model == PAID);
        let active = [exhaustion(FREE_A, chrono::TimeDelta::hours(3))];
        let decision = route_exhausted(&policy, &active, false, None).unwrap();
        assert_eq!(decision.model, PAID);
        assert_eq!(decision.considered[0].verdict, "model_exhausted");
    }

    #[test]
    fn a_free_model_of_another_provider_is_not_affected() {
        let mut policy = free_then_paid_policy();
        policy
            .task_types
            .get_mut("fast")
            .unwrap()
            .candidates
            .retain(|candidate| candidate.model != "opencode/big-paid");
        let active = [exhaustion(FREE_A, chrono::TimeDelta::hours(3))];
        let decision = route_exhausted(&policy, &active, false, None).unwrap();
        assert_eq!(decision.model, GO_FREE);
        assert_eq!(decision.considered.len(), 3);
    }

    #[test]
    fn a_paid_model_of_the_same_harness_is_not_affected() {
        let mut policy = free_then_paid_policy();
        policy
            .task_types
            .get_mut("fast")
            .unwrap()
            .candidates
            .retain(|candidate| candidate.model == PAID);
        let active = [exhaustion(FREE_A, chrono::TimeDelta::hours(3))];
        let decision = route_exhausted(&policy, &active, false, None).unwrap();
        assert_eq!(decision.model, PAID);
    }

    #[test]
    fn an_expired_exhaustion_chooses_the_free_model_again() {
        let past = [exhaustion(FREE_A, chrono::TimeDelta::minutes(-1))];
        let decision = route_exhausted(&free_then_paid_policy(), &past, false, None).unwrap();
        assert_eq!(decision.model, FREE_A);
    }

    #[test]
    fn an_exhaustion_of_another_harness_changes_nothing() {
        let mut other = exhaustion(FREE_A, chrono::TimeDelta::hours(3));
        other.harness = "pi".to_owned();
        let decision = route_exhausted(&free_then_paid_policy(), &[other], false, None).unwrap();
        assert_eq!(decision.model, FREE_A);
    }

    #[test]
    fn bypass_limits_ignores_the_free_tier_exhaustion() {
        let active = [exhaustion(FREE_A, chrono::TimeDelta::hours(3))];
        let decision = route_exhausted(&free_then_paid_policy(), &active, true, None).unwrap();
        assert_eq!(decision.model, FREE_A);
    }

    #[test]
    fn schedule_rules_skip_the_free_tier_too() {
        let active = [exhaustion(FREE_A, chrono::TimeDelta::hours(3))];
        let rules = Some(ScheduleRules {
            danger_remaining_pct: 5.0,
            fresh_for: Duration::from_secs(1800),
        });
        let decision = route_exhausted(&free_then_paid_policy(), &active, false, rules).unwrap();
        assert_eq!(decision.model, "opencode/big-paid");
    }

    // Когда выбрать нечего, срок сброса ведёт очередь: запуск ждёт его, а не отказывает.
    #[test]
    fn the_free_tier_reset_is_the_queue_reason_for_a_spawn() {
        let mut policy = free_then_paid_policy();
        policy
            .task_types
            .get_mut("fast")
            .unwrap()
            .candidates
            .truncate(2);
        let at = chrono::TimeDelta::hours(3);
        let Err(RouteError::NoExecutor { considered, reset }) =
            route_exhausted(&policy, &[exhaustion(FREE_A, at)], false, None)
        else {
            panic!("only exhausted free candidates must not be chosen");
        };
        assert_eq!(reset, Some(now() + at));
        assert!(blocked_by_limits(&considered));
        assert_eq!(
            queue_reason(&considered, reset, now(), Duration::from_secs(6 * 3600)),
            Some("limits")
        );
    }

    /// Правила расписаний применяются раньше исключения `unlimited_models`:
    /// красное окно основного кандидата отдаёт выбор зелёному запасному.
    #[test]
    fn schedule_rules_apply_before_the_unlimited_exemption() {
        let candidate = |harness: &str, model: &str| Candidate {
            go_intent: None,
            harness: harness.to_owned(),
            model: model.to_owned(),
            effort: None,
            levels: None,
            preset: None,
            nudge: None,
            exclude_workdirs: vec![],
            watchdog_minutes: None,
        };
        let mut policy = Policy::default();
        policy.task_types.insert(
            "fast".to_owned(),
            TaskType {
                title: "Быстро".to_owned(),
                candidates: vec![
                    candidate("opencode", "opencode-go/beam-free"),
                    candidate("claude_code", "opus[1m]"),
                ],
                preset: None,
                isolated: None,
                expected_minutes: DEFAULT_EXPECTED_MINUTES,
            },
        );
        policy.unlimited_models = vec!["opencode-go/beam-free".to_owned()];
        let limits = HashMap::from([(
            "opencode".to_owned(),
            ProviderView {
                five_hour: Some(reading(99.0, 5)),
                ..ProviderView::default()
            },
        )]);
        let decision = route(RouteInputs {
            policy: &policy,
            revision: 0,
            whitelist: &entries(),
            catalogs: &catalogs(),
            limits: &limits,
            live: &HashMap::new(),
            stale: Duration::from_secs(1800),
            now: now(),
            request: &request("fast"),
            bypass_limits: false,
            exhausted: &[],
            schedule_rules: Some(ScheduleRules {
                danger_remaining_pct: 5.0,
                fresh_for: Duration::from_secs(1800),
            }),
        })
        .unwrap();
        assert_eq!(
            decision.model, "opus[1m]",
            "red unlimited primary yields to the backup"
        );
    }

    #[test]
    fn stale_limits_allow_and_skip() {
        let mut limits = HashMap::new();
        limits.insert(
            "opencode".to_owned(),
            ProviderView {
                weekly: Some(reading(10.0, 120)),
                ..ProviderView::default()
            },
        );
        // allow: кандидат проходит с пометкой (пустой отчёт: он первый и выбран).
        let decision = route(RouteInputs {
            policy: &policy(),
            revision: 0,
            whitelist: &entries(),
            catalogs: &catalogs(),
            limits: &limits,
            live: &HashMap::new(),
            stale: Duration::from_secs(1800),
            now: now(),
            request: &request("bugfix"),
            bypass_limits: false,
            exhausted: &[],
            schedule_rules: None,
        })
        .unwrap();
        assert_eq!(decision.model, "opencode-go/deepseek-v4.1-flash");
        // skip: несвежий кандидат отсекается, выбирается следующий свежий.
        let mut strict = policy();
        strict.unknown_limits = UnknownLimits::Skip;
        let mut fresh = limits.clone();
        fresh.insert(
            "claude".to_owned(),
            ProviderView {
                weekly: Some(reading(10.0, 5)),
                five_hour: Some(reading(10.0, 5)),
                monthly: None,
                ..ProviderView::default()
            },
        );
        let error_or_next = route(RouteInputs {
            policy: &strict,
            revision: 0,
            whitelist: &entries(),
            catalogs: &catalogs(),
            limits: &fresh,
            live: &HashMap::new(),
            stale: Duration::from_secs(1800),
            now: now(),
            request: &request("bugfix"),
            bypass_limits: false,
            exhausted: &[],
            schedule_rules: None,
        });
        let decision = error_or_next.unwrap();
        assert_ne!(decision.model, "opencode-go/deepseek-v4.1-flash");
        assert!(
            decision
                .considered
                .iter()
                .any(|entry| entry.reason.contains("observed"))
        );
    }

    #[test]
    fn a_reading_after_its_reset_is_unknown_not_over() {
        let past = WindowReading {
            used_percent: 96.0,
            observed_at: now() - chrono::TimeDelta::minutes(10),
            resets_at: Some(now() - chrono::TimeDelta::minutes(1)),
            forecast: None,
        };
        for (unknown, expected) in [
            (UnknownLimits::Allow, None),
            (UnknownLimits::Skip, Some("limits_unknown")),
        ] {
            let mut nearest_reset = None;
            let verdict = check_window(
                "opencode",
                "weekly",
                Some(95.0),
                Some(&past),
                unknown,
                Duration::from_secs(1800),
                now(),
                60,
                &mut nearest_reset,
            );
            assert_eq!(verdict.map(|(verdict, _)| verdict), expected, "{unknown:?}");
            assert_eq!(nearest_reset, None, "a past reset is not a waiting target");
        }
    }

    #[test]
    fn a_stale_exhausted_window_stays_over_until_its_reset() {
        let stale = WindowReading {
            used_percent: 97.0,
            observed_at: now() - chrono::TimeDelta::minutes(120),
            resets_at: Some(now() + chrono::TimeDelta::days(3)),
            forecast: None,
        };
        for unknown in [UnknownLimits::Allow, UnknownLimits::Skip] {
            let mut nearest_reset = None;
            let verdict = check_window(
                "claude",
                "weekly",
                Some(90.0),
                Some(&stale),
                unknown,
                Duration::from_secs(1800),
                now(),
                60,
                &mut nearest_reset,
            );
            assert_eq!(
                verdict.map(|(verdict, _)| verdict),
                Some("limits_over"),
                "{unknown:?}"
            );
        }
    }

    #[test]
    fn a_stale_reading_without_a_reset_follows_the_unknown_policy() {
        let stale = WindowReading {
            used_percent: 97.0,
            observed_at: now() - chrono::TimeDelta::minutes(120),
            resets_at: None,
            forecast: None,
        };
        for (unknown, expected) in [
            (UnknownLimits::Allow, None),
            (UnknownLimits::Skip, Some("limits_unknown")),
        ] {
            let mut nearest_reset = None;
            let verdict = check_window(
                "opencode",
                "weekly",
                Some(95.0),
                Some(&stale),
                unknown,
                Duration::from_secs(1800),
                now(),
                60,
                &mut nearest_reset,
            );
            assert_eq!(verdict.map(|(verdict, _)| verdict), expected, "{unknown:?}");
        }
    }

    /// Правила расписаний (спека §39, пункт F): неизвестность не пропускает,
    /// месячное окно не смотрим — только 5ч/неделя по свежим показаниям.
    /// Красная неделя останавливает и расписания.
    #[test]
    fn schedule_rules_allow_unknown_and_ignore_monthly() {
        let req = request("one");
        let route_with_rules =
            |limits: &HashMap<String, ProviderView>, schedule_rules: bool, strict_unknown: bool| {
                let schedule_rules = schedule_rules.then_some(ScheduleRules {
                    danger_remaining_pct: 5.0,
                    fresh_for: Duration::from_secs(2100),
                });
                let mut policy = single_candidate_policy();
                if strict_unknown {
                    policy.unknown_limits = UnknownLimits::Skip;
                }
                route(RouteInputs {
                    policy: &policy,
                    revision: 0,
                    whitelist: &entries(),
                    catalogs: &catalogs(),
                    limits,
                    live: &HashMap::new(),
                    stale: Duration::from_secs(1800),
                    now: now(),
                    request: &req,
                    bypass_limits: false,
                    exhausted: &[],
                    schedule_rules,
                })
            };
        // Показаний нет вовсе: строгие обычные правила пропускают кандидата,
        // правила расписаний — выбирают его даже при строгой политике.
        let unknown = HashMap::from([("opencode".to_owned(), ProviderView::default())]);
        assert!(matches!(
            route_with_rules(&unknown, false, true),
            Err(RouteError::NoExecutor { .. })
        ));
        let decision = route_with_rules(&unknown, true, true).unwrap();
        assert_eq!(decision.model, "opencode-go/deepseek-v4.1-flash");
        // Месячное окно красное, неделя и 5ч в норме: обычные правила
        // пропускают, расписания — выбирают.
        let monthly_red = HashMap::from([(
            "opencode".to_owned(),
            ProviderView {
                weekly: Some(reading(10.0, 5)),
                five_hour: Some(reading(10.0, 5)),
                monthly: Some(reading(99.0, 5)),
                ..ProviderView::default()
            },
        )]);
        assert!(matches!(
            route_with_rules(&monthly_red, false, true),
            Err(RouteError::NoExecutor { .. })
        ));
        route_with_rules(&monthly_red, true, true).unwrap();
        // Красная неделя останавливает и расписания.
        let weekly_red = HashMap::from([(
            "opencode".to_owned(),
            ProviderView {
                weekly: Some(reading(99.0, 5)),
                ..ProviderView::default()
            },
        )]);
        assert!(matches!(
            route_with_rules(&weekly_red, true, true),
            Err(RouteError::NoExecutor { .. })
        ));
    }

    /// F: пороги и прогнозы дочерней политики к расписаниям не применяются,
    /// красным окно делает остаток приёма; давнее высокое показание со сбросом
    /// в будущем не отказывает.
    #[test]
    fn schedule_rules_use_the_admission_threshold_not_child_policy() {
        let req = request("one");
        let rules = Some(ScheduleRules {
            danger_remaining_pct: 5.0,
            fresh_for: Duration::from_secs(2100),
        });
        let run = |limits: &HashMap<String, ProviderView>, policy: &Policy| {
            route(RouteInputs {
                policy,
                revision: 0,
                whitelist: &entries(),
                catalogs: &catalogs(),
                limits,
                live: &HashMap::new(),
                stale: Duration::from_secs(1800),
                now: now(),
                request: &req,
                bypass_limits: false,
                exhausted: &[],
                schedule_rules: rules,
            })
        };
        // Порога у провайдера нет вовсе, а остаток 3% < 5%: приём отказал бы.
        let mut no_threshold = single_candidate_policy();
        no_threshold.providers.clear();
        let red = HashMap::from([(
            "opencode".to_owned(),
            ProviderView {
                five_hour: Some(reading(97.0, 5)),
                ..ProviderView::default()
            },
        )]);
        assert!(matches!(
            run(&red, &no_threshold),
            Err(RouteError::NoExecutor { .. })
        ));
        // Дочерний порог 90% красит 94%, а приём (остаток 6% ≥ 5%) — нет.
        let mut strict_child = single_candidate_policy();
        strict_child
            .providers
            .get_mut("opencode")
            .unwrap()
            .max_five_hour_percent = Some(90.0);
        let child_red_only = HashMap::from([(
            "opencode".to_owned(),
            ProviderView {
                five_hour: Some(reading(94.0, 5)),
                ..ProviderView::default()
            },
        )]);
        run(&child_red_only, &strict_child).unwrap();
        // Давнее показание 99% при сбросе в будущем: свежесть проверяется раньше.
        let stale_high = HashMap::from([(
            "opencode".to_owned(),
            ProviderView {
                five_hour: Some(WindowReading {
                    used_percent: 99.0,
                    observed_at: now() - chrono::TimeDelta::hours(3),
                    resets_at: Some(now() + chrono::TimeDelta::hours(1)),
                    forecast: None,
                }),
                ..ProviderView::default()
            },
        )]);
        run(&stale_high, &single_candidate_policy()).unwrap();
    }

    fn single_candidate_policy() -> Policy {
        let mut policy = Policy::default();
        policy.task_types.insert(
            "one".to_owned(),
            TaskType {
                title: "Один".to_owned(),
                candidates: vec![Candidate {
                    go_intent: None,
                    harness: "opencode".to_owned(),
                    model: "opencode-go/deepseek-v4.1-flash".to_owned(),
                    effort: Some("high".to_owned()),
                    levels: None,
                    preset: None,
                    nudge: None,
                    exclude_workdirs: vec![],
                    watchdog_minutes: None,
                }],
                preset: None,
                isolated: None,
                expected_minutes: DEFAULT_EXPECTED_MINUTES,
            },
        );
        policy.providers.insert(
            "opencode".to_owned(),
            ProviderThresholds {
                max_weekly_percent: Some(95.0),
                max_five_hour_percent: Some(95.0),
                max_monthly_percent: Some(95.0),
                ..ProviderThresholds::default()
            },
        );
        policy
    }

    fn window_at(percent: f64, reset: chrono::TimeDelta) -> WindowReading {
        WindowReading {
            used_percent: percent,
            observed_at: now() - chrono::TimeDelta::minutes(5),
            resets_at: Some(now() + reset),
            forecast: None,
        }
    }

    fn route_one(limits: &HashMap<String, ProviderView>) -> Result<Decision, RouteError> {
        route_with(&single_candidate_policy(), limits, &request("one"))
    }

    fn route_with(
        policy: &Policy,
        limits: &HashMap<String, ProviderView>,
        request: &RouteRequest,
    ) -> Result<Decision, RouteError> {
        route(RouteInputs {
            policy,
            revision: 0,
            whitelist: &entries(),
            catalogs: &catalogs(),
            limits,
            live: &HashMap::new(),
            stale: Duration::from_secs(1800),
            now: now(),
            request,
            bypass_limits: false,
            exhausted: &[],
            schedule_rules: None,
        })
    }

    fn claude_task_limits(
        fable_percent: f64,
        fable_reset: chrono::TimeDelta,
    ) -> HashMap<String, ProviderView> {
        HashMap::from([(
            "claude".to_owned(),
            ProviderView {
                weekly: Some(window_at(10.0, chrono::TimeDelta::hours(4))),
                weekly_fable: Some(window_at(fable_percent, fable_reset)),
                ..ProviderView::default()
            },
        )])
    }

    fn fable_policy(threshold: Option<f64>) -> Policy {
        let mut policy = Policy::default();
        policy.task_types.insert(
            "one".to_owned(),
            TaskType {
                title: "Проба".to_owned(),
                candidates: vec![
                    Candidate {
                        go_intent: None,
                        harness: "claude_code".to_owned(),
                        model: "fable[1m]".to_owned(),
                        effort: Some("high".to_owned()),
                        levels: None,
                        preset: None,
                        nudge: None,
                        exclude_workdirs: vec![],
                        watchdog_minutes: None,
                    },
                    Candidate {
                        go_intent: None,
                        harness: "claude_code".to_owned(),
                        model: "opus[1m]".to_owned(),
                        effort: Some("high".to_owned()),
                        levels: None,
                        preset: None,
                        nudge: None,
                        exclude_workdirs: vec![],
                        watchdog_minutes: None,
                    },
                ],
                preset: None,
                isolated: None,
                expected_minutes: DEFAULT_EXPECTED_MINUTES,
            },
        );
        policy.providers.insert(
            "claude".to_owned(),
            ProviderThresholds {
                max_weekly_percent: Some(90.0),
                max_weekly_fable_percent: threshold,
                ..ProviderThresholds::default()
            },
        );
        policy
    }

    fn route_claude(
        policy: &Policy,
        limits: &HashMap<String, ProviderView>,
    ) -> Result<Decision, RouteError> {
        route(RouteInputs {
            policy,
            revision: 0,
            whitelist: &entries(),
            catalogs: &catalogs(),
            limits,
            live: &HashMap::new(),
            stale: Duration::from_secs(1800),
            now: now(),
            request: &request("one"),
            bypass_limits: false,
            exhausted: &[],
            schedule_rules: None,
        })
    }

    #[test]
    fn a_fable_window_blocks_only_a_fable_candidate() {
        let limits = claude_task_limits(96.0, chrono::TimeDelta::hours(2));
        let decision = route_claude(&fable_policy(Some(90.0)), &limits).unwrap();
        assert_eq!(decision.model, "opus[1m]");
        let fable = &decision.considered[0];
        assert_eq!(fable.model, "fable[1m]");
        assert_eq!(fable.verdict, "limits_over");
        assert!(fable.reason.contains("weekly_fable"), "{}", fable.reason);
    }

    #[test]
    fn the_fable_threshold_defaults_to_the_weekly_one() {
        let limits = claude_task_limits(96.0, chrono::TimeDelta::hours(2));
        let decision = route_claude(&fable_policy(None), &limits).unwrap();
        assert_eq!(decision.considered[0].verdict, "limits_over");
        assert!(decision.considered[0].reason.contains("weekly_fable"));
    }

    #[test]
    fn a_fable_reset_is_the_queue_reason_for_a_fable_candidate() {
        let reset = now() + chrono::TimeDelta::hours(1);
        let limits = HashMap::from([(
            "claude".to_owned(),
            ProviderView {
                weekly: Some(window_at(10.0, chrono::TimeDelta::hours(4))),
                weekly_fable: Some(window_at(96.0, chrono::TimeDelta::hours(1))),
                ..ProviderView::default()
            },
        )]);
        let mut policy = fable_policy(Some(90.0));
        policy
            .task_types
            .get_mut("one")
            .unwrap()
            .candidates
            .truncate(1);
        let error = route_claude(&policy, &limits).unwrap_err();
        let RouteError::NoExecutor {
            considered,
            reset: nearest,
        } = error
        else {
            panic!("expected no executor");
        };
        assert_eq!(nearest, Some(reset));
        assert_eq!(
            queue_reason(&considered, nearest, now(), Duration::from_secs(6 * 3600)),
            Some("limits")
        );
        let message = no_executor_message(&considered, nearest);
        assert!(message.contains("weekly_fable"), "{message}");
    }

    #[test]
    fn only_the_blocking_window_sets_the_nearest_reset() {
        let limits = HashMap::from([(
            "opencode".to_owned(),
            ProviderView {
                weekly: Some(window_at(10.0, chrono::TimeDelta::hours(4))),
                five_hour: Some(window_at(10.0, chrono::TimeDelta::hours(1))),
                monthly: Some(window_at(96.0, chrono::TimeDelta::days(20))),
                ..ProviderView::default()
            },
        )]);
        let error = route_one(&limits).unwrap_err();
        let RouteError::NoExecutor { considered, reset } = error else {
            panic!("expected no executor");
        };
        assert_eq!(reset, Some(now() + chrono::TimeDelta::days(20)));
        assert!(
            considered
                .iter()
                .any(|entry| entry.verdict == "limits_over" && entry.reason.contains("monthly"))
        );
        assert_eq!(
            queue_reason(&considered, reset, now(), Duration::from_secs(6 * 3600)),
            None,
            "a reset beyond the horizon is not a reason to queue"
        );
    }

    #[test]
    fn a_blocking_five_hour_window_queues_with_its_own_reset() {
        let limits = HashMap::from([(
            "opencode".to_owned(),
            ProviderView {
                weekly: Some(window_at(10.0, chrono::TimeDelta::hours(4))),
                five_hour: Some(window_at(96.0, chrono::TimeDelta::hours(1))),
                ..ProviderView::default()
            },
        )]);
        let error = route_one(&limits).unwrap_err();
        let RouteError::NoExecutor { considered, reset } = error else {
            panic!("expected no executor");
        };
        let reset = reset.unwrap();
        assert_eq!(reset, now() + chrono::TimeDelta::hours(1));
        assert_eq!(
            queue_reason(
                &considered,
                Some(reset),
                now(),
                Duration::from_secs(6 * 3600)
            ),
            Some("limits")
        );
        assert!(no_executor_message(&considered, Some(reset)).contains("13:00 UTC"));
    }

    #[test]
    fn an_active_reserve_queues_until_its_reset() {
        let reset = now() + chrono::TimeDelta::hours(2);
        let limits = HashMap::from([(
            "opencode".to_owned(),
            ProviderView {
                reserve_active: true,
                reserve_resets_at: Some(reset),
                ..ProviderView::default()
            },
        )]);
        let error = route_one(&limits).unwrap_err();
        let RouteError::NoExecutor {
            considered,
            reset: nearest,
        } = error
        else {
            panic!("expected no executor");
        };
        assert_eq!(nearest, Some(reset));
        assert_eq!(
            queue_reason(&considered, nearest, now(), Duration::from_secs(6 * 3600)),
            Some("limits")
        );
    }

    #[test]
    fn an_active_reserve_without_a_reset_is_not_queued() {
        let limits = HashMap::from([(
            "opencode".to_owned(),
            ProviderView {
                reserve_active: true,
                reserve_resets_at: None,
                ..ProviderView::default()
            },
        )]);
        let error = route_one(&limits).unwrap_err();
        let RouteError::NoExecutor { considered, reset } = error else {
            panic!("expected no executor");
        };
        assert_eq!(reset, None);
        assert_eq!(
            queue_reason(&considered, reset, now(), Duration::from_secs(6 * 3600)),
            None
        );
    }

    #[test]
    fn reserve_pauses_with_time() {
        let limits: HashMap<String, ProviderView> = HashMap::from([(
            "opencode".to_owned(),
            ProviderView {
                reserve_active: true,
                reserve_resets_at: Some(now() + chrono::TimeDelta::hours(2)),
                ..ProviderView::default()
            },
        )]);
        let decision = route(RouteInputs {
            policy: &policy(),
            revision: 0,
            whitelist: &entries(),
            catalogs: &catalogs(),
            limits: &limits,
            live: &HashMap::new(),
            stale: Duration::from_secs(1800),
            now: now(),
            request: &request("bugfix"),
            bypass_limits: false,
            exhausted: &[],
            schedule_rules: None,
        })
        .unwrap();
        // Первый два кандидата на паузе; выбран opus.
        assert_eq!(decision.harness, "claude_code");
        assert!(
            decision
                .considered
                .iter()
                .any(|entry| entry.reason.contains("quota paused"))
        );
    }

    #[test]
    fn parallelism_counts_matching_pairs() {
        let live: HashMap<(String, String), i64> = HashMap::from([(
            (
                "opencode".to_owned(),
                "opencode-go/deepseek-v4.1-flash".to_owned(),
            ),
            4,
        )]);
        let decision = route(RouteInputs {
            policy: &policy(),
            revision: 0,
            whitelist: &entries(),
            catalogs: &catalogs(),
            limits: &HashMap::new(),
            live: &live,
            stale: Duration::from_secs(1800),
            now: now(),
            request: &request("bugfix"),
            bypass_limits: false,
            exhausted: &[],
            schedule_rules: None,
        })
        .unwrap();
        // DeepSeek занят 4 из 4; Muse исключён workdir? Нет: workdir /tmp/w.
        assert_eq!(decision.model, "opencode-go/muse-spark-1.3-contributor");
        assert!(
            decision
                .considered
                .iter()
                .any(|entry| entry.reason.contains("sessions busy"))
        );
    }

    fn excluded_single_candidate_policy() -> Policy {
        let mut policy = single_candidate_policy();
        policy.task_types.get_mut("one").unwrap().candidates[0].exclude_workdirs =
            vec!["/tmp/w".to_owned()];
        policy
    }

    #[test]
    fn an_excluded_workdir_is_decided_before_limits() {
        let limits = HashMap::from([(
            "opencode".to_owned(),
            ProviderView {
                weekly: Some(window_at(96.0, chrono::TimeDelta::hours(1))),
                ..ProviderView::default()
            },
        )]);
        let error = route_with(
            &excluded_single_candidate_policy(),
            &limits,
            &request("one"),
        )
        .unwrap_err();
        let RouteError::NoExecutor { considered, reset } = error else {
            panic!("expected no executor");
        };
        assert_eq!(considered.len(), 1);
        assert_eq!(considered[0].verdict, "excluded_workdir");
        assert_eq!(
            queue_reason(&considered, reset, now(), Duration::from_secs(6 * 3600)),
            None
        );
        assert_eq!(reset, None, "an excluded candidate does not feed the reset");
        assert!(!blocked_by_limits(&considered));
    }

    #[test]
    fn an_excluded_workdir_does_not_retry_unknown_limits() {
        let mut policy = excluded_single_candidate_policy();
        policy.unknown_limits = UnknownLimits::Skip;
        let error = route_with(&policy, &HashMap::new(), &request("one")).unwrap_err();
        let RouteError::NoExecutor { considered, reset } = error else {
            panic!("expected no executor");
        };
        assert_eq!(considered.len(), 1);
        assert_eq!(considered[0].verdict, "excluded_workdir");
        assert!(!retry_blocked_by_unknown_limits(&considered));
        assert_eq!(reset, None);
    }

    #[test]
    fn an_excluded_candidate_does_not_hide_the_next_one() {
        let mut policy = excluded_single_candidate_policy();
        policy
            .task_types
            .get_mut("one")
            .unwrap()
            .candidates
            .push(Candidate {
                go_intent: None,
                harness: "claude_code".to_owned(),
                model: "opus[1m]".to_owned(),
                effort: Some("high".to_owned()),
                levels: None,
                preset: None,
                nudge: None,
                exclude_workdirs: Vec::new(),
                watchdog_minutes: None,
            });
        let limits = HashMap::from([(
            "opencode".to_owned(),
            ProviderView {
                weekly: Some(window_at(96.0, chrono::TimeDelta::hours(1))),
                ..ProviderView::default()
            },
        )]);
        let decision = route_with(&policy, &limits, &request("one"))
            .expect("the second candidate is eligible");
        assert_eq!(decision.harness, "claude_code");
        assert_eq!(decision.considered[0].verdict, "excluded_workdir");
    }

    #[test]
    fn exclude_workdirs_matches_components() {
        let mut with_home = request("bugfix");
        with_home.workdir = "/home/fenicu/work/project".to_owned();
        let decision = route(RouteInputs {
            policy: &policy(),
            revision: 0,
            whitelist: &entries(),
            catalogs: &catalogs(),
            limits: &HashMap::new(),
            live: &HashMap::new(),
            stale: Duration::from_secs(1800),
            now: now(),
            request: &with_home,
            bypass_limits: false,
            exhausted: &[],
            schedule_rules: None,
        })
        .unwrap();
        // Muse исключён каталогом; DeepSeek первый и проходит.
        assert_eq!(decision.model, "opencode-go/deepseek-v4.1-flash");
        assert!(decision.considered.len() == 1);
        // А под workshops-префиксом Muse проходит: не тот компонент.
        let mut shop = request("feature");
        shop.workdir = "/home/fenicu/workshop".to_owned();
        let live: HashMap<(String, String), i64> = HashMap::from([(
            (
                "opencode".to_owned(),
                "opencode-go/deepseek-v4.1-flash".to_owned(),
            ),
            4,
        )]);
        let decision = route(RouteInputs {
            policy: &policy(),
            revision: 0,
            whitelist: &entries(),
            catalogs: &catalogs(),
            limits: &HashMap::new(),
            live: &live,
            stale: Duration::from_secs(1800),
            now: now(),
            request: &shop,
            bypass_limits: false,
            exhausted: &[],
            schedule_rules: None,
        })
        .unwrap();
        assert_eq!(decision.model, "opencode-go/muse-spark-1.3-contributor");
    }

    #[test]
    fn trailing_slash_and_dots_canonicalize() {
        assert_eq!(normalize_workdir("/home/fenicu/work/"), "/home/fenicu/work");
        assert_eq!(
            normalize_workdir("/home/fenicu/work/../work/x"),
            "/home/fenicu/work/x"
        );
        assert!(excluded_prefix(&["/home/fenicu/work".to_owned()], "/home/fenicu/work/").is_some());
        assert!(excluded_prefix(&["/home/fenicu/work/".to_owned()], "/home/fenicu/work").is_some());
        assert!(
            excluded_prefix(&["/home/fenicu/work".to_owned()], "/home/fenicu/workshop").is_none()
        );
    }

    #[test]
    fn queue_seam_marks_concurrency_and_limits() {
        let busy = vec![Considered {
            harness: "codex".to_owned(),
            model: "gpt-6.1-sol".to_owned(),
            verdict: "parallel_busy".to_owned(),
            reason: "1 of 1 sessions busy".to_owned(),
        }];
        assert_eq!(
            queue_reason(&busy, None, now(), Duration::from_secs(6 * 3600)),
            Some("concurrency")
        );
        let limited = vec![Considered {
            harness: "codex".to_owned(),
            model: "gpt-6.1-sol".to_owned(),
            verdict: "limits_over".to_owned(),
            reason: "codex weekly 83% > 80%".to_owned(),
        }];
        assert_eq!(
            queue_reason(
                &limited,
                Some(now() + chrono::TimeDelta::hours(4)),
                now(),
                Duration::from_secs(6 * 3600)
            ),
            Some("limits")
        );
        let skipped = vec![Considered {
            harness: "codex".to_owned(),
            model: "gpt-6.1-sol".to_owned(),
            verdict: "skipped".to_owned(),
            reason: "not in the owner's list".to_owned(),
        }];
        assert_eq!(
            queue_reason(&skipped, None, now(), Duration::from_secs(6 * 3600)),
            None
        );
        // Сброс дальше горизонта — не очередь, а ошибка.
        assert_eq!(
            queue_reason(
                &limited,
                Some(now() + chrono::TimeDelta::hours(9)),
                now(),
                Duration::from_secs(6 * 3600)
            ),
            None
        );
        // Пауза квоты без срока сброса тоже не лечится очередью.
        assert_eq!(
            queue_reason(&limited, None, now(), Duration::from_secs(6 * 3600)),
            None
        );
    }

    #[test]
    fn unknown_task_lists_available() {
        let error = route(RouteInputs {
            policy: &policy(),
            revision: 0,
            whitelist: &entries(),
            catalogs: &catalogs(),
            limits: &HashMap::new(),
            live: &HashMap::new(),
            stale: Duration::from_secs(1800),
            now: now(),
            request: &request("nope"),
            bypass_limits: false,
            exhausted: &[],
            schedule_rules: None,
        })
        .unwrap_err();
        let RouteError::UnknownTask { available } = error else {
            panic!("expected unknown task");
        };
        assert!(available.contains(&"bugfix".to_owned()));
    }

    #[test]
    fn validate_rejects_bad_policy() {
        let mut policy = builtin();
        policy.task_types.insert(
            "Bad Key".to_owned(),
            TaskType {
                title: "".to_owned(),
                candidates: vec![],
                preset: None,
                isolated: None,
                expected_minutes: DEFAULT_EXPECTED_MINUTES,
            },
        );
        assert!(validate(&policy).is_err());
        let mut policy = builtin();
        let task = policy.task_types.get_mut("bugfix").unwrap();
        task.candidates[0].harness = "nope".to_owned();
        assert!(validate(&policy).is_err());
        let mut policy = builtin();
        let task = policy.task_types.get_mut("bugfix").unwrap();
        task.candidates[0].watchdog_minutes = Some(4);
        assert!(validate(&policy).is_err());
        let mut policy = builtin();
        let task = policy.task_types.get_mut("bugfix").unwrap();
        task.candidates[0].exclude_workdirs = vec!["relative".to_owned()];
        assert!(validate(&policy).is_err());
        assert!(validate(&builtin()).is_ok());
        let _ = json!(null);
    }

    /// Разбор единственного кандидата Pi с названной моделью.
    fn route_pi(
        model: &str,
        policy: &Policy,
        limits: &HashMap<String, ProviderView>,
    ) -> Considered {
        let mut policy = policy.clone();
        policy.task_types.get_mut("bugfix").unwrap().candidates = vec![candidate(
            "pi",
            model,
            None,
            Value::Bool(false),
            None,
            false,
        )];
        let catalogs = HashMap::from([(
            "pi".to_owned(),
            catalog(&[(model, &["medium"])], &["bypass"]),
        )]);
        let entries = [WhitelistEntry {
            harness: "pi".to_owned(),
            model: model.to_owned(),
        }];
        let considered = match route(RouteInputs {
            policy: &policy,
            revision: 1,
            whitelist: &entries,
            catalogs: &catalogs,
            limits,
            live: &HashMap::new(),
            stale: Duration::from_secs(1800),
            now: now(),
            request: &request("bugfix"),
            bypass_limits: false,
            exhausted: &[],
            schedule_rules: None,
        }) {
            Ok(decision) => decision.considered,
            Err(RouteError::NoExecutor { considered, .. }) => considered,
            Err(error) => panic!("{error:?}"),
        };
        considered.into_iter().next().unwrap()
    }

    fn kimi_view(five_hour: f64, monthly: f64) -> HashMap<String, ProviderView> {
        HashMap::from([(
            "kimi".to_owned(),
            ProviderView {
                five_hour: Some(reading(five_hour, 5)),
                monthly: Some(reading(monthly, 5)),
                ..ProviderView::default()
            },
        )])
    }

    #[test]
    fn pi_with_a_kimi_model_is_checked_by_the_windows_of_kimi() {
        let mut strict = policy();
        strict.unknown_limits = UnknownLimits::Skip;
        let mut stored = strict.clone();
        // Политика, сохранённая до Kimi, его не называет.
        stored.providers.remove("kimi");
        // Недельный порог, заданный для Kimi, не проверяется: такого окна у него нет.
        let mut weekly = strict.clone();
        weekly.providers.get_mut("kimi").unwrap().max_weekly_percent = Some(10.0);
        for policy in [&strict, &stored, &weekly] {
            for (five_hour, monthly, over) in [
                (96.0, 10.0, Some("five_hour")),
                (10.0, 96.0, Some("monthly")),
                (95.0, 95.0, None),
            ] {
                let first = route_pi("kimi-coding/k3", policy, &kimi_view(five_hour, monthly));
                match over {
                    Some(window) => {
                        assert_eq!(first.verdict, "limits_over", "{first:?}");
                        assert!(first.reason.starts_with(&format!("kimi {window} 96%")));
                    }
                    None => assert_eq!(first.verdict, "chosen", "{first:?}"),
                }
            }
        }
        let mut off = policy();
        off.providers
            .insert("kimi".to_owned(), ProviderThresholds::default());
        let entry = route_pi("kimi-coding/k3", &off, &kimi_view(99.0, 99.0));
        assert_eq!(
            entry.verdict, "chosen",
            "an empty entry switches checks off"
        );
    }

    #[test]
    fn pi_without_a_subscription_has_no_limit_check_and_pi_thresholds_are_ignored() {
        let mut policy = policy();
        policy.unknown_limits = UnknownLimits::Skip;
        policy.providers.insert(
            "pi".to_owned(),
            ProviderThresholds {
                max_weekly_percent: Some(1.0),
                max_five_hour_percent: Some(1.0),
                max_monthly_percent: Some(1.0),
                max_weekly_fable_percent: None,
            },
        );
        assert!(validate(&policy).is_ok());
        let mut limits = kimi_view(99.0, 99.0);
        limits.insert(
            "pi".to_owned(),
            ProviderView {
                weekly: Some(reading(99.0, 5)),
                reserve_active: true,
                ..ProviderView::default()
            },
        );
        assert_eq!(route_pi("mock/gemma", &policy, &limits).verdict, "chosen");
        let entry = route_pi("kimi-coding/k3", &policy, &kimi_view(50.0, 50.0));
        assert_eq!(entry.verdict, "chosen", "{entry:?}");
    }
}
