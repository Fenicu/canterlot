use std::{
    collections::{HashMap, HashSet},
    fmt,
    time::Duration,
};

use chrono::{DateTime, SecondsFormat, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sqlx::{PgConnection, PgPool, Row, types::Json};
use tokio::{
    sync::{broadcast, watch},
    time::Instant,
};
use uuid::Uuid;

use crate::{
    bus::{self, EventBus, Notice},
    config::{ActivityConfig, MachinesConfig},
    events::{self, NewEvent, Scope},
    model::{CompactionProgress, ExecutionState, HoldReason, HoldView, PauseReason, RunSlot},
    session_tools::{
        settle::{SettleConfig, SettleFacts},
        subs,
    },
};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum ActivityState {
    Idle,
    Working,
    WaitingForUser,
    Stalled,
    QuotaPaused,
    Failed,
    Stopped,
}

impl ActivityState {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Idle => "idle",
            Self::Working => "working",
            Self::WaitingForUser => "waiting_for_user",
            Self::Stalled => "stalled",
            Self::QuotaPaused => "quota_paused",
            Self::Failed => "failed",
            Self::Stopped => "stopped",
        }
    }
}

/// Повтор запроса к модели, который сейчас идёт в фазе генерации. Нулевые значения
/// воркера («нет» для статуса, потолка и ожидания) здесь пустые.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
pub struct RetryEvidence {
    pub attempt: u32,
    #[serde(default)]
    pub max_retries: Option<u32>,
    /// Через сколько после начала фазы начнётся следующая попытка.
    pub delay_ms: u64,
    #[serde(default)]
    pub http_status: Option<u32>,
    /// Одна из `canterlot_proto::RETRY_CATEGORIES`.
    pub category: String,
    /// Сколько попытка ждала ответа, когда заголовков не было вовсе.
    #[serde(default)]
    pub no_response_waited_ms: Option<u64>,
}

impl RetryEvidence {
    pub fn from_proto(info: &canterlot_proto::worker::v1::RetryInfo) -> Self {
        Self {
            attempt: info.attempt,
            max_retries: (info.max_retries > 0).then_some(info.max_retries),
            delay_ms: info.delay_ms,
            http_status: (info.http_status > 0).then_some(info.http_status),
            category: canterlot_proto::retry_category(&info.category).to_owned(),
            no_response_waited_ms: (info.no_response_waited_ms > 0)
                .then_some(info.no_response_waited_ms),
        }
    }
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Evidence {
    Idle {
        #[serde(with = "optional_time")]
        last_turn_at: Option<DateTime<Utc>>,
        background_work: Option<u32>,
        /// Жив ли процесс CLI, пока сессия ждёт сообщения: `false` — исполнения нет или
        /// процесс умер, `true` — свежая телеметрия машины видит его живым. Без телеметрии
        /// (старый воркер, устаревшие метрики) поле не пишется: клиент судит по-старому.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        process_alive: Option<bool>,
    },
    Working {
        phase: String,
        tool_name: Option<String>,
        summary: Option<String>,
        /// Идёт повтор запроса к модели; старые клиенты берут `summary`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        retry: Option<RetryEvidence>,
        #[serde(with = "optional_time")]
        phase_since: Option<DateTime<Utc>>,
        /// Процесс исполнения ждёт очереди тяжёлых задач машины.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        lease_wait: Option<crate::leases::LeaseWait>,
    },
    WaitingForUser {
        phase: String,
        question: Option<String>,
    },
    Stalled {
        #[serde(with = "time")]
        last_event_at: DateTime<Utc>,
        phase: String,
        process_alive: Option<bool>,
        cpu_busy: Option<bool>,
        link: String,
        /// Зависание в генерации: живой процесс, пустое дерево, холостой CPU и долгое
        /// молчание. Старым клиентам поле не пишется, они читают ordinary `stalled`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        hung: Option<bool>,
    },
    QuotaPaused {
        reason: String,
        provider: Option<String>,
        window: Option<String>,
        #[serde(with = "optional_time")]
        until: Option<DateTime<Utc>>,
        /// Не пусто: исчерпан бесплатный лимит провайдера моделей, а не окно подписки; модель, упёршаяся в него.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        model: Option<String>,
    },
    Failed {
        reason: String,
    },
    Stopped {
        outcome: String,
    },
}

impl fmt::Debug for Evidence {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let kind = match self {
            Self::Idle { .. } => "idle",
            Self::Working { .. } => "working",
            Self::WaitingForUser { .. } => "waiting_for_user",
            Self::Stalled { .. } => "stalled",
            Self::QuotaPaused { .. } => "quota_paused",
            Self::Failed { .. } => "failed",
            Self::Stopped { .. } => "stopped",
        };
        f.debug_struct("Evidence")
            .field("kind", &kind)
            .finish_non_exhaustive()
    }
}

impl Evidence {
    /// Признак «завис в генерации» у свидетельства `stalled`.
    pub fn hung_flag(&self) -> Option<bool> {
        match self {
            Self::Stalled { hung, .. } => *hung,
            _ => None,
        }
    }
}

pub struct Activity {
    pub state: ActivityState,
    pub evidence: Evidence,
}
#[derive(Clone, Copy)]
pub struct Thresholds {
    pub stalled_generating: Duration,
    pub stalled_tool: Duration,
    pub hung_generating: Duration,
    pub hung_rescue: crate::config::HungRescue,
    pub idle_quiet: Duration,
    pub idle_background_max: Duration,
}
impl From<&ActivityConfig> for Thresholds {
    fn from(c: &ActivityConfig) -> Self {
        Self {
            stalled_generating: c.stalled_generating,
            stalled_tool: c.stalled_tool,
            hung_generating: c.hung_generating,
            hung_rescue: c.effective_hung_rescue(),
            idle_quiet: c.idle_quiet,
            idle_background_max: c.idle_background_max,
        }
    }
}
#[derive(Clone)]
pub struct ExecutionFacts {
    pub state: ExecutionState,
    pub outcome: Option<String>,
    pub phase: String,
    pub phase_at: Option<DateTime<Utc>>,
    pub tool_name: Option<String>,
    pub summary: Option<String>,
    pub retry: Option<RetryEvidence>,
}
/// Причина `failed`, из которой воркер ещё может вернуть исполнение.
pub const OWNER_LOST: &str = "owner_lost";

#[derive(Clone, Debug)]
pub struct QueueFacts {
    pub slot: RunSlot,
    pub queued: u32,
    pub pause_reasons: Vec<PauseReason>,
    pub hold_reasons: Vec<HoldReason>,
}
#[derive(Clone, Copy, Debug)]
pub struct ProcessFacts {
    pub alive: bool,
    pub cpu_permille: u32,
    /// Живые потомки CLI без зомби; у старого воркера поля нет.
    pub descendants: Option<u32>,
}
/// Свидетельства для verdict «завис в генерации», которых нет в обычных признаках сессии.
#[derive(Clone, Debug, Default)]
pub struct HangFacts {
    /// `command_id` ввода, который идёт в слоте `running`: устойчивое имя хода.
    /// Хода без слота (CLI начал его сам) имени не имеет и под verdict не попадает.
    pub turn_id: Option<Uuid>,
    /// Последняя подтверждённая хабом запись журнала сессии: охранный interrupt
    /// несёт её воркеру, и тот отказывает, если после неё был прогресс.
    pub progress_checkpoint: u64,
    /// Выборка метрик, по которой читаются `ProcessFacts`.
    pub sample: Option<SampleFacts>,
    pub execution_id: Option<Uuid>,
    /// Когда создано исполнение: выборки до этого момента ему не принадлежат.
    pub execution_created_at: Option<DateTime<Utc>>,
    /// С какого момента связь с машиной доступна (смена доступности, в том числе
    /// после переподключения воркера).
    pub link_since: Option<DateTime<Utc>>,
    /// Окно наблюдения после старта хаба, переподключения или старта исполнения
    /// собрало не меньше двух подряд идущих доказательных выборок CPU того же CLI.
    pub window_ready: bool,
    /// В базе уже лежит выборка новее `now` этого пересчёта: он взял часы до ожидания
    /// блокировки очереди и её не видит. Это отсутствие данных у пересчёта, а не
    /// доказательство, и окно наблюдения он не меняет.
    pub sample_ahead: bool,
}

/// Одна выборка метрик машины для исполнения.
#[derive(Clone, Copy, Debug)]
pub struct SampleFacts {
    pub observed_at: DateTime<Utc>,
    /// У CLI был прошлый замер CPU: без него ноль ничего не доказывает.
    /// `None` — воркер старой версии.
    pub cpu_valid: Option<bool>,
    pub cli_alive: Option<bool>,
}

/// Сколько доказательных выборок подряд нужно после старта хаба, переподключения
/// воркера или старта исполнения, прежде чем молчание превращается в verdict.
pub const WINDOW_SAMPLES: i32 = 2;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LinkState {
    Available,
    Degraded,
    Unavailable,
}
#[derive(Clone)]
pub struct ActivityInputs {
    pub now: DateTime<Utc>,
    pub execution: Option<ExecutionFacts>,
    pub queue: QueueFacts,
    pub open_requests: u32,
    /// Запросы секрета, которые ждут владельца: `open` и `lost`.
    pub open_secret_requests: u32,
    /// Имя первого такого запроса: карточка и пуш называют его.
    pub secret_question: Option<String>,
    pub last_event_at: Option<DateTime<Utc>>,
    pub last_turn_at: Option<DateTime<Utc>>,
    /// Когда занялся текущий слот (`dispatching`/`running`): молчание нового хода
    /// считается с него, а не с последнего события прошлого.
    pub turn_started_at: Option<DateTime<Utc>>,
    pub process: Option<ProcessFacts>,
    pub link: LinkState,
    pub awaiting_attachments: bool,
    pub background_work: Option<u32>,
    /// Идёт ход, который CLI начал сам: места в очереди у него нет.
    pub wake_turn: bool,
    pub question_summary: Option<String>,
    /// Место исполнения в очереди тяжёлых задач по свежему состоянию машины.
    pub lease_wait: Option<crate::leases::LeaseWait>,
    pub hang: HangFacts,
}

pub fn extract_request_summary(
    kind: crate::requests::RequestKind,
    payload: &Value,
) -> Option<String> {
    let summary = match kind {
        crate::requests::RequestKind::Question => {
            if let Some(questions) = payload.get("questions").and_then(|q| q.as_array()) {
                questions.first().and_then(|q| {
                    if let Some(s) = q.as_str() {
                        Some(s.to_string())
                    } else {
                        q.get("text")
                            .or_else(|| q.get("question"))
                            .or_else(|| q.get("prompt"))
                            .or_else(|| q.get("title"))
                            .and_then(|v| v.as_str())
                            .map(str::to_string)
                    }
                })
            } else if let Some(questions) = payload
                .get("ask_question")
                .and_then(|a| a.get("questions"))
                .and_then(|q| q.as_array())
            {
                questions.first().and_then(|q| {
                    if let Some(s) = q.as_str() {
                        Some(s.to_string())
                    } else {
                        q.get("text")
                            .or_else(|| q.get("question"))
                            .or_else(|| q.get("prompt"))
                            .or_else(|| q.get("title"))
                            .and_then(|v| v.as_str())
                            .map(str::to_string)
                    }
                })
            } else {
                payload
                    .get("question")
                    .or_else(|| payload.get("text"))
                    .or_else(|| payload.get("prompt"))
                    .or_else(|| payload.get("message"))
                    .and_then(|v| v.as_str())
                    .map(str::to_string)
            }
        }
        crate::requests::RequestKind::SpawnApproval
        | crate::requests::RequestKind::SettingsChange
        | crate::requests::RequestKind::CloudWindow
        | crate::requests::RequestKind::ReleaseChange => None,
        crate::requests::RequestKind::Permission => {
            if let Some(tool) = payload.get("tool_name").and_then(|v| v.as_str()) {
                if let Some(cmd) = payload
                    .get("command")
                    .or_else(|| payload.get("input").and_then(|i| i.get("command")))
                    .and_then(|v| v.as_str())
                {
                    Some(format!("{tool}: {cmd}"))
                } else {
                    Some(tool.to_string())
                }
            } else if let Some(perm) = payload.get("request_permission") {
                if let Some(tool) = perm.get("tool_name").and_then(|v| v.as_str()) {
                    if let Some(cmd) = perm.get("command").and_then(|v| v.as_str()) {
                        Some(format!("{tool}: {cmd}"))
                    } else {
                        Some(tool.to_string())
                    }
                } else {
                    perm.get("description")
                        .or_else(|| perm.get("message"))
                        .and_then(|v| v.as_str())
                        .map(str::to_string)
                }
            } else {
                payload
                    .get("description")
                    .or_else(|| payload.get("message"))
                    .and_then(|v| v.as_str())
                    .map(str::to_string)
            }
        }
    };
    summary.map(|s| {
        let s = s.trim();
        if s.chars().count() > 120 {
            s.chars().take(120).collect()
        } else {
            s.to_string()
        }
    })
}

/// Отметка начала текущей фазы: не раньше начала хода. Между ходами исполнение
/// стоит в прежней фазе, так что её отметка может относиться к прошлому ходу:
/// новый ход в той же фазе не присылает смену фазы, пока не начнёт работу.
pub fn phase_since(inputs: &ActivityInputs) -> Option<DateTime<Utc>> {
    inputs
        .execution
        .as_ref()
        .and_then(|execution| execution.phase_at.max(inputs.turn_started_at))
}

/// Ход, который хаб считает зависшим в генерации.
#[derive(Clone, Copy, Debug)]
pub struct HungTurn {
    pub turn_id: Uuid,
    /// С какого момента длится тишина.
    pub silent_since: DateTime<Utc>,
}

/// Единственное условие «завис в генерации»: его читают и проекция активности, и
/// спасение. Нужен идущий ход слота `running` с устойчивым именем и фаза `generating`
/// у живого исполнения; любое известное ожидание или удержание исключает verdict
/// (запрос или разрешение владельца, доставка вложений, очередь аренды, запуск и
/// остановка, лимиты и «кранч», сон). Процесс должен быть жив и холост, потомков нет,
/// а окно наблюдения после старта хаба, переподключения или старта исполнения собрано.
/// Отсутствие числа потомков (старый воркер) — неизвестность, а не доказательство.
pub fn hung_turn(i: &ActivityInputs, t: &Thresholds) -> Option<HungTurn> {
    if t.hung_rescue == crate::config::HungRescue::Off {
        return None;
    }
    let e = i.execution.as_ref()?;
    if e.state != ExecutionState::Running || e.phase != "generating" {
        return None;
    }
    // При испорченной связи проектор всё равно показывает `working("no_link")`.
    if i.link != LinkState::Available {
        return None;
    }
    let turn_id = match (&i.queue.slot, i.hang.turn_id) {
        (RunSlot::Running { .. }, Some(turn)) if !i.wake_turn => turn,
        _ => return None,
    };
    if i.open_requests > 0
        || i.open_secret_requests > 0
        || i.awaiting_attachments
        || i.lease_wait.is_some()
        || i.background_work.is_some()
        || !i.queue.hold_reasons.is_empty()
        || !i.queue.pause_reasons.is_empty()
    {
        return None;
    }
    let process = i.process?;
    if !process.alive || process.cpu_permille >= 50 || !matches!(process.descendants, Some(0)) {
        return None;
    }
    if !i.hang.window_ready {
        return None;
    }
    let last = i.last_event_at.max(e.phase_at).max(i.turn_started_at)?;
    (i.now - last)
        .to_std()
        .is_ok_and(|silence| silence > t.hung_generating)
        .then_some(HungTurn {
            turn_id,
            silent_since: last,
        })
}

pub fn compute(i: &ActivityInputs, t: &Thresholds) -> Activity {
    use ActivityState as S;
    let idle = || Activity {
        state: S::Idle,
        evidence: Evidence::Idle {
            last_turn_at: i.last_turn_at,
            background_work: i.background_work,
            process_alive: match &i.execution {
                None => Some(false),
                Some(_) => i.process.map(|process| process.alive),
            },
        },
    };
    // Секрет ждёт владельца и после конца хода: карточка у поля ввода, сессия в «Ждут вас».
    // Упавшее или остановленное исполнение говорит о себе громче.
    if i.open_requests == 0
        && i.open_secret_requests > 0
        && !i.execution.as_ref().is_some_and(|execution| {
            matches!(
                execution.state,
                ExecutionState::Stopped | ExecutionState::Failed | ExecutionState::OwnerLost
            )
        })
    {
        return Activity {
            state: S::WaitingForUser,
            evidence: Evidence::WaitingForUser {
                phase: "awaiting_secret".into(),
                question: i.secret_question.clone(),
            },
        };
    }
    let Some(e) = &i.execution else {
        return idle();
    };
    match e.state {
        ExecutionState::Stopped => {
            return Activity {
                state: S::Stopped,
                evidence: Evidence::Stopped {
                    outcome: e.outcome.clone().unwrap_or_else(|| "stopped".into()),
                },
            };
        }
        ExecutionState::Failed | ExecutionState::OwnerLost => {
            return Activity {
                state: S::Failed,
                evidence: Evidence::Failed {
                    reason: if e.state == ExecutionState::OwnerLost {
                        OWNER_LOST.into()
                    } else {
                        e.outcome.clone().unwrap_or_else(|| "failed".into())
                    },
                },
            };
        }
        _ => {}
    }
    let working = |phase: &str| Activity {
        state: S::Working,
        evidence: Evidence::Working {
            phase: phase.into(),
            tool_name: e.tool_name.clone(),
            summary: e.summary.clone(),
            retry: e.retry.clone(),
            phase_since: phase_since(i),
            lease_wait: i.lease_wait.clone(),
        },
    };
    if matches!(e.state, ExecutionState::Created | ExecutionState::Starting) {
        return working("starting");
    }
    if e.state == ExecutionState::Stopping {
        return working("stopping");
    }
    if i.open_requests > 0 || matches!(e.phase.as_str(), "awaiting_permission" | "awaiting_answer")
    {
        return Activity {
            state: S::WaitingForUser,
            evidence: Evidence::WaitingForUser {
                phase: e.phase.clone(),
                question: i.question_summary.clone(),
            },
        };
    }
    if !matches!(i.queue.slot, RunSlot::Free) || i.wake_turn {
        if i.link != LinkState::Available {
            return working("no_link");
        }
        if i.awaiting_attachments {
            return working("delivering_attachments");
        }
        // Ожидание очереди и есть причина тишины: процесс стоит, пока не получит
        // аренду, и это не зависание, сколько бы ни длилось.
        if i.lease_wait.is_some() {
            return working(&e.phase);
        }
        let last = i.last_event_at.max(e.phase_at).max(i.turn_started_at);
        // Без свежих метрик машинного процесса судить о зависании нельзя: не шлём ложный
        // `stalled` ни в одной фазе (старый воркер или пропавшая телеметрия).
        let Some(process) = i.process else {
            return working(&e.phase);
        };
        let cpu_busy = process.cpu_permille >= 50;
        let tool_phase = matches!(e.phase.as_str(), "running_tool" | "context_maintenance");
        // Дерево инструмента живёт, даже если сам CLI ждёт его без CPU. У старого
        // воркера числа потомков нет — осторожно считаем живой CLI доказательством работы.
        let live_descendants = process
            .descendants
            .map_or(process.alive, |descendants| descendants > 0);
        // Занятый CPU — работа, даже если фаза не инструмент: удалённая модель может
        // долго ждать токены без CPU, значит обратное неверно. Живой инструмент
        // доказывает работу и без CPU: его дерево просто спит.
        if cpu_busy || (process.alive && tool_phase && live_descendants) {
            return working(&e.phase);
        }
        let threshold = if tool_phase {
            t.stalled_tool
        } else {
            t.stalled_generating
        };
        if !tool_phase && hung_turn(i, t).is_some() {
            return Activity {
                state: S::Stalled,
                evidence: Evidence::Stalled {
                    last_event_at: last.unwrap_or(i.now),
                    phase: e.phase.clone(),
                    process_alive: Some(process.alive),
                    cpu_busy: Some(cpu_busy),
                    link: "available".into(),
                    hung: Some(true),
                },
            };
        }
        if let Some(last) = last
            && (i.now - last)
                .to_std()
                .is_ok_and(|silence| silence > threshold)
        {
            return Activity {
                state: S::Stalled,
                evidence: Evidence::Stalled {
                    last_event_at: last,
                    phase: e.phase.clone(),
                    process_alive: Some(process.alive),
                    cpu_busy: Some(cpu_busy),
                    link: "available".into(),
                    hung: None,
                },
            };
        }
        return working(&e.phase);
    }
    for hold in &i.queue.hold_reasons {
        let fields = match hold {
            HoldReason::QuotaExhausted {
                provider,
                window,
                wake_at,
                ..
            } => Some((
                "quota_exhausted",
                Some(provider.clone()),
                Some(window.clone()),
                Some(*wake_at),
            )),
            HoldReason::WeeklyReserve {
                provider,
                resets_at,
                ..
            } => Some((
                "weekly_reserve",
                Some(provider.clone()),
                Some("weekly".into()),
                *resets_at,
            )),
            _ => None,
        };
        if let Some((reason, provider, window, until)) = fields {
            return Activity {
                state: S::QuotaPaused,
                evidence: Evidence::QuotaPaused {
                    reason: reason.into(),
                    provider,
                    window,
                    until,
                    model: None,
                },
            };
        }
    }
    for pause in &i.queue.pause_reasons {
        match pause {
            PauseReason::LimitReached {
                provider,
                window,
                resets_at,
                model,
                ..
            } => {
                return Activity {
                    state: S::QuotaPaused,
                    evidence: Evidence::QuotaPaused {
                        reason: "limit_reached".into(),
                        provider: provider.clone(),
                        window: window.clone(),
                        until: *resets_at,
                        model: model.clone(),
                    },
                };
            }
            PauseReason::SessionStuck {
                compaction: Some(CompactionProgress::Requested),
            }
            | PauseReason::ContextExhausted {
                compaction: Some(CompactionProgress::Requested),
            } => return working("context_maintenance"),
            PauseReason::SessionStuck { .. } => {
                return Activity {
                    state: S::Failed,
                    evidence: Evidence::Failed {
                        reason: "session_stuck".into(),
                    },
                };
            }
            _ => {}
        }
    }
    idle()
}

pub async fn load_inputs(
    conn: &mut PgConnection,
    conversation_id: Uuid,
    now: DateTime<Utc>,
    stale_after: Duration,
) -> Result<ActivityInputs, sqlx::Error> {
    let q=sqlx::query("select q.*,m.availability,m.availability_at from queue_state q join conversations c on c.id=q.conversation_id join machines m on m.id=c.machine_id where q.conversation_id=$1")
        .bind(conversation_id).fetch_one(&mut *conn).await?;
    let slot = RunSlot::from_columns(
        q.try_get("run_slot")?,
        q.try_get("run_slot_input_id")?,
        q.try_get("run_slot_attempt")?,
    )
    .map_err(|e| sqlx::Error::Decode(Box::new(e)))?;
    let turn_started_at = match slot {
        RunSlot::Free => None,
        RunSlot::Dispatching { .. } | RunSlot::Running { .. } => q.try_get("run_slot_since")?,
    };
    let queued:i64=sqlx::query_scalar("select count(*) from inputs where conversation_id=$1 and state in ('queued','dispatched','on_machine')").bind(conversation_id).fetch_one(&mut *conn).await?;
    let latest=sqlx::query("select * from executions where conversation_id=$1 order by (state in ('created','starting','running','stopping')) desc,generation desc limit 1").bind(conversation_id).fetch_optional(&mut *conn).await?;
    let mut process = None;
    let mut last_event_at = None;
    let mut wake_turn = false;
    let mut lease_wait = None;
    let mut hang = HangFacts {
        link_since: q.try_get("availability_at")?,
        ..HangFacts::default()
    };
    hang.turn_id = match &slot {
        RunSlot::Running { input_id } => {
            sqlx::query_scalar("select command_id from inputs where id=$1")
                .bind(input_id)
                .fetch_optional(&mut *conn)
                .await?
        }
        _ => None,
    };
    let execution = if let Some(e) = latest {
        let id: Uuid = e.try_get("id")?;
        wake_turn = e.try_get("wake_turn")?;
        hang.execution_id = Some(id);
        hang.execution_created_at = Some(e.try_get("created_at")?);
        lease_wait = crate::leases::wait_of(&mut *conn, id, now).await?;
        last_event_at = e
            .try_get::<Option<DateTime<Utc>>, _>("last_event_at")?
            .or(Some(e.try_get("updated_at")?));
        // Потоковые блоки обновляют `executions.last_event_at` тем же приёмом журнала:
        // отметить прогресс по блокам здесь значило бы прочитать все строки исполнения.
        let detail: Option<Value> = e.try_get("phase_detail")?;
        let metrics:Option<(Value, DateTime<Utc>)>=sqlx::query_as("select mm.executions, mm.observed_at from machine_metrics mm join conversations c on c.machine_id=mm.machine_id where c.id=$1 and not mm.invalidated and mm.observed_at <= $2
            and mm.observed_at <= coalesce(mm.received_at,$2) + $4::bigint * interval '1 second'
            and mm.observed_at > $2 - $3 * interval '1 second'")
            .bind(conversation_id).bind(now).bind(stale_after.as_secs_f64())
            .bind(crate::machine_info::SAMPLE_TIME_MAX_AHEAD.num_seconds()).fetch_optional(&mut *conn).await?;
        if metrics.is_none() {
            hang.sample_ahead = sqlx::query_scalar(
                "select exists(select 1 from machine_metrics mm join conversations c on c.machine_id=mm.machine_id where c.id=$1 and not mm.invalidated and mm.observed_at > $2)",
            )
            .bind(conversation_id)
            .bind(now)
            .fetch_one(&mut *conn)
            .await?;
        }
        if let Some((metrics, observed_at)) = metrics
            && let Some(found) = metrics.as_array().and_then(|items| {
                items
                    .iter()
                    .find(|m| m["execution_id"].as_str() == Some(id.to_string().as_str()))
            })
            && let (Some(alive), Some(cpu)) =
                (found["alive"].as_bool(), found["cpu_permille"].as_u64())
        {
            process = Some(ProcessFacts {
                alive,
                cpu_permille: cpu.min(1000) as u32,
                descendants: found["descendants"]
                    .as_u64()
                    .map(|value| value.min(u32::MAX as u64) as u32),
            });
            hang.sample = Some(SampleFacts {
                observed_at,
                cpu_valid: found["cpu_valid"].as_bool(),
                cli_alive: found["cli_alive"].as_bool(),
            });
        }
        hang.progress_checkpoint = sqlx::query_scalar::<_, Option<i64>>(
            "select max(committed_seq) from journal_cursors where execution_id=$1",
        )
        .bind(id)
        .fetch_one(&mut *conn)
        .await?
        .unwrap_or(0)
        .max(0) as u64;
        let state: String = e.try_get("state")?;
        Some(ExecutionFacts {
            state: state
                .parse()
                .map_err(|e| sqlx::Error::Decode(Box::new(e)))?,
            outcome: e.try_get("outcome")?,
            phase: e
                .try_get::<Option<String>, _>("phase")?
                .unwrap_or_else(|| "unknown".into()),
            phase_at: e.try_get("phase_at")?,
            tool_name: detail
                .as_ref()
                .and_then(|d| d["tool_name"].as_str())
                .map(str::to_owned),
            summary: detail
                .as_ref()
                .and_then(|d| d["summary"].as_str())
                .map(str::to_owned),
            retry: detail
                .as_ref()
                .and_then(|d| serde_json::from_value(d["retry"].clone()).ok()),
        })
    } else {
        None
    };
    let last_turn_at =
        sqlx::query_scalar("select max(finished_at) from runs where conversation_id=$1")
            .bind(conversation_id)
            .fetch_one(&mut *conn)
            .await?;
    let availability: &str = q.try_get("availability")?;
    // Выданный ввод ждёт публикации файлов на машине, пока его вложения не готовы.
    let awaiting_attachments = match &slot {
        RunSlot::Free => false,
        RunSlot::Dispatching { input_id, .. } | RunSlot::Running { input_id } => {
            sqlx::query_scalar(
                "select exists(select 1 from input_attachments ia join inputs i on i.id = ia.input_id
                 where ia.input_id = $1 and i.state in ('dispatched','on_machine') and ia.machine_state <> 'ready')",
            )
            .bind(input_id)
            .fetch_one(&mut *conn)
            .await?
        }
    };
    let open_requests_rows: Vec<(String, Value)> = sqlx::query_as(
        "select r.kind, r.request_payload from requests r join executions e on e.id = r.execution_id
         where r.conversation_id = $1 and r.state = 'open'
           and r.kind not in ('spawn_approval', 'settings_change', 'cloud_window', 'release_change')
           and e.state not in ('stopped', 'failed', 'owner_lost')
         order by r.created_at asc",
    )
    .bind(conversation_id)
    .fetch_all(&mut *conn)
    .await?;

    let open_requests = open_requests_rows.len() as u32;
    let question_summary = open_requests_rows.first().and_then(|(kind_str, payload)| {
        let kind = kind_str
            .parse()
            .unwrap_or(crate::requests::RequestKind::Question);
        extract_request_summary(kind, payload)
    });
    let secret_rows: Vec<String> = sqlx::query_scalar(
        "select name from secret_requests
         where conversation_id = $1 and state in ('open', 'lost')
         order by created_at asc, id asc",
    )
    .bind(conversation_id)
    .fetch_all(&mut *conn)
    .await?;
    let open_secret_requests = secret_rows.len() as u32;
    let secret_question = secret_rows.first().cloned();
    let background_work =
        match crate::background_tasks::running(&mut *conn, conversation_id).await? {
            0 => None,
            running => Some(running),
        };
    Ok(ActivityInputs {
        now,
        execution,
        queue: QueueFacts {
            slot,
            queued: queued as u32,
            pause_reasons: q.try_get::<Json<Vec<PauseReason>>, _>("pause_reasons")?.0,
            hold_reasons: q.try_get::<Json<Vec<HoldReason>>, _>("hold_reasons")?.0,
        },
        open_requests,
        open_secret_requests,
        secret_question,
        last_event_at,
        last_turn_at,
        turn_started_at,
        process,
        link: match availability {
            "available" => LinkState::Available,
            "degraded" => LinkState::Degraded,
            _ => LinkState::Unavailable,
        },
        awaiting_attachments,
        background_work,
        wake_turn,
        question_summary,
        lease_wait,
        hang,
    })
}

#[derive(Debug, PartialEq, Eq)]
pub enum Refresh {
    Unchanged,
    Changed,
}

pub async fn refresh(
    pool: &PgPool,
    conversation_id: Uuid,
    now: DateTime<Utc>,
    thresholds: &Thresholds,
    correlation_id: Uuid,
) -> Result<Refresh, sqlx::Error> {
    refresh_with_metrics(
        pool,
        conversation_id,
        now,
        thresholds,
        MachinesConfig::default().metrics_stale_after,
        true,
        correlation_id,
    )
    .await
}

/// Пересчёт по живым часам: время берётся из базы уже под блокировкой очереди, поэтому
/// выборка метрик, записанная до неё, никогда не оказывается «впереди» пересчёта.
pub async fn refresh_live(
    pool: &PgPool,
    conversation_id: Uuid,
    thresholds: &Thresholds,
    stale_after: Duration,
    nudge_enabled: bool,
    correlation_id: Uuid,
) -> Result<Refresh, sqlx::Error> {
    refresh_at(
        pool,
        conversation_id,
        None,
        thresholds,
        stale_after,
        nudge_enabled,
        correlation_id,
    )
    .await
}

/// Пересчёт в заданный момент: шов для тестов с синтетическими часами.
pub async fn refresh_with_metrics(
    pool: &PgPool,
    conversation_id: Uuid,
    now: DateTime<Utc>,
    thresholds: &Thresholds,
    stale_after: Duration,
    nudge_enabled: bool,
    correlation_id: Uuid,
) -> Result<Refresh, sqlx::Error> {
    refresh_at(
        pool,
        conversation_id,
        Some(now),
        thresholds,
        stale_after,
        nudge_enabled,
        correlation_id,
    )
    .await
}

async fn refresh_at(
    pool: &PgPool,
    conversation_id: Uuid,
    fixed_now: Option<DateTime<Utc>>,
    thresholds: &Thresholds,
    stale_after: Duration,
    nudge_enabled: bool,
    correlation_id: Uuid,
) -> Result<Refresh, sqlx::Error> {
    let thresholds = *thresholds;
    let (refresh, fired) = crate::db::in_tx::<_, sqlx::Error, _>(pool, move |conn| {
        Box::pin(async move {
    // До блокировки очереди: её ждёт приём журналов.
    let working_ms:i64=sqlx::query_scalar("select coalesce(sum(working_ms),0)::bigint from run_working where conversation_id=$1").bind(conversation_id).fetch_one(&mut *conn).await?;
    sqlx::query("select conversation_id from queue_state where conversation_id=$1 for update")
        .bind(conversation_id)
        .fetch_one(&mut *conn)
        .await?;
    let now = match fixed_now {
        Some(now) => now,
        None => {
            sqlx::query_scalar("select clock_timestamp()")
                .fetch_one(&mut *conn)
                .await?
        }
    };
    let (owner_id, read_seq, model, effort, permission, crunch, mut snoozed_until): (Uuid, i64, String, String, String, bool, Option<DateTime<Utc>>) =
        sqlx::query_as("select owner_id,last_read_seq,model,effort,permission_mode,crunch_enabled,snoozed_until from conversations where id=$1 for no key update")
            .bind(conversation_id)
            .fetch_one(&mut *conn)
            .await?;
    let mut inputs = load_inputs(&mut *conn, conversation_id, now, stale_after).await?;
    // Окно наблюдения ведётся до вердикта: без двух доказательных выборок подряд
    // после старта хаба, переподключения или старта исполнения verdict не выносится.
    crate::rescue::observe_in_tx(&mut *conn, conversation_id, &mut inputs, stale_after, now)
        .await?;
    let activity = compute(&inputs, &thresholds);
    // Спасение зависшего хода идёт под той же блокировкой очереди, что и проекция:
    // решение принимается по тем же признакам и не может обгонять приём журнала.
    let rescued = crate::rescue::evaluate_in_tx(
        &mut *conn,
        conversation_id,
        &inputs,
        &thresholds,
        now,
        correlation_id,
    )
    .await?;
    if rescued != crate::rescue::RescueAction::None {
        tracing::info!(
            kind = "hung_turn_rescued",
            %conversation_id,
            action = rescued.as_str(),
            "a hung turn was rescued"
        );
    }
    let evidence =
        serde_json::to_value(&activity.evidence).map_err(|e| sqlx::Error::Encode(Box::new(e)))?;
    let unread:i64=sqlx::query_scalar("select count(*) from blocks where conversation_id=$1 and kind in ('text','warning','error') and state in ('streaming','final') and created_seq>$2").bind(conversation_id).bind(read_seq).fetch_one(&mut *conn).await?;
    let last_activity:Option<DateTime<Utc>>=sqlx::query_scalar("select date_trunc('minute',greatest((select max(committed_at) from inputs where conversation_id=$1),(select max(created_at) from blocks where conversation_id=$1)))").bind(conversation_id).fetch_one(&mut *conn).await?;
    let (resolved, previous_resolved) =
        crate::model_resolution::conversation_resolved(&mut *conn, conversation_id, &model).await?;
    let old = sqlx::query("select * from conversation_derived where conversation_id=$1 for update")
        .bind(conversation_id)
        .fetch_optional(&mut *conn)
        .await?;
    // «Отложить» кончается раньше срока, только если владелец нужен: вопрос, сбой
    // или подвисание. Законченный ход ждёт срока; истёкший срок снимается сам.
    let old_activity_state: Option<String> = match &old {
        Some(row) => Some(row.try_get("activity_state")?),
        None => None,
    };
    let owner_needed = matches!(
        activity.state,
        ActivityState::WaitingForUser | ActivityState::Failed | ActivityState::Stalled
    );
    let woke_by_owner = owner_needed
        && old_activity_state.as_deref() != Some(activity.state.as_str());
    // Снятие «отложить» пишется вместе с `last_activity_at` ниже, одним UPDATE: второе
    // изменение той же строки ребёнка в этой транзакции заставило бы Postgres заново
    // брать `KEY SHARE` на строку родителя, а её держит удаление родителя.
    let snooze_cleared = snoozed_until.is_some_and(|until| until <= now) || woke_by_owner;
    if snooze_cleared {
        snoozed_until = None;
    }
    let pauses = json!(inputs.queue.pause_reasons);
    let mut holds: Vec<HoldView> = inputs
        .queue
        .hold_reasons
        .iter()
        .cloned()
        .map(HoldView::from)
        .collect();
    for (input_id, reason) in
        crate::conversations::attachments_pending(&mut *conn, conversation_id).await?
    {
        holds.push(HoldView::AttachmentsPending { input_id, reason });
    }
    let holds = json!(holds);
    // Превью ответа считается один раз на ход; пустое переспрашивается, пока ответ не придёт.
    let turn_at = inputs.last_turn_at;
    let kept: Option<(Option<String>, Option<DateTime<Utc>>)> = old
        .as_ref()
        .map(|old| -> Result<_, sqlx::Error> {
            Ok((old.try_get("preview")?, old.try_get("preview_turn_at")?))
        })
        .transpose()?;
    let preview = match (kept, turn_at) {
        (Some((Some(text), at)), _) if at == turn_at => Some(text),
        (_, Some(at)) => crate::preview::last_answer(&mut *conn, conversation_id, at).await?,
        (_, None) => None,
    };
    let mut since = now;
    if let Some(old) = old {
        let old_state: String = old.try_get("activity_state")?;
        if old_state == activity.state.as_str() {
            since = old.try_get("activity_since")?;
        }
        // Состояние работы переживает границу ходов: часы нового хода начинаются
        // с него, а не тянутся из прошлого.
        if activity.state == ActivityState::Working
            && let Some(turn_started_at) = inputs.turn_started_at
            && since < turn_started_at
        {
            since = turn_started_at;
        }
        // Рабочее время открытого хода растёт на каждом пересчёте, но само по себе
        // это не изменение для списка: событие уходит вместе с другими полями.
        if old_state == activity.state.as_str()
            && old.try_get::<DateTime<Utc>, _>("activity_since")? == since
            && old.try_get::<Value, _>("activity_evidence")? == evidence
            && old.try_get::<i32, _>("unread_count")? == unread as i32
            && old.try_get::<i32, _>("queue_queued")? == inputs.queue.queued as i32
            && old.try_get::<Value, _>("pause_reasons")? == pauses
            && old.try_get::<Value, _>("hold_reasons")? == holds
            && old.try_get::<Option<DateTime<Utc>>, _>("last_activity_at")? == last_activity
            && old.try_get::<String, _>("effective_model")? == model
            && old.try_get::<String, _>("effective_model_resolved")? == resolved
            && old.try_get::<String, _>("effective_model_previous")? == previous_resolved
            && old.try_get::<String, _>("effective_effort")? == effort
            && old.try_get::<String, _>("effective_permission_mode")? == permission
            && old.try_get::<bool, _>("crunch_enabled")? == crunch
            && old.try_get::<Option<DateTime<Utc>>, _>("snoozed_until")? == snoozed_until
            && old.try_get::<Option<String>, _>("preview")? == preview
            && old.try_get::<Option<DateTime<Utc>>, _>("preview_turn_at")? == turn_at
        {
            sqlx::query("update conversation_derived d set updated_at=clock_timestamp() where d.conversation_id=$1 and d.updated_at < (select max(e.committed_at) from events e where e.scope='conversation:'||d.conversation_id::text and e.kind not in ('block_delta','derived_changed','scheduled_changed'))")
                .bind(conversation_id).execute(&mut *conn).await?;
            if snooze_cleared {
                sqlx::query("update conversations set snoozed_until=null where id=$1")
                    .bind(conversation_id)
                    .execute(&mut *conn)
                    .await?;
            }
            let fired = evaluate_subscriptions(&mut *conn, conversation_id, &activity, &inputs, since, &thresholds, nudge_enabled).await?;
            return Ok((Refresh::Unchanged, fired));
        }
    }
    sqlx::query(
        "update conversations set last_activity_at=$2,
             snoozed_until=case when $3 then null else snoozed_until end where id=$1",
    )
    .bind(conversation_id)
    .bind(last_activity)
    .bind(snooze_cleared)
    .execute(&mut *conn)
    .await?;
    sqlx::query("insert into conversation_derived(conversation_id,activity_state,activity_evidence,activity_since,unread_count,queue_queued,pause_reasons,hold_reasons,last_activity_at,effective_model,effective_effort,effective_permission_mode,crunch_enabled,effective_model_resolved,preview,preview_turn_at,snoozed_until,effective_model_previous) values($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$13,$14,$15,$16,$17,$18) on conflict(conversation_id) do update set effective_model_resolved=excluded.effective_model_resolved,effective_model_previous=excluded.effective_model_previous,preview=excluded.preview,preview_turn_at=excluded.preview_turn_at,snoozed_until=excluded.snoozed_until, activity_state=excluded.activity_state,activity_evidence=excluded.activity_evidence,activity_since=excluded.activity_since,unread_count=excluded.unread_count,queue_queued=excluded.queue_queued,pause_reasons=excluded.pause_reasons,hold_reasons=excluded.hold_reasons,last_activity_at=excluded.last_activity_at,effective_model=excluded.effective_model,effective_effort=excluded.effective_effort,effective_permission_mode=excluded.effective_permission_mode,crunch_enabled=excluded.crunch_enabled,updated_at=clock_timestamp()")
        .bind(conversation_id).bind(activity.state.as_str()).bind(&evidence).bind(since).bind(unread as i32).bind(inputs.queue.queued as i32).bind(&pauses).bind(&holds).bind(last_activity).bind(&model).bind(&effort).bind(&permission).bind(crunch).bind(&resolved).bind(&preview).bind(turn_at).bind(snoozed_until).bind(&previous_resolved).execute(&mut *conn).await?;
    // Конкретная модель приходит, только когда известна: без неё объект настроек прежний.
    let mut settings = json!({"model":model,"effort":effort,"permission_mode":permission});
    if !resolved.is_empty() {
        settings["model_resolved"] = json!(resolved);
    }
    if let Some(change) = crate::model_resolution::compared(&resolved, &previous_resolved) {
        settings["model_change"] = json!(change);
    }
    let payload = json!({"conversation_id":conversation_id,"activity":{"state":activity.state,"evidence":evidence,"since":since.to_rfc3339_opts(SecondsFormat::Millis,true)},"unread_count":unread,"queue":{"queued":inputs.queue.queued,"pause_reasons":pauses,"hold_reasons":holds},"last_activity_at":last_activity.map(|at|at.to_rfc3339_opts(SecondsFormat::Millis,true)),"snoozed_until":snoozed_until.map(|at|at.to_rfc3339_opts(SecondsFormat::Millis,true)),"settings":settings,"crunch":{"enabled":crunch},"working_ms":working_ms,"preview":preview});
    // Боковой чат публикуется только в своей области: в списке владельца его нет.
    let side: bool = sqlx::query_scalar(
        "select exists(select 1 from conversations where id=$1 and side_of is not null)",
    )
    .bind(conversation_id)
    .fetch_one(&mut *conn)
    .await?;
    let mut scopes = vec![Scope::Conversation {
        id: conversation_id,
    }];
    if !side {
        scopes.push(Scope::Conversations { owner_id });
    }
    for scope in scopes {
        events::append(
            &mut *conn,
            NewEvent {
                scope,
                kind: "derived_changed",
                conversation_id: Some(conversation_id),
                execution_id: None,
                payload: payload.clone(),
                correlation_id,
            },
        )
        .await?;
    }
    let fired = evaluate_subscriptions(&mut *conn, conversation_id, &activity, &inputs, since, &thresholds, nudge_enabled).await?;
    Ok((Refresh::Changed, fired))
        })
    })
    .await?;
    // Заметка родителю уходит после фиксации ребёнка и без ожидания блокировки
    // родителя: удаление родителя держит его строку и потом отвязывает детей.
    if crate::rescue::flush_parent_note(pool, conversation_id).await? {
        crate::scheduler::notify_pool(pool);
    }
    if fired {
        crate::scheduler::notify_pool(pool);
    }
    Ok(refresh)
}

async fn evaluate_subscriptions(
    conn: &mut PgConnection,
    conversation_id: Uuid,
    activity: &Activity,
    inputs: &ActivityInputs,
    since: DateTime<Utc>,
    thresholds: &Thresholds,
    nudge_enabled: bool,
) -> Result<bool, sqlx::Error> {
    if inputs.wake_turn
        && matches!(
            activity.state,
            ActivityState::Working | ActivityState::Stalled
        )
    {
        subs::reopen_for_wake_turn_in_tx(conn, conversation_id).await?;
    }
    let facts = SettleFacts {
        now: inputs.now,
        since,
        last_turn_at: inputs.last_turn_at,
        last_event_at: inputs.last_event_at,
        phase_since: inputs
            .execution
            .as_ref()
            .and_then(|execution| execution.phase_at),
    };
    let config = SettleConfig {
        nudge_enabled,
        ..SettleConfig::from(thresholds)
    };
    let subscriptions = subs::evaluate_in_tx(
        conn,
        conversation_id,
        activity,
        &inputs.queue,
        &facts,
        &config,
    )
    .await?;
    let alarms = crate::session_tools::alarms::evaluate_session_in_tx(
        conn,
        conversation_id,
        activity,
        &inputs.queue,
        &facts,
        &config,
        inputs.now,
        Uuid::now_v7(),
    )
    .await?;
    // Последним: строки плана берутся после подписок, будильников и заданий.
    crate::session_tools::plan::evaluate_executor_in_tx(
        conn,
        conversation_id,
        activity,
        &inputs.queue,
        &facts,
        &config,
        Uuid::now_v7(),
    )
    .await?;
    Ok(subscriptions || alarms)
}

/// Корневая сессия без подписчиков после хода больше не пересчитывается: окно тишины
/// `idle` проходит без нового события. Пока включены пуши об итоге хода, недавно
/// ставшая `idle` корневая сессия идёт в обход столько же, сколько живёт свежесть пуша.
/// Превью старых сессий обход не пересчитывает: его тихо дописывает `backfill_previews`.
async fn sweep(pool: &PgPool) -> Result<Vec<Uuid>, sqlx::Error> {
    sqlx::query_scalar("select c.id from conversations c left join conversation_derived d on d.conversation_id=c.id where d.conversation_id is null or d.activity_state in ('working','stalled','waiting_for_user') or exists(select 1 from session_subscriptions s where s.target_id=c.id and s.closed_at is null) or exists(select 1 from alarms a where a.state='armed' and a.condition->'session_ids' ? c.id::text) or exists(select 1 from plan_tasks p where p.executor_conversation_id=c.id and p.state='in_progress') or exists(select 1 from hung_rescues h where h.conversation_id=c.id and h.parent_note is not null) or exists(select 1 from nudge_rules nr where nr.conversation_id=c.id and nr.state in ('watching','pending')) or exists(select 1 from executions e where e.conversation_id=c.id and e.state in ('created','starting','running','stopping')) or d.updated_at < (select max(e.committed_at) from events e where e.scope='conversation:'||c.id::text and e.kind not in ('block_delta','derived_changed','scheduled_changed','alarm_changed')) or (c.parent_conversation_id is null and d.activity_state='idle' and d.updated_at > now()-interval '10 minutes' and exists(select 1 from push_settings ps where ps.turn_finished)) order by c.id").fetch_all(pool).await
}

/// Сколько сессий за один обход получают превью, посчитанное до этого релиза.
pub const BACKFILL_BATCH: i64 = 200;

/// Превью сессий, чьи ходы закончились до появления превью: не больше `limit` за вызов,
/// без событий `derived_changed` (список получит превью со снимком). Отметка хода — та
/// же, что берёт пересчёт, поэтому следующий настоящий ход сравнивает с ней как обычно.
/// Возвращает число дописанных строк.
pub async fn backfill_previews(pool: &PgPool, limit: i64) -> Result<u64, sqlx::Error> {
    let todo: Vec<(Uuid, DateTime<Utc>)> = sqlx::query_as(
        "select d.conversation_id,t.turn_at from conversation_derived d
         cross join lateral (select max(r.finished_at) as turn_at from runs r
                             where r.conversation_id=d.conversation_id) t
         where d.preview_turn_at is null and t.turn_at is not null
         order by d.conversation_id limit $1",
    )
    .bind(limit)
    .fetch_all(pool)
    .await?;
    let mut filled = 0;
    let mut conn = pool.acquire().await?;
    for (conversation_id, turn_at) in todo {
        let preview = crate::preview::last_answer(&mut conn, conversation_id, turn_at).await?;
        filled += sqlx::query(
            "update conversation_derived set preview=$2,preview_turn_at=$3
             where conversation_id=$1 and preview_turn_at is null",
        )
        .bind(conversation_id)
        .bind(preview)
        .bind(turn_at)
        .execute(&mut *conn)
        .await?
        .rows_affected();
    }
    Ok(filled)
}

/// Когда хаб начал вести проекцию активности в этой базе (мс Unix). Выборки метрик,
/// снятые до этого момента, окно наблюдения для verdict не засчитывает: после рестарта
/// хаба молчание нельзя оценивать по картине до него. Отметка привязана к имени базы,
/// а не к процессу: хабы с разными базами в одном процессе (тесты) друг другу не мешают.
static PROJECTOR_STARTED_MS: std::sync::LazyLock<
    std::sync::Mutex<std::collections::HashMap<String, i64>>,
> = std::sync::LazyLock::new(Default::default);

pub fn mark_projector_started(database: &str, at: DateTime<Utc>) {
    PROJECTOR_STARTED_MS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .insert(database.to_owned(), at.timestamp_millis());
}

pub fn projector_started(database: &str) -> Option<DateTime<Utc>> {
    let ms = *PROJECTOR_STARTED_MS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .get(database)?;
    DateTime::from_timestamp_millis(ms)
}

/// Имя базы пула для отметки старта проектора.
pub fn database_of(pool: &PgPool) -> String {
    pool.connect_options()
        .get_database()
        .unwrap_or_default()
        .to_owned()
}

pub async fn run(
    pool: PgPool,
    bus: EventBus,
    config: ActivityConfig,
    machines: MachinesConfig,
    nudge_enabled: bool,
    shutdown: watch::Receiver<bool>,
) {
    crate::singleton::supervise(&pool, "activity", shutdown, || async {
        mark_projector_started(&database_of(&pool), Utc::now());
        if !nudge_enabled
            && let Err(error) =
                crate::session_tools::nudge::disable_all_on_startup(&pool, Utc::now()).await
        {
            log_error(&error);
        }
        let mut notices = bus.subscribe();
        let mut tick = tokio::time::interval(config.tick.max(Duration::from_millis(1)));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut pending: HashMap<Uuid, (Instant, Option<Notice>)> = HashMap::new();
        let mut sweep_at = None;
        let thresholds = Thresholds::from(&config);
        loop {
            let next = pending
                .values()
                .map(|(at, _)| *at)
                .chain(sweep_at)
                .min()
                .unwrap_or_else(|| Instant::now() + config.tick.max(Duration::from_millis(1)));
            tokio::select! {
                _=tick.tick()=>sweep_at=Some(Instant::now()),
                notice=notices.recv()=>match notice {
                    Ok(n) if n.scope=="*"=>sweep_at=Some(Instant::now()),
                    Ok(n) if !matches!(n.kind.as_str(),"block_delta"|"derived_changed"|"scheduled_changed")=>{
                        if let Some(id)=n.scope.strip_prefix("conversation:").and_then(|s|Uuid::parse_str(s).ok()) {
                            pending.insert(id,(Instant::now()+config.debounce,Some((*n).clone())));
                        }
                        else if n.scope.ends_with(":machines") {sweep_at.get_or_insert(Instant::now()+config.debounce);}
                    },
                    Err(broadcast::error::RecvError::Lagged(_))=>sweep_at=Some(Instant::now()),
                    Err(broadcast::error::RecvError::Closed)=>break,
                    _=>{},
                },
                _=tokio::time::sleep_until(next)=>{},
            }
            if sweep_at.is_some_and(|at| at <= Instant::now()) {
                sweep_at = None;
                match sweep(&pool).await {
                    Ok(ids) => {
                        for id in ids {
                            pending.insert(id, (Instant::now(), None));
                        }
                    }
                    Err(e) => log_error(&e),
                }
                if let Err(e) = backfill_previews(&pool, BACKFILL_BATCH).await {
                    log_error(&e);
                }
                crate::bus::warn_notification_queue(&pool).await;
            }
            let ready: Vec<_> = pending
                .iter()
                .filter(|(_, (at, _))| *at <= Instant::now())
                .map(|(id, _)| *id)
                .collect();
            if ready.is_empty() {
                continue;
            }
            let owned: HashSet<Uuid> = match sqlx::query_scalar::<_, Uuid>(
                "select id from conversations where id=any($1)",
            )
            .bind(&ready)
            .fetch_all(&pool)
            .await
            {
                Ok(ids) => ids.into_iter().collect(),
                Err(e) => {
                    log_error(&e);
                    continue;
                }
            };
            for id in ready {
                let notice = pending.remove(&id).and_then(|(_, notice)| notice);
                if !owned.contains(&id) {
                    continue;
                }
                if let Some(notice) = notice {
                    match bus::wait_visible(
                        &pool,
                        &notice,
                        crate::config::WsConfig::default().poll_interval,
                    )
                    .await
                    {
                        Ok(true) => {}
                        Ok(false) => continue,
                        Err(e) => {
                            log_error(&e);
                            continue;
                        }
                    }
                }
                if let Err(e) = refresh_live(
                    &pool,
                    id,
                    &thresholds,
                    machines.metrics_stale_after,
                    nudge_enabled,
                    Uuid::now_v7(),
                )
                .await
                {
                    log_error(&e);
                }
            }
        }
    }).await;
}

fn log_error(error: &sqlx::Error) {
    tracing::error!(kind="activity_db_error",error=%crate::dberr::describe(error),"activity refresh failed");
}

pub(crate) mod time {
    use super::*;
    pub fn serialize<S: serde::Serializer>(value: &DateTime<Utc>, s: S) -> Result<S::Ok, S::Error> {
        value
            .to_rfc3339_opts(SecondsFormat::Millis, true)
            .serialize(s)
    }
    pub fn deserialize<'de, D: serde::Deserializer<'de>>(d: D) -> Result<DateTime<Utc>, D::Error> {
        DateTime::<Utc>::deserialize(d)
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::notify::{self, PushSettings};
    use chrono::TimeDelta;

    /// Протухшая строка не должна прятать новый факт: у разговора, простоявшего
    /// дольше срока хранения событий, уведомление о потерянном владельце всё равно
    /// поднимает его на сверку.
    #[tokio::test]
    async fn sweep_repairs_a_conversation_after_a_lost_notice_past_retention() {
        let pool = crate::testkit::db().await;
        let seed = crate::testkit::seed(&pool).await;
        let thresholds = Thresholds::from(&ActivityConfig::default());
        refresh(
            &pool,
            seed.conversation_id,
            Utc::now(),
            &thresholds,
            Uuid::now_v7(),
        )
        .await
        .unwrap();
        sqlx::query(
            "update conversation_derived set updated_at=clock_timestamp()-interval '8 days'
             where conversation_id=$1",
        )
        .bind(seed.conversation_id)
        .execute(&pool)
        .await
        .unwrap();
        let mut tx = crate::db::begin(&pool).await.unwrap();
        let notice = events::append(
            &mut tx,
            NewEvent {
                scope: Scope::Conversation {
                    id: seed.conversation_id,
                },
                kind: "request_closed",
                conversation_id: Some(seed.conversation_id),
                execution_id: None,
                payload: json!({"request_id": Uuid::now_v7(), "reason": "owner_lost"}),
                correlation_id: Uuid::now_v7(),
            },
        )
        .await
        .unwrap();
        tx.commit().await.unwrap();
        let swept = sweep(&pool).await.unwrap();
        assert!(
            swept.contains(&seed.conversation_id),
            "an eight-day-old session hid a new lost notice: {swept:?}"
        );
        assert_eq!(
            refresh(
                &pool,
                seed.conversation_id,
                Utc::now(),
                &thresholds,
                Uuid::now_v7(),
            )
            .await
            .unwrap(),
            Refresh::Unchanged
        );
        let repaired: bool = sqlx::query_scalar(
            "select updated_at >= $2 from conversation_derived where conversation_id=$1",
        )
        .bind(seed.conversation_id)
        .bind(notice.committed_at)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert!(repaired, "the projection did not catch up with the notice");
    }

    /// Обход обязан видеть недавно осевшую корневую сессию столько же, сколько живёт
    /// свежесть пуша: иначе после перезапуска хаба итог в окне десяти минут теряется.
    #[tokio::test]
    async fn sweep_keeps_a_root_idle_session_within_the_push_freshness() {
        let pool = crate::testkit::db().await;
        let seed = crate::testkit::seed(&pool).await;
        notify::configure(
            &pool,
            Some(&PushSettings {
                waiting: true,
                turn_finished: true,
                failures: true,
                timezone: "UTC".into(),
            }),
        )
        .await
        .unwrap();
        refresh(
            &pool,
            seed.conversation_id,
            Utc::now() - TimeDelta::minutes(6),
            &Thresholds::from(&ActivityConfig::default()),
            Uuid::now_v7(),
        )
        .await
        .unwrap();
        sqlx::query(
            "update conversation_derived set updated_at=clock_timestamp()-interval '6 minutes'
             where conversation_id=$1",
        )
        .bind(seed.conversation_id)
        .execute(&pool)
        .await
        .unwrap();
        let swept = sweep(&pool).await.unwrap();
        assert!(swept.contains(&seed.conversation_id), "{swept:?}");
    }
}

mod optional_time {
    use super::*;
    pub fn serialize<S: serde::Serializer>(
        value: &Option<DateTime<Utc>>,
        s: S,
    ) -> Result<S::Ok, S::Error> {
        value
            .map(|v| v.to_rfc3339_opts(SecondsFormat::Millis, true))
            .serialize(s)
    }
    pub fn deserialize<'de, D: serde::Deserializer<'de>>(
        d: D,
    ) -> Result<Option<DateTime<Utc>>, D::Error> {
        Option::<DateTime<Utc>>::deserialize(d)
    }
}
