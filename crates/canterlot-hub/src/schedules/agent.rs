//! Расписание как настройка агента: полное значение для карточки, общие проверки формы и
//! ограничения, которые владелец поставил на запуски из предложения агента.
//!
//! Значение — то же, что у экрана расписаний: поля `NewSchedule`/`PatchSchedule` целиком плюс
//! `enabled`. Поля `machine_name`, `workdir` и `next_fires` заполняет хаб только для карточки:
//! они не пишутся и не сравниваются.

use chrono::{DateTime, SecondsFormat, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sqlx::PgConnection;
use utoipa::ToSchema;
use uuid::Uuid;

use super::{
    CronSchedule, NewSchedule, OverlapPolicy, PatchSchedule, Schedule, ScheduleError,
    ScheduleGoIntent, ScheduleGoIntentValue, ScheduleTarget, cron, owner_timezone,
};
use crate::{
    config::SessionToolsConfig,
    conversations, machines,
    memory::{self, MemoryDomain},
    presets::PresetRef,
    session::Registry,
    session_tools::{access, routing, spawn::resolve_mode},
};

pub const DEFAULT_PRECHECK_TIMEOUT_SECONDS: i32 = 60;
pub const DEFAULT_CATCH_UP_MINUTES: i32 = 30;
pub const DEFAULT_TITLE_TEMPLATE: &str = "{name} · {date}";

/// Значение без полей карточки: по нему сравниваются «до» и «после».
pub fn without_display(value: &Value) -> Value {
    let Some(object) = value.as_object() else {
        return value.clone();
    };
    let mut copy = object.clone();
    copy.remove("machine_name");
    copy.remove("workdir");
    copy.remove("go_account");
    copy.remove("next_fires");
    copy.remove("parent_title");
    copy.remove("group_name");
    Value::Object(copy)
}

fn default_enabled() -> bool {
    true
}

fn default_precheck_timeout() -> i32 {
    DEFAULT_PRECHECK_TIMEOUT_SECONDS
}

fn default_catch_up() -> i32 {
    DEFAULT_CATCH_UP_MINUTES
}

fn default_title_template() -> String {
    DEFAULT_TITLE_TEMPLATE.to_owned()
}

/// Полное значение расписания в карточке и в `settings_propose`.
#[derive(Clone, Debug, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct ScheduleValue {
    pub name: String,
    #[serde(default = "default_enabled")]
    pub enabled: bool,
    pub cron: String,
    /// IANA; без поля берётся пояс владельца, как у экрана.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timezone: Option<String>,
    pub target: ScheduleTarget,
    pub prompt: String,
    /// Агентские расписания не несут предпроверку: поле должно быть пустым.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub precheck: Option<String>,
    #[serde(default = "default_precheck_timeout")]
    pub precheck_timeout_seconds: i32,
    #[serde(default = "default_catch_up")]
    pub catch_up_minutes: i32,
    #[serde(default)]
    pub overlap: OverlapPolicy,
    #[serde(default = "default_title_template")]
    pub title_template: String,
    /// `null` — прежний путь; пропуск в после сохраняет прежний выбор, `null` очищает.
    #[serde(default, deserialize_with = "super::nullable_go_intent")]
    pub go_intent: Option<Option<ScheduleGoIntentValue>>,
    /// Заполняет хаб: публичный явно выбранный аккаунт, не подтверждение воркера.
    #[serde(default)]
    pub go_account: Option<String>,
    /// Заполняет хаб: имя машины запуска.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub machine_name: Option<String>,
    /// Заполняет хаб: каталог запуска.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workdir: Option<String>,
    /// Заполняет хаб: ближайшие три срабатывания, RFC 3339.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub next_fires: Vec<String>,
    /// Заполняет хаб: название разговора-родителя у отчёта.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_title: Option<String>,
    /// Заполняет хаб: название группы запуска.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group_name: Option<String>,
}

/// Контекст вызывающей сессии для ограничений расписания.
#[derive(Clone, Copy)]
pub struct AgentScheduleContext<'a> {
    pub owner: Uuid,
    pub harness: &'a str,
    /// Действующий режим сессии, уже сужённый ожидающим.
    pub mode: &'a str,
    pub machine_id: Uuid,
    pub domain: Option<&'a str>,
    /// Корневая сессия: расписание предлагают только корни, не делегаты.
    pub root: bool,
    pub caller: Uuid,
    pub config: &'a SessionToolsConfig,
    pub registry: Option<&'a Registry>,
}

/// Расписание без служебных полей: то, что проверяют ограничения.
#[derive(Clone, Debug)]
pub struct ScheduleDraft {
    pub name: String,
    pub enabled: bool,
    pub cron: String,
    pub timezone: String,
    pub target: ScheduleTarget,
    pub prompt: String,
    pub precheck: Option<String>,
    pub precheck_timeout_seconds: i32,
    pub catch_up_minutes: i32,
    pub overlap: OverlapPolicy,
    pub title_template: String,
}

impl ScheduleDraft {
    pub fn from_schedule(schedule: &Schedule) -> Self {
        Self {
            name: schedule.name.clone(),
            enabled: schedule.enabled,
            cron: schedule.cron.clone(),
            timezone: schedule.timezone.clone(),
            target: schedule.target.clone(),
            prompt: schedule.prompt.clone(),
            precheck: schedule.precheck.clone(),
            precheck_timeout_seconds: schedule.precheck_timeout_seconds,
            catch_up_minutes: schedule.catch_up_minutes,
            overlap: schedule.overlap,
            title_template: schedule.title_template.clone(),
        }
    }

    pub fn from_value(value: &ScheduleValue) -> Self {
        Self {
            name: value.name.clone(),
            enabled: value.enabled,
            cron: value.cron.clone(),
            timezone: value.timezone.clone().unwrap_or_default(),
            target: value.target.clone(),
            prompt: value.prompt.clone(),
            precheck: value.precheck.clone(),
            precheck_timeout_seconds: value.precheck_timeout_seconds,
            catch_up_minutes: value.catch_up_minutes,
            overlap: value.overlap,
            title_template: value.title_template.clone(),
        }
    }

    /// Значение для записи: без полей карточки.
    pub fn into_schedule(&self, id: Uuid, owner: Uuid, next_fire_at: DateTime<Utc>) -> Schedule {
        let now = Utc::now();
        Schedule {
            id,
            owner_id: owner,
            name: self.name.clone(),
            enabled: self.enabled,
            cron: self.cron.clone(),
            timezone: self.timezone.clone(),
            target: self.target.clone(),
            prompt: self.prompt.clone(),
            precheck: self.precheck.clone(),
            precheck_timeout_seconds: self.precheck_timeout_seconds,
            catch_up_minutes: self.catch_up_minutes,
            overlap: self.overlap,
            title_template: self.title_template.clone(),
            next_fire_at,
            created_at: now,
            updated_at: now,
            revision: 0,
            go_intent: None,
            go_account: None,
        }
    }
}

/// Где пойдёт запуск: машина и каталог. У отчёта они берутся у разговора-родителя.
pub async fn place_of(
    conn: &mut PgConnection,
    owner: Uuid,
    target: &ScheduleTarget,
) -> Result<Option<(Uuid, String)>, sqlx::Error> {
    match target {
        ScheduleTarget::NewSession {
            machine_id,
            workdir,
            ..
        } => Ok(Some((*machine_id, workdir.clone()))),
        ScheduleTarget::SessionReport { conversation_id } => {
            let row: Option<(Uuid, String)> = sqlx::query_as(
                "select machine_id,workdir from conversations
                  where id=$1 and owner_id=$2 and trashed_at is null and side_of is null",
            )
            .bind(conversation_id)
            .bind(owner)
            .fetch_optional(conn)
            .await?;
            Ok(row)
        }
        ScheduleTarget::ExistingSession { .. } => Ok(None),
    }
}

async fn machine_name(
    conn: &mut PgConnection,
    owner: Uuid,
    machine: Uuid,
) -> Result<Option<String>, sqlx::Error> {
    sqlx::query_scalar("select name from machines where id=$1 and owner_id=$2")
        .bind(machine)
        .bind(owner)
        .fetch_optional(conn)
        .await
}

fn fire_preview(cron: &str, timezone: &str, now: DateTime<Utc>) -> Vec<String> {
    let (Ok(parsed), Ok(tz)) = (CronSchedule::parse(cron), cron::timezone(timezone)) else {
        return Vec::new();
    };
    parsed
        .next_n_after(now, tz, 3)
        .into_iter()
        .map(|at| at.to_rfc3339_opts(SecondsFormat::Millis, true))
        .collect()
}

async fn fill_display(
    conn: &mut PgConnection,
    owner: Uuid,
    value: &mut ScheduleValue,
    now: DateTime<Utc>,
) -> Result<(), sqlx::Error> {
    value.go_account = match value.go_intent.as_ref().and_then(Option::as_ref) {
        Some(ScheduleGoIntentValue::Explicit { account }) => Some(account.clone()),
        Some(ScheduleGoIntentValue::Auto | ScheduleGoIntentValue::NativeAuto) | None => None,
    };
    let place = place_of(conn, owner, &value.target).await?;
    if let Some((machine, workdir)) = place {
        value.machine_name = machine_name(conn, owner, machine).await?;
        value.workdir = Some(workdir);
    } else {
        value.machine_name = None;
        value.workdir = None;
    }
    value.next_fires = value
        .timezone
        .as_deref()
        .map(|timezone| fire_preview(&value.cron, timezone, now))
        .unwrap_or_default();
    value.parent_title = match &value.target {
        ScheduleTarget::ExistingSession { conversation_id }
        | ScheduleTarget::SessionReport { conversation_id } => {
            sqlx::query_scalar("select title from conversations where id=$1 and owner_id=$2")
                .bind(conversation_id)
                .bind(owner)
                .fetch_optional(&mut *conn)
                .await?
                .flatten()
        }
        ScheduleTarget::NewSession { .. } => None,
    };
    value.group_name = match &value.target {
        ScheduleTarget::NewSession {
            group_id: Some(group_id),
            ..
        } => {
            sqlx::query_scalar("select name from conversation_groups where id=$1 and owner_id=$2")
                .bind(group_id)
                .bind(owner)
                .fetch_optional(&mut *conn)
                .await?
        }
        _ => None,
    };
    Ok(())
}

impl ScheduleValue {
    pub async fn from_schedule(
        conn: &mut PgConnection,
        owner: Uuid,
        schedule: &Schedule,
        now: DateTime<Utc>,
    ) -> Result<Self, sqlx::Error> {
        let mut value = Self {
            name: schedule.name.clone(),
            enabled: schedule.enabled,
            cron: schedule.cron.clone(),
            timezone: Some(schedule.timezone.clone()),
            target: schedule.target.clone(),
            prompt: schedule.prompt.clone(),
            // Предпроверка — команда владельца: агенту она не показывается. Расписание с
            // непустой предпроверкой агент всё равно не правит (ограничение ниже).
            precheck: None,
            precheck_timeout_seconds: schedule.precheck_timeout_seconds,
            catch_up_minutes: schedule.catch_up_minutes,
            overlap: schedule.overlap,
            title_template: schedule.title_template.clone(),
            go_intent: schedule.go_intent.clone().map(Some),
            go_account: schedule.go_account.clone(),
            machine_name: None,
            workdir: None,
            next_fires: Vec::new(),
            parent_title: None,
            group_name: None,
        };
        fill_display(&mut *conn, owner, &mut value, now).await?;
        Ok(value)
    }

    pub fn to_new(&self, timezone: String) -> NewSchedule {
        NewSchedule {
            name: self.name.clone(),
            cron: self.cron.clone(),
            timezone: Some(timezone),
            target: self.target.clone(),
            prompt: self.prompt.clone(),
            precheck: self.precheck.clone(),
            precheck_timeout_seconds: Some(self.precheck_timeout_seconds),
            catch_up_minutes: Some(self.catch_up_minutes),
            overlap: Some(self.overlap),
            title_template: Some(self.title_template.clone()),
            native_auto_revision: None,
            go_intent: None,
        }
    }

    pub fn to_patch(&self, base_revision: i64, timezone: String) -> PatchSchedule {
        PatchSchedule {
            base_revision,
            name: Some(self.name.clone()),
            cron: Some(self.cron.clone()),
            timezone: Some(timezone),
            target: Some(self.target.clone()),
            prompt: Some(self.prompt.clone()),
            precheck: Some(self.precheck.clone().filter(|text| !text.trim().is_empty())),
            precheck_timeout_seconds: Some(self.precheck_timeout_seconds),
            catch_up_minutes: Some(self.catch_up_minutes),
            overlap: Some(self.overlap),
            title_template: Some(self.title_template.clone()),
            native_auto_revision: None,
            go_intent: None,
        }
    }

    pub fn create_go_intent(&self) -> Result<ScheduleGoIntent, ScheduleError> {
        match self.go_intent.as_ref() {
            None | Some(None) => Ok(ScheduleGoIntent::Absent),
            Some(Some(wire)) => ScheduleGoIntent::try_from(wire.clone()),
        }
    }

    pub fn update_go_intent(&self) -> Result<Option<ScheduleGoIntent>, ScheduleError> {
        match self.go_intent.as_ref() {
            None => Ok(None),
            Some(None) => Ok(Some(ScheduleGoIntent::Absent)),
            Some(Some(wire)) => Ok(Some(ScheduleGoIntent::try_from(wire.clone())?)),
        }
    }
}

/// Разбор и нормализация значения: пояс владельца вместо пропущенного, поля карточки и
/// проверка общих полей теми же функциями, что у HTTP-маршрута.
pub async fn canonical_value(
    conn: &mut PgConnection,
    owner: Uuid,
    after: Value,
    now: DateTime<Utc>,
) -> Result<ScheduleValue, String> {
    if after.get("enabled").is_none() {
        return Err("schedule: after must include enabled (true running, false paused)".to_owned());
    }
    let mut value: ScheduleValue = serde_json::from_value(after)
        .map_err(|error| format!("schedule: expected the full schedule value: {error}"))?;
    // Пробельная предпроверка — та же пустая: не храним и не показываем её как команду.
    value.precheck = value.precheck.filter(|text| !text.trim().is_empty());
    let timezone = match value.timezone.as_deref() {
        Some(timezone) => timezone.to_owned(),
        None => owner_timezone(&mut *conn)
            .await
            .map_err(|_| "schedule: the owner timezone is unavailable".to_owned())?,
    };
    super::validate_common(
        &value.name,
        &value.cron,
        &timezone,
        &value.prompt,
        value.precheck.as_deref(),
        value.precheck_timeout_seconds,
        value.catch_up_minutes,
        &value.title_template,
        now,
    )
    .map_err(|error| format!("schedule: {error}"))?;
    super::validate_target(&value.target).map_err(|error| format!("schedule: {error}"))?;
    if let Some(Some(wire)) = value.go_intent.as_ref() {
        if matches!(wire, ScheduleGoIntentValue::NativeAuto) && value.go_account.is_some() {
            return Err("schedule: native_auto cannot specify go_account".to_owned());
        }
        ScheduleGoIntent::try_from(wire.clone()).map_err(|error| format!("schedule: {error}"))?;
    }
    value.timezone = Some(timezone);
    fill_display(&mut *conn, owner, &mut value, now)
        .await
        .map_err(|_| "schedule: the machine details are unavailable".to_owned())?;
    Ok(value)
}

/// Ограничения владельца на создание: проверяются на предложенном расписании.
pub async fn check_new(
    conn: &mut PgConnection,
    draft: &ScheduleDraft,
    now: DateTime<Utc>,
    context: &AgentScheduleContext<'_>,
) -> Result<(), ScheduleError> {
    check_one(conn, draft, now, context)
        .await
        .map_err(ScheduleError::AgentRefused)
}

/// Та же проверка для правки: если владелец уже сохранил расписание, которое нарушает
/// ограничения, агент не правит его вообще — только владелец.
pub async fn check_edit(
    conn: &mut PgConnection,
    current: &ScheduleDraft,
    proposed: &ScheduleDraft,
    now: DateTime<Utc>,
    context: &AgentScheduleContext<'_>,
) -> Result<(), ScheduleError> {
    if let Err(reason) = check_one(conn, current, now, context).await {
        return Err(ScheduleError::AgentRefused(format!(
            "this schedule is owner-only for agents ({reason}); ask the owner to change it"
        )));
    }
    check_one(conn, proposed, now, context)
        .await
        .map_err(ScheduleError::AgentRefused)
}

async fn check_one(
    conn: &mut PgConnection,
    draft: &ScheduleDraft,
    now: DateTime<Utc>,
    context: &AgentScheduleContext<'_>,
) -> Result<(), String> {
    if !context.root {
        return Err(
            "only a root session may propose a schedule; this session is a delegate".to_owned(),
        );
    }
    if draft
        .precheck
        .as_deref()
        .is_some_and(|text| !text.trim().is_empty())
    {
        return Err("a precheck command is owner-only".to_owned());
    }
    for (field, text) in [
        ("name", draft.name.as_str()),
        ("prompt", draft.prompt.as_str()),
        ("title_template", draft.title_template.as_str()),
    ] {
        if crate::memory::secrets::scan(text).is_some() {
            return Err(format!(
                "{field} looks_like_secret; ask the owner for secrets with secret_request instead of putting them in a schedule"
            ));
        }
    }
    match &draft.target {
        ScheduleTarget::ExistingSession { .. } => {
            return Err(
                "existing_session targets are owner-only: a schedule cannot type into a live session"
                    .to_owned(),
            );
        }
        ScheduleTarget::NewSession {
            machine_id,
            workdir,
            route,
            executor,
            preset,
            permission_mode,
            ..
        } => {
            if executor.is_some() {
                return Err(
                    "an explicit executor is owner-only: use route with a task type".to_owned(),
                );
            }
            let Some(route) = route else {
                return Err("the target needs route with a task type".to_owned());
            };
            let (policy, _) = routing::load_policy(&mut *conn, context.owner)
                .await
                .map_err(|_| "the routing policy is unavailable".to_owned())?;
            let Some(task) = policy.task_types.get(&route.task_type) else {
                return Err(format!(
                    "unknown routing task type '{}'; call route_preview to list them",
                    route.task_type
                ));
            };
            if let Some(level) = route.level.as_deref()
                && !routing::LEVELS.contains(&level)
            {
                return Err(format!(
                    "unknown route level '{level}'; use low, medium, high or xhigh"
                ));
            }
            if let Some(preset) = preset.as_deref() {
                check_preset(conn, context.owner, preset).await?;
            }
            // Пропущенный режим расписание запускает как `bypass` (умолчание создания
            // сессии), поэтому агент обязан назвать `ask` или `read_only` явно.
            let Some(mode) = permission_mode.as_deref() else {
                return Err(
                    "permission_mode is required: a schedule without it runs with the default bypass; pick ask or read_only"
                        .to_owned(),
                );
            };
            let remote = *machine_id != context.machine_id;
            if mode == "bypass" {
                return Err("the bypass permission mode is owner-only".to_owned());
            }
            if mode == "owner" {
                return Err(
                    "the owner permission mode is not available to scheduled sessions; pick ask or read_only"
                        .to_owned(),
                );
            }
            let child = resolve_mode(
                context.harness,
                context.mode,
                context.harness,
                Some(mode),
                remote,
            )
            .map_err(|error| format!("permission_mode: {}", error.message))?;
            if child.wider_than_parent {
                return Err("permission_mode is wider than this session's own mode".to_owned());
            }
            // Маршрут может выбрать другой харнесс, у которого тот же режим сильнее:
            // у Codex `ask` работает без песочницы, то есть как `bypass`. Проверяем
            // каждым настоящим харнессом кандидата, а не рангом названия.
            for candidate in &task.candidates {
                match resolve_mode(
                    context.harness,
                    context.mode,
                    &candidate.harness,
                    Some(mode),
                    remote,
                ) {
                    Ok(child) if !child.wider_than_parent => {}
                    _ => {
                        return Err(format!(
                            "permission_mode '{mode}' is wider than this session's own mode for route candidate {}",
                            candidate.harness
                        ));
                    }
                }
            }
            check_place(conn, context, *machine_id, workdir).await?;
        }
        ScheduleTarget::SessionReport { conversation_id } => {
            // Боковая копия отчёта стартует с `permission_mode = read_only`, `canterlot_mcp =
            // side` и `isolate_mcp = true` (`side::insert_copy_in_tx`, `side::prepare_start_in_tx`):
            // у неё нет ни одного инструмента canterlot, а CLI работает только на чтение.
            let caller = access::session_any_in_tx(conn, context.owner, context.caller)
                .await
                .map_err(|_| "the calling session is unavailable".to_owned())?
                .ok_or_else(|| "the calling session is unavailable".to_owned())?;
            access::target_in_tx(
                conn,
                context.config,
                &caller,
                context.owner,
                *conversation_id,
            )
            .await
            .map_err(|_| "the report target is not visible to this session".to_owned())?;
            let target = access::session_any_in_tx(conn, context.owner, *conversation_id)
                .await
                .map_err(|_| "the report target is unavailable".to_owned())?
                .ok_or_else(|| "the report target is not visible to this session".to_owned())?;
            if !access::same_domain(
                caller.memory_domain.as_deref(),
                target.memory_domain.as_deref(),
            ) {
                return Err("the report target is in another memory domain".to_owned());
            }
            let Some(registry) = context.registry else {
                return Err(
                    "the report target cannot be checked without a machine registry".to_owned(),
                );
            };
            super::check_target(conn, registry, context.owner, &draft.target)
                .await
                .map_err(|error| format!("the report target is unavailable: {error}"))?;
            let place = place_of(&mut *conn, context.owner, &draft.target)
                .await
                .map_err(|_| "the report target is unavailable".to_owned())?
                .ok_or_else(|| "the report target was not found".to_owned())?;
            if place.0 == Uuid::nil() || place.1.is_empty() {
                return Err("the report target has no machine or working directory".to_owned());
            }
            check_place(conn, context, place.0, &place.1).await?;
        }
    }
    let parsed =
        CronSchedule::parse(&draft.cron).map_err(|_| "invalid cron expression".to_owned())?;
    let tz = cron::timezone(&draft.timezone).map_err(|_| "invalid timezone".to_owned())?;
    parsed
        .validate_agent_interval(now, tz)
        .map_err(|_| "a schedule may fire at most once an hour".to_owned())?;
    Ok(())
}

/// Проверка перед каждым срабатыванием агентского расписания: маршрут мог выбрать харнесс,
/// у которого тот же режим сильнее одобренного, а допуск удалённой машины могли выключить.
pub async fn check_fire(
    conn: &mut PgConnection,
    schedule: &Schedule,
    machine_id: Uuid,
    harness: &str,
    mode: Option<&str>,
) -> Result<(), String> {
    type FireOrigin = (bool, Option<String>, Option<String>, Option<Uuid>);
    let row: Option<FireOrigin> = sqlx::query_as(
        "select agent_origin,agent_origin_harness,agent_origin_mode,agent_origin_machine_id
           from schedules where id=$1",
    )
    .bind(schedule.id)
    .fetch_optional(&mut *conn)
    .await
    .map_err(|_| "the schedule origin is unavailable".to_owned())?;
    let Some((origin, origin_harness, origin_mode, origin_machine)) = row else {
        return Ok(());
    };
    if !origin {
        return Ok(());
    }
    let remote = origin_machine.is_some_and(|origin| origin != machine_id);
    if remote
        && !machines::accepts_remote_work_for_share(&mut *conn, machine_id)
            .await
            .map_err(|_| "the machine admission is unavailable".to_owned())?
    {
        return Err("remote_work_disabled".to_owned());
    }
    if let (Some(origin_harness), Some(origin_mode), Some(mode)) =
        (origin_harness, origin_mode, mode)
    {
        match resolve_mode(&origin_harness, &origin_mode, harness, Some(mode), remote) {
            Ok(child) if !child.wider_than_parent => {}
            _ => return Err("mode_wider_than_approved".to_owned()),
        }
    }
    Ok(())
}

/// Сохранённое происхождение полномочия расписания.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ScheduleOrigin {
    pub agent: bool,
    pub harness: Option<String>,
    pub mode: Option<String>,
    pub machine_id: Option<Uuid>,
}

pub(crate) async fn load_origin_in_tx(
    conn: &mut PgConnection,
    schedule_id: Uuid,
) -> Result<Option<ScheduleOrigin>, sqlx::Error> {
    type OriginRow = (bool, Option<String>, Option<String>, Option<Uuid>);
    let row: Option<OriginRow> = sqlx::query_as(
        "select agent_origin,agent_origin_harness,agent_origin_mode,agent_origin_machine_id
           from schedules where id=$1",
    )
    .bind(schedule_id)
    .fetch_optional(&mut *conn)
    .await?;
    Ok(
        row.map(|(agent, harness, mode, machine_id)| ScheduleOrigin {
            agent,
            harness,
            mode,
            machine_id,
        }),
    )
}

/// Создана ли сессия по агентскому расписанию: для неё воркер сверит канонический путь.
pub async fn is_agent_origin(
    conn: &mut PgConnection,
    schedule_id: Uuid,
) -> Result<bool, sqlx::Error> {
    Ok(load_origin_in_tx(&mut *conn, schedule_id)
        .await?
        .is_some_and(|origin| origin.agent))
}

async fn check_preset(conn: &mut PgConnection, owner: Uuid, preset: &str) -> Result<(), String> {
    match PresetRef::parse(preset) {
        Err(_) => Err(format!("unknown instruction preset '{preset}'")),
        Ok(PresetRef::Owner) => Err(
            "the owner preset is not available to scheduled sessions; use clean or a custom preset"
                .to_owned(),
        ),
        Ok(PresetRef::Clean) => Ok(()),
        Ok(PresetRef::Custom(id)) => {
            let alive: bool = sqlx::query_scalar(
                "select exists(select 1 from instruction_presets
                               where owner_id=$1 and id=$2 and deleted_at is null)",
            )
            .bind(owner)
            .bind(id)
            .fetch_one(&mut *conn)
            .await
            .map_err(|_| "the instruction preset is unavailable".to_owned())?;
            if alive {
                Ok(())
            } else {
                Err(format!("unknown instruction preset '{preset}'"))
            }
        }
    }
}

async fn check_place(
    conn: &mut PgConnection,
    context: &AgentScheduleContext<'_>,
    machine_id: Uuid,
    workdir: &str,
) -> Result<(), String> {
    if crate::memory::secrets::scan(workdir).is_some() {
        return Err(
            "workdir looks_like_secret; ask the owner for secrets with secret_request instead of putting them in a schedule"
                .to_owned(),
        );
    }
    if machine_id != context.machine_id
        && !machines::accepts_remote_work_for_share(&mut *conn, machine_id)
            .await
            .map_err(|_| "the machine admission is unavailable".to_owned())?
    {
        return Err(
            "the machine does not accept delegates and commands from other machines".to_owned(),
        );
    }
    let row: Option<(String, Value)> =
        sqlx::query_as("select role,allowed_roots from machines where id=$1 and owner_id=$2")
            .bind(machine_id)
            .bind(context.owner)
            .fetch_optional(&mut *conn)
            .await
            .map_err(|_| "the machine is unavailable".to_owned())?;
    let Some((role, roots)) = row else {
        return Err("the machine was not found".to_owned());
    };
    if role == "runner" {
        return Err("a runner takes jobs, not sessions".to_owned());
    }
    if !conversations::workdir_allowed(workdir, &roots) {
        return Err("the working directory is outside the machine's allowed roots".to_owned());
    }
    let domain = memory::path_domain(&mut *conn, machine_id, workdir)
        .await
        .map_err(|_| "the working directory domain is unavailable".to_owned())?;
    if domain.map(MemoryDomain::as_str) != context.domain {
        return Err("the working directory is outside this session's memory domain".to_owned());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn value_defaults_match_the_schedule_editor() {
        let value: ScheduleValue = serde_json::from_value(serde_json::json!({
            "name": "Проверка",
            "cron": "0 9 * * *",
            "target": {"kind": "new_session", "machine_id": Uuid::nil(), "workdir": "/srv/work"},
            "prompt": "запусти тесты"
        }))
        .unwrap();
        assert!(value.enabled);
        assert_eq!(value.precheck_timeout_seconds, 60);
        assert_eq!(value.catch_up_minutes, 30);
        assert_eq!(value.overlap, OverlapPolicy::Skip);
        assert_eq!(value.title_template, DEFAULT_TITLE_TEMPLATE);
        assert!(value.timezone.is_none());
    }

    #[test]
    fn card_fields_do_not_serialize_when_empty() {
        let value = ScheduleValue {
            name: "Проверка".into(),
            enabled: true,
            cron: "0 9 * * *".into(),
            timezone: Some("Europe/Moscow".into()),
            target: ScheduleTarget::NewSession {
                machine_id: Uuid::nil(),
                workdir: "/srv/work".into(),
                route: Some(super::super::RouteTarget {
                    task_type: "feature".into(),
                    level: None,
                }),
                executor: None,
                preset: None,
                permission_mode: None,
                group_id: None,
            },
            prompt: "запусти тесты".into(),
            precheck: None,
            precheck_timeout_seconds: 60,
            catch_up_minutes: 30,
            overlap: OverlapPolicy::Skip,
            title_template: DEFAULT_TITLE_TEMPLATE.into(),
            go_intent: None,
            go_account: None,
            machine_name: None,
            workdir: None,
            next_fires: Vec::new(),
            parent_title: None,
            group_name: None,
        };
        let json = serde_json::to_value(&value).unwrap();
        assert!(json.get("machine_name").is_none());
        assert!(json.get("next_fires").is_none());
    }
}
