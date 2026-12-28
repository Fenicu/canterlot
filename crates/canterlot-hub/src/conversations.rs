use std::collections::BTreeSet;

use crate::{
    activity,
    branches::{self, BranchError, BranchFrom},
    config::{GuardsConfig, LimitsConfig},
    delivery::SubmitError,
    events::{self, NewEvent, Scope},
    executions::{self, StartedExecution},
    idempotency,
    model::{HoldReason, HoldView},
    presets::{self, AppliedPreset, PresetRef},
    session::{
        CAPABILITY_CLAUDE_HISTORIES_V1, CAPABILITY_INSTRUCTIONS_V1, CAPABILITY_SESSION_TOOLS_V1,
        Registry,
    },
    session_tools::{guard, routing},
};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use chrono::{DateTime, SecondsFormat, TimeDelta, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sqlx::{PgConnection, PgPool, Row, postgres::PgRow};
use utoipa::ToSchema;
use uuid::Uuid;

#[derive(Clone, Default, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct CrunchSetting {
    pub enabled: bool,
    pub resume_text: Option<String>,
}
#[derive(Serialize, Clone)]
pub struct NewConversation {
    pub owner_id: Uuid,
    pub machine_id: Uuid,
    pub harness: String,
    pub workdir: String,
    pub model: String,
    pub effort: String,
    pub permission_mode: Option<String>,
    pub instruction_profile: Option<String>,
    pub title: Option<String>,
    pub color: Option<String>,
    pub group_ids: Vec<Uuid>,
    pub crunch: CrunchSetting,
    pub start: bool,
    /// Продолжить готовую беседу Claude Code: только идентификатор, путь строит воркер.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resume_native_id: Option<String>,
    // Сессии владельца эти поля не несут: их хеш идемпотентности не меняется.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parent: Option<ParentLink>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub worktree_source: Option<WorktreeSource>,
    /// «Ветка отсюда»: историю, базу копии и первый ввод хаб выводит сам.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub branch_from: Option<BranchFrom>,
    /// Сессия создана агентом: воркер сверит каталог с каноническим видом.
    #[serde(default, skip_serializing_if = "is_false")]
    pub canonical_workdir: bool,
}

fn is_false(value: &bool) -> bool {
    !*value
}
/// Кто запустил сессию: родитель и глубина самой новой сессии.
#[derive(Clone, Copy, Serialize)]
pub struct ParentLink {
    pub id: Uuid,
    pub spawn_depth: i32,
}
/// Сессия работает в своей рабочей копии: `workdir` тогда значит исходный репозиторий.
#[derive(Clone, Serialize)]
pub struct WorktreeSource {
    pub base: String,
}
/// Выбор исполнителя по политике владельца вместо харнесса, модели и усилия в запросе.
#[derive(Clone, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct RouteChoice {
    pub task_type: String,
    pub level: Option<String>,
}
/// Настройки хаба для выбора исполнителя корневой сессии.
#[derive(Clone)]
pub struct RouteSettings {
    /// `[orchestrator.routing] enabled`.
    pub enabled: bool,
    /// Выпускной рубильник именованного исполнения Go.
    pub go_execution: bool,
    pub stale: std::time::Duration,
    pub guards: GuardsConfig,
}
/// Почему сессию по маршруту сейчас не создать: очереди у корневой сессии нет.
#[derive(Debug)]
pub enum RouteRefusal {
    Disabled,
    UnknownTask,
    NoExecutor {
        considered: Vec<routing::Considered>,
        reset: Option<DateTime<Utc>>,
    },
    /// Страж машины: нарушенные пороги его же словами.
    MachineBusy {
        violations: Vec<String>,
    },
}
#[derive(Serialize, Deserialize, ToSchema)]
pub struct Created {
    pub conversation_id: Uuid,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub execution: Option<StartedExecution>,
    /// Назначенная публичная подписка Go; пусто у прежнего пути.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub go_account: Option<String>,
    /// Воркер уже подтвердил старт назначенной подписки.
    #[serde(default)]
    pub go_confirmed: bool,
}
#[derive(thiserror::Error)]
pub enum CreateError {
    #[error("machine not found")]
    MachineNotFound,
    #[error("machine unavailable")]
    MachineUnavailable,
    /// Машина — раннер: сессии на ней не начинаются ни у владельца, ни у делегата.
    #[error("machine is a runner")]
    MachineIsRunner,
    #[error("capability missing")]
    CapabilityMissing,
    #[error("harness unknown")]
    HarnessUnknown,
    #[error("model unknown")]
    ModelUnknown,
    /// Модели нет в текущем каталоге машины: её провайдер выключен в «Модели OpenCode».
    #[error("model {model} is not in the catalog of machine {machine}")]
    ModelNotInCatalog { model: String, machine: Uuid },
    #[error("effort not allowed")]
    EffortNotAllowed,
    #[error("permission mode unknown")]
    PermissionModeUnknown,
    /// Режим `read_only` без песочницы Codex на машине не запустить.
    #[error("codex sandbox unavailable")]
    CodexSandboxUnavailable,
    #[error("profile unknown")]
    ProfileUnknown,
    #[error("resume harness unsupported")]
    ResumeHarnessUnsupported,
    #[error("workdir not allowed")]
    WorkdirNotAllowed,
    #[error("group not found")]
    GroupNotFound,
    /// Каталог делегата из другого домена памяти, чем у родителя.
    #[error("domain mismatch")]
    DomainMismatch,
    #[error("invalid request")]
    Invalid(&'static str),
    #[error("route refused")]
    Route(RouteRefusal),
    /// Ветку с этого сообщения создать нельзя.
    #[error("branch refused")]
    Branch(BranchError),
    /// Первый ввод ветки не принят: размер, вложения.
    #[error("first input refused")]
    Submit(Box<SubmitError>),
    #[error("idempotency conflict")]
    IdempotencyConflict,
    #[error("named owner operation failed: {0}")]
    Owner(Box<crate::go_owner::OwnerChatError>),
    #[error("database error")]
    Db(#[from] sqlx::Error),
}
impl From<BranchError> for CreateError {
    fn from(error: BranchError) -> Self {
        match error {
            BranchError::Db(error) => Self::Db(error),
            other => Self::Branch(other),
        }
    }
}
impl From<SubmitError> for CreateError {
    fn from(error: SubmitError) -> Self {
        match error {
            SubmitError::Db(error) => Self::Db(error),
            other => Self::Submit(Box::new(other)),
        }
    }
}
#[derive(thiserror::Error)]
pub enum UpdateError {
    #[error("not found")]
    NotFound,
    #[error("group not found")]
    GroupNotFound,
    #[error("invalid request")]
    Invalid(&'static str),
    #[error("archive active")]
    ArchiveActive(Vec<&'static str>),
    #[error("idempotency conflict")]
    IdempotencyConflict,
    #[error("database error")]
    Db(#[from] sqlx::Error),
}
impl std::fmt::Debug for CreateError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Display::fmt(self, f)
    }
}
impl std::fmt::Debug for UpdateError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Display::fmt(self, f)
    }
}
impl From<idempotency::IdempotencyConflict> for CreateError {
    fn from(_: idempotency::IdempotencyConflict) -> Self {
        Self::IdempotencyConflict
    }
}
impl From<idempotency::IdempotencyConflict> for UpdateError {
    fn from(_: idempotency::IdempotencyConflict) -> Self {
        Self::IdempotencyConflict
    }
}

#[derive(Clone, Default, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct Attributes {
    pub title: Option<String>,
    #[serde(
        default,
        deserialize_with = "nullable_color",
        skip_serializing_if = "Option::is_none"
    )]
    pub color: Option<Option<String>>,
    pub pinned: Option<bool>,
    pub archived: Option<bool>,
    #[serde(default)]
    pub force: bool,
}
fn nullable_color<'de, D: serde::Deserializer<'de>>(
    d: D,
) -> Result<Option<Option<String>>, D::Error> {
    Option::<String>::deserialize(d).map(Some)
}
#[derive(Clone, Serialize, Deserialize, ToSchema)]
pub struct MachineRef {
    pub id: Uuid,
    pub name: String,
}
#[derive(Clone, Serialize, Deserialize, ToSchema)]
pub struct HarnessRef {
    pub id: String,
    pub title: String,
    pub provider: String,
    /// Поддерживает ли харнесс цели; старые записи без колонки дают `false`.
    #[serde(default)]
    pub goals: bool,
}
/// Закрепление сессии внутри одной группы; глобальное `pinned` живёт отдельно.
#[derive(Clone, Serialize, Deserialize, ToSchema)]
pub struct GroupPinView {
    pub group_id: Uuid,
    pub pinned_at: String,
}
#[derive(Clone, Serialize, Deserialize, ToSchema)]
pub struct AttributeView {
    pub id: Uuid,
    pub title: String,
    pub title_source: String,
    pub color: Option<String>,
    pub pinned: bool,
    pub archived: bool,
    /// Владелец выключил пуши этой сессии и её делегатов.
    #[serde(default)]
    pub notifications_muted: bool,
    /// Сессия принята родителем через `session_accept`: живёт в архиве до срока хранения.
    #[serde(default)]
    pub accepted: bool,
    /// Сессия в корзине владельца: видна только на своей странице и во вкладке «Корзина».
    #[serde(default)]
    pub trashed: bool,
    #[serde(default)]
    pub trashed_at: Option<String>,
    pub groups: Vec<Uuid>,
    pub group_pins: Vec<GroupPinView>,
    pub machine: MachineRef,
    pub harness: HarnessRef,
    pub workdir: String,
    pub created_at: String,
    #[serde(default)]
    pub parent_id: Option<Uuid>,
    #[serde(default)]
    pub spawn_depth: i32,
    #[serde(default)]
    pub worktree: Option<WorktreeView>,
    /// Родитель бокового чата; `None` у обычной сессии.
    #[serde(default)]
    pub side_of: Option<Uuid>,
}
/// Рабочая копия делегированной сессии: остальное из `conversations.worktree` хабу для себя.
#[derive(Clone, Serialize, Deserialize, ToSchema)]
pub struct WorktreeView {
    pub branch: String,
    pub state: String,
    pub path: String,
}
#[derive(Clone, Serialize, Deserialize, ToSchema)]
pub struct ActivityView {
    #[schema(value_type=activity::ActivityState)]
    pub state: String,
    #[schema(value_type=activity::Evidence)]
    pub evidence: Value,
    pub since: String,
}
#[derive(Clone, Serialize, Deserialize, ToSchema)]
pub struct QueueView {
    pub queued: i32,
    #[schema(value_type=Vec<crate::model::PauseReason>)]
    pub pause_reasons: Value,
    #[schema(value_type=Vec<HoldView>)]
    pub hold_reasons: Value,
}
#[derive(Clone, Serialize, Deserialize, ToSchema)]
pub struct CrunchView {
    pub enabled: bool,
}
#[derive(Clone, Serialize, Deserialize, ToSchema)]
pub struct ListItem {
    #[serde(flatten)]
    pub attributes: AttributeView,
    pub model: String,
    /// Конкретная модель за псевдонимом `model` (`fable[1m]` → `claude-fable-5-2`): из ходов
    /// сессии, до первого хода на этой модели — последнее наблюдение на машине; `None` — неизвестно.
    pub model_resolved: Option<String>,
    pub effort: String,
    pub permission_mode: String,
    pub activity: ActivityView,
    /// Незавершённые задачи на месте этого разговора: шапка и строка списка показывают
    /// их короткой сводкой, не трогая активность харнесса.
    pub jobs: crate::inplace_jobs::SessionJobsView,
    pub unread_count: i32,
    pub queue: QueueView,
    pub crunch: CrunchView,
    pub last_activity_at: Option<String>,
    /// До этого времени сессия отложена владельцем; срока в прошлом значит «уже вернулась».
    pub snoozed_until: Option<String>,
    /// Сумма ходов без ожидания владельца; у живой сессии — вместе с текущим ходом.
    pub working_ms: i64,
    /// Решение маршрута, выбравшее исполнителя; `None` — запуск без маршрута.
    pub routing: Option<Value>,
    /// Начало последнего ответа агента без разметки, до 160 символов: финальный текст
    /// основного агента в последнем завершённом ходе; `None` — ответа ещё нет.
    #[serde(default)]
    pub preview: Option<String>,
    /// Назначенная публичная подписка Go; пусто у прежнего пути.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub go_account: Option<String>,
    /// Воркер уже подтвердил старт назначенной подписки.
    #[serde(default)]
    pub go_confirmed: bool,
}
#[derive(Serialize, Deserialize, ToSchema)]
pub struct EffectiveSettings {
    pub model: String,
    pub effort: String,
    pub permission_mode: String,
    pub instruction_profile: String,
    pub instruction_preset: AppliedPreset,
}
#[derive(Serialize, Deserialize, ToSchema)]
pub struct SettingsView {
    pub effective: EffectiveSettings,
    pub pending: Value,
    pub rev: i64,
}
#[derive(Serialize, Deserialize, ToSchema)]
pub struct CrunchDetail {
    pub enabled: bool,
    pub resume_text: Option<String>,
    pub reserve_override_until: Option<String>,
    pub resume_pending: bool,
}
#[derive(Serialize, Deserialize, ToSchema)]
pub struct ConversationDetail {
    #[serde(flatten)]
    pub attributes: AttributeView,
    pub model: String,
    /// Конкретная модель за псевдонимом `model` (`fable[1m]` → `claude-fable-5-2`): из ходов
    /// сессии, до первого хода на этой модели — последнее наблюдение на машине; `None` — неизвестно.
    pub model_resolved: Option<String>,
    /// Прежнее разрешение, с которым сравнивать `model_resolved`; `None` — модель не менялась
    /// или сравнивать не с чем.
    pub model_change: Option<crate::model_resolution::PreviousResolution>,
    pub effort: String,
    pub permission_mode: String,
    pub activity: ActivityView,
    pub unread_count: i32,
    pub queue: QueueView,
    pub last_activity_at: Option<String>,
    pub snoozed_until: Option<String>,
    pub settings: SettingsView,
    pub crunch: CrunchDetail,
    #[schema(value_type=Option<LiveExecutionView>)]
    pub execution: Option<Value>,
    /// Начало продолженной истории Claude Code; тихая первая строка ленты.
    pub continued_from_at: Option<String>,
    /// Свежий перефорк копии после первого старта: тихая строка «Начато заново…».
    #[serde(default)]
    pub side_fresh_at: Option<String>,
    pub holds: Vec<HoldView>,
    /// Принятый ход записан: следующий запуск продолжит беседу, а не начнёт новую.
    pub turn_recorded: bool,
    /// Откат ждёт отправки или принятия истории свежей сессией; `None` — активного нет.
    #[serde(default)]
    pub active_rewind: Option<crate::rewinds::ActiveRewindView>,
    /// Решение маршрута, выбравшее исполнителя; `None` — запуск без маршрута.
    pub routing: Option<Value>,
    /// Домен общей памяти сессии (`work` или `personal`); `None` — у сессии нет памяти.
    #[serde(default)]
    pub memory_domain: Option<String>,
    /// Проект памяти: канонический рабочий каталог запуска.
    #[serde(default)]
    pub memory_project: Option<String>,
    /// Лексический и канонический домены разошлись: память сессии выключена.
    #[serde(default)]
    pub memory_conflict: bool,
    /// Последний снимок подключённых MCP-серверов CLI; `null` — CLI не сообщал.
    #[serde(default)]
    pub mcp_servers: Option<serde_json::Value>,
    /// Назначенная публичная подписка Go; пусто у прежнего пути.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub go_account: Option<String>,
    /// Воркер уже подтвердил старт назначенной подписки.
    #[serde(default)]
    pub go_confirmed: bool,
}
#[derive(Serialize, Deserialize, ToSchema)]
pub struct GroupCount {
    pub id: Uuid,
    pub count: i64,
}
#[derive(Serialize, Deserialize, ToSchema)]
pub struct Counts {
    pub all: i64,
    pub pinned: i64,
    pub archived: i64,
    pub trashed: i64,
    pub groups: Vec<GroupCount>,
}
#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
pub enum ListFilter {
    All,
    Pinned,
    Group(Uuid),
    Children(Uuid),
    Archived,
    Trashed,
}
#[derive(Serialize, Deserialize)]
pub struct ListCursor {
    pub pinned: bool,
    pub pinned_at: Option<DateTime<Utc>>,
    pub last_activity_at: Option<DateTime<Utc>>,
    /// Верхняя граница страницы корзины: время переноса в корзину.
    #[serde(default)]
    pub trashed_at: Option<DateTime<Utc>>,
    pub id: Uuid,
    pub seen: Vec<Uuid>,
    pub filter: ListFilter,
    pub q: Option<String>,
    pub owner_id: Uuid,
}
impl ListCursor {
    pub fn decode(value: &str) -> Option<Self> {
        if value.len() > 512 * 1024 {
            return None;
        }
        serde_json::from_slice(&URL_SAFE_NO_PAD.decode(value).ok()?).ok()
    }
    fn encode(&self) -> String {
        URL_SAFE_NO_PAD.encode(serde_json::to_vec(self).expect("cursor JSON"))
    }
}
pub struct ListQuery {
    pub owner_id: Uuid,
    pub filter: ListFilter,
    pub q: Option<String>,
    pub cursor: Option<ListCursor>,
    pub limit: i64,
}
#[derive(Serialize, Deserialize, ToSchema)]
pub struct ListPage {
    pub items: Vec<ListItem>,
    pub next_cursor: Option<String>,
    pub counts: Counts,
}
pub(crate) fn time(at: DateTime<Utc>) -> String {
    at.to_rfc3339_opts(SecondsFormat::Millis, true)
}
fn optional_time(row: &PgRow, col: &str) -> Result<Option<String>, sqlx::Error> {
    Ok(row.try_get::<Option<DateTime<Utc>>, _>(col)?.map(time))
}

const SELECT:&str="select c.*,m.name machine_name,m.capabilities,m.availability,
 h.title harness_title,h.provider,coalesce(h.goals,false) harness_goals,
 coalesce(d.effective_model,'') effective_model,coalesce(d.effective_model_resolved,'') effective_model_resolved,coalesce(d.effective_model_previous,'') effective_model_previous,coalesce(d.effective_effort,'') effective_effort,
 coalesce(d.effective_permission_mode,'') effective_permission_mode,coalesce(d.crunch_enabled,false) derived_crunch,
 coalesce(d.activity_state,'idle') activity_state,coalesce(nullif(d.activity_evidence,'{}'),'{\"kind\":\"idle\",\"last_turn_at\":null,\"background_work\":null}') activity_evidence,
 coalesce(d.activity_since,c.created_at) activity_since,coalesce(d.unread_count,0) unread_count,
 coalesce(d.queue_queued,0) queue_queued,coalesce(d.pause_reasons,'[]') derived_pauses,coalesce(d.hold_reasons,'[]') derived_holds,
 d.last_activity_at derived_last_activity,d.preview derived_preview,
 coalesce((select sum(w.working_ms)::bigint from run_working w where w.conversation_id=c.id),0) working_ms,
 array(select gm.group_id from conversation_group_members gm where gm.conversation_id=c.id order by gm.group_id) groups,
 coalesce((select jsonb_agg(jsonb_build_object('group_id',gp.group_id,'pinned_at',to_char(gp.pinned_at at time zone 'UTC','YYYY-MM-DD\"T\"HH24:MI:SS.MS\"Z\"')) order by gp.group_id) from conversation_group_pins gp where gp.conversation_id=c.id),'[]'::jsonb) group_pins,
 coalesce(jb.jobs_waiting,0) jobs_waiting,coalesce(jb.jobs_preparing,0) jobs_preparing,
 coalesce(jb.jobs_running,0) jobs_running,coalesce(jb.jobs_collecting,0) jobs_collecting,
 jb.jobs_title,
 (select b.account from go_chat_bindings b where b.conversation_id=c.id) go_binding_account,
 exists(
   select 1 from go_chat_bindings b
     join go_execution_bindings eb on eb.conversation_id=b.conversation_id
     join executions e on e.id=eb.execution_id and e.conversation_id=eb.conversation_id
       and eb.execution_generation=e.generation
     join commands cmd on cmd.conversation_id=eb.conversation_id
       and cmd.execution_id=e.id and cmd.execution_generation=e.generation
       and cmd.machine_id=eb.machine_id
       and cmd.kind='go_start' and cmd.delivery_state='completed'
       and cmd.result->>'started'='true'
    where b.conversation_id=c.id
      and eb.machine_id=b.machine_id and eb.harness=b.harness
      and eb.account=b.account and eb.profile_id=b.profile_id
      and eb.binding_revision=b.current_binding_revision
      and e.state in ('running','stopping')
 ) go_binding_confirmed
 from conversations c join machines m on m.id=c.machine_id
 left join machine_harnesses h on h.machine_id=c.machine_id and h.harness=c.harness
 left join conversation_derived d on d.conversation_id=c.id
 left join lateral (
   select
     count(*) filter (where j.state in
       ('waiting_runner','queued','dispatched','waiting_lease','retry_pending'))::int as jobs_waiting,
     count(*) filter (where j.state = 'staging')::int as jobs_preparing,
     count(*) filter (where j.state = 'running')::int as jobs_running,
     count(*) filter (where j.state = 'collecting')::int as jobs_collecting,
     case when count(*) = 1 and bool_or(j.state = 'running')
          then nullif(btrim(max(j.title) filter (where j.state = 'running')), '')
     end as jobs_title
   from jobs j
   where j.conversation_id = c.id and j.owner_id = c.owner_id
     and j.state not in ('succeeded','failed','timed_out','canceled','lost')
 ) jb on true";
fn item(row: &PgRow) -> Result<ListItem, sqlx::Error> {
    Ok(ListItem {
        attributes: AttributeView {
            id: row.try_get("id")?,
            title: row.try_get("title")?,
            title_source: row.try_get("title_source")?,
            color: row.try_get("color")?,
            pinned: row.try_get("pinned")?,
            archived: row
                .try_get::<Option<DateTime<Utc>>, _>("archived_at")?
                .is_some(),
            notifications_muted: row.try_get("notifications_muted")?,
            accepted: row
                .try_get::<Option<DateTime<Utc>>, _>("accepted_at")?
                .is_some(),
            trashed: row
                .try_get::<Option<DateTime<Utc>>, _>("trashed_at")?
                .is_some(),
            trashed_at: optional_time(row, "trashed_at")?,
            groups: row.try_get("groups")?,
            group_pins: serde_json::from_value(row.try_get("group_pins")?)
                .map_err(|e| sqlx::Error::Decode(Box::new(e)))?,
            machine: MachineRef {
                id: row.try_get("machine_id")?,
                name: row.try_get("machine_name")?,
            },
            harness: HarnessRef {
                id: row.try_get("harness")?,
                title: row
                    .try_get::<Option<String>, _>("harness_title")?
                    .unwrap_or_else(|| "Неизвестный харнесс".into()),
                provider: row
                    .try_get::<Option<String>, _>("provider")?
                    .unwrap_or_default(),
                goals: row
                    .try_get::<Option<bool>, _>("harness_goals")?
                    .unwrap_or(false),
            },
            workdir: row.try_get("workdir")?,
            created_at: time(row.try_get("created_at")?),
            parent_id: row.try_get("parent_conversation_id")?,
            spawn_depth: row.try_get("spawn_depth")?,
            worktree: row
                .try_get::<Option<Value>, _>("worktree")?
                .and_then(|worktree| serde_json::from_value(worktree).ok()),
            side_of: row.try_get("side_of")?,
        },
        model: row.try_get("effective_model")?,
        model_resolved: row
            .try_get::<String, _>("effective_model_resolved")
            .map(|m| (!m.is_empty()).then_some(m))?,
        effort: row.try_get("effective_effort")?,
        permission_mode: row.try_get("effective_permission_mode")?,
        activity: ActivityView {
            state: row.try_get("activity_state")?,
            evidence: row.try_get("activity_evidence")?,
            since: time(row.try_get("activity_since")?),
        },
        jobs: crate::inplace_jobs::SessionJobsView {
            waiting: row.try_get::<i32, _>("jobs_waiting")?.max(0) as u32,
            preparing: row.try_get::<i32, _>("jobs_preparing")?.max(0) as u32,
            running: row.try_get::<i32, _>("jobs_running")?.max(0) as u32,
            collecting: row.try_get::<i32, _>("jobs_collecting")?.max(0) as u32,
            title: row.try_get("jobs_title")?,
        },
        unread_count: row.try_get("unread_count")?,
        queue: QueueView {
            queued: row.try_get("queue_queued")?,
            pause_reasons: row.try_get("derived_pauses")?,
            hold_reasons: row.try_get("derived_holds")?,
        },
        crunch: CrunchView {
            enabled: row.try_get("derived_crunch")?,
        },
        last_activity_at: optional_time(row, "derived_last_activity")?,
        snoozed_until: optional_time(row, "snoozed_until")?,
        working_ms: row.try_get("working_ms")?,
        routing: row.try_get("routing").ok().flatten(),
        preview: row.try_get("derived_preview")?,
        go_account: row
            .try_get::<Option<String>, _>("go_binding_account")?
            .filter(|account| !account.is_empty()),
        go_confirmed: row.try_get("go_binding_confirmed")?,
    })
}
pub async fn counts(conn: &mut PgConnection, owner_id: Uuid) -> Result<Counts, sqlx::Error> {
    let (all,pinned,archived,trashed)=sqlx::query_as("select count(*) filter(where side_of is null and harness <> 'cloud' and archived_at is null and trashed_at is null),count(*) filter(where side_of is null and harness <> 'cloud' and archived_at is null and trashed_at is null and pinned),count(*) filter(where side_of is null and harness <> 'cloud' and archived_at is not null and accepted_at is null and trashed_at is null),count(*) filter(where side_of is null and harness <> 'cloud' and trashed_at is not null) from conversations where owner_id=$1").bind(owner_id).fetch_one(&mut *conn).await?;
    let groups=sqlx::query_as::<_,(Uuid,i64)>("select g.id,count(c.id) from conversation_groups g left join conversation_group_members gm on gm.group_id=g.id left join conversations c on c.id=gm.conversation_id and c.owner_id=$1 and c.side_of is null and c.harness <> 'cloud' and c.archived_at is null and c.trashed_at is null where g.owner_id=$1 group by g.id order by g.position,g.id").bind(owner_id).fetch_all(conn).await?.into_iter().map(|(id,count)|GroupCount{id,count}).collect();
    Ok(Counts {
        all,
        pinned,
        archived,
        trashed,
        groups,
    })
}
pub async fn list(conn: &mut PgConnection, q: &ListQuery) -> Result<ListPage, sqlx::Error> {
    list_page(conn, q, false).await
}

pub(crate) async fn list_page(
    conn: &mut PgConnection,
    q: &ListQuery,
    compact: bool,
) -> Result<ListPage, sqlx::Error> {
    let invalid = || sqlx::Error::InvalidArgument("invalid list query".into());
    if !(1..=200).contains(&q.limit) || q.q.as_ref().is_some_and(|s| s.len() > 4096) {
        return Err(invalid());
    }
    if let Some(c) = &q.cursor
        && (c.owner_id != q.owner_id || c.filter != q.filter || c.q != q.q || c.seen.len() > 10000)
    {
        return Err(invalid());
    }
    let mut sql = sqlx::QueryBuilder::new(SELECT);
    sql.push(" where c.owner_id=").push_bind(q.owner_id);
    // Боковые чаты живут только в своей панели; служебный разговор облачных карточек
    // не чат и в списке сессий не показывается (карточки приходят через open requests).
    sql.push(" and c.side_of is null and c.harness <> 'cloud'");
    if q.filter == ListFilter::Trashed {
        sql.push(" and c.trashed_at is not null");
    } else {
        sql.push(" and c.trashed_at is null");
    }
    let group_filter = match q.filter {
        ListFilter::Group(id) => Some(id),
        _ => None,
    };
    match q.filter {
        ListFilter::All => {
            sql.push(" and c.archived_at is null");
        }
        ListFilter::Pinned => {
            sql.push(" and c.archived_at is null and c.pinned");
        }
        ListFilter::Archived => {
            sql.push(" and c.archived_at is not null and c.accepted_at is null");
        }
        ListFilter::Group(id) => {
            sql.push(" and c.archived_at is null and exists(select 1 from conversation_group_members gm where gm.conversation_id=c.id and gm.group_id=").push_bind(id).push(")");
        }
        ListFilter::Children(parent) => {
            // Дерево родителя включает и принятых делегатов, пока они хранятся.
            sql.push(" and c.parent_conversation_id=").push_bind(parent);
        }
        ListFilter::Trashed => {}
    }
    if let Some(text) = &q.q {
        let pattern = format!(
            "%{}%",
            text.replace('\\', "\\\\")
                .replace('%', "\\%")
                .replace('_', "\\_")
        );
        sql.push(" and lower(c.title collate \"und-x-icu\") like lower(")
            .push_bind(pattern)
            .push(" collate \"und-x-icu\") escape E'\\\\'");
    }
    // Корзина листается по времени переноса, а не по закреплению или активности.
    if let Some(c) = &q.cursor
        && q.filter == ListFilter::Trashed
    {
        sql.push(" and not(c.id=any(")
            .push_bind(c.seen.clone())
            .push(")) and (c.trashed_at < ")
            .push_bind(c.trashed_at)
            .push("::timestamptz or (c.trashed_at = ")
            .push_bind(c.trashed_at)
            .push("::timestamptz and c.id > ")
            .push_bind(c.id)
            .push("))");
    } else if let Some(c) = &q.cursor
        && let Some(group) = group_filter
    {
        sql.push(" and not(c.id=any(")
            .push_bind(c.seen.clone())
            .push(")) and (coalesce((select gp.pinned_at from conversation_group_pins gp where gp.conversation_id=c.id and gp.group_id=")
            .push_bind(group)
            .push("),'-infinity') < coalesce(")
            .push_bind(c.pinned_at)
            .push("::timestamptz,'-infinity') or (coalesce((select gp.pinned_at from conversation_group_pins gp where gp.conversation_id=c.id and gp.group_id=")
            .push_bind(group)
            .push("),'-infinity')=coalesce(")
            .push_bind(c.pinned_at)
            .push("::timestamptz,'-infinity') and (coalesce(c.last_activity_at,'-infinity') < coalesce(")
            .push_bind(c.last_activity_at)
            .push("::timestamptz,'-infinity') or (coalesce(c.last_activity_at,'-infinity')=coalesce(")
            .push_bind(c.last_activity_at)
            .push("::timestamptz,'-infinity') and c.id > ")
            .push_bind(c.id)
            .push("))))");
    } else if let Some(c) = &q.cursor {
        sql.push(" and not(c.id=any(").push_bind(c.seen.clone()).push(")) and (c.pinned < ").push_bind(c.pinned)
            .push(" or (c.pinned = ").push_bind(c.pinned).push(" and (coalesce(c.pinned_at,'-infinity') < coalesce(").push_bind(c.pinned_at).push("::timestamptz,'-infinity') or (coalesce(c.pinned_at,'-infinity')=coalesce(").push_bind(c.pinned_at)
            .push("::timestamptz,'-infinity') and (coalesce(c.last_activity_at,'-infinity') < coalesce(").push_bind(c.last_activity_at).push("::timestamptz,'-infinity') or (coalesce(c.last_activity_at,'-infinity')=coalesce(").push_bind(c.last_activity_at).push("::timestamptz,'-infinity') and c.id > ").push_bind(c.id).push("))))))");
    }
    if q.filter == ListFilter::Trashed {
        sql.push(" order by c.trashed_at desc,c.id limit ")
            .push_bind(q.limit + 1);
    } else if let Some(group) = group_filter {
        sql.push(" order by (select gp.pinned_at from conversation_group_pins gp where gp.conversation_id=c.id and gp.group_id=")
            .push_bind(group)
            .push(") desc nulls last,c.last_activity_at desc nulls last,c.id limit ")
            .push_bind(q.limit + 1);
    } else {
        sql.push(" order by c.pinned desc,c.pinned_at desc nulls last,c.last_activity_at desc nulls last,c.id limit ").push_bind(q.limit+1);
    }
    let mut rows = sql.build().fetch_all(&mut *conn).await?;
    let more = rows.len() > q.limit as usize;
    rows.truncate(q.limit as usize);
    let next_cursor = if more {
        let row = rows.last().expect("nonempty page");
        // Телефон хранит строки по id. Без их копии в URL длина запроса не растёт
        // с каждой страницей. Остальным клиентам по-прежнему убираем повторы здесь.
        let mut seen = Vec::new();
        if !compact {
            if let Some(cursor) = &q.cursor {
                seen.extend_from_slice(&cursor.seen);
            }
            for row in &rows {
                seen.push(row.try_get("id")?);
            }
        }
        let last_id: Uuid = row.try_get("id")?;
        let trashed_at = if q.filter == ListFilter::Trashed {
            row.try_get("trashed_at")?
        } else {
            None
        };
        let pinned_at = if let Some(group) = group_filter {
            sqlx::query_scalar(
                "select pinned_at from conversation_group_pins where conversation_id=$1 and group_id=$2",
            )
            .bind(last_id)
            .bind(group)
            .fetch_optional(&mut *conn)
            .await?
        } else {
            row.try_get("pinned_at")?
        };
        Some(
            ListCursor {
                pinned: if group_filter.is_some() {
                    false
                } else {
                    row.try_get("pinned")?
                },
                pinned_at,
                last_activity_at: row.try_get("last_activity_at")?,
                trashed_at,
                id: last_id,
                seen,
                filter: q.filter.clone(),
                q: q.q.clone(),
                owner_id: q.owner_id,
            }
            .encode(),
        )
    } else {
        None
    };
    let items = rows.iter().map(item).collect::<Result<_, _>>()?;
    Ok(ListPage {
        items,
        next_cursor,
        counts: counts(conn, q.owner_id).await?,
    })
}
/// Список для инструмента агента: `family` сужает его до семьи делегированной сессии,
/// `domain` оставляет разговоры только домена вызывающего.
pub struct AgentListQuery {
    pub owner_id: Uuid,
    pub family: Option<Vec<Uuid>>,
    pub state: Option<activity::ActivityState>,
    pub include_archived: bool,
    /// Вызывающий и его домен памяти: видны разговоры того же домена и сам вызывающий.
    /// Разговоры без домена не видны никому, кроме себя.
    pub caller: Uuid,
    pub domain: Option<String>,
    pub limit: i64,
}
pub async fn agent_list(
    conn: &mut PgConnection,
    q: &AgentListQuery,
) -> Result<Vec<ListItem>, sqlx::Error> {
    let mut sql = sqlx::QueryBuilder::new(SELECT);
    sql.push(" where c.owner_id=")
        .push_bind(q.owner_id)
        .push(" and c.trashed_at is null and c.side_of is null");
    if let Some(family) = &q.family {
        sql.push(" and c.id=any(")
            .push_bind(family.clone())
            .push(")");
    }
    sql.push(" and (c.id=")
        .push_bind(q.caller)
        .push(" or c.memory_domain=")
        .push_bind(q.domain.clone())
        .push(")");
    if !q.include_archived {
        sql.push(" and c.archived_at is null");
    }
    if let Some(state) = q.state {
        sql.push(" and coalesce(d.activity_state,'idle')=")
            .push_bind(state.as_str());
    }
    sql.push(" order by c.last_activity_at desc nulls last,c.id limit ")
        .push_bind(q.limit);
    sql.build()
        .fetch_all(conn)
        .await?
        .iter()
        .map(item)
        .collect()
}
pub(crate) async fn list_item(
    conn: &mut PgConnection,
    owner: Uuid,
    id: Uuid,
) -> Result<Option<ListItem>, sqlx::Error> {
    load_row(conn, owner, id)
        .await?
        .as_ref()
        .map(item)
        .transpose()
}
pub async fn snapshot_items(
    conn: &mut PgConnection,
    owner_id: Uuid,
) -> Result<Vec<ListItem>, sqlx::Error> {
    let mut q = sqlx::QueryBuilder::new(SELECT);
    q.push(" where c.owner_id=").push_bind(owner_id)
        .push(" and c.side_of is null and c.harness <> 'cloud'")
        // Сначала вкладка «Все» в порядке REST. Скрытые строки тоже учитываем
        // в усечении: только полный снимок позволяет судить об удалении.
        .push(" order by case when c.trashed_at is not null then 2
                              when c.archived_at is null then 0
                              when c.accepted_at is null then 1 else 3 end,
                 c.pinned desc,c.pinned_at desc nulls last,c.last_activity_at desc nulls last,c.id limit 501");
    q.build().fetch_all(conn).await?.iter().map(item).collect()
}
/// Голова очереди, команда которой несёт настройки или вложения: без `pilot_v1` в сеансе она не уйдёт.
/// Первый ввод в очереди, который повезёт не-владельческий пресет: без `instructions_v1`
/// он ждёт обновления воркера.
pub async fn instructions_hold_input(
    conn: &mut PgConnection,
    id: Uuid,
) -> Result<Option<Uuid>, sqlx::Error> {
    sqlx::query_scalar(
        "select i.id from inputs i join conversations c on c.id=i.conversation_id
         where i.conversation_id=$1 and i.state='queued'
           and c.pending_settings->>'instruction_profile' <> 'owner'
         order by i.input_seq limit 1",
    )
    .bind(id)
    .fetch_optional(conn)
    .await
}
pub async fn capability_hold_input(
    conn: &mut PgConnection,
    id: Uuid,
) -> Result<Option<Uuid>, sqlx::Error> {
    sqlx::query_scalar(
        "select i.id from inputs i join commands cmd on cmd.id=i.command_id
         where i.conversation_id=$1 and i.state in ('queued','dispatched')
           and ((i.state='queued' and (select pending_settings <> '{}'::jsonb from conversations where id=i.conversation_id))
                or (i.state='dispatched' and cmd.payload ? 'settings')
                or jsonb_array_length(coalesce(cmd.payload->'attachment_ids','[]')) > 0)
         order by i.input_seq limit 1",
    )
    .bind(id)
    .fetch_optional(conn)
    .await
}
/// Вычисляемое удержание: ввод выдан машине, но не все его файлы опубликованы у агента.
/// Причина берётся из `input_attachments.machine_reason` и нигде не хранится как удержание.
pub async fn attachments_pending(
    conn: &mut PgConnection,
    id: Uuid,
) -> Result<Vec<(Uuid, Option<String>)>, sqlx::Error> {
    sqlx::query_as(
        "select ia.input_id, (array_agg(ia.machine_reason order by ia.position)
                filter (where ia.machine_reason is not null))[1]
         from input_attachments ia join inputs i on i.id = ia.input_id
         where i.conversation_id = $1 and i.state in ('dispatched','on_machine')
           and ia.machine_state <> 'ready'
         group by ia.input_id order by min(i.input_seq)",
    )
    .bind(id)
    .fetch_all(conn)
    .await
}
pub async fn detail(
    conn: &mut PgConnection,
    owner_id: Uuid,
    id: Uuid,
) -> Result<Option<ConversationDetail>, sqlx::Error> {
    let Some(row) = load_row(conn, owner_id, id).await? else {
        return Ok(None);
    };
    let mut i = item(&row)?;
    let queue = sqlx::query("select hold_reasons from queue_state where conversation_id=$1")
        .bind(id)
        .fetch_optional(&mut *conn)
        .await?;
    let mut holds: Vec<HoldView> = queue
        .map(|r| r.try_get::<sqlx::types::Json<Vec<HoldReason>>, _>("hold_reasons"))
        .transpose()?
        .map(|v| v.0.into_iter().map(HoldView::from).collect())
        .unwrap_or_default();
    let caps: Vec<String> = row.try_get("capabilities")?;
    let held = if !caps.iter().any(|c| c == "pilot_v1") {
        capability_hold_input(conn, id).await?
    } else if !caps.iter().any(|c| c == CAPABILITY_INSTRUCTIONS_V1) {
        instructions_hold_input(conn, id).await?
    } else {
        None
    };
    if let Some(input_id) = held {
        holds.push(HoldView::CapabilityMissing { input_id });
        if let Some(reasons) = i.queue.hold_reasons.as_array_mut() {
            reasons.push(json!({"reason":"capability_missing","input_id":input_id}));
        }
    }
    if let Some(reasons) = i.queue.hold_reasons.as_array_mut() {
        reasons.retain(|hold| hold["reason"] != "attachments_pending");
    }
    for (input_id, reason) in attachments_pending(conn, id).await? {
        let hold = HoldView::AttachmentsPending { input_id, reason };
        if let Some(reasons) = i.queue.hold_reasons.as_array_mut() {
            reasons
                .push(serde_json::to_value(&hold).map_err(|e| sqlx::Error::Encode(Box::new(e)))?);
        }
        holds.push(hold);
    }
    let execution=sqlx::query("select id,generation,state,outcome,native_conversation_id,created_at from executions where conversation_id=$1 and state not in ('stopped','failed')").bind(id).fetch_optional(&mut *conn).await?.map(|r|->Result<Value,sqlx::Error>{Ok(json!({"execution_id":r.try_get::<Uuid,_>("id")?,"generation":r.try_get::<i64,_>("generation")?,"state":r.try_get::<String,_>("state")?,"outcome":r.try_get::<Option<String>,_>("outcome")?,"native_conversation_id":r.try_get::<Option<String>,_>("native_conversation_id")?,"created_at":time(r.try_get("created_at")?)}))}).transpose()?;
    let resume_pending: bool = row.try_get("resume_pending")?;
    let turn_recorded = executions::resumable_native_id(&mut *conn, id)
        .await?
        .is_some();
    let mcp_servers: Option<serde_json::Value> =
        sqlx::query_scalar("select mcp_servers from conversations where id=$1")
            .bind(id)
            .fetch_one(&mut *conn)
            .await?;
    Ok(Some(ConversationDetail {
        attributes: i.attributes,
        model: i.model,
        model_change: crate::model_resolution::compared(
            i.model_resolved.as_deref().unwrap_or_default(),
            row.try_get("effective_model_previous")?,
        ),
        model_resolved: i.model_resolved,
        effort: i.effort,
        permission_mode: i.permission_mode,
        activity: i.activity,
        unread_count: i.unread_count,
        queue: i.queue,
        last_activity_at: i.last_activity_at,
        snoozed_until: i.snoozed_until,
        settings: SettingsView {
            effective: {
                let profile: String = row.try_get("instruction_profile")?;
                let revision: Option<i64> = row.try_get("instruction_preset_revision")?;
                let instruction_preset =
                    presets::applied_in_tx(&mut *conn, owner_id, &profile, revision)
                        .await
                        .map_err(|error| match error {
                            presets::PresetError::Db(error) => error,
                            _ => sqlx::Error::RowNotFound,
                        })?;
                EffectiveSettings {
                    model: row.try_get("model")?,
                    effort: row.try_get("effort")?,
                    permission_mode: row.try_get("permission_mode")?,
                    instruction_profile: profile,
                    instruction_preset,
                }
            },
            pending: row.try_get("pending_settings")?,
            rev: row.try_get("settings_rev")?,
        },
        crunch: CrunchDetail {
            enabled: row.try_get("crunch_enabled")?,
            resume_text: row.try_get("crunch_resume_text")?,
            reserve_override_until: optional_time(&row, "reserve_override_until")?,
            resume_pending,
        },
        execution,
        continued_from_at: optional_time(&row, "continued_from_at")?,
        side_fresh_at: optional_time(&row, "side_fresh_at")?,
        holds,
        turn_recorded,
        active_rewind: crate::rewinds::active(&mut *conn, id).await?,
        routing: row.try_get("routing").ok().flatten(),
        memory_domain: row.try_get("memory_domain")?,
        memory_project: row.try_get("memory_project")?,
        memory_conflict: row
            .try_get::<Option<DateTime<Utc>>, _>("memory_domain_conflict_at")?
            .is_some(),
        mcp_servers,
        go_account: i.go_account,
        go_confirmed: i.go_confirmed,
    }))
}
pub async fn recent_workdirs(
    conn: &mut PgConnection,
    owner_id: Uuid,
    machine_id: Uuid,
    limit: i64,
) -> Result<Vec<String>, sqlx::Error> {
    sqlx::query_scalar("select workdir from machine_workdirs where owner_id=$1 and machine_id=$2 order by last_used_at desc, workdir desc limit $3").bind(owner_id).bind(machine_id).bind(limit.clamp(0,20)).fetch_all(conn).await
}

/// Запомнить рабочий каталог машины: upsert метки использования, старше
/// 20 самых свежих удаляются. Вызывать только с проверенным каталогом.
pub async fn remember_workdir(
    conn: &mut PgConnection,
    owner_id: Uuid,
    machine_id: Uuid,
    workdir: &str,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "insert into machine_workdirs(owner_id, machine_id, workdir, last_used_at)
         values ($1, $2, $3, clock_timestamp())
         on conflict (owner_id, machine_id, workdir)
         do update set last_used_at = clock_timestamp()",
    )
    .bind(owner_id)
    .bind(machine_id)
    .bind(workdir)
    .execute(&mut *conn)
    .await?;
    sqlx::query(
        "delete from machine_workdirs
         where owner_id = $1 and machine_id = $2 and workdir not in (
           select workdir from machine_workdirs
           where owner_id = $1 and machine_id = $2
           order by last_used_at desc, workdir desc limit 20)",
    )
    .bind(owner_id)
    .bind(machine_id)
    .execute(&mut *conn)
    .await?;
    Ok(())
}

/// Первая блокировка инструментов сессии: docs/design/delivery.md, «Порядок блокировок».
pub(crate) async fn lock_owner(conn: &mut PgConnection, owner: Uuid) -> Result<(), sqlx::Error> {
    sqlx::query(
        "select pg_advisory_xact_lock(hashtextextended('canterlot:attributes:'||$1::text,0))",
    )
    .bind(owner)
    .execute(conn)
    .await?;
    Ok(())
}
pub(crate) async fn lock_conversation(
    conn: &mut PgConnection,
    owner: Uuid,
    id: Uuid,
) -> Result<(), UpdateError> {
    sqlx::query("select q.conversation_id from queue_state q join conversations c on c.id=q.conversation_id where c.owner_id=$1 and c.id=$2 for update of q").bind(owner).bind(id).fetch_optional(&mut *conn).await?.ok_or(UpdateError::NotFound)?;
    sqlx::query("select id from conversations where id=$1 and owner_id=$2 for no key update")
        .bind(id)
        .bind(owner)
        .fetch_optional(conn)
        .await?
        .ok_or(UpdateError::NotFound)?;
    Ok(())
}
fn valid_color(color: &str) -> bool {
    !color.is_empty()
        && color.len() <= 24
        && color
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-')
}
fn valid_text(s: &str, max: usize) -> bool {
    !s.contains('\0') && s.chars().count() <= max
}
/// Путь входит в ключ `machine_workdirs`, а строка btree ограничена примерно 2700 байтами.
pub use canterlot_proto::limits::MAX_WORKDIR_BYTES;

pub(crate) fn workdir_allowed(workdir: &str, roots: &Value) -> bool {
    use std::path::{Component, Path};
    let path = Path::new(workdir);
    workdir.len() <= MAX_WORKDIR_BYTES
        && path.is_absolute()
        && !workdir.contains('\0')
        && !path.components().any(|c| c == Component::ParentDir)
        && roots.as_array().is_some_and(|rs| {
            rs.iter()
                .filter_map(Value::as_str)
                .any(|root| Path::new(root).is_absolute() && path.starts_with(root))
        })
}
async fn groups_valid(
    conn: &mut PgConnection,
    owner: Uuid,
    groups: &[Uuid],
) -> Result<bool, sqlx::Error> {
    let n: i64 = sqlx::query_scalar(
        "select count(*) from conversation_groups where owner_id=$1 and id=any($2)",
    )
    .bind(owner)
    .bind(groups)
    .fetch_one(conn)
    .await?;
    let mut unique = groups.to_vec();
    unique.sort_unstable();
    unique.dedup();
    Ok(n == unique.len() as i64)
}
async fn replace_groups(
    conn: &mut PgConnection,
    id: Uuid,
    groups: &[Uuid],
) -> Result<(), sqlx::Error> {
    sqlx::query("delete from conversation_group_members where conversation_id=$1")
        .bind(id)
        .execute(&mut *conn)
        .await?;
    // Сессия вышла из группы - закрепление в ней больше не к чему относить.
    sqlx::query(
        "delete from conversation_group_pins where conversation_id=$1 and not(group_id=any($2))",
    )
    .bind(id)
    .bind(groups)
    .execute(&mut *conn)
    .await?;
    for group in groups {
        sqlx::query("insert into conversation_group_members(group_id,conversation_id) values($1,$2) on conflict do nothing").bind(group).bind(id).execute(&mut *conn).await?;
    }
    Ok(())
}
/// Время UUIDv7: у бесед Claude Code оно совпадает с началом истории.
fn uuid_v7_time(value: &str) -> Option<DateTime<Utc>> {
    let bytes = Uuid::parse_str(value).ok()?.into_bytes();
    if bytes[6] >> 4 != 7 {
        return None;
    }
    let millis = u64::from_be_bytes([
        0, 0, bytes[0], bytes[1], bytes[2], bytes[3], bytes[4], bytes[5],
    ]);
    DateTime::from_timestamp_millis(i64::try_from(millis).ok()?)
}

fn validate_crunch(setting: &CrunchSetting) -> bool {
    setting
        .resume_text
        .as_ref()
        .is_none_or(|s| valid_text(s, 262144) && s.len() <= 262144)
}
/// Решение владельца: новая сессия запускается без подтверждений.
pub const DEFAULT_PERMISSION_MODE: &str = "bypass";

pub async fn create(
    pool: &PgPool,
    key: &str,
    req: NewConversation,
    limits: &LimitsConfig,
    correlation_id: Uuid,
    registry: &Registry,
) -> Result<Created, CreateError> {
    let request = serde_json::to_value(&req).expect("create request");
    let limits = limits.clone();
    let registry = registry.clone();
    let outcome = idempotency::run_in_tx(
        pool,
        req.owner_id,
        key,
        "create_conversation",
        &request,
        None,
        move |conn| {
            let registry = registry.clone();
            Box::pin(async move {
                let mut req = req;
                match req.branch_from.take() {
                    Some(from) => {
                        branches::create_in_tx(conn, req, from, limits, correlation_id, &registry)
                            .await
                    }
                    None => {
                        let owner_original = req.resume_native_id.is_none()
                            && req.parent.is_none()
                            && req.worktree_source.is_none()
                            && !req.canonical_workdir;
                        create_in_tx(
                            conn,
                            req,
                            limits,
                            correlation_id,
                            &registry,
                            None,
                            owner_original,
                        )
                        .await
                    }
                }
            })
        },
    )
    .await?;
    Ok(outcome.value)
}
/// Машина, на которой владелец может начать сессию: своя и не раннер.
pub(crate) async fn session_machine(
    conn: &mut PgConnection,
    owner: Uuid,
    machine: Uuid,
) -> Result<(), CreateError> {
    let role: Option<String> =
        sqlx::query_scalar("select role from machines where id=$1 and owner_id=$2")
            .bind(machine)
            .bind(owner)
            .fetch_optional(conn)
            .await?;
    match role.as_deref() {
        None => Err(CreateError::MachineNotFound),
        Some(crate::machines::ROLE_RUNNER) => Err(CreateError::MachineIsRunner),
        Some(_) => Ok(()),
    }
}
/// Исполнитель корневой сессии по политике: тот же выбор и тот же страж машины, что у запуска
/// делегата. Автопинок, сторож и пресет политики остаются делегатам: сохранённый разбор их не
/// называет.
async fn choose_executor(
    conn: &mut PgConnection,
    req: &NewConversation,
    choice: &RouteChoice,
    settings: &RouteSettings,
) -> Result<routing::Decision, CreateError> {
    if !settings.enabled {
        return Err(CreateError::Route(RouteRefusal::Disabled));
    }
    session_machine(conn, req.owner_id, req.machine_id).await?;
    let (policy, revision) = routing::load_policy(conn, req.owner_id).await?;
    let request = routing::root_request(
        &choice.task_type,
        choice.level.as_deref(),
        &req.workdir,
        req.permission_mode.as_deref(),
    );
    let now = Utc::now();
    let decision = routing::route_on_machine(
        conn,
        req.owner_id,
        req.machine_id,
        &policy,
        revision,
        &request,
        settings.stale,
        now,
    )
    .await?
    .map_err(|error| {
        CreateError::Route(match error {
            routing::RouteError::UnknownTask { .. } => RouteRefusal::UnknownTask,
            routing::RouteError::NoExecutor { considered, reset } => {
                RouteRefusal::NoExecutor { considered, reset }
            }
        })
    })?;
    let guard = guard::check_in_tx(
        conn,
        req.owner_id,
        req.machine_id,
        None,
        &settings.guards,
        now,
    )
    .await?;
    if guard.blocked() {
        return Err(CreateError::Route(RouteRefusal::MachineBusy {
            violations: guard.violations,
        }));
    }
    Ok(routing::Decision {
        nudge: Value::Bool(false),
        watchdog_minutes: None,
        preset: None,
        ..decision
    })
}
/// Корневая сессия с исполнителем по маршруту: `harness`, `model` и `effort` запроса пусты и
/// заполняются выбором в той же транзакции. Отпечаток идемпотентности берётся от запроса с
/// `route`, а не от выбора: повтор отдаёт ту же сессию, даже если лимиты с тех пор изменились.
#[allow(clippy::too_many_arguments)]
pub async fn create_routed(
    pool: &PgPool,
    key: &str,
    req: NewConversation,
    choice: RouteChoice,
    go_intent: Option<crate::go_intent::GoIntentInput>,
    settings: RouteSettings,
    limits: &LimitsConfig,
    correlation_id: Uuid,
    registry: &Registry,
) -> Result<Created, CreateError> {
    let mut request = serde_json::to_value(&req).expect("create request");
    request["route"] = serde_json::to_value(&choice).expect("route choice");
    if let Some(intent) = &go_intent {
        request["go_intent"] = serde_json::to_value(intent).expect("go intent");
    }
    let limits = limits.clone();
    let registry = registry.clone();
    let outcome = idempotency::run_in_tx(
        pool,
        req.owner_id,
        key,
        "create_conversation",
        &request,
        None,
        move |conn| {
            let registry = registry.clone();
            let limits = limits.clone();
            let go_intent = go_intent.clone();
            Box::pin(async move {
                let mut req = req;
                // До чтения занятости: два создания подряд не проходят один предел параллельности.
                lock_owner(conn, req.owner_id).await?;
                let (policy, _) = routing::load_policy(&mut *conn, req.owner_id).await?;
                let intents =
                    routing::candidate_intents(&policy, &choice.task_type, go_intent.as_ref())
                        .map_err(|_| CreateError::Invalid("go_intent"))?;
                let any_named = intents.iter().any(|intent| {
                    !matches!(
                        intent,
                        crate::session_tools::go_selection::AccountIntent::Absent
                    )
                });
                if any_named {
                    if !settings.go_execution {
                        return Err(CreateError::CapabilityMissing);
                    }
                    if !settings.enabled {
                        return Err(CreateError::Route(RouteRefusal::Disabled));
                    }
                    session_machine(&mut *conn, req.owner_id, req.machine_id).await?;
                    let now = Utc::now();
                    let guard = guard::check_in_tx(
                        &mut *conn,
                        req.owner_id,
                        req.machine_id,
                        None,
                        &settings.guards,
                        now,
                    )
                    .await?;
                    if guard.blocked() {
                        return Err(CreateError::Route(RouteRefusal::MachineBusy {
                            violations: guard.violations,
                        }));
                    }
                    let context = crate::go_owner::named_context(
                        &mut *conn,
                        &registry,
                        req.machine_id,
                        limits.stale_after,
                    )
                    .await
                    .map_err(|error| match error {
                        crate::go_owner::OwnerChatError::Db(error) => CreateError::Db(error),
                        other => CreateError::Owner(Box::new(other)),
                    })?;
                    let request = routing::root_request(
                        &choice.task_type,
                        choice.level.as_deref(),
                        &req.workdir,
                        req.permission_mode.as_deref(),
                    );
                    let query = crate::go_accounts::GoRouteQuery {
                        owner_id: req.owner_id,
                        machine_id: req.machine_id,
                        request,
                        intents,
                        actor: crate::session_tools::go_selection::Actor::Owner,
                        now,
                        stale: settings.stale,
                        force_busy: Vec::new(),
                        schedule_rules: None,
                    };
                    let placed = crate::go_accounts::place_owner_chat_in_tx(
                        &mut *conn,
                        crate::go_accounts::PlaceOwnerGoChatRequest {
                            selection: crate::go_accounts::OwnerGoSelection::Route(&query),
                            template: req.clone(),
                            limits: limits.clone(),
                            registry: &registry,
                            correlation_id,
                            context: &context,
                        },
                    )
                    .await
                    .map_err(|error| match error {
                        crate::go_accounts::GoAccountError::Db(error) => CreateError::Db(error),
                        other => CreateError::Owner(Box::new(other.into())),
                    })?;
                    let decision = match placed {
                        crate::go_accounts::PlacedOwnerGoChat::Named {
                            created, decision, ..
                        } => {
                            sqlx::query("update conversations set routing=$2 where id=$1")
                                .bind(created.conversation_id)
                                .bind(sqlx::types::Json(&decision))
                                .execute(&mut *conn)
                                .await?;
                            return Ok(created);
                        }
                        crate::go_accounts::PlacedOwnerGoChat::Legacy { decision, .. } => decision,
                    };
                    req.harness = decision.harness.clone();
                    req.model = decision.model.clone();
                    req.effort = decision.effort.clone();
                    let owner_original = req.resume_native_id.is_none()
                        && req.parent.is_none()
                        && req.worktree_source.is_none()
                        && req.branch_from.is_none()
                        && !req.canonical_workdir;
                    let created = create_in_tx(
                        &mut *conn,
                        req,
                        limits,
                        correlation_id,
                        &registry,
                        None,
                        owner_original,
                    )
                    .await?;
                    sqlx::query("update conversations set routing=$2 where id=$1")
                        .bind(created.conversation_id)
                        .bind(sqlx::types::Json(&decision))
                        .execute(&mut *conn)
                        .await?;
                    return Ok(created);
                }
                let decision = choose_executor(conn, &req, &choice, &settings).await?;
                req.harness = decision.harness.clone();
                req.model = decision.model.clone();
                req.effort = decision.effort.clone();
                let owner_original = req.resume_native_id.is_none()
                    && req.parent.is_none()
                    && req.worktree_source.is_none()
                    && req.branch_from.is_none()
                    && !req.canonical_workdir;
                let created = create_in_tx(
                    conn,
                    req,
                    limits,
                    correlation_id,
                    &registry,
                    None,
                    owner_original,
                )
                .await?;
                sqlx::query("update conversations set routing=$2 where id=$1")
                    .bind(created.conversation_id)
                    .bind(sqlx::types::Json(&decision))
                    .execute(&mut *conn)
                    .await?;
                Ok::<_, CreateError>(created)
            })
        },
    )
    .await?;
    Ok(outcome.value)
}
pub(crate) async fn append(
    conn: &mut PgConnection,
    scope: Scope,
    kind: &'static str,
    id: Option<Uuid>,
    payload: Value,
    correlation_id: Uuid,
) -> Result<(), sqlx::Error> {
    events::append(
        conn,
        NewEvent {
            scope,
            kind,
            conversation_id: id,
            execution_id: None,
            payload,
            correlation_id,
        },
    )
    .await?;
    Ok(())
}
pub(crate) async fn attribute_payload(
    conn: &mut PgConnection,
    owner: Uuid,
    id: Uuid,
) -> Result<Value, sqlx::Error> {
    let row = load_row(conn, owner, id)
        .await?
        .ok_or(sqlx::Error::RowNotFound)?;
    let listed = item(&row)?;
    let mut p = serde_json::to_value(&listed.attributes).expect("attributes");
    if let Some(account) = listed.go_account {
        p["go_account"] = json!(account);
        p["go_confirmed"] = json!(listed.go_confirmed);
    }
    p["counts"] = serde_json::to_value(counts(conn, owner).await?).expect("counts");
    Ok(p)
}
pub async fn emit_attributes(
    conn: &mut PgConnection,
    owner: Uuid,
    id: Uuid,
    correlation: Uuid,
) -> Result<(), sqlx::Error> {
    let mut p = attribute_payload(conn, owner, id).await?;
    append(
        conn,
        Scope::Conversation { id },
        "conversation_updated",
        Some(id),
        p.clone(),
        correlation,
    )
    .await?;
    // Боковой чат не входит в список владельца: событие остаётся только в его области.
    let side: bool = sqlx::query_scalar(
        "select exists(select 1 from conversations where id=$1 and side_of is not null)",
    )
    .bind(id)
    .fetch_one(&mut *conn)
    .await?;
    if side {
        return Ok(());
    }
    let scope = Scope::Conversations { owner_id: owner }.key();
    sqlx::query("insert into scope_counters(scope,last_seq) values($1,0) on conflict do nothing")
        .bind(&scope)
        .execute(&mut *conn)
        .await?;
    sqlx::query("select scope from scope_counters where scope=$1 for update")
        .bind(scope)
        .execute(&mut *conn)
        .await?;
    p["counts"] = serde_json::to_value(counts(conn, owner).await?).expect("counts");
    append(
        conn,
        Scope::Conversations { owner_id: owner },
        "conversation_updated",
        Some(id),
        p,
        correlation,
    )
    .await
}
pub async fn update_attributes(
    pool: &PgPool,
    owner_id: Uuid,
    id: Uuid,
    key: &str,
    attrs: Attributes,
    correlation_id: Uuid,
) -> Result<ConversationDetail, UpdateError> {
    let request = json!({"id":id,"attributes":attrs});
    let outcome = idempotency::run_in_tx(
        pool,
        owner_id,
        key,
        "update_attributes",
        &request,
        Some(id),
        move |conn| {
            Box::pin(update_attributes_in_tx(
                conn,
                owner_id,
                id,
                attrs,
                correlation_id,
            ))
        },
    )
    .await?;
    Ok(outcome.value)
}
pub async fn set_groups(
    pool: &PgPool,
    owner_id: Uuid,
    id: Uuid,
    key: &str,
    groups: Vec<Uuid>,
    correlation_id: Uuid,
) -> Result<ConversationDetail, UpdateError> {
    let request = json!({"id":id,"group_ids":groups});
    Ok(idempotency::run_in_tx(
        pool,
        owner_id,
        key,
        "set_groups",
        &request,
        Some(id),
        move |conn| {
            Box::pin(async move {
                lock_owner(conn, owner_id).await?;
                lock_conversation(conn, owner_id, id).await?;
                if !groups_valid(conn, owner_id, &groups).await? {
                    return Err(UpdateError::GroupNotFound);
                }
                replace_groups(conn, id, &groups).await?;
                emit_attributes(conn, owner_id, id, correlation_id).await?;
                detail(conn, owner_id, id)
                    .await?
                    .ok_or(UpdateError::NotFound)
            })
        },
    )
    .await?
    .value)
}
/// Закрепление в группе идемпотентно: повтор оставляет одно время закрепления,
/// а снятие уже снятого ничего не меняет. Членство обязательно.
pub async fn set_group_pin(
    pool: &PgPool,
    owner_id: Uuid,
    id: Uuid,
    group_id: Uuid,
    pinned: bool,
    key: &str,
    correlation_id: Uuid,
) -> Result<ConversationDetail, UpdateError> {
    let request = json!({"id":id,"group_id":group_id,"pinned":pinned});
    let kind = if pinned {
        "pin_in_group"
    } else {
        "unpin_in_group"
    };
    Ok(idempotency::run_in_tx(
        pool,
        owner_id,
        key,
        kind,
        &request,
        Some(id),
        move |conn| {
            Box::pin(async move {
                lock_owner(conn, owner_id).await?;
                lock_conversation(conn, owner_id, id).await?;
                let member: bool = sqlx::query_scalar(
                    "select exists(select 1 from conversation_group_members gm
                       join conversation_groups g on g.id=gm.group_id
                       where gm.conversation_id=$1 and gm.group_id=$2 and g.owner_id=$3)",
                )
                .bind(id)
                .bind(group_id)
                .bind(owner_id)
                .fetch_one(&mut *conn)
                .await?;
                if !member {
                    return Err(UpdateError::GroupNotFound);
                }
                if pinned {
                    sqlx::query(
                        "insert into conversation_group_pins(conversation_id,group_id) values($1,$2)
                         on conflict do nothing",
                    )
                    .bind(id)
                    .bind(group_id)
                    .execute(&mut *conn)
                    .await?;
                } else {
                    sqlx::query(
                        "delete from conversation_group_pins where conversation_id=$1 and group_id=$2",
                    )
                    .bind(id)
                    .bind(group_id)
                    .execute(&mut *conn)
                    .await?;
                }
                emit_attributes(conn, owner_id, id, correlation_id).await?;
                detail(conn, owner_id, id)
                    .await?
                    .ok_or(UpdateError::NotFound)
            })
        },
    )
    .await?
    .value)
}
pub async fn set_crunch(
    pool: &PgPool,
    owner_id: Uuid,
    id: Uuid,
    key: &str,
    setting: CrunchSetting,
    limits: &LimitsConfig,
    correlation_id: Uuid,
) -> Result<ConversationDetail, UpdateError> {
    let request = json!({"id":id,"crunch":setting});
    let limits = limits.clone();
    let outcome = idempotency::run_in_tx(
        pool,
        owner_id,
        key,
        "set_crunch",
        &request,
        Some(id),
        move |conn| {
            Box::pin(set_crunch_in_tx(
                conn,
                owner_id,
                id,
                setting,
                limits,
                correlation_id,
            ))
        },
    )
    .await?;
    Ok(outcome.value)
}
pub async fn mark_read(
    pool: &PgPool,
    owner_id: Uuid,
    id: Uuid,
    seq: i64,
    thresholds: &activity::Thresholds,
    metrics_stale_after: std::time::Duration,
    nudge_enabled: bool,
) -> Result<(), UpdateError> {
    if seq < 0 {
        return Err(UpdateError::Invalid("seq"));
    }
    crate::db::in_tx(pool, move |conn| {
        Box::pin(async move {
            lock_conversation(&mut *conn, owner_id, id).await?;
            sqlx::query(
                "update conversations set last_read_seq=greatest(last_read_seq,$2) where id=$1",
            )
            .bind(id)
            .bind(seq)
            .execute(&mut *conn)
            .await?;
            Ok::<(), UpdateError>(())
        })
    })
    .await?;
    activity::refresh_live(
        pool,
        id,
        thresholds,
        metrics_stale_after,
        nudge_enabled,
        Uuid::now_v7(),
    )
    .await?;
    Ok(())
}

async fn load_row(
    conn: &mut PgConnection,
    owner: Uuid,
    id: Uuid,
) -> Result<Option<PgRow>, sqlx::Error> {
    sqlx::QueryBuilder::new(SELECT)
        .push(" where c.id=")
        .push_bind(id)
        .push(" and c.owner_id=")
        .push_bind(owner)
        .build()
        .fetch_optional(conn)
        .await
}

#[derive(ToSchema)]
pub struct LiveExecutionView {
    pub execution_id: Uuid,
    pub generation: i64,
    pub state: String,
    pub outcome: Option<String>,
    pub native_conversation_id: Option<String>,
    pub created_at: DateTime<Utc>,
}

/// Ветка берёт хвост идентификатора: начало UUIDv7 одинаково у сессий, запущенных подряд.
fn worktree_row(id: Uuid, root: &str, source: &str, base: &str) -> (String, Value) {
    let hex = id.simple().to_string();
    let path = format!("{}/{id}", root.trim_end_matches('/'));
    let row = json!({
        "source_workdir": source,
        "path": path,
        "branch": format!("canterlot/{}", &hex[hex.len() - 8..]),
        "base": base,
        "state": "active",
        "detail": null,
        "branch_kept": null,
    });
    (path, row)
}

/// Сессии Codex в `read_only` нужна его песочница. `reason` — `sandbox_unavailable` харнесса на
/// машине: воркер при непустом и сам убирает режим из каталога, но отказ называет причину.
pub(crate) fn needs_missing_sandbox(harness: &str, mode: &str, reason: &str) -> bool {
    harness == "codex" && mode == "read_only" && !reason.is_empty()
}

/// Переключение в `read_only`, которое машина без песочницы не применит: `current` —
/// действующий режим, `asked` — ожидающий. Отбросить такую просьбу, как прочие недоступные
/// настройки, значило бы оставить сессию шире, чем просил владелец.
fn read_only_switch_blocked(
    harness: &str,
    current: &str,
    asked: Option<&str>,
    reason: &str,
) -> bool {
    current != "read_only" && asked.is_some_and(|mode| needs_missing_sandbox(harness, mode, reason))
}

/// То же по текущим записям разговора и отчёту его машины.
pub(crate) async fn read_only_switch_blocked_in_tx(
    conn: &mut PgConnection,
    conversation_id: Uuid,
) -> Result<bool, sqlx::Error> {
    let row: Option<(String, String, Option<String>, Option<String>)> = sqlx::query_as(
        "select c.harness, c.permission_mode, c.pending_settings->>'permission_mode',
                h.sandbox_unavailable
           from conversations c
           left join machine_harnesses h on h.machine_id=c.machine_id and h.harness=c.harness
          where c.id=$1",
    )
    .bind(conversation_id)
    .fetch_optional(conn)
    .await?;
    Ok(row.is_some_and(|(harness, current, asked, reason)| {
        read_only_switch_blocked(
            &harness,
            &current,
            asked.as_deref(),
            reason.as_deref().unwrap_or_default(),
        )
    }))
}

/// Строка пары уже взята до очереди родителя: под очередью новую строку не
/// ждём и не создаём, иначе SJ с той же парой и очередью даёт взаимоблокировку.
pub(crate) const LAUNCH_PAIR_BUSY: &str = "launch pair locked or missing";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ModelCatalogCheck {
    Ambient,
    NamedDeclaration,
}

pub(crate) async fn create_in_tx(
    conn: &mut PgConnection,
    req: NewConversation,
    limits: LimitsConfig,
    correlation_id: Uuid,
    registry: &Registry,
    fork: Option<&executions::ForkRecipe>,
    owner_original: bool,
) -> Result<Created, CreateError> {
    create_in_tx_impl(
        conn,
        req,
        limits,
        correlation_id,
        registry,
        fork,
        owner_original,
        None,
        ModelCatalogCheck::Ambient,
        true,
    )
    .await
}

/// Именованный запуск Go: точная модель и усилие уже проверены по объявлению
/// профиля и политике, поэтому старый каталог харнесса здесь не спрашивается.
pub(crate) async fn create_named_in_tx(
    conn: &mut PgConnection,
    req: NewConversation,
    limits: LimitsConfig,
    correlation_id: Uuid,
    registry: &Registry,
    fork: Option<&executions::ForkRecipe>,
    owner_original: bool,
) -> Result<Created, CreateError> {
    create_in_tx_impl(
        conn,
        req,
        limits,
        correlation_id,
        registry,
        fork,
        owner_original,
        None,
        ModelCatalogCheck::NamedDeclaration,
        false,
    )
    .await
}

pub(crate) async fn create_prelocked_in_tx(
    conn: &mut PgConnection,
    req: NewConversation,
    limits: LimitsConfig,
    correlation_id: Uuid,
    registry: &Registry,
    fork: Option<&executions::ForkRecipe>,
    prelocked: &BTreeSet<(String, String)>,
) -> Result<Created, CreateError> {
    create_in_tx_impl(
        conn,
        req,
        limits,
        correlation_id,
        registry,
        fork,
        false,
        Some(prelocked),
        ModelCatalogCheck::Ambient,
        true,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn create_in_tx_impl(
    conn: &mut PgConnection,
    req: NewConversation,
    limits: LimitsConfig,
    correlation_id: Uuid,
    registry: &Registry,
    fork: Option<&executions::ForkRecipe>,
    owner_original: bool,
    prelocked: Option<&BTreeSet<(String, String)>>,
    model_check: ModelCatalogCheck,
    emit_created: bool,
) -> Result<Created, CreateError> {
    lock_owner(conn, req.owner_id).await?;
    let m = sqlx::query("select * from machines where id=$1 and owner_id=$2 for no key update")
        .bind(req.machine_id)
        .bind(req.owner_id)
        .fetch_optional(&mut *conn)
        .await?
        .ok_or(CreateError::MachineNotFound)?;
    // Раньше всех остальных проверок: каталог и возможности раннера не имеют значения.
    if m.try_get::<String, _>("role")? == crate::machines::ROLE_RUNNER {
        return Err(CreateError::MachineIsRunner);
    }
    if !m
        .try_get::<Vec<String>, _>("capabilities")?
        .iter()
        .any(|c| c == "pilot_v1")
    {
        return Err(CreateError::CapabilityMissing);
    }
    let h = sqlx::query("select * from machine_harnesses where machine_id=$1 and harness=$2")
        .bind(req.machine_id)
        .bind(&req.harness)
        .fetch_optional(&mut *conn)
        .await?
        .ok_or(CreateError::HarnessUnknown)?;
    if let Some(native) = req.resume_native_id.as_deref() {
        if req.harness != "claude_code" {
            return Err(CreateError::ResumeHarnessUnsupported);
        }
        if Uuid::parse_str(native).is_err() || !req.start {
            return Err(CreateError::Invalid("resume_native_id"));
        }
        if !registry.has_capability(req.machine_id, CAPABILITY_CLAUDE_HISTORIES_V1) {
            return Err(CreateError::CapabilityMissing);
        }
    }
    if model_check == ModelCatalogCheck::Ambient {
        let models: Value = h.try_get("models")?;
        let listed = models
            .as_array()
            .and_then(|ms| ms.iter().find(|m| m["id"] == req.model));
        match listed {
            Some(model) => {
                if !model["efforts"]
                    .as_array()
                    .is_some_and(|es| es.iter().any(|e| e == &req.effort))
                {
                    return Err(CreateError::EffortNotAllowed);
                }
            }
            // Пустой каталог ничего не запрещает: воркер ещё не отчитался о моделях.
            None if req.harness == "opencode"
                && crate::opencode_catalog::model_allowed(&models, &req.model) => {}
            None if req.harness == "opencode" => {
                return Err(CreateError::ModelNotInCatalog {
                    model: req.model.clone(),
                    machine: req.machine_id,
                });
            }
            None => return Err(CreateError::ModelUnknown),
        }
    }
    let permission = req
        .permission_mode
        .as_deref()
        .filter(|mode| !mode.is_empty())
        .unwrap_or(DEFAULT_PERMISSION_MODE);
    if needs_missing_sandbox(&req.harness, permission, h.try_get("sandbox_unavailable")?) {
        return Err(CreateError::CodexSandboxUnavailable);
    }
    if !h
        .try_get::<Value, _>("permission_modes")?
        .as_array()
        .is_some_and(|ps| ps.iter().any(|p| p == permission))
    {
        return Err(CreateError::PermissionModeUnknown);
    }
    let profile = req.instruction_profile.as_deref().unwrap_or("clean");
    let reference = PresetRef::parse(profile).map_err(|_| CreateError::ProfileUnknown)?;
    let revision = match &reference {
        PresetRef::Clean | PresetRef::Owner => None,
        PresetRef::Custom(id) => {
            let alive: bool = sqlx::query_scalar(
                "select exists(select 1 from instruction_presets where owner_id=$1 and id=$2 and purpose='instructions' and deleted_at is null)",
            )
            .bind(req.owner_id)
            .bind(id)
            .fetch_one(&mut *conn)
            .await?;
            if !alive {
                return Err(CreateError::ProfileUnknown);
            }
            let resolved = presets::resolve_in_tx(&mut *conn, req.owner_id, &reference, None)
                .await
                .map_err(|_| CreateError::ProfileUnknown)?;
            Some(
                resolved
                    .revision
                    .expect("custom preset resolves with revision"),
            )
        }
    };
    // Без instructions_v1 машина запустит только «Как у владельца». Нет сеанса - машина
    // недоступна: о версии воркера без него судить нельзя.
    if !matches!(reference, PresetRef::Owner) && req.start {
        if registry.session_info(req.machine_id).is_none() {
            return Err(CreateError::MachineUnavailable);
        }
        if !registry.has_capability(req.machine_id, CAPABILITY_INSTRUCTIONS_V1) {
            return Err(CreateError::CapabilityMissing);
        }
    }
    if !workdir_allowed(&req.workdir, &m.try_get("allowed_roots")?) {
        return Err(CreateError::WorkdirNotAllowed);
    }
    let worktree_root: Option<String> = m.try_get("worktree_root")?;
    let worktree_root = match &req.worktree_source {
        Some(_) if !registry.has_capability(req.machine_id, CAPABILITY_SESSION_TOOLS_V1) => {
            return Err(CreateError::CapabilityMissing);
        }
        Some(_) => Some(worktree_root.ok_or(CreateError::CapabilityMissing)?),
        None => None,
    };
    if !groups_valid(conn, req.owner_id, &req.group_ids).await? {
        return Err(CreateError::GroupNotFound);
    }
    if req.start && m.try_get::<String, _>("availability")? == "unavailable" {
        return Err(CreateError::MachineUnavailable);
    }
    if req.title.as_ref().is_some_and(|t| !valid_text(t, 256))
        || req.color.as_ref().is_some_and(|c| !valid_color(c))
        || !validate_crunch(&req.crunch)
    {
        return Err(CreateError::Invalid("attributes"));
    }
    // Область памяти ставится той же вставкой, что и строка. Рабочая копия классифицируется
    // по исходному каталогу (`req.workdir`), а не по пути копии.
    let (memory_domain, memory_project) = match req.parent {
        Some(parent) => crate::memory::child_scope(conn, parent.id, &req.workdir, req.machine_id)
            .await
            .map_err(|e| match e {
                crate::memory::ScopeError::DomainMismatch => CreateError::DomainMismatch,
                crate::memory::ScopeError::Db(e) => CreateError::Db(e),
            })?,
        None => crate::memory::root_scope(conn, req.machine_id, &req.workdir).await?,
    };
    // Строка провайдера `for share` раньше очереди: правило резерва видит новый разговор или наоборот.
    // Именованный запуск Go уже выбрал и проверил собственную пару, поэтому старые
    // строки владельца и их удержания здесь не читаются.
    let legacy_delivery = if model_check == ModelCatalogCheck::NamedDeclaration {
        None
    } else {
        let snapshot = crate::quota_snapshot::load_snapshot_in_tx(&mut *conn, req.owner_id).await?;
        let delivery = crate::limits_exemption::resolve_command_from_snapshot(
            &snapshot,
            req.owner_id,
            req.machine_id,
            &req.harness,
            &req.model,
            true,
        );
        let pair = match &delivery.identity {
            crate::quota_identity::QuotaIdentity::Subscription { pair, .. } => {
                Some((pair.subscription.clone(), pair.account.clone()))
            }
            crate::quota_identity::QuotaIdentity::LegacyUnknown { .. } => {
                canterlot_proto::harness::provider_of(&req.harness)
                    .map(|provider| (provider.to_owned(), delivery.account.clone()))
            }
            _ => None,
        };
        if let Some((provider, account)) = pair {
            if let Some(prelocked) = prelocked {
                // Под очередью цель обязана остаться ровно той парой, чья строка
                // захвачена до очереди: новую свободную пару здесь не берём.
                if !prelocked.contains(&(provider.clone(), account.clone()))
                    || !crate::executions::try_share_provider(conn, &provider, &account).await?
                {
                    return Err(CreateError::Db(sqlx::Error::Protocol(
                        LAUNCH_PAIR_BUSY.to_owned(),
                    )));
                }
            } else {
                crate::limits::share_provider(conn, &provider, &account).await?;
            }
        }
        Some(delivery)
    };
    let id = Uuid::now_v7();
    let mut holds = vec![HoldReason::NoLiveExecution];
    if let Some(delivery) = legacy_delivery {
        let now: chrono::DateTime<chrono::Utc> = sqlx::query_scalar("select clock_timestamp()")
            .fetch_one(&mut *conn)
            .await?;
        holds.extend(
            crate::crunch::initial_holds_for_delivery_in_tx(conn, req.owner_id, id, &delivery, now)
                .await?,
        );
    }
    let isolated = req
        .worktree_source
        .as_ref()
        .zip(worktree_root.as_deref())
        .map(|(source, root)| worktree_row(id, root, &req.workdir, &source.base));
    let workdir = isolated
        .as_ref()
        .map_or(req.workdir.as_str(), |(path, _)| path);
    let title = req.title.as_deref().unwrap_or("");
    let user = !title.trim().is_empty();
    let continued_from_at = req.resume_native_id.as_deref().and_then(uuid_v7_time);
    let resume = if req.crunch.enabled {
        Some(
            req.crunch
                .resume_text
                .as_deref()
                .unwrap_or(&limits.default_resume_text),
        )
    } else {
        req.crunch.resume_text.as_deref()
    };
    sqlx::query("insert into conversations(id,owner_id,machine_id,harness,workdir,title,title_source,color,model,effort,permission_mode,instruction_profile,instruction_preset_revision,crunch_enabled,crunch_resume_text,parent_conversation_id,spawn_depth,worktree,continued_from_at,memory_domain,memory_project,canonical_workdir) values($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$13,$14,$15,$16,$17,$18,$19,$20,$21,$22)")
            .bind(id).bind(req.owner_id).bind(req.machine_id).bind(&req.harness).bind(workdir).bind(if user{title}else{"Новая сессия"}).bind(if user{"user"}else{"auto"}).bind(&req.color).bind(&req.model).bind(&req.effort).bind(permission).bind(reference.as_str()).bind(revision).bind(req.crunch.enabled).bind(resume)
            .bind(req.parent.map(|parent| parent.id)).bind(req.parent.map_or(0, |parent| parent.spawn_depth)).bind(isolated.as_ref().map(|(_, row)| row)).bind(continued_from_at).bind(memory_domain.map(crate::memory::MemoryDomain::as_str)).bind(memory_project).bind(req.canonical_workdir).execute(&mut *conn).await?;
    // Путь рабочей копии одноразовый: на экране новой сессии ему делать нечего.
    if isolated.is_none() {
        remember_workdir(&mut *conn, req.owner_id, req.machine_id, &req.workdir).await?;
    }
    sqlx::query("insert into queue_state(conversation_id,hold_reasons) values($1,$2)")
        .bind(id)
        .bind(sqlx::types::Json(&holds))
        .execute(&mut *conn)
        .await?;
    replace_groups(conn, id, &req.group_ids).await?;
    if owner_original
        && req.harness == "codex"
        && req.parent.is_none()
        && req.resume_native_id.is_none()
        && req.worktree_source.is_none()
        && fork.is_none()
        && !req.canonical_workdir
    {
        crate::multiple_choice::record_root_in_tx(&mut *conn, id, req.owner_id, req.machine_id)
            .await
            .map_err(CreateError::Db)?;
    }
    let execution = if req.start {
        Some(
            executions::start_in_tx_with_native(
                conn,
                req.owner_id,
                id,
                correlation_id,
                req.resume_native_id.as_deref(),
                fork,
            )
            .await
            .map_err(|e| match e {
                executions::ExecutionError::Db(e) => CreateError::Db(e),
                executions::ExecutionError::CodexSandboxUnavailable => {
                    CreateError::CodexSandboxUnavailable
                }
                _ => CreateError::Invalid("start"),
            })?,
        )
    } else {
        None
    };
    sqlx::query("insert into conversation_derived(conversation_id,effective_model,effective_effort,effective_permission_mode,crunch_enabled,hold_reasons,activity_evidence) select id,model,effort,permission_mode,crunch_enabled,q.hold_reasons,'{\"kind\":\"idle\",\"last_turn_at\":null,\"background_work\":null}' from conversations c join queue_state q on q.conversation_id=c.id where c.id=$1").bind(id).execute(&mut *conn).await?;
    let row = load_row(conn, req.owner_id, id)
        .await?
        .ok_or(sqlx::Error::RowNotFound)?;
    let make = item(&row)?;
    if emit_created {
        let mut payload = serde_json::to_value(&make).expect("list item");
        payload["counts"] =
            serde_json::to_value(counts(conn, req.owner_id).await?).expect("counts");
        append(
            conn,
            Scope::Conversations {
                owner_id: req.owner_id,
            },
            "conversation_created",
            Some(id),
            payload,
            correlation_id,
        )
        .await?;
    }
    Ok(Created {
        conversation_id: id,
        execution,
        go_account: make.go_account,
        go_confirmed: make.go_confirmed,
    })
}

/// Опубликовать создание именованного чата после записи привязки и старта,
/// чтобы список сразу видел назначенную подписку, а не пустое прежнее значение.
pub(crate) async fn emit_created_in_tx(
    conn: &mut PgConnection,
    owner_id: Uuid,
    id: Uuid,
    correlation_id: Uuid,
) -> Result<(), sqlx::Error> {
    let row = load_row(conn, owner_id, id)
        .await?
        .ok_or(sqlx::Error::RowNotFound)?;
    let mut payload = serde_json::to_value(item(&row)?).expect("list item");
    payload["counts"] = serde_json::to_value(counts(conn, owner_id).await?).expect("counts");
    append(
        conn,
        Scope::Conversations { owner_id },
        "conversation_created",
        Some(id),
        payload,
        correlation_id,
    )
    .await?;
    Ok(())
}

pub(crate) async fn update_attributes_in_tx(
    conn: &mut PgConnection,
    owner_id: Uuid,
    id: Uuid,
    attrs: Attributes,
    correlation_id: Uuid,
) -> Result<ConversationDetail, UpdateError> {
    lock_owner(conn, owner_id).await?;
    lock_conversation(conn, owner_id, id).await?;
    if attrs.title.as_ref().is_some_and(|t| !valid_text(t, 256))
        || attrs
            .color
            .as_ref()
            .and_then(Option::as_ref)
            .is_some_and(|c| !valid_color(c))
        || attrs.force && attrs.archived != Some(true)
    {
        return Err(UpdateError::Invalid("attributes"));
    }
    if attrs.archived == Some(true) {
        let crunch: bool =
            sqlx::query_scalar("select crunch_enabled from conversations where id=$1")
                .bind(id)
                .fetch_one(&mut *conn)
                .await?;
        let jobs:Vec<Uuid>=sqlx::query_scalar("select id from scheduled_jobs where conversation_id=$1 and state='pending' and kind in ('message','wake')").bind(id).fetch_all(&mut *conn).await?;
        let mut reasons = Vec::new();
        if crunch {
            reasons.push("crunch");
        }
        if !jobs.is_empty() {
            reasons.push("scheduled");
        }
        if executions::turn_in_progress(conn, id).await? {
            reasons.push("live_execution");
        }
        if !attrs.force && !reasons.is_empty() {
            return Err(UpdateError::ArchiveActive(reasons));
        }
        if attrs.force {
            let locked: Vec<Uuid> = sqlx::query_scalar(
                "select id from scheduled_jobs where id=any($1) for update skip locked",
            )
            .bind(&jobs)
            .fetch_all(&mut *conn)
            .await?;
            if locked.len() != jobs.len() {
                return Err(UpdateError::ArchiveActive(vec!["scheduled"]));
            }
            sqlx::query("update scheduled_jobs set state='cancelled',updated_at=clock_timestamp() where id=any($1)").bind(&locked).execute(&mut *conn).await?;
            crate::attachments::unlink_scheduled_in_tx(conn, &locked).await?;
            crate::scheduler::publish_archive_cancellations(conn, &locked, correlation_id).await?;
            sqlx::query("update conversations set crunch_enabled=false where id=$1")
                .bind(id)
                .execute(&mut *conn)
                .await?;
            if crunch {
                crate::crunch::disable_in_tx(conn, id, correlation_id).await?;
            }
        }
    }
    sqlx::query("update conversations set title=coalesce($2,title),title_source=case when $2::text is null then title_source when length(btrim($2))=0 then 'auto' else 'user' end,color=case when $3 then $4 else color end,pinned=coalesce($5,pinned),pinned_at=case when $5=true and not pinned then clock_timestamp() when $5=false then null else pinned_at end,archived_at=case when $6=true then coalesce(archived_at,clock_timestamp()) when $6=false then null else archived_at end,archive_changed_at=case when $6::boolean is null then archive_changed_at when $6::boolean and archived_at is null then clock_timestamp() when not $6::boolean and archived_at is not null then clock_timestamp() else archive_changed_at end,accepted_at=case when $6=false then null else accepted_at end,updated_at=clock_timestamp() where id=$1")
            .bind(id).bind(&attrs.title).bind(attrs.color.is_some()).bind(attrs.color.flatten()).bind(attrs.pinned).bind(attrs.archived).execute(&mut *conn).await?;
    emit_attributes(conn, owner_id, id, correlation_id).await?;
    detail(conn, owner_id, id)
        .await?
        .ok_or(UpdateError::NotFound)
}

async fn set_crunch_in_tx(
    conn: &mut PgConnection,
    owner_id: Uuid,
    id: Uuid,
    setting: CrunchSetting,
    limits: LimitsConfig,
    correlation_id: Uuid,
) -> Result<ConversationDetail, UpdateError> {
    lock_conversation(conn, owner_id, id).await?;
    if !validate_crunch(&setting) {
        return Err(UpdateError::Invalid("resume_text"));
    }
    sqlx::query("update conversations set crunch_enabled=$2,crunch_resume_text=case when $3::text is not null then $3 when $2 then $4 else crunch_resume_text end,updated_at=clock_timestamp() where id=$1").bind(id).bind(setting.enabled).bind(&setting.resume_text).bind(&limits.default_resume_text).execute(&mut *conn).await?;
    if !setting.enabled {
        crate::crunch::disable_in_tx(conn, id, correlation_id).await?;
    }
    let (resume_pending, until): (bool, Option<DateTime<Utc>>) = sqlx::query_as(
        "select resume_pending,reserve_override_until from conversations where id=$1",
    )
    .bind(id)
    .fetch_one(&mut *conn)
    .await?;
    append(
        conn,
        Scope::Conversation { id },
        "crunch_changed",
        Some(id),
        json!({"enabled":setting.enabled,"resume_pending":resume_pending,"reserve_override_until":until.map(time)}),
        correlation_id,
    )
    .await?;
    detail(conn, owner_id, id)
        .await?
        .ok_or(UpdateError::NotFound)
}

#[derive(Clone, Default, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct SnoozeBody {
    /// Абсолютное время возврата в UTC.
    pub until: DateTime<Utc>,
}

/// Отложить сессию до указанного времени: не дольше тридцати дней вперёд.
pub async fn set_snooze(
    pool: &PgPool,
    owner_id: Uuid,
    id: Uuid,
    key: &str,
    until: DateTime<Utc>,
    now: DateTime<Utc>,
    _correlation_id: Uuid,
) -> Result<ConversationDetail, UpdateError> {
    if until <= now || until > now + TimeDelta::days(30) {
        return Err(UpdateError::Invalid("until"));
    }
    let request = json!({"id":id,"until":time(until)});
    let outcome = idempotency::run_in_tx(
        pool,
        owner_id,
        key,
        "set_snooze",
        &request,
        Some(id),
        move |conn| {
            Box::pin(async move {
                lock_conversation(conn, owner_id, id).await?;
                sqlx::query("update conversations set snoozed_until=$2,updated_at=clock_timestamp() where id=$1")
                    .bind(id)
                    .bind(until)
                    .execute(&mut *conn)
                    .await?;
                detail(conn, owner_id, id)
                    .await?
                    .ok_or(UpdateError::NotFound)
            })
        },
    )
    .await?;
    Ok(outcome.value)
}

/// Снять срок «Отложить»: сессия сразу возвращается в обычный список.
pub async fn clear_snooze(
    pool: &PgPool,
    owner_id: Uuid,
    id: Uuid,
    key: &str,
    _correlation_id: Uuid,
) -> Result<(), UpdateError> {
    let request = json!({"id":id});
    idempotency::run_in_tx(
        pool,
        owner_id,
        key,
        "clear_snooze",
        &request,
        Some(id),
        move |conn| {
            Box::pin(async move {
                lock_conversation(conn, owner_id, id).await?;
                sqlx::query("update conversations set snoozed_until=null,updated_at=clock_timestamp() where id=$1")
                    .bind(id)
                    .execute(&mut *conn)
                    .await?;
                Ok::<(), UpdateError>(())
            })
        },
    )
    .await?;
    Ok(())
}

#[derive(Clone, Default, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct NotificationsMuteBody {
    /// `true` — не присылать пуши этой сессии и её делегатам.
    pub muted: bool,
}

/// «Без уведомлений»: выключает или включает все пуши сессии и её потомков.
/// Выключение сразу отменяет ещё не отправленные пуши дерева.
pub async fn set_notifications_muted(
    pool: &PgPool,
    owner_id: Uuid,
    id: Uuid,
    key: &str,
    muted: bool,
    correlation_id: Uuid,
) -> Result<ConversationDetail, UpdateError> {
    let request = json!({"id":id,"muted":muted});
    let outcome = idempotency::run_in_tx(
        pool,
        owner_id,
        key,
        "set_notifications_muted",
        &request,
        Some(id),
        move |conn| {
            Box::pin(async move {
                lock_conversation(conn, owner_id, id).await?;
                sqlx::query(
                    "update conversations set notifications_muted=$2,updated_at=clock_timestamp() where id=$1",
                )
                .bind(id)
                .bind(muted)
                .execute(&mut *conn)
                .await?;
                if muted {
                    crate::notify::cancel_for_conversation_tree_in_tx(&mut *conn, id).await?;
                }
                emit_attributes(&mut *conn, owner_id, id, correlation_id).await?;
                detail(&mut *conn, owner_id, id)
                    .await?
                    .ok_or(UpdateError::NotFound)
            })
        },
    )
    .await?;
    Ok(outcome.value)
}

#[derive(Clone, Default, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct SettingsPatch {
    pub model: Option<String>,
    pub effort: Option<String>,
    pub permission_mode: Option<String>,
    pub instruction_profile: Option<String>,
}

#[derive(thiserror::Error)]
pub enum SettingsError {
    #[error("not found")]
    NotFound,
    #[error("model unknown")]
    ModelUnknown,
    /// Модели нет в текущем каталоге машины: её провайдер выключен в «Модели OpenCode».
    #[error("model {model} is not in the catalog of machine {machine}")]
    ModelNotInCatalog { model: String, machine: Uuid },
    #[error("capability missing")]
    CapabilityMissing,
    #[error("effort not allowed")]
    EffortNotAllowed,
    #[error("permission mode unknown")]
    PermissionModeUnknown,
    #[error("codex sandbox unavailable")]
    CodexSandboxUnavailable,
    #[error("preset unknown")]
    PresetUnknown,
    #[error("settings midsession unsupported")]
    MidsessionUnsupported,
    #[error("named conversation uses its own path")]
    NamedConversation,
    #[error("idempotency conflict")]
    IdempotencyConflict,
    #[error("database error")]
    Db(#[from] sqlx::Error),
}
impl std::fmt::Debug for SettingsError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Display::fmt(self, f)
    }
}
impl From<idempotency::IdempotencyConflict> for SettingsError {
    fn from(_: idempotency::IdempotencyConflict) -> Self {
        Self::IdempotencyConflict
    }
}

/// Пара эффективной подписки для модели без загрузки всего снимка владельца:
/// явное правило ключа точнее автоопределения, отсутствующая строка пары не создаётся.
/// Точную перепроверку с текущим снимком под очередью делает неблокирующий guard.
async fn model_pair_for_prelock_in_tx(
    conn: &mut PgConnection,
    owner_id: Uuid,
    machine_id: Uuid,
    harness: &str,
    model: &str,
) -> Result<Option<(String, String)>, sqlx::Error> {
    let Some(provider) = canterlot_proto::harness::provider_of(harness) else {
        return Ok(None);
    };
    if let Ok(group) = crate::quota_identity::binding_group_for_model(harness, model) {
        let target: Option<(String, Option<String>, Option<String>)> = sqlx::query_as(
            "select target_kind, target_subscription, target_account
               from quota_binding_overrides
              where owner_id=$1 and machine_id=$2 and harness=$3
                and group_kind=$4 and provider_group=$5",
        )
        .bind(owner_id)
        .bind(machine_id)
        .bind(harness)
        .bind(group.kind())
        .bind(group.value())
        .fetch_optional(&mut *conn)
        .await?;
        if let Some((kind, subscription, account)) = target {
            if kind != "pair" {
                return Ok(None);
            }
            return Ok(subscription
                .zip(account)
                .and_then(|(subscription, account)| {
                    crate::quota_identity::QuotaPair::new(subscription, account)
                        .ok()
                        .map(|pair| (pair.subscription, pair.account))
                }));
        }
    }
    match crate::quota_identity::auto_subscription(harness, model) {
        crate::quota_identity::AutoSubscription::Subscription(subscription) => {
            let account = crate::limits::harness_account(&mut *conn, machine_id, harness).await?;
            Ok(crate::quota_identity::QuotaPair::new(subscription, account)
                .ok()
                .map(|pair| (pair.subscription, pair.account)))
        }
        crate::quota_identity::AutoSubscription::Outside => Ok(None),
        crate::quota_identity::AutoSubscription::Legacy(_) => {
            let account = crate::limits::harness_account(&mut *conn, machine_id, harness).await?;
            Ok(crate::quota_identity::QuotaPair::new(provider, account)
                .ok()
                .map(|pair| (pair.subscription, pair.account)))
        }
    }
}

/// Делит строки эффективных пар до очереди по текущей и новой модели: правило
/// недельного резерва тоже берёт строку пары раньше очередей, поэтому смена
/// модели не проскакивает до очереди. Полный снимок не грузится: достаточно
/// адресной пары, а сменившуюся под очередью пару защитит неблокирующий guard.
async fn prelock_settings_model_pairs_in_tx(
    conn: &mut PgConnection,
    owner_id: Uuid,
    id: Uuid,
    new_model: Option<&str>,
) -> Result<(), sqlx::Error> {
    let row: Option<(Uuid, String, String, Option<Value>)> = sqlx::query_as(
        "select machine_id, harness, model, pending_settings
           from conversations where id=$1 and owner_id=$2",
    )
    .bind(id)
    .bind(owner_id)
    .fetch_optional(&mut *conn)
    .await?;
    let Some((machine_id, harness, current, pending)) = row else {
        return Ok(());
    };
    let pending_model = pending
        .as_ref()
        .and_then(|value| value.get("model"))
        .and_then(Value::as_str)
        .filter(|model| !model.is_empty());
    let mut models = vec![current.as_str()];
    if let Some(model) = pending_model {
        models.push(model);
    }
    if let Some(model) = new_model {
        models.push(model);
    }
    let mut pairs = BTreeSet::new();
    for model in models {
        if let Some(pair) =
            model_pair_for_prelock_in_tx(&mut *conn, owner_id, machine_id, &harness, model).await?
        {
            pairs.insert(pair);
        }
    }
    for (provider, account) in pairs {
        sqlx::query(
            "select provider from provider_limits where provider=$1 and account=$2 for share",
        )
        .bind(&provider)
        .bind(&account)
        .fetch_optional(&mut *conn)
        .await?;
    }
    Ok(())
}

pub async fn change_settings(
    pool: &PgPool,
    owner_id: Uuid,
    id: Uuid,
    key: &str,
    patch: SettingsPatch,
    correlation_id: Uuid,
) -> Result<SettingsView, SettingsError> {
    let owned: bool = sqlx::query_scalar(
        "select exists(select 1 from conversations where id=$1 and owner_id=$2)",
    )
    .bind(id)
    .bind(owner_id)
    .fetch_one(pool)
    .await?;
    if !owned {
        return Err(SettingsError::NotFound);
    }
    let request = json!({"id": id, "settings": patch});
    let requested_model = request["settings"]["model"].as_str().map(str::to_owned);
    Ok(idempotency::run_in_tx(pool, owner_id, key, "change_settings", &request, Some(id), move |conn| Box::pin(async move {
        if crate::go_named::is_named_conversation_in_tx(&mut *conn, id).await? {
            return Err(SettingsError::NamedConversation);
        }
         prelock_settings_model_pairs_in_tx(&mut *conn, owner_id, id, requested_model.as_deref()).await?;
        sqlx::query("select q.conversation_id from queue_state q join conversations c on c.id=q.conversation_id where c.id=$1 and c.owner_id=$2 for update of q").bind(id).bind(owner_id).fetch_optional(&mut *conn).await?.ok_or(SettingsError::NotFound)?;
                let row = sqlx::query("select c.*, m.capabilities, h.models, h.permission_modes, h.sandbox_unavailable, h.settings_midsession, h.settings_midsession_effort from conversations c join machines m on m.id=c.machine_id left join machine_harnesses h on h.machine_id=c.machine_id and h.harness=c.harness where c.id=$1 and c.owner_id=$2 for no key update of c").bind(id).bind(owner_id).fetch_optional(&mut *conn).await?.ok_or(SettingsError::NotFound)?;
                if !row.try_get::<Vec<String>, _>("capabilities")?.iter().any(|v| v == "pilot_v1") { return Err(SettingsError::CapabilityMissing); }
        let mut pending: Value = row.try_get("pending_settings")?;
        let effort_patched = patch.effort.is_some();
        for (k, v) in [("model", patch.model), ("effort", patch.effort), ("permission_mode", patch.permission_mode)] { if let Some(v) = v { pending[k] = json!(v); } }
        if let Some(profile) = patch.instruction_profile.as_deref() {
            let reference = PresetRef::parse(profile).map_err(|_| SettingsError::PresetUnknown)?;
            if let PresetRef::Custom(id) = reference {
                let alive: bool = sqlx::query_scalar(
                    "select exists(select 1 from instruction_presets where owner_id=$1 and id=$2 and purpose='instructions' and deleted_at is null)",
                )
                .bind(owner_id)
                .bind(id)
                .fetch_one(&mut *conn)
                .await?;
                if !alive {
                    return Err(SettingsError::PresetUnknown);
                }
            }
            pending["instruction_profile"] = json!(reference.as_str());
        }
        let model: String = pending.get("model").and_then(Value::as_str).map(str::to_owned).unwrap_or(row.try_get("model")?);
        let effort: String = pending.get("effort").and_then(Value::as_str).map(str::to_owned).unwrap_or(row.try_get("effort")?);
        let permission: String = pending.get("permission_mode").and_then(Value::as_str).map(str::to_owned).unwrap_or(row.try_get("permission_mode")?);
        let models: Option<Value> = row.try_get("models")?;
        let listed = models.as_ref().and_then(Value::as_array).and_then(|v| v.iter().find(|v| v["id"] == model));
        // Модель уже убрана из каталога, но сессия на ней живёт: выбрать её заново нельзя, менять остальное можно.
        if listed.is_none() && pending.get("model").is_some() {
            let harness: String = row.try_get("harness")?;
            if harness != "opencode" {
                return Err(SettingsError::ModelUnknown);
            }
            let allowed = models.as_ref().is_none_or(|models| crate::opencode_catalog::model_allowed(models, &model));
            if !allowed {
                return Err(SettingsError::ModelNotInCatalog { model, machine: row.try_get("machine_id")? });
            }
        }
        if let Some(m) = listed && !m["efforts"].as_array().is_some_and(|v| v.iter().any(|v| v == &effort)) { return Err(SettingsError::EffortNotAllowed); }
        if needs_missing_sandbox(&row.try_get::<String, _>("harness")?, &permission, row.try_get::<Option<&str>, _>("sandbox_unavailable")?.unwrap_or_default()) { return Err(SettingsError::CodexSandboxUnavailable); }
        let modes: Option<Value> = row.try_get("permission_modes")?;
        if (pending.get("permission_mode").is_some() || !permission.is_empty()) && !modes.as_ref().and_then(Value::as_array).is_some_and(|v| v.iter().any(|v| v == &permission)) { return Err(SettingsError::PermissionModeUnknown); }
        let live = executions::live(conn, id).await?.is_some();
        if live && !row.try_get::<Option<bool>, _>("settings_midsession")?.unwrap_or(false) { return Err(SettingsError::MidsessionUnsupported); }
        // Глубину размышлений часть харнессов меняет только перезапуском (старые воркеры Claude Code).
        if live && effort_patched && effort != row.try_get::<String, _>("effort")? && !row.try_get::<Option<bool>, _>("settings_midsession_effort")?.unwrap_or(true) { return Err(SettingsError::MidsessionUnsupported); }
        crate::crunch::remember_conversation_effective_in_tx(&mut *conn, owner_id, id, chrono::Utc::now()).await?;
        sqlx::query("update conversations set pending_settings=$2,settings_rev=settings_rev+1 where id=$1").bind(id).bind(&pending).execute(&mut *conn).await?;
        // Ожидающая смена уже определяет следующую доставку: переход на модель без
        // подписки снимает лимитные удержания пары харнесса, и ввод со сменой уходит.
        let mut queue: crate::delivery::LockedQueue = sqlx::query_as("select * from queue_state where conversation_id=$1 for update").bind(id).fetch_one(&mut *conn).await?;
        crate::crunch::reconcile_exemption_in_tx(&mut *conn, id, &mut queue, correlation_id).await?;
        let view = detail(conn, owner_id, id).await?.ok_or(SettingsError::NotFound)?.settings;
        append(conn, Scope::Conversation { id }, "conversation_settings_changed", Some(id), serde_json::to_value(&view).map_err(|e| sqlx::Error::Encode(Box::new(e)))?, correlation_id).await?;
        Ok(view)
    })).await?.value)
}

pub async fn promote_settings_in_tx(
    conn: &mut PgConnection,
    accepted_command_id: Uuid,
    correlation_id: Uuid,
) -> Result<(), sqlx::Error> {
    apply_sent_settings(conn, accepted_command_id, correlation_id, None).await
}
pub async fn drop_rejected_settings_in_tx(
    conn: &mut PgConnection,
    rejected_command_id: Uuid,
    correlation_id: Uuid,
) -> Result<(), sqlx::Error> {
    drop_settings_rejected_for_in_tx(
        conn,
        rejected_command_id,
        SETTINGS_UNAVAILABLE,
        correlation_id,
    )
    .await
}

const SETTINGS_UNAVAILABLE: &str = "settings_unavailable";

/// Причины отказа воркера, вызванные самими настройками ввода.
pub const SETTINGS_REJECTION_REASONS: [&str; 11] = [
    SETTINGS_UNAVAILABLE,
    "effort_change_unsupported",
    "effort_change_failed",
    "permission_mode_needs_restart",
    "instructions_change_failed",
    "codex_home_failed",
    "codex_home_unusable",
    "go_profile_model_disallowed",
    "go_profile_model_switch_unsupported",
    "go_profile_model_not_in_catalog",
    "go_profile_effort_unsupported",
];

/// Отклонённые воркером настройки снимаются с ожидания, иначе каждый следующий ввод
/// повёз бы их снова и получил тот же отказ.
pub async fn drop_settings_rejected_for_in_tx(
    conn: &mut PgConnection,
    rejected_command_id: Uuid,
    reason: &str,
    correlation_id: Uuid,
) -> Result<(), sqlx::Error> {
    apply_sent_settings(conn, rejected_command_id, correlation_id, Some(reason)).await
}

async fn apply_sent_settings(
    conn: &mut PgConnection,
    command: Uuid,
    correlation: Uuid,
    rejected: Option<&str>,
) -> Result<(), sqlx::Error> {
    let promote = rejected.is_none();
    let Some((id, sent)): Option<(Uuid, Value)> = sqlx::query_as("select conversation_id,payload->'settings' from commands where id=$1 and payload ? 'settings'").bind(command).fetch_optional(&mut *conn).await? else { return Ok(()); };
    sqlx::query("select conversation_id from queue_state where conversation_id=$1 for update")
        .bind(id)
        .fetch_one(&mut *conn)
        .await?;
    let row = sqlx::query("select owner_id,model,effort,permission_mode,instruction_profile,instruction_preset_revision,pending_settings from conversations where id=$1 for no key update").bind(id).fetch_one(&mut *conn).await?;
    let owner: Uuid = row.try_get("owner_id")?;
    let mut pending: Value = row.try_get("pending_settings")?;
    let mut model: String = row.try_get("model")?;
    let mut effort: String = row.try_get("effort")?;
    let mut permission: String = row.try_get("permission_mode")?;
    let mut profile: String = row.try_get("instruction_profile")?;
    let mut revision: Option<i64> = row.try_get("instruction_preset_revision")?;
    // Отказ команде, ушедшей до потери песочницы, не снимает `read_only`: следующий ввод
    // подождёт, а не уйдёт в прежнем режиме.
    let keep_read_only = !promote && read_only_switch_blocked_in_tx(&mut *conn, id).await?;
    let mut sent_keys = Vec::new();
    for (key, effective) in [
        ("model", &mut model),
        ("effort", &mut effort),
        ("permission_mode", &mut permission),
    ] {
        if let Some(value) = sent.get(key).and_then(Value::as_str) {
            if keep_read_only && key == "permission_mode" && value == "read_only" {
                continue;
            }
            sent_keys.push(key);
            if promote {
                *effective = value.to_owned();
            }
            if pending.get(key).and_then(Value::as_str) == Some(value) {
                pending
                    .as_object_mut()
                    .expect("settings object")
                    .remove(key);
            }
        }
    }
    if let Some(sent_ref) = sent.get("instruction_profile").and_then(Value::as_str) {
        sent_keys.push("instruction_profile");
        if promote {
            profile = sent_ref.to_owned();
            // Закреплённую версию несут только пользовательские пресеты; у встроенных
            // («clean», «owner») снимок всегда с revision 0, в строке хранится NULL.
            revision = match PresetRef::parse(sent_ref) {
                Ok(PresetRef::Custom(_)) => sent
                    .get("instructions")
                    .and_then(|instructions| instructions.get("revision"))
                    .and_then(Value::as_i64),
                _ => None,
            };
        }
        if pending.get("instruction_profile").and_then(Value::as_str) == Some(sent_ref) {
            pending
                .as_object_mut()
                .expect("settings object")
                .remove("instruction_profile");
        }
    }
    crate::crunch::remember_conversation_effective_in_tx(&mut *conn, owner, id, chrono::Utc::now())
        .await?;
    sqlx::query("update conversations set model=$2,effort=$3,permission_mode=$4,instruction_profile=$6,instruction_preset_revision=$7,pending_settings=$5 where id=$1").bind(id).bind(model).bind(effort).bind(permission).bind(pending).bind(profile).bind(revision).execute(&mut *conn).await?;
    // Подтверждённая смена модели: переход на модель без подписки снимает лимитные
    // удержания пары харнесса под очередью, доставка получает сигнал.
    let mut queue: crate::delivery::LockedQueue =
        sqlx::query_as("select * from queue_state where conversation_id=$1 for update")
            .bind(id)
            .fetch_one(&mut *conn)
            .await?;
    crate::crunch::reconcile_exemption_in_tx(&mut *conn, id, &mut queue, correlation).await?;
    let view = detail(conn, owner, id)
        .await?
        .ok_or(sqlx::Error::RowNotFound)?
        .settings;
    let mut payload = serde_json::to_value(view).map_err(|e| sqlx::Error::Encode(Box::new(e)))?;
    // Без отброшенных ключей сообщать владельцу нечего: он увидит удержание очереди.
    if let Some(reason) = rejected.filter(|_| !sent_keys.is_empty()) {
        payload["rejected"] = json!({"keys":sent_keys,"reason":reason});
    }
    append(
        conn,
        Scope::Conversation { id },
        "conversation_settings_changed",
        Some(id),
        payload,
        correlation,
    )
    .await
}

/// Отбрасывает ожидающие настройки, которых нет в каталоге машины, и отдаёт оставшиеся с их
/// ревизией. Третье значение — среди них переключение в `read_only`, которое машина не
/// применит (`read_only_switch_blocked`): оно не отбрасывается, а вызывающий не выдаёт ввод.
/// Признак читается той же строкой, что и каталог: отчёт машины не вклинится между ними.
pub(crate) async fn revalidate_pending_in_tx(
    conn: &mut PgConnection,
    id: Uuid,
    correlation: Uuid,
) -> Result<(Value, i64, bool), sqlx::Error> {
    let row = sqlx::query("select c.owner_id,c.harness,c.model,c.effort,c.permission_mode,c.pending_settings,c.settings_rev,h.models,h.permission_modes,h.sandbox_unavailable from conversations c left join machine_harnesses h on h.machine_id=c.machine_id and h.harness=c.harness where c.id=$1 for no key update of c").bind(id).fetch_one(&mut *conn).await?;
    let mut pending: Value = row.try_get("pending_settings")?;
    let rev = row.try_get("settings_rev")?;
    if pending.as_object().is_none_or(|p| p.is_empty()) {
        return Ok((pending, rev, false));
    }
    let blocked = read_only_switch_blocked(
        &row.try_get::<String, _>("harness")?,
        &row.try_get::<String, _>("permission_mode")?,
        pending.get("permission_mode").and_then(Value::as_str),
        row.try_get::<Option<&str>, _>("sandbox_unavailable")?
            .unwrap_or_default(),
    );
    let owner: Uuid = row.try_get("owner_id")?;
    let effective_model: String = row.try_get("model")?;
    let effective_effort: String = row.try_get("effort")?;
    let models: Option<Value> = row.try_get("models")?;
    let modes: Option<Value> = row.try_get("permission_modes")?;
    let mut rejected = Vec::new();
    if let Some(model) = pending.get("model").and_then(Value::as_str)
        && !models
            .as_ref()
            .and_then(Value::as_array)
            .is_some_and(|v| v.iter().any(|m| m["id"] == model))
    {
        pending.as_object_mut().expect("settings").remove("model");
        rejected.push("model");
    }
    let model = pending
        .get("model")
        .and_then(Value::as_str)
        .unwrap_or(&effective_model);
    let effort = pending
        .get("effort")
        .and_then(Value::as_str)
        .unwrap_or(&effective_effort);
    if !models
        .as_ref()
        .and_then(Value::as_array)
        .and_then(|v| v.iter().find(|m| m["id"] == model))
        .and_then(|m| m["efforts"].as_array())
        .is_some_and(|v| v.iter().any(|e| e == effort))
    {
        let key = if pending.get("effort").is_some() {
            "effort"
        } else {
            "model"
        };
        if pending
            .as_object_mut()
            .expect("settings")
            .remove(key)
            .is_some()
        {
            rejected.push(key);
        }
    }
    if let Some(model) = pending.get("model").and_then(Value::as_str) {
        let effort = pending
            .get("effort")
            .and_then(Value::as_str)
            .unwrap_or(&effective_effort);
        if !models
            .as_ref()
            .and_then(Value::as_array)
            .and_then(|v| v.iter().find(|m| m["id"] == model))
            .and_then(|m| m["efforts"].as_array())
            .is_some_and(|v| v.iter().any(|e| e == effort))
        {
            pending.as_object_mut().expect("settings").remove("model");
            rejected.push("model");
        }
    }
    if let Some(mode) = pending.get("permission_mode").and_then(Value::as_str)
        && !blocked
        && !modes
            .as_ref()
            .and_then(Value::as_array)
            .is_some_and(|v| v.iter().any(|m| m == mode))
    {
        pending
            .as_object_mut()
            .expect("settings")
            .remove("permission_mode");
        rejected.push("permission_mode");
    }
    if let Some(profile) = pending.get("instruction_profile").and_then(Value::as_str) {
        let stale = match PresetRef::parse(profile) {
            Err(_) => true,
            Ok(PresetRef::Custom(_)) => {
                // Живой пресет с текстом текущей версии: иначе диспетчер не соберёт снимок.
                let alive: bool = sqlx::query_scalar(
                    "select exists(select 1 from instruction_presets p
                       join instruction_preset_revisions r on r.preset_id=p.id and r.revision=p.revision
                      where p.owner_id=$1 and p.id::text=$2 and p.purpose='instructions' and p.deleted_at is null)",
                )
                .bind(owner)
                .bind(profile)
                .fetch_one(&mut *conn)
                .await?;
                !alive
            }
            _ => false,
        };
        if stale {
            pending
                .as_object_mut()
                .expect("settings")
                .remove("instruction_profile");
            rejected.push("instruction_profile");
        }
    }
    let model = pending
        .get("model")
        .and_then(Value::as_str)
        .unwrap_or(&effective_model);
    let effort = pending
        .get("effort")
        .and_then(Value::as_str)
        .unwrap_or(&effective_effort);
    let effective_permission: String = row.try_get("permission_mode")?;
    let permission = pending
        .get("permission_mode")
        .and_then(Value::as_str)
        .unwrap_or(&effective_permission);
    let valid_model = models
        .as_ref()
        .and_then(Value::as_array)
        .and_then(|v| v.iter().find(|m| m["id"] == model))
        .and_then(|m| m["efforts"].as_array())
        .is_some_and(|v| v.iter().any(|e| e == effort));
    let valid_permission = blocked
        || permission.is_empty()
        || modes
            .as_ref()
            .and_then(Value::as_array)
            .is_some_and(|v| v.iter().any(|m| m == permission));
    if !valid_model || !valid_permission {
        for key in ["model", "effort", "permission_mode"] {
            if blocked && key == "permission_mode" {
                continue;
            }
            if pending
                .as_object_mut()
                .expect("settings")
                .remove(key)
                .is_some()
            {
                rejected.push(key);
            }
        }
    }
    if !rejected.is_empty() {
        reject_pending_in_tx(conn, owner, id, &pending, &rejected, correlation).await?;
    }
    Ok((pending, rev, blocked))
}

/// Записывает очищенные ожидающие настройки и сообщает, какие ключи отброшены.
pub(crate) async fn reject_pending_in_tx(
    conn: &mut PgConnection,
    owner: Uuid,
    id: Uuid,
    pending: &Value,
    rejected: &[&str],
    correlation: Uuid,
) -> Result<(), sqlx::Error> {
    sqlx::query("update conversations set pending_settings=$2 where id=$1")
        .bind(id)
        .bind(pending)
        .execute(&mut *conn)
        .await?;
    let view = detail(conn, owner, id)
        .await?
        .ok_or(sqlx::Error::RowNotFound)?
        .settings;
    let mut payload = serde_json::to_value(view).map_err(|e| sqlx::Error::Encode(Box::new(e)))?;
    payload["rejected"] = json!({"keys":rejected,"reason":"settings_unavailable"});
    append(
        conn,
        Scope::Conversation { id },
        "conversation_settings_changed",
        Some(id),
        payload,
        correlation,
    )
    .await
}

/// Новое исполнение стартует с ожидающими значениями, поэтому первому вводу нечего менять.
/// Пресет остаётся ждать ввод: снимок и смену инструкций несёт диспетчер.
pub(crate) async fn promote_pending_for_launch_in_tx(
    conn: &mut PgConnection,
    id: Uuid,
    correlation: Uuid,
) -> Result<(), sqlx::Error> {
    let (pending, _, _) = revalidate_pending_in_tx(conn, id, correlation).await?;
    let value = |key: &str| pending.get(key).and_then(Value::as_str);
    let (model, effort, permission) = (value("model"), value("effort"), value("permission_mode"));
    if model.is_none() && effort.is_none() && permission.is_none() {
        return Ok(());
    }
    let owner: Uuid = sqlx::query_scalar("update conversations set model=coalesce($2,model),effort=coalesce($3,effort),permission_mode=coalesce($4,permission_mode),pending_settings=pending_settings-'{model,effort,permission_mode}'::text[] where id=$1 returning owner_id").bind(id).bind(model).bind(effort).bind(permission).fetch_one(&mut *conn).await?;
    publish_settings_in_tx(conn, owner, id, correlation).await
}

/// Закрепляет версию пресета, выбранную при запуске сессии.
pub(crate) async fn pin_preset_revision_in_tx(
    conn: &mut PgConnection,
    id: Uuid,
    revision: Option<i64>,
    correlation: Uuid,
) -> Result<(), sqlx::Error> {
    let owner: Uuid = sqlx::query_scalar(
        "update conversations set instruction_preset_revision=$2 where id=$1 returning owner_id",
    )
    .bind(id)
    .bind(revision)
    .fetch_one(&mut *conn)
    .await?;
    publish_settings_in_tx(conn, owner, id, correlation).await
}

async fn publish_settings_in_tx(
    conn: &mut PgConnection,
    owner: Uuid,
    id: Uuid,
    correlation: Uuid,
) -> Result<(), sqlx::Error> {
    let view = detail(conn, owner, id)
        .await?
        .ok_or(sqlx::Error::RowNotFound)?
        .settings;
    append(
        conn,
        Scope::Conversation { id },
        "conversation_settings_changed",
        Some(id),
        serde_json::to_value(view).map_err(|e| sqlx::Error::Encode(Box::new(e)))?,
        correlation,
    )
    .await
}

#[derive(Clone)]
pub struct SubmitMessage {
    pub owner_id: Uuid,
    pub conversation_id: Uuid,
    pub key: String,
    pub content: Vec<crate::delivery::ContentBlock>,
    pub attachment_ids: Vec<Uuid>,
    pub retry_of: Option<Uuid>,
    pub received_at: DateTime<Utc>,
}

pub async fn submit_message(
    pool: &PgPool,
    req: SubmitMessage,
    correlation_id: Uuid,
) -> Result<crate::delivery::SubmittedInput, crate::delivery::SubmitError> {
    submit_message_with_device(pool, req, correlation_id, None).await
}

/// Ввод из композера удаляет общий черновик в той же транзакции, что и приём.
/// `device_id` уходит в событие, чтобы отправившее устройство не применило свой же
/// очищающий `draft_changed` к тексту, набранному после нажатия.
pub async fn submit_message_with_device(
    pool: &PgPool,
    req: SubmitMessage,
    correlation_id: Uuid,
    device_id: Option<String>,
) -> Result<crate::delivery::SubmittedInput, crate::delivery::SubmitError> {
    // Гонка за ключ: первая попытка фиксирует или откатывает, вторая идёт в новой транзакции.
    let retry = req.clone();
    let retry_device = device_id.clone();
    match crate::db::in_tx(pool, move |conn| {
        Box::pin(async move {
            submit_message_in_tx_with_device(conn, &req, correlation_id, device_id.as_deref()).await
        })
    })
    .await
    {
        Ok(value) => Ok(value),
        Err(crate::delivery::SubmitError::KeyRaceLost) => {
            crate::db::in_tx(pool, move |conn| {
                Box::pin(async move {
                    submit_message_in_tx_with_device(
                        conn,
                        &retry,
                        correlation_id,
                        retry_device.as_deref(),
                    )
                    .await
                })
            })
            .await
        }
        Err(error) => Err(error),
    }
}

pub async fn submit_message_in_tx(
    conn: &mut PgConnection,
    req: &SubmitMessage,
    correlation_id: Uuid,
) -> Result<crate::delivery::SubmittedInput, crate::delivery::SubmitError> {
    submit_without_draft_in_tx(
        conn,
        req,
        correlation_id,
        crate::delivery::submit::Author::Other,
    )
    .await
}

/// Отложенное сообщение: владелец написал его сам, хаб только отправил в назначенный час.
pub(crate) async fn submit_delayed_message_in_tx(
    conn: &mut PgConnection,
    req: &SubmitMessage,
    correlation_id: Uuid,
) -> Result<crate::delivery::SubmittedInput, crate::delivery::SubmitError> {
    submit_without_draft_in_tx(
        conn,
        req,
        correlation_id,
        crate::delivery::submit::Author::Owner,
    )
    .await
}

async fn submit_without_draft_in_tx(
    conn: &mut PgConnection,
    req: &SubmitMessage,
    correlation_id: Uuid,
    author: crate::delivery::submit::Author,
) -> Result<crate::delivery::SubmittedInput, crate::delivery::SubmitError> {
    ensure_owned_in_tx(conn, req).await?;
    crate::delivery::submit::submit_scheduled_message_input_in_tx(
        conn,
        &crate::delivery::SubmitInput {
            owner_id: req.owner_id,
            conversation_id: req.conversation_id,
            idempotency_key: req.key.clone(),
            content: req.content.clone(),
            received_at: req.received_at,
            correlation_id,
            origin: None,
        },
        &req.attachment_ids,
        req.retry_of,
        author,
    )
    .await
}

async fn submit_message_in_tx_with_device(
    conn: &mut PgConnection,
    req: &SubmitMessage,
    correlation_id: Uuid,
    draft_device: Option<&str>,
) -> Result<crate::delivery::SubmittedInput, crate::delivery::SubmitError> {
    ensure_owned_in_tx(conn, req).await?;
    // Вопрос в боковой чат поднимает копию в этой же транзакции: строка провайдера, которую
    // берёт старт, идёт раньше очереди.
    let side: bool = sqlx::query_scalar(
        "select exists(select 1 from conversations where id=$1 and side_of is not null)",
    )
    .bind(req.conversation_id)
    .fetch_one(&mut *conn)
    .await?;
    if side {
        crate::executions::share_provider_in_tx(conn, req.owner_id, req.conversation_id).await?;
    }
    let submitted = crate::delivery::submit::submit_message_input_in_tx(
        conn,
        &crate::delivery::SubmitInput {
            owner_id: req.owner_id,
            conversation_id: req.conversation_id,
            idempotency_key: req.key.clone(),
            content: req.content.clone(),
            received_at: req.received_at,
            correlation_id,
            origin: None,
        },
        &req.attachment_ids,
        req.retry_of,
        draft_device,
    )
    .await?;
    // Сообщение владельца возвращает отложенную сессию раньше срока.
    sqlx::query(
        "update conversations set snoozed_until=null where id=$1 and snoozed_until is not null",
    )
    .bind(req.conversation_id)
    .execute(&mut *conn)
    .await?;
    // Вопрос владельца сам поднимает боковой чат: копия форкается заново и отвечает.
    crate::side::start_for_input_in_tx(conn, req.owner_id, req.conversation_id, correlation_id)
        .await
        .map_err(|error| match error {
            crate::side::SideError::Db(error) => crate::delivery::SubmitError::Db(error),
            crate::side::SideError::CodexSandboxUnavailable => {
                crate::delivery::SubmitError::CodexSandboxUnavailable
            }
            _ => crate::delivery::SubmitError::ConversationNotFound,
        })?;
    Ok(submitted)
}

async fn ensure_owned_in_tx(
    conn: &mut PgConnection,
    req: &SubmitMessage,
) -> Result<(), crate::delivery::SubmitError> {
    let harness: Option<String> = sqlx::query_scalar(
        "select harness from conversations
          where id=$1 and owner_id=$2 and trashed_at is null",
    )
    .bind(req.conversation_id)
    .bind(req.owner_id)
    .fetch_optional(&mut *conn)
    .await?;
    match harness {
        None => Err(crate::delivery::SubmitError::ConversationNotFound),
        Some(harness) if harness == crate::session_tools::cloud_propose::SYSTEM_HARNESS => {
            Err(crate::delivery::SubmitError::SystemConversation)
        }
        Some(_) => Ok(()),
    }
}

pub(crate) async fn auto_title_in_tx(
    conn: &mut PgConnection,
    owner: Uuid,
    id: Uuid,
    content: &[crate::delivery::ContentBlock],
) -> Result<bool, sqlx::Error> {
    let text = content
        .iter()
        .flat_map(|b| match b {
            crate::delivery::ContentBlock::Text { text } => text.split_whitespace(),
            crate::delivery::ContentBlock::Attachment { .. } => "".split_whitespace(),
        })
        .collect::<Vec<_>>()
        .join(" ");
    let mut title: String = text.chars().take(60).collect();
    let cut = text.chars().nth(60).is_some();
    if text.chars().nth(60).is_some_and(|c| !c.is_whitespace())
        && let Some(i) = title.rfind(char::is_whitespace)
    {
        title.truncate(i);
    }
    let title = if title.trim().is_empty() {
        "Новая сессия".to_owned()
    } else if cut {
        format!("{}…", title.trim())
    } else {
        title.trim().to_owned()
    };
    Ok(sqlx::query("update conversations set title=$3,updated_at=clock_timestamp() where id=$1 and owner_id=$2 and title_source='auto'").bind(id).bind(owner).bind(&title).execute(conn).await?.rows_affected() == 1)
}
