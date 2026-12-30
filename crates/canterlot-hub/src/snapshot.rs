pub use crate::http::limits::ProviderView as ProviderLimits;
use crate::http::machines::MachineView;
use crate::{
    conversations::{self, ConversationDetail, Counts, ListItem},
    events::{self, Scope},
    groups::{self, Group},
    history::{self, HistoryCursor, HistoryPage, InputView},
    model::{HoldView, PauseReason, RunSlot, RunSlotView},
    presets::PresetSummary,
    scheduler::{self, ScheduledMessage},
    session::Registry,
};
use serde::{Deserialize, Serialize};
use sqlx::{PgPool, Postgres, Row, Transaction};
use utoipa::ToSchema;
use uuid::Uuid;

#[derive(Serialize, ToSchema)]
pub struct Snapshot<T> {
    pub scope: String,
    pub cursor: String,
    pub data: T,
}
#[derive(Serialize, ToSchema)]
pub struct ListSnapshot {
    pub items: Vec<ListItem>,
    pub truncated: bool,
    pub counts: Counts,
    pub groups: Vec<Group>,
    pub presets: Vec<PresetSummary>,
    pub limits: Vec<ProviderLimits>,
    /// Задачи досок плана корневых оркестраторов вне архива и корзины; готовые и
    /// отменённые — за 7 дней, не больше 50 оркестраторов. Снимок заменяет набор целиком.
    pub plan_tasks: Vec<crate::session_tools::plan::PlanTask>,
    /// Открытые карточки облачных окон из служебного разговора: приходят через requests,
    /// хотя сам разговор не чат и в списке сессий не показан.
    pub cloud_cards: Vec<RequestView>,
}
#[derive(Serialize, ToSchema)]
pub struct ConversationSnapshot {
    pub detail: ConversationDetail,
    pub queue: QueueView,
    pub history: HistoryPage,
    /// Общий черновик поля ввода; `None` — черновика нет.
    pub draft: Option<crate::drafts::DraftView>,
    /// Подсказка следующего сообщения Claude Code для пустого поля ввода; `None` — подсказки нет.
    pub prompt_suggestion: Option<crate::prompt_suggestions::PromptSuggestionView>,
    /// Текущая цель разговора; `None` — цели нет.
    pub goal: Option<crate::goals::GoalView>,
    pub scheduled: Vec<ScheduledMessage>,
    /// Незавершённые запросы по времени создания: открытые, с сохранённым и с передаваемым агенту решением.
    pub open_requests: Vec<RequestView>,
    /// Списки задач агента по дорожкам, основной агент первым.
    pub todos: Vec<crate::todos::TodoListView>,
    pub background: Vec<crate::background_tasks::BackgroundTaskView>,
    /// Незавершённые задачи на месте этого разговора: короткая сводка для шапки чата.
    pub jobs: crate::inplace_jobs::SessionJobsView,
    /// Последний известный расход контекста; `None` — данных нет, индикатор скрыт.
    pub context: Option<crate::compactions::ContextSnapshot>,
    /// Взведённые и недавние завершившиеся будильники разговора.
    pub alarms: Vec<crate::session_tools::alarms::AlarmView>,
    /// Очередь запусков этого разговора: ожидающие и недавно завершённые.
    pub spawn_queue: Vec<crate::session_tools::spawn_queue::QueueItemView>,
    /// Правило автопинка этой сессии и последние события толчков.
    pub nudge: Option<crate::session_tools::nudge::NudgeRuleView>,
    pub nudge_events: Vec<crate::session_tools::nudge::NudgeEventView>,
    /// Ожидающее автоматическое продолжение после временной ошибки API.
    pub continuation: Option<crate::session_tools::continuations::ContinuationView>,
    /// Открытые карточки рутин: отчёт собирается, готов или не собран. Не ввод и не блок ленты.
    pub routine_reports: Vec<crate::routines::RoutineReportView>,
}

pub type ConversationSnapshotView = ConversationSnapshot;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct RequestView {
    pub id: Uuid,
    pub conversation_id: Uuid,
    pub execution_id: Uuid,
    pub generation: i64,
    pub kind: String,
    pub native_request_id: String,
    pub state: String,
    pub request_payload: serde_json::Value,
    pub decision_payload: Option<serde_json::Value>,
    pub winner_decision_id: Option<Uuid>,
    pub created_at: String,
    pub updated_at: String,
}

impl From<crate::requests::RequestRow> for RequestView {
    fn from(row: crate::requests::RequestRow) -> Self {
        Self {
            id: row.id,
            conversation_id: row.conversation_id,
            execution_id: row.execution_id,
            generation: row.generation,
            kind: row.kind.as_str().to_string(),
            native_request_id: row.native_request_id,
            state: row.state.as_str().to_string(),
            request_payload: row.request_payload,
            decision_payload: row.decision_payload,
            winner_decision_id: row.winner_decision_id,
            created_at: crate::conversations::time(row.created_at),
            updated_at: crate::conversations::time(row.updated_at),
        }
    }
}
#[derive(Serialize, ToSchema)]
#[schema(as = SnapshotQueueView)]
pub struct QueueView {
    pub queued: Vec<InputView>,
    pub pause_reasons: Vec<PauseReason>,
    /// Причины, требующие ручного продолжения Pi. У старых снимков поле отсутствует.
    #[schema(required = false)]
    pub manual_pi_pauses: Vec<crate::quota_lifecycle::ManualPiPauseView>,
    pub hold_reasons: Vec<HoldView>,
    /// Ревизия пауз по лимиту для действия «Продолжить при сбросе».
    #[schema(required = false, pattern = "^[0-9]+$")]
    pub auto_resume_arm_revision: String,
    /// Ревизия удержаний по исчерпанной квоте для действия «Не продолжать».
    #[schema(required = false, pattern = "^[0-9]+$")]
    pub auto_resume_cancel_revision: String,
    pub run_slot: RunSlotView,
}
#[derive(Serialize, ToSchema)]
pub struct MachinesSnapshot {
    pub items: Vec<MachineView>,
}

pub async fn begin(pool: &PgPool) -> Result<Transaction<'static, Postgres>, sqlx::Error> {
    let mut tx = crate::db::begin(pool).await?;
    sqlx::query("set transaction isolation level repeatable read read only")
        .execute(&mut *tx)
        .await?;
    Ok(tx)
}
pub async fn conversations(
    pool: &PgPool,
    owner_id: Uuid,
) -> Result<Snapshot<ListSnapshot>, sqlx::Error> {
    conversations_with_limits(pool, owner_id, &Default::default()).await
}

pub(crate) async fn conversations_with_limits(
    pool: &PgPool,
    owner_id: Uuid,
    limits: &crate::config::LimitsConfig,
) -> Result<Snapshot<ListSnapshot>, sqlx::Error> {
    let limits = limits.clone();
    crate::db::in_tx(pool, move |conn| {
        Box::pin(async move {
            sqlx::query("set transaction isolation level repeatable read read only")
                .execute(&mut *conn)
                .await?;
            let scope = Scope::Conversations { owner_id };
            let cursor = events::boundary(&mut *conn, &scope).await?.to_string();
            let mut items = conversations::snapshot_items(&mut *conn, owner_id).await?;
            let truncated = items.len() > 500;
            items.truncate(500);
            let data = ListSnapshot {
                items,
                truncated,
                counts: conversations::counts(&mut *conn, owner_id).await?,
                groups: groups::list(&mut *conn, owner_id).await?,
                presets: crate::presets::list(&mut *conn, owner_id).await?,
                limits: crate::limits::shown_with_readings(
                    &mut *conn,
                    owner_id,
                    None,
                    None,
                    chrono::Utc::now(),
                    &limits,
                )
                .await?
                .into_iter()
                .map(ProviderLimits::from)
                .collect(),
                plan_tasks: crate::session_tools::plan::snapshot_views(&mut *conn, owner_id)
                    .await?,
                cloud_cards: sqlx::query_as::<_, crate::requests::RequestRow>(
                    "select r.* from requests r join conversations c on c.id = r.conversation_id
                      where c.owner_id = $1 and r.kind = 'cloud_window'
                        and r.state in ('open', 'decision_saved')
                      order by r.created_at asc, r.id asc",
                )
                .bind(owner_id)
                .fetch_all(&mut *conn)
                .await?
                .into_iter()
                .map(RequestView::from)
                .collect(),
            };
            Ok(Snapshot {
                scope: events::wire_scope(&scope),
                cursor,
                data,
            })
        })
    })
    .await
}
pub async fn conversation(
    pool: &PgPool,
    owner_id: Uuid,
    id: Uuid,
    history_limit: i64,
) -> Result<Option<Snapshot<ConversationSnapshot>>, sqlx::Error> {
    conversation_with_registry(pool, owner_id, id, history_limit, None).await
}
pub async fn conversation_with_registry(
    pool: &PgPool,
    owner_id: Uuid,
    id: Uuid,
    history_limit: i64,
    registry: Option<&Registry>,
) -> Result<Option<Snapshot<ConversationSnapshot>>, sqlx::Error> {
    let registry = registry.cloned();
    crate::db::in_tx(pool, move |conn| {
        Box::pin(async move {
    sqlx::query("set transaction isolation level repeatable read read only")
        .execute(&mut *conn)
        .await?;
    let scope = Scope::Conversation { id };
    let cursor = events::boundary(&mut *conn, &scope).await?.to_string();
    let Some(detail) = conversations::detail(&mut *conn, owner_id, id).await? else {
        return Ok(None);
    };
    let row = sqlx::query("select * from queue_state where conversation_id=$1")
        .bind(id)
        .fetch_one(&mut *conn)
        .await?;
    let queued=sqlx::query("select * from inputs where conversation_id=$1 and feed_seq is null and state in ('queued','dispatched','on_machine') order by input_seq limit 100").bind(id).fetch_all(&mut *conn).await?.into_iter().map(history::input_view).collect::<Result<Vec<_>,_>>()?;
    let pauses: sqlx::types::Json<Vec<PauseReason>> = row.try_get("pause_reasons")?;
    let manual_pi_pauses = crate::quota_lifecycle::manual_pi_pause_views_in_tx(&mut *conn, id, &pauses.0).await?;
    let run_slot = RunSlot::from_columns(
        row.try_get("run_slot")?,
        row.try_get("run_slot_input_id")?,
        row.try_get("run_slot_attempt")?,
    )
    .map_err(|_| sqlx::Error::Protocol("invalid run slot".into()))?;
    let run_slot = crate::delivery::run_slot_view(&mut *conn, &run_slot).await?;
    let mut holds = detail.holds.clone();
    let machine = detail.attributes.machine.id;
    if !queued.is_empty()
        && detail.execution.is_some()
        && !registry.as_ref().is_some_and(|r| r.is_reconciled(machine))
    {
        holds.push(HoldView::MachineNotReconciled);
    }
    let live = registry
        .as_ref()
        .filter(|r| r.session_info(machine).is_some());
    let held = match live {
        Some(r) if !r.has_capability(machine, "pilot_v1") => {
            conversations::capability_hold_input(&mut *conn, id).await?
        }
        Some(r) if !r.has_capability(machine, crate::session::CAPABILITY_INSTRUCTIONS_V1) => {
            conversations::instructions_hold_input(&mut *conn, id).await?
        }
        _ => None,
    };
    if let Some(input_id) = held
        && !holds
            .iter()
            .any(|h| matches!(h, HoldView::CapabilityMissing { .. }))
    {
        holds.push(HoldView::CapabilityMissing { input_id });
    }
    let history = history::page(&mut *conn, owner_id, id, HistoryCursor::Tail, history_limit)
        .await?
        .ok_or(sqlx::Error::RowNotFound)?;
    let draft = crate::drafts::in_snapshot(&mut *conn, id).await?;
    let prompt_suggestion = crate::prompt_suggestions::in_snapshot(&mut *conn, id).await?;
    let goal = crate::goals::in_snapshot(&mut *conn, id).await?;
    let scheduled = scheduler::list_messages(&mut *conn, owner_id, id).await?;
    let open_requests_rows: Vec<crate::requests::RequestRow> = sqlx::query_as(
        "select r.* from requests r join executions e on e.id = r.execution_id
         where r.conversation_id = $1 and r.state in ('open', 'decision_saved', 'decision_transmitting')
           and (e.state not in ('stopped', 'failed', 'owner_lost') or r.kind in ('settings_change', 'cloud_window', 'release_change'))
         order by r.created_at asc, r.id asc",
    )
    .bind(id)
    .fetch_all(&mut *conn)
    .await?;
    let open_requests = open_requests_rows
        .into_iter()
        .map(RequestView::from)
        .collect();
    let todos = crate::todos::list(&mut *conn, id).await?;
    let background = crate::background_tasks::list(&mut *conn, id).await?;
    let jobs = crate::inplace_jobs::session_jobs(&mut *conn, owner_id, id).await?;
    let context = crate::compactions::latest_context(&mut *conn, id).await?;
    let alarm_rows = crate::session_tools::alarms::snapshot_rows(&mut *conn, id).await?;
    let nudge = crate::session_tools::nudge::snapshot_rule(&mut *conn, id).await?;
    let nudge_events = crate::session_tools::nudge::snapshot_events(&mut *conn, id, 5).await?;
    let continuation = crate::session_tools::continuations::snapshot_in_tx(&mut *conn, id).await?;
    let spawn_queue = crate::session_tools::spawn_queue::snapshot_views(&mut *conn, id).await?;
    let routine_reports = crate::routines::open_for_conversation(&mut *conn, id).await?;
    let data = ConversationSnapshot {
        detail,
        queue: QueueView {
            queued,
            pause_reasons: pauses.0,
            manual_pi_pauses,
            hold_reasons: holds,
            auto_resume_arm_revision: row.try_get::<i64, _>("auto_resume_arm_revision")?.to_string(),
            auto_resume_cancel_revision: row.try_get::<i64, _>("auto_resume_cancel_revision")?.to_string(),
            run_slot,
        },
        history,
        draft,
        prompt_suggestion,
        goal,
        scheduled,
        open_requests,
        todos,
        background,
        jobs,
        context,
        alarms: crate::session_tools::alarms::snapshot_views(&alarm_rows),
        spawn_queue,
        nudge,
        nudge_events,
        continuation,
        routine_reports,
    };
    Ok(Some(Snapshot {
        scope: events::wire_scope(&scope),
        cursor,
        data,
    }))
        })
    })
    .await
}
pub async fn machines(
    pool: &PgPool,
    owner_id: Uuid,
) -> Result<Snapshot<MachinesSnapshot>, sqlx::Error> {
    machines_with_config(pool, owner_id, &Default::default(), None).await
}
/// Живой реестр сообщает возраст heartbeat, возможности и доступность раннеров.
pub async fn machines_with_config(
    pool: &PgPool,
    owner_id: Uuid,
    config: &crate::config::MachinesConfig,
    registry: Option<&Registry>,
) -> Result<Snapshot<MachinesSnapshot>, sqlx::Error> {
    let config = config.clone();
    let registry = registry.cloned();
    crate::db::in_tx(pool, move |conn| {
        Box::pin(async move {
            sqlx::query("set transaction isolation level repeatable read read only")
                .execute(&mut *conn)
                .await?;
            let scope = Scope::Machines { owner_id };
            let cursor = events::boundary(&mut *conn, &scope).await?.to_string();
            let ids: Vec<Uuid> =
                sqlx::query_scalar("select id from machines where owner_id=$1 order by name,id")
                    .bind(owner_id)
                    .fetch_all(&mut *conn)
                    .await?;
            let mut items = Vec::with_capacity(ids.len());
            for id in ids {
                items.push(
                    crate::http::machines::load_stored(
                        &mut *conn,
                        &config,
                        registry.as_ref(),
                        owner_id,
                        id,
                    )
                    .await?,
                );
            }
            Ok(Snapshot {
                scope: events::wire_scope(&scope),
                cursor,
                data: MachinesSnapshot { items },
            })
        })
    })
    .await
}
