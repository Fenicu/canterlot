// Перевод уведомлений app-server в события адаптера: блоки, фазы, субагенты,
// расход, картинки и ошибки. Переводчик не паникует и сессию не завершает:
// неизвестное игнорируется с одной диагностикой на метод за исполнение.
use super::super::frame_names::object_field_names;
use super::super::labels::{command_label, cut_end};
use super::super::{AdapterEvent, BlockKind, MediaSource, ModelUsage, Phase, TodoItem, TodoStatus};
use super::rpc::RpcId;
use crate::adapter::RunEnd;
use canterlot_proto::goals::{GoalState, GoalStatus};
use serde_json::Value;
use std::collections::{HashMap, HashSet, VecDeque};
use std::fmt;
use std::path::{Path, PathBuf};
use uuid::Uuid;

/// Потолки диагностик неизвестных методов те же, что у OpenCode.
const MAX_UNKNOWN_METHODS: usize = 64;
const MAX_METHOD_CHARS: usize = 64;

/// Кадры тредов, которых ещё нет: потомок обгоняет своё объявление (живой
/// `thread/status/changed` идёт раньше `subAgentActivity`).
const MAX_ORPHAN_FRAMES: usize = 512;
/// Имя потомка без `agentPath`: режим v1 и `thread/started` без роли.
const UNNAMED_CHILD: &str = "subagent";
const RESULT_FAILED: &str = "error";
const RESULT_INTERRUPTED: &str = "interrupted";

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum TurnStatus {
    Completed,
    Interrupted,
    Failed,
    InProgress,
    Unknown,
}

impl fmt::Debug for TurnStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let name = match self {
            TurnStatus::Completed => "Completed",
            TurnStatus::Interrupted => "Interrupted",
            TurnStatus::Failed => "Failed",
            TurnStatus::InProgress => "InProgress",
            TurnStatus::Unknown => "Unknown",
        };
        f.write_str(name)
    }
}

fn parse_turn_status(status: &str) -> TurnStatus {
    match status {
        "completed" => TurnStatus::Completed,
        "interrupted" => TurnStatus::Interrupted,
        "failed" => TurnStatus::Failed,
        "inProgress" => TurnStatus::InProgress,
        _ => TurnStatus::Unknown,
    }
}

pub struct TurnErrorInfo {
    pub kind: String,
    pub http_status: Option<u16>,
    pub message: String,
}

impl fmt::Debug for TurnErrorInfo {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TurnErrorInfo")
            .field("kind", &self.kind)
            .field("http_status", &self.http_status)
            .finish_non_exhaustive()
    }
}

impl TurnErrorInfo {
    pub(super) fn code(&self) -> &str {
        if self.kind == "other" && self.message == "model_not_found" {
            "modelNotFound"
        } else {
            &self.kind
        }
    }

    fn unknown() -> Self {
        Self {
            kind: "other".into(),
            http_status: None,
            message: String::new(),
        }
    }
}

// Неизвестный тег или испорченный статус противоречит запасной причине.
// Только отсутствие сведений и явный other допускают подстановку.
fn parse_turn_error(error: &Value) -> Option<TurnErrorInfo> {
    let info = error
        .as_object()?
        .get("codexErrorInfo")
        .unwrap_or(&Value::Null);
    let (kind, http_status) = match info {
        Value::Null => ("other", None),
        Value::String(tag) => (tag.as_str(), None),
        Value::Object(map) if map.len() == 1 => {
            let (tag, data) = map.iter().next()?;
            let status = match data.as_object()?.get("httpStatusCode") {
                None | Some(Value::Null) => None,
                Some(n) => Some(u16::try_from(n.as_u64()?).ok()?),
            };
            (tag.as_str(), status)
        }
        _ => return None,
    };
    let diagnosis = canterlot_proto::codex_failure::Diagnosis::new(kind, http_status)?;
    let mut result = TurnErrorInfo {
        kind: diagnosis.code.into(),
        http_status,
        message: String::new(),
    };
    // Старый CLI вкладывал в message JSON. Сохраняем только известный код.
    if kind == "other"
        && let Some(message) = error.get("message").and_then(Value::as_str)
        && (message == "model_not_found"
            || serde_json::from_str::<Value>(message)
                .ok()
                .is_some_and(|v| {
                    v.pointer("/error/code").and_then(Value::as_str) == Some("model_not_found")
                }))
    {
        result.message = "model_not_found".into();
    }
    Some(result)
}

/// Шаг живого расхода контекста между записями `ContextProgress`.
const CONTEXT_PROGRESS_STEP: u64 = 10_000;

pub enum Translated {
    Event(AdapterEvent),
    UserMessage {
        thread_id: String,
        turn_id: String,
        client_id: Option<String>,
    },
    TurnStarted {
        turn_id: String,
    },
    TurnCompleted {
        turn_id: String,
        status: TurnStatus,
        error: Option<TurnErrorInfo>,
    },
    // Конец хода главного треда без ввода canterlot.
    UntrackedTurnEnded,
    RateLimits(Value),
    ServerRequestResolved {
        request_id: RpcId,
    },
    ItemCompleted {
        item_id: String,
        item_type: String,
        status: Option<String>,
        approved_by_cli: bool,
    },
    SettingsUpdated(Value),
    /// Полный снимок цели; `None` — цель снята.
    Goal {
        goal: Option<GoalState>,
    },
    Ignored,
}

impl fmt::Debug for Translated {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Translated::Event(event) => f.debug_tuple("Event").field(event).finish(),
            Translated::UserMessage {
                thread_id,
                turn_id,
                client_id,
            } => f
                .debug_struct("UserMessage")
                .field("thread_id", thread_id)
                .field("turn_id", turn_id)
                .field("has_client_id", &client_id.is_some())
                .finish(),
            Translated::TurnStarted { turn_id } => f
                .debug_struct("TurnStarted")
                .field("turn_id", turn_id)
                .finish(),
            Translated::TurnCompleted {
                turn_id,
                status,
                error,
            } => f
                .debug_struct("TurnCompleted")
                .field("turn_id", turn_id)
                .field("status", status)
                .field("has_error", &error.is_some())
                .finish(),
            Translated::UntrackedTurnEnded => f.write_str("UntrackedTurnEnded"),
            Translated::RateLimits(_) => f.write_str("RateLimits"),
            Translated::ServerRequestResolved { request_id } => f
                .debug_struct("ServerRequestResolved")
                .field("request_id", request_id)
                .finish(),
            Translated::ItemCompleted {
                item_id,
                item_type,
                status,
                approved_by_cli,
            } => f
                .debug_struct("ItemCompleted")
                .field("item_id", item_id)
                .field("item_type", item_type)
                .field("status", status)
                .field("approved_by_cli", approved_by_cli)
                .finish(),
            Translated::SettingsUpdated(_) => f.write_str("SettingsUpdated"),
            Translated::Goal { goal } => f
                .debug_struct("Goal")
                .field("present", &goal.is_some())
                .finish(),
            Translated::Ignored => f.write_str("Ignored"),
        }
    }
}

struct ChildInfo {
    agent: String,
    model: String,
    parent: Option<Uuid>,
    /// Агент, чей вызов породил потомка: его имя у блока результата.
    spawner: String,
    /// Итог хода потомка ещё не показан.
    running: bool,
}

struct OpenBlock {
    block_id: Uuid,
    agent: String,
    model: String,
    parent: Option<Uuid>,
    command_id: Option<Uuid>,
    item_type: String,
    result_block: Option<Uuid>,
    reasoning: Option<ReasoningState>,
    pending_diff: String,
    /// Тред и ход, открывшие элемент: чужой кадр не дописывает и не закрывает блок.
    thread_id: String,
    turn_id: String,
    /// Блок доказан как финальный текст основного ответа при открытии.
    trusted_text: bool,
    private_sound: bool,
}

struct ReasoningState {
    parts: Vec<String>,
    has_summary: bool,
    opened: bool,
}

struct UsageAcc {
    agent: String,
    model: String,
    input: u64,
    output: u64,
    cache_read: u64,
    cache_write: u64,
}

pub struct Translator {
    main_thread_id: String,
    model: String,
    workdir: Option<PathBuf>,
    children: HashMap<String, ChildInfo>,
    spawn_parents: HashMap<String, Uuid>,
    open: HashMap<String, OpenBlock>,
    active_turn: Option<(String, Uuid)>,
    usage: HashMap<(String, String), UsageAcc>,
    last_context_tokens: u64,
    last_context_window: u64,
    /// Живой расход, уже отданный `ContextProgress`: реже журнала, не чаще каждых
    /// `CONTEXT_PROGRESS_STEP` токенов.
    progress_sent: u64,
    phase: Phase,
    previous_phase: Phase,
    waiting: bool,
    tool: Option<String>,
    retry_count: u32,
    approval_items: HashSet<String>,
    unknown_methods: HashSet<String>,
    orphans: HashMap<String, Vec<(String, Value)>>,
    orphan_frames: usize,
    replay: VecDeque<(String, Value)>,
    unattributed_methods: HashSet<String>,
    late_usage_noted: bool,
    /// Последнее закрытое сжатие: повторный финиш того же элемента — дубль, а не эпизод.
    last_compaction_item: Option<String>,
    /// Сжатие главного потока началось и ещё не закрыто своим `item/completed`.
    open_compaction: bool,
    /// Категория финальной ошибки хода: hub решает по ней, продолжать ли сам.
    pending_error: Option<TurnErrorInfo>,
    error_category: Option<&'static str>,
}

impl fmt::Debug for Translator {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Translator")
            .field("main_thread_id", &self.main_thread_id)
            .field("open_blocks", &self.open.len())
            .field("children", &self.children.len())
            .field("has_active_turn", &self.active_turn.is_some())
            .field("usage_entries", &self.usage.len())
            .finish_non_exhaustive()
    }
}

fn cut120(text: &str) -> String {
    if text.chars().nth(120).is_none() {
        return text.to_owned();
    }
    let mut label: String = text.chars().take(119).collect();
    label.push('…');
    label
}

fn file_name(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}

impl Translator {
    /// Текущая опубликованная фаза перевода хода (без временных ожиданий адаптера).
    pub fn current_phase(&self) -> Phase {
        self.phase.clone()
    }

    pub fn new(main_thread_id: &str, model: &str) -> Self {
        Self {
            main_thread_id: main_thread_id.to_owned(),
            model: model.to_owned(),
            workdir: None,
            children: HashMap::new(),
            spawn_parents: HashMap::new(),
            open: HashMap::new(),
            active_turn: None,
            usage: HashMap::new(),
            last_context_tokens: 0,
            last_context_window: 0,
            progress_sent: 0,
            phase: Phase::Generating,
            previous_phase: Phase::Generating,
            waiting: false,
            tool: None,
            retry_count: 0,
            approval_items: HashSet::new(),
            unknown_methods: HashSet::new(),
            orphans: HashMap::new(),
            orphan_frames: 0,
            replay: VecDeque::new(),
            unattributed_methods: HashSet::new(),
            late_usage_noted: false,
            last_compaction_item: None,
            open_compaction: false,
            pending_error: None,
            error_category: None,
        }
    }

    // Рабочий каталог для относительных путей в сводке apply_patch.
    pub fn set_workdir(&mut self, workdir: &Path) {
        self.workdir = Some(workdir.to_owned());
    }

    // Задача 3 зовёт после ответа turn/start.
    pub fn begin_turn(&mut self, turn_id: &str, command_id: Uuid) {
        self.pending_error = None;
        self.error_category = None;
        self.active_turn = Some((turn_id.to_owned(), command_id));
        self.usage.clear();
        self.last_context_tokens = 0;
        self.last_context_window = 0;
        self.progress_sent = 0;
        self.retry_count = 0;
    }

    // Запрос разрешения по элементу пришёл серверным запросом: решал владелец, не CLI.
    pub fn note_approval(&mut self, item_id: &str) {
        self.approval_items.insert(item_id.to_owned());
    }

    pub fn approval_noted(&self, item_id: &str) -> bool {
        self.approval_items.contains(item_id)
    }

    // Смена модели ходом без уведомления от сервера (задача 7 правит оптимистично).
    pub fn set_model(&mut self, model: &str) {
        self.model = model.to_owned();
    }

    // Не-JSON строка stdout: диагностика, поток жив.
    pub fn feed_unparsed(&mut self) -> Translated {
        Translated::Event(AdapterEvent::Diagnostic {
            kind: "unparsed_line",
            event_type: "unparsed_line".into(),
            required: false,
            field_names: Vec::new(),
        })
    }

    // Категория ошибки, с которой ход кончится: `finish_turn` забирает её.
    pub fn note_error_category(&mut self, kind: &str, status: Option<u16>) {
        self.error_category = crate::adapter::retry::from_codex_failure(kind, status);
    }

    // RunFinished с расходом и контекстом; зовут на TurnCompleted главного хода.
    pub fn finish_turn(&mut self, end: RunEnd) -> AdapterEvent {
        self.pending_error = None;
        let command_id = self
            .active_turn
            .take()
            .map(|(_, id)| id)
            .unwrap_or_default();
        let mut usage: Vec<ModelUsage> = self
            .usage
            .values()
            .map(|acc| ModelUsage {
                model: acc.model.clone(),
                agent: acc.agent.clone(),
                input_tokens: acc.input,
                output_tokens: acc.output,
                cache_read_tokens: acc.cache_read,
                cache_write_tokens: acc.cache_write,
                // Цену Codex не называет: хаб считает её по таблице цен.
                cost_micro_usd: None,
                cost_partial: false,
            })
            .collect();
        usage.sort_by(|a, b| (&a.agent, &a.model).cmp(&(&b.agent, &b.model)));
        self.usage.clear();
        let error_category = if end == RunEnd::Failed {
            self.error_category.take()
        } else {
            self.error_category = None;
            None
        };
        AdapterEvent::RunFinished {
            input_command_id: command_id,
            usage,
            context_tokens: self.last_context_tokens,
            context_window_tokens: self.last_context_window,
            end,
            error_category,
        }
    }

    pub fn feed(&mut self, method: &str, params: &Value) -> Vec<Translated> {
        if method == "error" {
            return self.on_error(params);
        }
        if let Some(held) = self.hold_orphan(method, params) {
            return held;
        }
        let mut out = self.translate(method, params);
        while let Some((method, params)) = self.replay.pop_front() {
            out.extend(self.translate(&method, &params));
        }
        out
    }

    // Кадр треда, которого ещё нет: ждёт своего потомка до конца главного хода.
    fn hold_orphan(&mut self, method: &str, params: &Value) -> Option<Vec<Translated>> {
        let thread = Self::thread_of(params)?;
        if thread == self.main_thread_id
            || self.children.contains_key(thread)
            || method == "serverRequest/resolved"
        {
            return None;
        }
        if self.active_turn.is_none() || self.orphan_frames >= MAX_ORPHAN_FRAMES {
            return Some(self.unattributed(method, params));
        }
        self.orphans
            .entry(thread.to_owned())
            .or_default()
            .push((method.to_owned(), params.clone()));
        self.orphan_frames += 1;
        Some(vec![Translated::Ignored])
    }

    fn unattributed(&mut self, method: &str, params: &Value) -> Vec<Translated> {
        let name: String = method.chars().take(MAX_METHOD_CHARS).collect();
        if self.unattributed_methods.len() >= MAX_UNKNOWN_METHODS
            || !self.unattributed_methods.insert(name.clone())
        {
            return vec![Translated::Ignored];
        }
        vec![Translated::Event(AdapterEvent::Diagnostic {
            kind: "unattributed_thread_frame",
            event_type: name,
            required: false,
            field_names: object_field_names(params),
        })]
    }

    fn flush_orphans(&mut self) -> Vec<Translated> {
        let frames: Vec<_> = self.orphans.drain().flat_map(|(_, held)| held).collect();
        self.orphan_frames = 0;
        frames
            .iter()
            .flat_map(|(method, params)| self.unattributed(method, params))
            .collect()
    }

    fn adopt_child(&mut self, thread_id: &str, child: ChildInfo) {
        self.children.insert(thread_id.to_owned(), child);
        if let Some(held) = self.orphans.remove(thread_id) {
            self.orphan_frames -= held.len();
            self.replay.extend(held);
        }
    }

    // Потомок живёт и после главного хода, но занятой сессию уже не делает.
    fn translate(&mut self, method: &str, params: &Value) -> Vec<Translated> {
        let mut out = self.route(method, params);
        if self.active_turn.is_none()
            && Self::thread_of(params).is_some_and(|thread| self.children.contains_key(thread))
        {
            out.retain(|item| !matches!(item, Translated::Event(AdapterEvent::Phase { .. })));
        }
        out
    }

    fn route(&mut self, method: &str, params: &Value) -> Vec<Translated> {
        match method {
            "turn/started" => self.on_turn_started(params),
            "turn/completed" => self.on_turn_completed(params),
            "item/started" => self.on_item_started(params),
            "item/completed" => self.on_item_completed(params),
            "item/agentMessage/delta" => self.on_text_delta(params),
            "item/reasoning/summaryTextDelta" => self.on_reasoning_delta(params, true),
            "item/reasoning/textDelta" => self.on_reasoning_delta(params, false),
            "item/reasoning/summaryPartAdded" => self.on_reasoning_part(params),
            "item/commandExecution/outputDelta" => self.on_output_delta(params),
            "item/fileChange/patchUpdated" => self.on_patch_updated(params),
            "item/mcpToolCall/progress" => self.on_mcp_progress(params),
            "thread/goal/updated" => self.on_goal_updated(params),
            "thread/goal/cleared" => self.on_goal_cleared(params),
            "thread/status/changed" => self.on_status_changed(params),
            "thread/tokenUsage/updated" => self.on_token_usage(params),
            "thread/started" => self.on_thread_started(params),
            "thread/closed" => self.on_thread_closed(params),
            "thread/settings/updated" => self.on_settings_updated(params),
            "model/rerouted" => self.on_model_rerouted(params),
            "subAgentActivity" => self.on_sub_agent_activity(params),
            "serverRequest/resolved" => self.on_request_resolved(params),
            "turn/plan/updated" => self.on_plan_updated(params),
            "account/rateLimits/updated" => vec![Translated::RateLimits(
                params.get("rateLimits").cloned().unwrap_or(Value::Null),
            )],
            "mcpServer/startupStatus/updated" => vec![Translated::Ignored],
            "warning" => self.on_warning(params),
            "configWarning" => vec![self.optional("codex_config_warning")],
            "deprecationNotice" => vec![self.optional("codex_deprecation")],
            "account/updated"
            | "thread/compacted"
            | "turn/moderationMetadata"
            | "remoteControl/status/changed"
            | "thread/readState/changed"
            | "turn/diff/updated"
            | "skills/changed"
            | "fs/changed"
            | "app/list/updated" => vec![Translated::Ignored],
            _ if method.starts_with("hook/") => vec![Translated::Ignored],
            _ if method.ends_with("/requestApproval") => self.on_approval_request(params),
            _ if method == "item/tool/requestUserInput" => vec![Translated::Ignored],
            _ => self.on_unknown(method, params),
        }
    }

    fn optional(&self, kind: &'static str) -> Translated {
        Translated::Event(AdapterEvent::Diagnostic {
            kind,
            event_type: kind.into(),
            required: false,
            field_names: Vec::new(),
        })
    }

    fn on_unknown(&mut self, method: &str, params: &Value) -> Vec<Translated> {
        let name: String = method.chars().take(MAX_METHOD_CHARS).collect();
        if self.unknown_methods.len() < MAX_UNKNOWN_METHODS
            && self.unknown_methods.insert(name.clone())
        {
            vec![
                Translated::Event(AdapterEvent::Diagnostic {
                    kind: "unknown_notification",
                    event_type: name,
                    required: false,
                    field_names: object_field_names(params),
                }),
                Translated::Ignored,
            ]
        } else {
            vec![Translated::Ignored]
        }
    }

    fn thread_of(params: &Value) -> Option<&str> {
        params.get("threadId").and_then(Value::as_str)
    }

    fn is_main(&self, params: &Value) -> bool {
        Self::thread_of(params) == Some(self.main_thread_id.as_str())
    }

    fn on_turn_started(&mut self, params: &Value) -> Vec<Translated> {
        let turn_id = params
            .get("turn")
            .and_then(|t| t.get("id"))
            .and_then(Value::as_str)
            .unwrap_or_default();
        if !self.is_main(params) {
            if let Some(child) =
                Self::thread_of(params).and_then(|thread| self.children.get_mut(thread))
            {
                child.running = true;
            }
            return vec![Translated::Ignored];
        }
        self.phase = Phase::Generating;
        vec![
            Translated::Event(AdapterEvent::Phase {
                phase: Phase::Generating,
                tool_name: None,
                summary: None,
            }),
            Translated::TurnStarted {
                turn_id: turn_id.to_owned(),
            },
        ]
    }

    fn on_turn_completed(&mut self, params: &Value) -> Vec<Translated> {
        if !self.is_main(params) {
            return self.on_child_turn_completed(params);
        }
        let mut out = self.main_turn_completed(params);
        out.extend(self.flush_orphans());
        out
    }

    // Итог потомка: результат вызова, как у Claude Code. Состояние в панели идёт от него.
    fn on_child_turn_completed(&mut self, params: &Value) -> Vec<Translated> {
        let Some(child) = Self::thread_of(params).and_then(|id| self.children.get_mut(id)) else {
            return vec![Translated::Ignored];
        };
        child.running = false;
        let Some(call) = child.parent else {
            return vec![Translated::Ignored];
        };
        let (spawner, model) = (child.spawner.clone(), child.model.clone());
        let turn = params.get("turn").unwrap_or(&Value::Null);
        let summary =
            match parse_turn_status(turn.get("status").and_then(Value::as_str).unwrap_or("")) {
                TurnStatus::Failed => Some(RESULT_FAILED),
                TurnStatus::Interrupted => Some(RESULT_INTERRUPTED),
                _ => None,
            };
        self.spawn_result(call, &spawner, &model, final_message(turn), summary)
            .into()
    }

    fn spawn_result(
        &self,
        call: Uuid,
        spawner: &str,
        model: &str,
        text: String,
        summary: Option<&str>,
    ) -> [Translated; 2] {
        let block_id = Uuid::now_v7();
        [
            self.started(
                block_id,
                BlockKind::ToolResult,
                spawner,
                model,
                Some(call),
                None,
                None,
                None,
            ),
            Translated::Event(AdapterEvent::BlockFinal {
                block_id,
                text,
                summary: summary.map(str::to_owned),
            }),
        ]
    }

    /// Сервер сменился: потомки умерли с ним, и `turn/completed` от них не придёт.
    pub fn abandon_children(&mut self) -> Vec<AdapterEvent> {
        let mut gone = Vec::new();
        for child in self.children.values_mut().filter(|child| child.running) {
            child.running = false;
            if let Some(call) = child.parent {
                gone.push((call, child.spawner.clone(), child.model.clone()));
            }
        }
        gone.into_iter()
            .flat_map(|(call, spawner, model)| {
                self.spawn_result(
                    call,
                    &spawner,
                    &model,
                    String::new(),
                    Some(RESULT_INTERRUPTED),
                )
            })
            .filter_map(|item| match item {
                Translated::Event(event) => Some(event),
                _ => None,
            })
            .collect()
    }

    fn main_turn_completed(&mut self, params: &Value) -> Vec<Translated> {
        let turn = params.get("turn").unwrap_or(&Value::Null);
        let turn_id = turn
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        let active = self
            .active_turn
            .as_ref()
            .is_some_and(|(id, _)| *id == turn_id);
        if !active {
            if self.active_turn.is_some() {
                return vec![Translated::Ignored];
            }
            let mut out = self.close_open_compaction();
            out.push(Translated::UntrackedTurnEnded);
            return out;
        }
        // Поздние завершения старого хода не должны переоткрывать блоки.
        let active_command = self.active_turn.as_ref().map(|(_, id)| *id);
        self.open
            .retain(|_, block| block.command_id != active_command);
        let status = parse_turn_status(turn.get("status").and_then(Value::as_str).unwrap_or(""));
        let pending = self.pending_error.take();
        let error = if status == TurnStatus::Failed {
            let final_error = match turn.get("error") {
                None | Some(Value::Null) => Some(TurnErrorInfo::unknown()),
                Some(value) => parse_turn_error(value),
            };
            Some(match final_error {
                Some(e) if e.code() == "other" => pending.unwrap_or(e),
                Some(e) => e,
                None => TurnErrorInfo::unknown(),
            })
        } else {
            None
        };
        let context_exhausted = error
            .as_ref()
            .is_some_and(|e| e.kind == "contextWindowExceeded");
        let mut out = self.close_open_compaction();
        out.push(Translated::TurnCompleted {
            turn_id,
            status,
            error,
        });
        if context_exhausted {
            out.push(Translated::Event(AdapterEvent::ContextExhausted));
        }
        out
    }

    fn on_item_started(&mut self, params: &Value) -> Vec<Translated> {
        let item = params.get("item").unwrap_or(&Value::Null);
        let item_id = item.get("id").and_then(Value::as_str).unwrap_or_default();
        let item_type = item.get("type").and_then(Value::as_str).unwrap_or_default();
        let thread_id = Self::thread_of(params).unwrap_or_default();
        let turn_id = params
            .get("turnId")
            .and_then(Value::as_str)
            .unwrap_or_default();
        // Пустой id и повтор старта доказанного блока не начинают второй блок:
        // иначе повтор заменил бы доверенный текст новым блоком. Обычные
        // элементы сохраняют прежний путь.
        if item_id.is_empty() {
            return vec![Translated::Ignored];
        }
        if self
            .open
            .get(item_id)
            .is_some_and(|block| block.trusted_text)
        {
            return vec![Translated::Ignored];
        }
        if thread_id == self.main_thread_id {
            // Ручное сжатие стартует между ходами: активного хода и открытого
            // элемента нет, допуск ему не нужен.
            if item_type == "contextCompaction" {
                self.open_compaction = true;
                return self.context_maintenance();
            }
            let known_turn = self
                .active_turn
                .as_ref()
                .is_some_and(|(id, _)| id == turn_id);
            let known_item = self.open.contains_key(item_id);
            if !known_turn && !known_item {
                return vec![Translated::Ignored];
            }
            if item_type == "userMessage" {
                if known_item || !known_turn {
                    return vec![Translated::Ignored];
                }
                return vec![Translated::UserMessage {
                    thread_id: thread_id.to_owned(),
                    turn_id: turn_id.to_owned(),
                    client_id: item
                        .get("clientId")
                        .and_then(Value::as_str)
                        .map(str::to_owned),
                }];
            }
            return self.start_main_item(params, item, item_id, item_type);
        }
        if item_type == "userMessage" {
            return vec![Translated::Ignored];
        }
        if let Some((agent, model, parent)) = self
            .children
            .get(thread_id)
            .map(|child| (child.agent.clone(), child.model.clone(), child.parent))
        {
            // Детские ходы главный не завершают; их блоки без привязки к команде.
            return self.start_item(
                item, item_id, item_type, &agent, model, parent, None, false, thread_id, turn_id,
            );
        }
        vec![Translated::Ignored]
    }

    fn start_main_item(
        &mut self,
        params: &Value,
        item: &Value,
        item_id: &str,
        item_type: &str,
    ) -> Vec<Translated> {
        let turn_id = params
            .get("turnId")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let command_id = self
            .active_turn
            .as_ref()
            .filter(|(id, _)| *id == turn_id)
            .map(|(_, id)| *id);
        self.start_item(
            item,
            item_id,
            item_type,
            "orchestrator",
            self.model.clone(),
            None,
            command_id,
            true,
            Self::thread_of(params).unwrap_or_default(),
            turn_id,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn start_item(
        &mut self,
        item: &Value,
        item_id: &str,
        item_type: &str,
        agent: &str,
        model: String,
        parent: Option<Uuid>,
        command_id: Option<Uuid>,
        main_lane: bool,
        thread_id: &str,
        turn_id: &str,
    ) -> Vec<Translated> {
        // Только финальный текст настоящего главного треда: комментарий,
        // реплика потомка и кадр без явной фазы остаются обычным Markdown.
        let trusted_text = main_lane
            && item_type == "agentMessage"
            && item.get("phase").and_then(Value::as_str) == Some("final_answer");
        // Пустой reasoning ничего не даёт: блок откроется на первой дельте.
        if item_type == "reasoning" {
            self.open.insert(
                item_id.to_owned(),
                OpenBlock {
                    block_id: Uuid::now_v7(),
                    agent: agent.to_owned(),
                    model,
                    parent,
                    command_id,
                    item_type: item_type.to_owned(),
                    result_block: None,
                    reasoning: Some(ReasoningState {
                        parts: Vec::new(),
                        has_summary: false,
                        opened: false,
                    }),
                    pending_diff: String::new(),
                    thread_id: thread_id.to_owned(),
                    turn_id: turn_id.to_owned(),
                    trusted_text,
                    private_sound: false,
                },
            );
            // Блок откроется на первой дельте, но ход уже думает: это признак жизни.
            return vec![Translated::Event(AdapterEvent::Progress)];
        }
        // Сжатие потомка главный контекст не трогает: эпизод открывает только главный поток.
        if item_type == "contextCompaction" {
            return vec![Translated::Ignored];
        }
        if item_type == "subAgentActivity" {
            return self.on_sub_agent_item(item, agent, &model, parent, command_id);
        }
        let block_id = Uuid::now_v7();
        let mut out = Vec::new();
        match item_type {
            "agentMessage" => {
                let mut event = self.started(
                    block_id,
                    BlockKind::Text,
                    agent,
                    &model,
                    parent,
                    command_id,
                    None,
                    None,
                );
                if trusted_text
                    && let Translated::Event(AdapterEvent::BlockStarted {
                        main_assistant_text,
                        ..
                    }) = &mut event
                {
                    *main_assistant_text = true;
                }
                out.push(event);
            }
            "commandExecution" => {
                let summary = command_summary(item);
                out.push(self.started(
                    block_id,
                    BlockKind::ToolCall,
                    agent,
                    &model,
                    parent,
                    command_id,
                    Some("shell"),
                    Some(&summary),
                ));
                out.push(self.running_tool("shell"));
            }
            "fileChange" => {
                let summary = file_summary(item, self.workdir.as_deref());
                let diff = file_diff(item, self.workdir.as_deref());
                self.open.insert(
                    item_id.to_owned(),
                    OpenBlock {
                        block_id,
                        agent: agent.to_owned(),
                        model,
                        parent,
                        command_id,
                        item_type: item_type.to_owned(),
                        result_block: None,
                        reasoning: None,
                        pending_diff: diff,
                        thread_id: thread_id.to_owned(),
                        turn_id: turn_id.to_owned(),
                        trusted_text,
                        private_sound: false,
                    },
                );
                out.push(self.started(
                    block_id,
                    BlockKind::ToolCall,
                    agent,
                    &self.open[item_id].model,
                    parent,
                    command_id,
                    Some("apply_patch"),
                    Some(&summary),
                ));
                out.push(self.running_tool("apply_patch"));
                return out;
            }
            "mcpToolCall" => {
                let (name, summary) = mcp_summary(item);
                out.push(self.started(
                    block_id,
                    BlockKind::ToolCall,
                    agent,
                    &model,
                    parent,
                    command_id,
                    Some(&name),
                    Some(&summary),
                ));
                out.push(self.running_tool(&name));
            }
            "collabAgentToolCall" => {
                let (name, summary, model_override) = collab_summary(item);
                let model = model_override.unwrap_or(model);
                self.note_spawned(item, block_id, agent);
                out.push(self.started(
                    block_id,
                    BlockKind::ToolCall,
                    agent,
                    &model,
                    parent,
                    command_id,
                    Some(&name),
                    if summary.is_empty() {
                        None
                    } else {
                        Some(&summary)
                    },
                ));
                out.push(self.running_tool(&name));
                self.open.insert(
                    item_id.to_owned(),
                    OpenBlock {
                        block_id,
                        agent: agent.to_owned(),
                        model,
                        parent,
                        command_id,
                        item_type: item_type.to_owned(),
                        result_block: None,
                        reasoning: None,
                        pending_diff: String::new(),
                        thread_id: thread_id.to_owned(),
                        turn_id: turn_id.to_owned(),
                        trusted_text,
                        private_sound: false,
                    },
                );
                return out;
            }
            "webSearch" => {
                let summary = item
                    .get("query")
                    .and_then(Value::as_str)
                    .map(cut120)
                    .unwrap_or_default();
                out.push(self.started(
                    block_id,
                    BlockKind::ToolCall,
                    agent,
                    &model,
                    parent,
                    command_id,
                    Some("web_search"),
                    if summary.is_empty() {
                        None
                    } else {
                        Some(&summary)
                    },
                ));
                out.push(self.running_tool("web_search"));
            }
            "imageView" => {
                let path = item.get("path").and_then(Value::as_str).unwrap_or_default();
                out.push(self.started(
                    block_id,
                    BlockKind::ToolCall,
                    agent,
                    &model,
                    parent,
                    command_id,
                    Some("view_image"),
                    Some(&cut120(file_name(path))),
                ));
                // Сопровождение читает файл сразу; относительный путь — от workdir.
                out.push(Translated::Event(AdapterEvent::Media {
                    block_id,
                    source: MediaSource::Path(PathBuf::from(path)),
                }));
                out.push(self.running_tool("view_image"));
                self.open.insert(
                    item_id.to_owned(),
                    OpenBlock {
                        block_id,
                        agent: agent.to_owned(),
                        model,
                        parent,
                        command_id,
                        item_type: item_type.to_owned(),
                        result_block: None,
                        reasoning: None,
                        pending_diff: String::new(),
                        thread_id: thread_id.to_owned(),
                        turn_id: turn_id.to_owned(),
                        trusted_text,
                        private_sound: false,
                    },
                );
                return out;
            }
            "imageGeneration" => {
                let summary = item
                    .get("revisedPrompt")
                    .and_then(Value::as_str)
                    .map(cut120)
                    .unwrap_or_default();
                out.push(self.started(
                    block_id,
                    BlockKind::ToolCall,
                    agent,
                    &model,
                    parent,
                    command_id,
                    Some("image_generation"),
                    if summary.is_empty() {
                        None
                    } else {
                        Some(&summary)
                    },
                ));
                out.push(self.running_tool("image_generation"));
            }
            "plan" => {
                out.push(self.started(
                    block_id,
                    BlockKind::ToolCall,
                    agent,
                    &model,
                    parent,
                    command_id,
                    Some("plan"),
                    None,
                ));
                out.push(self.running_tool("plan"));
            }
            "functionCallOutput" => {
                let name = item
                    .get("name")
                    .and_then(Value::as_str)
                    .filter(|name| !name.is_empty())
                    .unwrap_or("function_call_output");
                out.push(self.started(
                    block_id,
                    BlockKind::ToolCall,
                    agent,
                    &model,
                    parent,
                    command_id,
                    Some(name),
                    None,
                ));
                out.push(self.running_tool(name));
            }
            "enteredReviewMode" | "exitedReviewMode" => {
                let (name, review) = review_summary(item_type, item);
                out.push(self.started(
                    block_id,
                    BlockKind::ToolCall,
                    agent,
                    &model,
                    parent,
                    command_id,
                    Some(name),
                    if review.is_empty() {
                        None
                    } else {
                        Some(&review)
                    },
                ));
                out.push(self.running_tool(name));
            }
            _ => {
                out.push(self.started(
                    block_id,
                    BlockKind::ToolCall,
                    agent,
                    &model,
                    parent,
                    command_id,
                    Some(item_type),
                    None,
                ));
                out.push(self.running_tool(item_type));
            }
        }
        self.open.insert(
            item_id.to_owned(),
            OpenBlock {
                block_id,
                agent: agent.to_owned(),
                model,
                parent,
                command_id,
                item_type: item_type.to_owned(),
                result_block: None,
                reasoning: None,
                pending_diff: String::new(),
                thread_id: thread_id.to_owned(),
                turn_id: turn_id.to_owned(),
                trusted_text,
                private_sound: item_type == "mcpToolCall" && sound_call(item),
            },
        );
        out
    }

    #[allow(clippy::too_many_arguments)]
    fn started(
        &self,
        block_id: Uuid,
        kind: BlockKind,
        agent: &str,
        model: &str,
        parent: Option<Uuid>,
        command_id: Option<Uuid>,
        tool_name: Option<&str>,
        summary: Option<&str>,
    ) -> Translated {
        Translated::Event(AdapterEvent::BlockStarted {
            main_assistant_text: false,
            block_id,
            kind,
            input_command_id: command_id,
            parent,
            agent: agent.to_owned(),
            model: model.to_owned(),
            tool_name: tool_name.map(str::to_owned),
            summary: summary.map(str::to_owned),
            approved_by: None,
        })
    }

    fn running_tool(&mut self, name: &str) -> Translated {
        self.phase = Phase::RunningTool;
        self.tool = Some(name.to_owned());
        Translated::Event(AdapterEvent::Phase {
            phase: Phase::RunningTool,
            tool_name: Some(name.to_owned()),
            summary: None,
        })
    }

    /// Ход кончился, а сжатие так и не завершилось: эпизод закрывается отказом, иначе он
    /// висел бы открытым и запрещал «Отправить сейчас».
    fn close_open_compaction(&mut self) -> Vec<Translated> {
        if !std::mem::take(&mut self.open_compaction) {
            return Vec::new();
        }
        self.phase = Phase::Generating;
        vec![Translated::Event(AdapterEvent::CompactionFinished {
            manual: false,
            ok: false,
            pre_tokens: 0,
            post_tokens: 0,
        })]
    }

    fn context_maintenance(&mut self) -> Vec<Translated> {
        self.phase = Phase::ContextMaintenance;
        // Кадры дают только факт сжатия без токенов и триггера: кнопка для Codex
        // отключена, поэтому эпизод всегда автоматический.
        vec![
            Translated::Event(AdapterEvent::Phase {
                phase: Phase::ContextMaintenance,
                tool_name: None,
                summary: None,
            }),
            Translated::Event(AdapterEvent::CompactionStarted { manual: false }),
        ]
    }

    fn on_item_completed(&mut self, params: &Value) -> Vec<Translated> {
        let item = params.get("item").unwrap_or(&Value::Null);
        let item_id = item.get("id").and_then(Value::as_str).unwrap_or_default();
        let item_type = item.get("type").and_then(Value::as_str).unwrap_or_default();
        if item_type == "contextCompaction" {
            // Сжатие потомка главный контекст не трогает.
            if !self.is_main(params) {
                return vec![Translated::Ignored];
            }
            // Повторный финиш того же элемента — дубль доставки, а не новый эпизод.
            if self.last_compaction_item.as_deref() == Some(item_id) {
                return vec![Translated::Ignored];
            }
            self.last_compaction_item = Some(item_id.to_owned());
            self.open_compaction = false;
            self.phase = Phase::Generating;
            // После сжатия расход начинается заново: старые проценты не должны пережить границу.
            self.last_context_tokens = 0;
            self.last_context_window = 0;
            self.progress_sent = 0;
            return vec![
                Translated::Event(AdapterEvent::Phase {
                    phase: Phase::Generating,
                    tool_name: None,
                    summary: None,
                }),
                Translated::Event(AdapterEvent::CompactionFinished {
                    manual: false,
                    ok: true,
                    pre_tokens: 0,
                    post_tokens: 0,
                }),
            ];
        }
        let thread_id = Self::thread_of(params).unwrap_or_default();
        let turn_id = params
            .get("turnId")
            .and_then(Value::as_str)
            .unwrap_or_default();
        // Противоречивая фаза не закрывает доверенный блок: настоящий финал
        // ещё может прийти. Отсутствие фазы завершение не отменяет.
        let owned = self.open.get(item_id).is_some_and(|block| {
            !block.trusted_text
                || (block.thread_id == thread_id
                    && block.turn_id == turn_id
                    && block.item_type == item_type
                    && matches!(
                        item.get("phase").and_then(Value::as_str),
                        None | Some("final_answer")
                    ))
        });
        if !owned {
            return vec![Translated::Ignored];
        }
        let Some(mut block) = self.open.remove(item_id) else {
            return vec![Translated::Ignored];
        };
        let mut out = Vec::new();
        // Отложенный reasoning: непустой финал открывает и закрывает блок парой.
        if let Some(reasoning) = block.reasoning.take() {
            let final_text = reasoning_final(item, &reasoning);
            if final_text.is_empty() {
                return vec![Translated::Ignored];
            }
            let mut out = Vec::new();
            if !reasoning.opened {
                out.push(self.started(
                    block.block_id,
                    BlockKind::Reasoning,
                    &block.agent,
                    &block.model,
                    block.parent,
                    block.command_id,
                    None,
                    None,
                ));
            }
            out.push(Translated::Event(AdapterEvent::BlockFinal {
                block_id: block.block_id,
                text: final_text,
                summary: None,
            }));
            return out;
        }
        match item_type {
            "agentMessage" => {
                let text = agent_message_text(item);
                out.push(Translated::Event(AdapterEvent::BlockFinal {
                    block_id: block.block_id,
                    text,
                    summary: None,
                }));
                // Вопрос без запроса к серверу: тред начат с инкрементальными инструментами.
                if item.get("delivery").and_then(Value::as_str) == Some("async") {
                    out.push(self.optional("codex_async_question"));
                }
            }
            "commandExecution" => {
                let status = item
                    .get("status")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let exit = item.get("exitCode").and_then(Value::as_u64);
                let summary = format!("{}, {}", command_summary(item), call_status(status, exit));
                let command = command_call_text(item);
                let output = item
                    .get("aggregatedOutput")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let result_block = block.result_block.unwrap_or_else(Uuid::now_v7);
                if block.result_block.is_none() {
                    out.push(self.started(
                        result_block,
                        BlockKind::ToolResult,
                        &block.agent,
                        &block.model,
                        Some(block.block_id),
                        block.command_id,
                        None,
                        None,
                    ));
                }
                out.push(Translated::Event(AdapterEvent::BlockFinal {
                    block_id: result_block,
                    text: output.to_owned(),
                    summary: None,
                }));
                out.push(Translated::Event(AdapterEvent::BlockFinal {
                    block_id: block.block_id,
                    text: command,
                    summary: Some(summary),
                }));
                out.push(self.item_completed(item));
                self.phase = Phase::Generating;
                out.push(Translated::Event(AdapterEvent::Phase {
                    phase: Phase::Generating,
                    tool_name: None,
                    summary: None,
                }));
            }
            "fileChange" => {
                let status = item
                    .get("status")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let summary = file_summary(item, self.workdir.as_deref());
                let diff = file_diff(item, self.workdir.as_deref());
                if !diff.is_empty() {
                    block.pending_diff = diff;
                }
                out.push(Translated::Event(AdapterEvent::BlockFinal {
                    block_id: block.block_id,
                    text: block.pending_diff,
                    summary: Some(format!("{}, {}", summary, status)),
                }));
                out.push(self.item_completed(item));
                self.phase = Phase::Generating;
                out.push(Translated::Event(AdapterEvent::Phase {
                    phase: Phase::Generating,
                    tool_name: None,
                    summary: None,
                }));
            }
            "mcpToolCall" => {
                let private = block.private_sound || sound_call(item);
                let text = if private {
                    match item.get("status").and_then(Value::as_str) {
                        Some("completed") => "completed",
                        Some("failed") => "failed",
                        _ => "unknown",
                    }
                    .to_owned()
                } else {
                    mcp_result_text(item)
                };
                let result_block = block.result_block.unwrap_or_else(Uuid::now_v7);
                if block.result_block.is_none() {
                    out.push(self.started(
                        result_block,
                        BlockKind::ToolResult,
                        &block.agent,
                        &block.model,
                        Some(block.block_id),
                        block.command_id,
                        None,
                        None,
                    ));
                }
                out.push(Translated::Event(AdapterEvent::BlockFinal {
                    block_id: result_block,
                    text,
                    summary: None,
                }));
                let arguments = if private {
                    String::new()
                } else {
                    serde_json::to_string(item.get("arguments").unwrap_or(&Value::Null))
                        .unwrap_or_default()
                };
                out.push(Translated::Event(AdapterEvent::BlockFinal {
                    block_id: block.block_id,
                    text: arguments,
                    summary: None,
                }));
                out.push(self.item_completed(item));
                self.phase = Phase::Generating;
                out.push(Translated::Event(AdapterEvent::Phase {
                    phase: Phase::Generating,
                    tool_name: None,
                    summary: None,
                }));
            }
            "collabAgentToolCall" | "webSearch" | "imageView" => {
                let mut text = String::new();
                if item_type == "collabAgentToolCall" {
                    self.note_spawned(item, block.block_id, &block.agent);
                    if is_spawn(item) {
                        let prompt = item.get("prompt").and_then(Value::as_str);
                        text = prompt.unwrap_or_default().to_owned();
                    }
                }
                if item_type == "webSearch" {
                    text = web_search_results(item);
                }
                out.push(Translated::Event(AdapterEvent::BlockFinal {
                    block_id: block.block_id,
                    text,
                    summary: None,
                }));
                if is_spawn(item) && item.get("status").and_then(Value::as_str) == Some("failed") {
                    let result = self.spawn_result(
                        block.block_id,
                        &block.agent,
                        &block.model,
                        String::new(),
                        Some(RESULT_FAILED),
                    );
                    out.extend(result);
                }
                if matches!(item_type, "collabAgentToolCall" | "webSearch") {
                    out.push(self.item_completed(item));
                }
                self.phase = Phase::Generating;
                out.push(Translated::Event(AdapterEvent::Phase {
                    phase: Phase::Generating,
                    tool_name: None,
                    summary: None,
                }));
            }
            "plan" | "functionCallOutput" | "enteredReviewMode" | "exitedReviewMode" => {
                let text = match item_type {
                    "plan" => item
                        .get("text")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_owned(),
                    "functionCallOutput" => function_output_text(item),
                    _ => review_final(item_type, item),
                };
                out.push(Translated::Event(AdapterEvent::BlockFinal {
                    block_id: block.block_id,
                    text,
                    summary: None,
                }));
                out.push(self.item_completed(item));
                self.phase = Phase::Generating;
                out.push(Translated::Event(AdapterEvent::Phase {
                    phase: Phase::Generating,
                    tool_name: None,
                    summary: None,
                }));
            }
            "imageGeneration" => {
                let status = item
                    .get("status")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let prompt = item
                    .get("revisedPrompt")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let failure = item
                    .get("failure")
                    .and_then(|failure| failure.get("type"))
                    .and_then(Value::as_str);
                // Отказ определяет только тип исхода, не текст подсказки: подсказка остаётся
                // текстом вызова, а отказ уходит в один связанный результат с сводкой ошибки.
                let failure_text = if failure == Some("usageLimitExceeded") {
                    Some("Image generation limit reached".to_owned())
                } else if status != "completed" {
                    Some(format!("image_generation failed: {status}"))
                } else {
                    None
                };
                if let Some(failure_text) = failure_text {
                    out.push(Translated::Event(AdapterEvent::BlockFinal {
                        block_id: block.block_id,
                        text: prompt.to_owned(),
                        summary: None,
                    }));
                    out.extend(self.spawn_result(
                        block.block_id,
                        &block.agent,
                        &block.model,
                        failure_text,
                        Some(RESULT_FAILED),
                    ));
                } else {
                    let saved = item
                        .get("savedPath")
                        .and_then(Value::as_str)
                        .unwrap_or_default();
                    let inline = item
                        .get("result")
                        .and_then(Value::as_str)
                        .unwrap_or_default();
                    // Картинка идёт до финала: сопровождение принимает её только вместе с блоком.
                    let text = if !saved.is_empty() {
                        out.push(Translated::Event(AdapterEvent::Media {
                            block_id: block.block_id,
                            source: MediaSource::Path(PathBuf::from(saved)),
                        }));
                        prompt.to_owned()
                    } else if !inline.is_empty() {
                        out.push(Translated::Event(AdapterEvent::Media {
                            block_id: block.block_id,
                            source: MediaSource::Base64(inline.to_owned()),
                        }));
                        prompt.to_owned()
                    } else if let Some(file_id) = item.get("fileId").and_then(Value::as_str) {
                        // Хранилище вложений CLI воркеру недоступно: остаётся только имя.
                        format!("image_generation: file {file_id} unavailable")
                    } else {
                        prompt.to_owned()
                    };
                    out.push(Translated::Event(AdapterEvent::BlockFinal {
                        block_id: block.block_id,
                        text,
                        summary: None,
                    }));
                }
                self.phase = Phase::Generating;
                out.push(Translated::Event(AdapterEvent::Phase {
                    phase: Phase::Generating,
                    tool_name: None,
                    summary: None,
                }));
            }
            _ => {
                out.push(Translated::Event(AdapterEvent::BlockFinal {
                    block_id: block.block_id,
                    text: String::new(),
                    summary: None,
                }));
                self.phase = Phase::Generating;
                out.push(Translated::Event(AdapterEvent::Phase {
                    phase: Phase::Generating,
                    tool_name: None,
                    summary: None,
                }));
            }
        }
        out
    }

    fn item_completed(&self, item: &Value) -> Translated {
        Translated::ItemCompleted {
            item_id: item
                .get("id")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned(),
            item_type: item
                .get("type")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned(),
            status: item
                .get("status")
                .and_then(Value::as_str)
                .map(str::to_owned),
            // Элемент, по которому был запрос разрешения, CLI сам не одобрял.
            approved_by_cli: !self
                .approval_items
                .contains(item.get("id").and_then(Value::as_str).unwrap_or_default()),
        }
    }

    fn on_text_delta(&mut self, params: &Value) -> Vec<Translated> {
        let item_id = params
            .get("itemId")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let delta = params
            .get("delta")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if item_id.is_empty() {
            return vec![Translated::Ignored];
        }
        let thread_id = Self::thread_of(params).unwrap_or_default();
        let turn_id = params
            .get("turnId")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let Some(block) = self.open.get(item_id) else {
            return vec![Translated::Ignored];
        };
        if block.reasoning.is_some() || block.item_type != "agentMessage" {
            return vec![Translated::Ignored];
        }
        if block.trusted_text && (block.thread_id != thread_id || block.turn_id != turn_id) {
            return vec![Translated::Ignored];
        }
        vec![Translated::Event(AdapterEvent::BlockDelta {
            block_id: block.block_id,
            append: delta.to_owned(),
        })]
    }

    fn on_reasoning_delta(&mut self, params: &Value, summary: bool) -> Vec<Translated> {
        let item_id = params
            .get("itemId")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let delta = params
            .get("delta")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if delta.is_empty() {
            return vec![Translated::Ignored];
        }
        let Some(block) = self.open.get_mut(item_id) else {
            return vec![Translated::Ignored];
        };
        if block.reasoning.is_none() {
            return vec![Translated::Ignored];
        }
        // Сырой текст идёт только пока сводки не было.
        if !summary && block.reasoning.as_ref().is_some_and(|r| r.has_summary) {
            return vec![Translated::Ignored];
        }
        let already_open = block.reasoning.as_ref().is_some_and(|r| r.opened);
        {
            let reasoning = block.reasoning.as_mut().unwrap();
            if summary {
                reasoning.has_summary = true;
            }
            if reasoning.parts.is_empty() {
                reasoning.parts.push(String::new());
            }
            reasoning.parts.last_mut().unwrap().push_str(delta);
            reasoning.opened = true;
        }
        let block_id = block.block_id;
        let mut out = Vec::new();
        if !already_open {
            let (agent, model, parent, command_id) = (
                block.agent.clone(),
                block.model.clone(),
                block.parent,
                block.command_id,
            );
            out.push(Translated::Event(AdapterEvent::BlockStarted {
                main_assistant_text: false,
                block_id,
                kind: BlockKind::Reasoning,
                input_command_id: command_id,
                parent,
                agent,
                model,
                tool_name: None,
                summary: None,
                approved_by: None,
            }));
        }
        out.push(Translated::Event(AdapterEvent::BlockDelta {
            block_id,
            append: delta.to_owned(),
        }));
        out
    }

    fn on_reasoning_part(&mut self, params: &Value) -> Vec<Translated> {
        let item_id = params
            .get("itemId")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let Some(block) = self.open.get_mut(item_id) else {
            return vec![Translated::Ignored];
        };
        let Some(reasoning) = block.reasoning.as_mut() else {
            return vec![Translated::Ignored];
        };
        let has_content = reasoning.parts.iter().any(|p| !p.is_empty());
        if !has_content {
            if reasoning.parts.is_empty() {
                reasoning.parts.push(String::new());
            }
            return vec![Translated::Ignored];
        }
        reasoning.parts.push(String::new());
        vec![Translated::Event(AdapterEvent::BlockDelta {
            block_id: block.block_id,
            append: "\n\n".into(),
        })]
    }

    fn on_output_delta(&mut self, params: &Value) -> Vec<Translated> {
        let item_id = params
            .get("itemId")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let delta = params
            .get("delta")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let Some(block) = self.open.get(item_id) else {
            return vec![Translated::Ignored];
        };
        if block.item_type != "commandExecution" {
            return vec![Translated::Ignored];
        }
        let mut out = Vec::new();
        if block.result_block.is_none() {
            let result_block = Uuid::now_v7();
            out.push(self.started(
                result_block,
                BlockKind::ToolResult,
                &block.agent,
                &block.model,
                Some(block.block_id),
                block.command_id,
                None,
                None,
            ));
            let block = self.open.get_mut(item_id).unwrap();
            block.result_block = Some(result_block);
        }
        let block = self.open.get(item_id).unwrap();
        out.push(Translated::Event(AdapterEvent::BlockDelta {
            block_id: block.result_block.unwrap(),
            append: delta.to_owned(),
        }));
        out
    }

    fn on_patch_updated(&mut self, params: &Value) -> Vec<Translated> {
        let item_id = params
            .get("itemId")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let Some(block) = self.open.get_mut(item_id) else {
            return vec![Translated::Ignored];
        };
        if block.item_type != "fileChange" {
            return vec![Translated::Ignored];
        }
        if let Some(diff) = params.get("diff").and_then(Value::as_str) {
            block.pending_diff = diff.to_owned();
        } else if let Some(changes) = params.get("changes") {
            let diff = extract_diffs(changes, self.workdir.as_deref());
            if !diff.is_empty() {
                block.pending_diff = diff;
            }
        }
        vec![Translated::Ignored]
    }

    fn on_mcp_progress(&mut self, params: &Value) -> Vec<Translated> {
        let item_id = params
            .get("itemId")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if self
            .open
            .get(item_id)
            .is_none_or(|block| block.private_sound)
        {
            return vec![Translated::Ignored];
        }
        let message = params
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or_default();
        vec![Translated::Event(AdapterEvent::Phase {
            phase: Phase::RunningTool,
            tool_name: None,
            summary: if message.is_empty() {
                None
            } else {
                Some(message.to_owned())
            },
        })]
    }

    /// Разбор `ThreadGoal` из уведомления и ответа `thread/goal/*`. Незнакомый
    /// статус или отсутствие формулировки не обрывают ход: кадр игнорируется.
    pub fn goal_from_value(value: &Value) -> Option<GoalState> {
        let objective = value.get("objective")?.as_str()?.to_owned();
        let status = GoalStatus::parse(value.get("status")?.as_str()?)?;
        let number = |key: &str| value.get(key).and_then(Value::as_i64).unwrap_or(0);
        let optional = |key: &str| value.get(key).and_then(Value::as_i64);
        Some(
            GoalState {
                objective,
                status,
                tokens_used: number("tokensUsed"),
                time_used_seconds: number("timeUsedSeconds"),
                token_budget: optional("tokenBudget"),
                turns_used: None,
                updated_at_ms: optional("updatedAt").unwrap_or_else(|| number("createdAt")),
            }
            .bounded(),
        )
    }

    fn on_goal_updated(&mut self, params: &Value) -> Vec<Translated> {
        if !self.is_main(params) {
            return vec![Translated::Ignored];
        }
        match params.get("goal").and_then(Self::goal_from_value) {
            Some(goal) => vec![Translated::Goal { goal: Some(goal) }],
            None => vec![self.optional("codex_goal_invalid")],
        }
    }

    fn on_goal_cleared(&mut self, params: &Value) -> Vec<Translated> {
        if !self.is_main(params) {
            return vec![Translated::Ignored];
        }
        vec![Translated::Goal { goal: None }]
    }

    fn on_status_changed(&mut self, params: &Value) -> Vec<Translated> {
        if !self.is_main(params) {
            return vec![Translated::Ignored];
        }
        let status = params.get("status").unwrap_or(&Value::Null);
        if status.get("type").and_then(Value::as_str) == Some("systemError") {
            return vec![Translated::Event(AdapterEvent::Diagnostic {
                kind: "codex_system_error",
                event_type: "codex_system_error".into(),
                required: false,
                field_names: Vec::new(),
            })];
        }
        // Вне хода запрос сразу отклоняется: фаза ожидания держала бы очередь хаба.
        if self.active_turn.is_none() {
            return vec![Translated::Ignored];
        }
        let flags: Vec<&str> = status
            .get("activeFlags")
            .and_then(Value::as_array)
            .map(|flags| flags.iter().filter_map(Value::as_str).collect())
            .unwrap_or_default();
        let waiting = if flags.contains(&"waitingOnApproval") {
            Some(Phase::AwaitingPermission)
        } else if flags.contains(&"waitingOnUserInput") {
            Some(Phase::AwaitingAnswer)
        } else {
            None
        };
        let in_wait = matches!(
            self.phase,
            Phase::AwaitingPermission | Phase::AwaitingAnswer
        );
        if let Some(phase) = waiting {
            if !in_wait {
                self.previous_phase = self.phase.clone();
            }
            self.phase = phase.clone();
            self.waiting = true;
            return vec![Translated::Event(AdapterEvent::Phase {
                phase,
                tool_name: None,
                summary: None,
            })];
        }
        if !self.waiting {
            return vec![Translated::Ignored];
        }
        // Флаг снят, а элемент мог начаться за время ожидания: последней ушла фаза
        // ожидания от самого запроса, поэтому текущая отправляется в любом случае.
        self.waiting = false;
        if in_wait {
            self.phase = self.previous_phase.clone();
        }
        let tool_name = if matches!(self.phase, Phase::RunningTool) {
            self.tool.clone()
        } else {
            None
        };
        vec![Translated::Event(AdapterEvent::Phase {
            phase: self.phase.clone(),
            tool_name,
            summary: None,
        })]
    }

    fn on_token_usage(&mut self, params: &Value) -> Vec<Translated> {
        let thread_id = Self::thread_of(params).unwrap_or_default();
        let turn_id = params
            .get("turnId")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let usage = params.get("tokenUsage").unwrap_or(&Value::Null);
        let last = usage.get("last").unwrap_or(&Value::Null);
        let get = |key: &str| last.get(key).and_then(Value::as_u64).unwrap_or(0);
        let input = get("inputTokens").saturating_sub(get("cachedInputTokens"));
        if thread_id == self.main_thread_id {
            if self
                .active_turn
                .as_ref()
                .is_some_and(|(id, _)| id == turn_id)
            {
                let key = ("orchestrator".to_owned(), self.model.clone());
                let acc = self.usage.entry(key.clone()).or_insert(UsageAcc {
                    agent: key.0,
                    model: key.1,
                    input: 0,
                    output: 0,
                    cache_read: 0,
                    cache_write: 0,
                });
                acc.input += input;
                acc.output += get("outputTokens");
                acc.cache_read += get("cachedInputTokens");
                acc.cache_write += get("cacheWriteInputTokens");
                self.last_context_tokens =
                    last.get("totalTokens").and_then(Value::as_u64).unwrap_or(0);
                self.last_context_window = usage
                    .get("modelContextWindow")
                    .and_then(Value::as_u64)
                    .unwrap_or(0);
                // Живой расход в ходу: реже журнала, иначе болтливый ход зальёт хаб.
                if self.last_context_tokens >= self.progress_sent + CONTEXT_PROGRESS_STEP {
                    self.progress_sent = self.last_context_tokens;
                    return vec![Translated::Event(AdapterEvent::ContextProgress {
                        context_tokens: self.last_context_tokens,
                        context_window_tokens: self.last_context_window,
                    })];
                }
            }
            return vec![Translated::Ignored];
        }
        // Расход ребёнка засчитывается, пока жив главный ход.
        if self.active_turn.is_none() {
            if self.children.contains_key(thread_id) && !self.late_usage_noted {
                self.late_usage_noted = true;
                return vec![self.optional("child_usage_outside_turn")];
            }
            return vec![Translated::Ignored];
        }
        if let Some(child) = self.children.get(thread_id) {
            let key = (child.agent.clone(), child.model.clone());
            let acc = self.usage.entry(key.clone()).or_insert(UsageAcc {
                agent: key.0,
                model: key.1,
                input: 0,
                output: 0,
                cache_read: 0,
                cache_write: 0,
            });
            acc.input += input;
            acc.output += get("outputTokens");
            acc.cache_read += get("cachedInputTokens");
            acc.cache_write += get("cacheWriteInputTokens");
        }
        vec![Translated::Ignored]
    }

    /// План хода приходит целиком; детский поток пишет в дорожку своего вызова.
    fn on_plan_updated(&self, params: &Value) -> Vec<Translated> {
        let thread_id = Self::thread_of(params).unwrap_or_default();
        let lane = if thread_id == self.main_thread_id {
            None
        } else {
            match self.children.get(thread_id) {
                Some(ChildInfo {
                    parent: Some(block),
                    ..
                }) => Some(*block),
                Some(_) => return vec![self.optional("todo_lane_unknown")],
                None => return vec![Translated::Ignored],
            }
        };
        let Some(plan) = params.get("plan").and_then(Value::as_array) else {
            return vec![Translated::Ignored];
        };
        let items = plan
            .iter()
            .filter_map(|step| {
                Some(TodoItem {
                    text: step.get("step")?.as_str()?.to_owned(),
                    status: match step.get("status").and_then(Value::as_str) {
                        Some("inProgress") => TodoStatus::InProgress,
                        Some("completed") => TodoStatus::Completed,
                        _ => TodoStatus::Pending,
                    },
                })
            })
            .collect();
        vec![Translated::Event(AdapterEvent::TodoUpdated { lane, items })]
    }

    // В 0.164 потомок этого кадра не шлёт; остаётся для имени, если он появится.
    fn on_thread_started(&mut self, params: &Value) -> Vec<Translated> {
        let thread = params.get("thread").unwrap_or(&Value::Null);
        let id = thread.get("id").and_then(Value::as_str).unwrap_or_default();
        if thread
            .get("parentThreadId")
            .and_then(Value::as_str)
            .is_none()
        {
            return if id == self.main_thread_id {
                vec![Translated::Ignored]
            } else {
                self.unattributed("thread/started", params)
            };
        }
        let name = thread
            .get("agentRole")
            .and_then(Value::as_str)
            .or_else(|| thread.get("agentNickname").and_then(Value::as_str))
            .map(str::to_owned);
        let model = thread
            .get("model")
            .and_then(Value::as_str)
            .map(str::to_owned);
        if let Some(child) = self.children.get_mut(id) {
            child.agent = name.unwrap_or_else(|| child.agent.clone());
            child.model = model.unwrap_or_else(|| child.model.clone());
            return vec![Translated::Ignored];
        }
        let child = ChildInfo {
            agent: name.unwrap_or_else(|| UNNAMED_CHILD.to_owned()),
            model: model.unwrap_or_else(|| self.model.clone()),
            parent: self.spawn_parents.get(id).copied(),
            spawner: "orchestrator".to_owned(),
            running: true,
        };
        self.adopt_child(id, child);
        vec![Translated::Ignored]
    }

    fn on_thread_closed(&mut self, params: &Value) -> Vec<Translated> {
        if !self.is_main(params) {
            return vec![Translated::Ignored];
        }
        vec![Translated::Event(AdapterEvent::Diagnostic {
            kind: "thread_closed",
            event_type: "thread_closed".into(),
            required: true,
            field_names: Vec::new(),
        })]
    }

    fn on_settings_updated(&mut self, params: &Value) -> Vec<Translated> {
        if !self.is_main(params) {
            return vec![Translated::Ignored];
        }
        let settings = params.get("threadSettings").cloned().unwrap_or(Value::Null);
        if let Some(model) = settings.get("model").and_then(Value::as_str) {
            self.model = model.to_owned();
        }
        vec![Translated::SettingsUpdated(settings)]
    }

    fn on_model_rerouted(&mut self, params: &Value) -> Vec<Translated> {
        if !self.is_main(params) {
            return vec![Translated::Ignored];
        }
        if let Some(model) = params
            .get("toModel")
            .and_then(Value::as_str)
            .or_else(|| params.get("model").and_then(Value::as_str))
        {
            self.model = model.to_owned();
        }
        vec![Translated::Ignored]
    }

    // Режим v1: id потомка приходит только к завершению вызова, модель там же.
    fn note_spawned(&mut self, item: &Value, block_id: Uuid, spawner: &str) {
        if !is_spawn(item) {
            return;
        }
        let model = requested_model(item).unwrap_or(&self.model).to_owned();
        let receivers = item
            .get("receiverThreadIds")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_str);
        for child_id in receivers {
            self.spawn_parents.insert(child_id.to_owned(), block_id);
            if let Some(child) = self.children.get_mut(child_id) {
                child.parent = Some(block_id);
                child.spawner = spawner.to_owned();
                continue;
            }
            let child = ChildInfo {
                agent: UNNAMED_CHILD.to_owned(),
                model: model.clone(),
                parent: Some(block_id),
                spawner: spawner.to_owned(),
                running: true,
            };
            self.adopt_child(child_id, child);
        }
    }

    // Режим v2: элемент сообщает о потомке, вызова инструмента в кадрах нет, поэтому
    // вызов делает сам переводчик. Текст задачи в 0.164 зашифрован, имя берётся из пути.
    fn on_sub_agent_item(
        &mut self,
        item: &Value,
        agent: &str,
        model: &str,
        parent: Option<Uuid>,
        command_id: Option<Uuid>,
    ) -> Vec<Translated> {
        let path = item.get("agentPath").and_then(Value::as_str);
        let kind = item.get("kind").and_then(Value::as_str).unwrap_or_default();
        let mut out = Vec::new();
        if let Some(thread) = item.get("agentThreadId").and_then(Value::as_str) {
            let known = self.children.get(thread);
            if known.is_none() || (kind == "started" && known.is_some_and(|c| c.parent.is_none())) {
                let block_id = Uuid::now_v7();
                out.push(self.started(
                    block_id,
                    BlockKind::ToolCall,
                    agent,
                    model,
                    parent,
                    command_id,
                    Some("spawn_agent"),
                    None,
                ));
                out.push(Translated::Event(AdapterEvent::BlockFinal {
                    block_id,
                    text: path.unwrap_or_default().to_owned(),
                    summary: None,
                }));
                let child = ChildInfo {
                    agent: known
                        .map(|child| child.agent.clone())
                        .unwrap_or_else(|| agent_name(path)),
                    model: requested_model(item).unwrap_or(model).to_owned(),
                    parent: Some(block_id),
                    spawner: agent.to_owned(),
                    running: true,
                };
                self.adopt_child(thread, child);
            }
        }
        let name = item
            .get("agentThreadId")
            .and_then(Value::as_str)
            .and_then(|thread| self.children.get(thread))
            .map_or(UNNAMED_CHILD, |child| child.agent.as_str());
        out.push(Translated::Event(AdapterEvent::Phase {
            phase: Phase::Generating,
            tool_name: None,
            summary: Some(format!("Субагент {name}: {kind}")),
        }));
        out
    }

    fn on_sub_agent_activity(&mut self, params: &Value) -> Vec<Translated> {
        let name = params
            .get("agentName")
            .and_then(Value::as_str)
            .unwrap_or("subagent");
        let kind = params
            .get("kind")
            .and_then(Value::as_str)
            .unwrap_or_default();
        vec![Translated::Event(AdapterEvent::Phase {
            phase: Phase::Generating,
            tool_name: None,
            summary: Some(format!("Субагент {name}: {kind}")),
        })]
    }

    fn on_request_resolved(&mut self, params: &Value) -> Vec<Translated> {
        let request_id = params.get("requestId").cloned().unwrap_or(Value::Null);
        let id = match serde_json::from_value::<RpcId>(request_id) {
            Ok(id) => id,
            Err(_) => return vec![Translated::Ignored],
        };
        vec![Translated::ServerRequestResolved { request_id: id }]
    }

    fn on_error(&mut self, params: &Value) -> Vec<Translated> {
        if !self.is_main(params)
            || !self.active_turn.as_ref().is_some_and(|(id, _)| {
                !id.trim().is_empty()
                    && params.get("turnId").and_then(Value::as_str) == Some(id.as_str())
            })
        {
            return vec![Translated::Ignored];
        }
        match params.get("willRetry").and_then(Value::as_bool) {
            Some(false) => {
                self.pending_error = params.get("error").and_then(parse_turn_error);
                return vec![Translated::Ignored];
            }
            None => return vec![Translated::Ignored],
            Some(true) => {}
        }
        self.retry_count += 1;
        let n = self.retry_count;
        self.phase = Phase::Generating;
        vec![Translated::Event(AdapterEvent::Phase {
            phase: Phase::Generating,
            tool_name: None,
            summary: Some(format!("повтор запроса к модели ({n})")),
        })]
    }

    fn on_warning(&mut self, params: &Value) -> Vec<Translated> {
        let message = params
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if message.starts_with("Under-development features enabled:") {
            return vec![Translated::Ignored];
        }
        if self.active_turn.is_none() {
            return vec![Translated::Event(AdapterEvent::Diagnostic {
                kind: "codex_warning",
                event_type: "codex_warning".into(),
                required: false,
                field_names: Vec::new(),
            })];
        }
        let command_id = self.active_turn.as_ref().map(|(_, id)| *id);
        let block_id = Uuid::now_v7();
        vec![
            Translated::Event(AdapterEvent::BlockStarted {
                main_assistant_text: false,
                block_id,
                kind: BlockKind::Warning,
                input_command_id: command_id,
                parent: None,
                agent: "orchestrator".into(),
                model: self.model.clone(),
                tool_name: None,
                summary: None,
                approved_by: None,
            }),
            Translated::Event(AdapterEvent::BlockFinal {
                block_id,
                text: message.to_owned(),
                summary: None,
            }),
        ]
    }

    fn on_approval_request(&mut self, params: &Value) -> Vec<Translated> {
        // Задача 4 разбирает запрос сама; здесь только метка для ItemCompleted.
        if let Some(item_id) = params.get("itemId").and_then(Value::as_str) {
            self.approval_items.insert(item_id.to_owned());
        }
        vec![Translated::Ignored]
    }
}

/// Хаб отдаёт в истории первые 4096 байт текста вызова: конверт с папкой не должен
/// отнимать место у самой команды — иначе её копия станет короче кадра.
const CALL_TEXT_PREVIEW_BYTES: usize = 4096;

/// Текст вызова команды: карточка берёт папку исполнения из входа, поэтому она стоит
/// рядом с командой. Кадр без папки остаётся голой командой, как и раньше.
fn command_call_text(item: &Value) -> String {
    let command = item
        .get("command")
        .and_then(Value::as_str)
        .unwrap_or_default();
    match item
        .get("cwd")
        .and_then(Value::as_str)
        .filter(|dir| !dir.is_empty())
    {
        Some(dir) => {
            let text = serde_json::json!({"command": command, "cwd": dir}).to_string();
            if text.len() > CALL_TEXT_PREVIEW_BYTES {
                command.to_owned()
            } else {
                text
            }
        }
        None => command.to_owned(),
    }
}

fn command_summary(item: &Value) -> String {
    let actions = item
        .get("commandActions")
        .and_then(Value::as_array)
        .map(|actions| {
            actions
                .iter()
                .filter_map(|a| a.get("command").and_then(Value::as_str))
                .collect::<Vec<_>>()
                .join("; ")
        })
        .unwrap_or_default();
    if actions.is_empty() {
        cut120(command_label(
            item.get("command")
                .and_then(Value::as_str)
                .unwrap_or_default(),
        ))
    } else {
        cut120(&actions)
    }
}

fn call_status(status: &str, exit: Option<u64>) -> String {
    match (status, exit) {
        ("completed", Some(code)) => format!("exit {code}"),
        ("completed", None) => "completed".into(),
        ("failed", Some(code)) => format!("exit {code}"),
        ("failed", None) => "failed".into(),
        ("declined", _) => "declined".into(),
        (other, _) => other.to_owned(),
    }
}

fn relative_path<'a>(path: &'a str, workdir: Option<&Path>) -> &'a str {
    match workdir {
        Some(root) => path
            .strip_prefix(root.to_string_lossy().as_ref())
            .map(|rest| rest.trim_prefix('/'))
            .unwrap_or(path),
        None => path,
    }
}

fn file_summary(item: &Value, workdir: Option<&Path>) -> String {
    let paths = item
        .get("changes")
        .and_then(Value::as_array)
        .map(|changes| {
            changes
                .iter()
                .filter_map(|c| c.get("path").and_then(Value::as_str))
                .map(|p| relative_path(p, workdir))
                .collect::<Vec<_>>()
                .join(", ")
        })
        .unwrap_or_default();
    cut120(&paths)
}

// Содержимое нового или удалённого файла: каждая строка с знаком и переводом.
fn content_lines(content: &str, sign: char) -> (usize, String) {
    let lines: Vec<&str> = content.lines().collect();
    let count = lines.len();
    let mut out = String::new();
    for line in lines {
        out.push(sign);
        out.push_str(line);
        out.push('\n');
    }
    (count, out)
}

// Тело правки уже несёт свою шапку — вторую добавлять нельзя.
fn has_diff_headers(body: &str) -> bool {
    let mut lines = body.lines();
    lines.next().is_some_and(|line| line.starts_with("--- "))
        && lines.next().is_some_and(|line| line.starts_with("+++ "))
}

// Каждая секция заканчивается переводом строки перед следующей шапкой.
fn finish_section(out: &mut String, body: &str) {
    out.push_str(body);
    if !body.is_empty() && !body.ends_with('\n') {
        out.push('\n');
    }
}

fn extract_diffs(changes: &Value, workdir: Option<&Path>) -> String {
    let Some(changes) = changes.as_array() else {
        return String::new();
    };
    let mut out = String::new();
    for change in changes {
        let path = change
            .get("path")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let rel = relative_path(path, workdir);
        let body = change
            .get("diff")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let kind = change
            .get("kind")
            .and_then(|kind| kind.get("type"))
            .and_then(Value::as_str)
            .unwrap_or("update");
        match kind {
            "add" => {
                out.push_str("--- /dev/null\n+++ b/");
                out.push_str(rel);
                out.push('\n');
                let (count, lines) = content_lines(body, '+');
                if count > 0 {
                    out.push_str(&format!("@@ -0,0 +1,{count} @@\n"));
                    out.push_str(&lines);
                }
            }
            "delete" => {
                out.push_str("--- a/");
                out.push_str(rel);
                out.push_str("\n+++ /dev/null\n");
                let (count, lines) = content_lines(body, '-');
                if count > 0 {
                    out.push_str(&format!("@@ -1,{count} +0,0 @@\n"));
                    out.push_str(&lines);
                }
            }
            _ => {
                if !has_diff_headers(body) {
                    let new_path = change
                        .get("kind")
                        .and_then(|kind| kind.get("move_path"))
                        .and_then(Value::as_str)
                        .map(|path| relative_path(path, workdir))
                        .unwrap_or(rel);
                    out.push_str("--- a/");
                    out.push_str(rel);
                    out.push_str("\n+++ b/");
                    out.push_str(new_path);
                    out.push('\n');
                }
                finish_section(&mut out, body);
            }
        }
    }
    out
}

fn file_diff(item: &Value, workdir: Option<&Path>) -> String {
    item.get("changes")
        .map(|changes| extract_diffs(changes, workdir))
        .unwrap_or_default()
}

// В аргументах и ответах Sound бывают подписанные ссылки и состояние генерации.
// В ленту попадают статус вызова и только явно переданные через share_file файлы.
fn sound_call(item: &Value) -> bool {
    item.get("server").and_then(Value::as_str) == Some("codex_apps")
        && item
            .get("tool")
            .and_then(Value::as_str)
            .is_some_and(|tool| tool.starts_with("sound_"))
}

fn mcp_summary(item: &Value) -> (String, String) {
    let name = format!(
        "{}.{}",
        item.get("server")
            .and_then(Value::as_str)
            .unwrap_or_default(),
        item.get("tool").and_then(Value::as_str).unwrap_or_default()
    );
    if sound_call(item) {
        return (name, String::new());
    }
    let summary = item
        .get("arguments")
        .and_then(Value::as_object)
        .and_then(|args| args.iter().filter_map(|(_, v)| v.as_str()).next())
        .map(cut120)
        .unwrap_or_default();
    (name, summary)
}

fn collab_summary(item: &Value) -> (String, String, Option<String>) {
    match item.get("tool").and_then(Value::as_str) {
        Some("spawnAgent") => (
            "spawn_agent".into(),
            item.get("prompt")
                .and_then(Value::as_str)
                .map(cut120)
                .unwrap_or_default(),
            requested_model(item).map(str::to_owned),
        ),
        Some(tool) => (tool.to_owned(), String::new(), None),
        None => ("collabAgentToolCall".into(), String::new(), None),
    }
}

fn is_spawn(item: &Value) -> bool {
    item.get("type").and_then(Value::as_str) == Some("collabAgentToolCall")
        && item.get("tool").and_then(Value::as_str) == Some("spawnAgent")
}

// На старте spawnAgent модель пустая, настоящая приходит с завершением.
fn requested_model(item: &Value) -> Option<&str> {
    item.get("model")
        .and_then(Value::as_str)
        .filter(|model| !model.is_empty())
}

fn agent_name(path: Option<&str>) -> String {
    path.and_then(|path| path.rsplit('/').next())
        .filter(|name| !name.is_empty())
        .unwrap_or(UNNAMED_CHILD)
        .to_owned()
}

// Последнее сообщение потомка, иначе текст ошибки хода.
fn final_message(turn: &Value) -> String {
    let items = turn.get("items").and_then(Value::as_array);
    items
        .into_iter()
        .flatten()
        .rev()
        .find(|item| item.get("type").and_then(Value::as_str) == Some("agentMessage"))
        .and_then(|item| item.get("text").and_then(Value::as_str))
        .or_else(|| {
            turn.get("error")
                .and_then(|error| error.get("message"))
                .and_then(Value::as_str)
        })
        .unwrap_or_default()
        .to_owned()
}

fn mcp_result_text(item: &Value) -> String {
    if let Some(content) = item
        .get("result")
        .and_then(|r| r.get("content"))
        .and_then(Value::as_array)
    {
        let texts: Vec<&str> = content
            .iter()
            .filter_map(|part| {
                if part.get("type").and_then(Value::as_str) == Some("text") {
                    part.get("text").and_then(Value::as_str)
                } else {
                    None
                }
            })
            .collect();
        if !texts.is_empty() {
            return texts.join("\n");
        }
    }
    item.get("error")
        .and_then(|e| e.get("message"))
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned()
}

/// Результаты поиска приходят непрозрачным JSON: показываем заголовок и адрес.
const MAX_SEARCH_RESULTS: usize = 10;
const SEARCH_LINE_BYTES: usize = 240;

fn web_search_results(item: &Value) -> String {
    item.get("results")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .take(MAX_SEARCH_RESULTS)
        .filter_map(|result| {
            // Новые виды результатов кладут поля на уровень ниже: смотрим и туда.
            let inner = result
                .get("result")
                .filter(|value| value.is_object())
                .unwrap_or(result);
            let field = |key: &str| {
                result
                    .get(key)
                    .and_then(Value::as_str)
                    .filter(|text| !text.is_empty())
                    .or_else(|| {
                        inner
                            .get(key)
                            .and_then(Value::as_str)
                            .filter(|text| !text.is_empty())
                    })
            };
            match (field("title"), field("url")) {
                (Some(title), Some(url)) => {
                    Some(cut_end(&format!("{title} — {url}"), SEARCH_LINE_BYTES))
                }
                (Some(title), None) => Some(cut_end(title, SEARCH_LINE_BYTES)),
                (None, Some(url)) => Some(cut_end(url, SEARCH_LINE_BYTES)),
                (None, None) => None,
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

// Строка или текстовые части массива: картинки и прочее в тексте блока не нужны.
fn function_output_text(item: &Value) -> String {
    match item.get("output") {
        Some(Value::String(text)) => text.clone(),
        Some(Value::Array(parts)) => parts
            .iter()
            .filter_map(|part| part.get("text").and_then(Value::as_str))
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

fn review_summary(item_type: &str, item: &Value) -> (&'static str, String) {
    let name = if item_type == "enteredReviewMode" {
        "enter_review_mode"
    } else {
        "exit_review_mode"
    };
    let review = item
        .get("review")
        .and_then(Value::as_str)
        .filter(|review| !review.is_empty())
        .map(cut120)
        .unwrap_or_default();
    (name, review)
}

fn review_final(item_type: &str, item: &Value) -> String {
    let (_, review) = review_summary(item_type, item);
    let lead = if item_type == "enteredReviewMode" {
        "Entered review mode"
    } else {
        "Exited review mode"
    };
    if review.is_empty() {
        lead.to_owned()
    } else {
        format!("{lead}: {review}")
    }
}

/// Асинхронный вопрос без карточки: варианты идут текстом, чтобы владелец ответил репликой.
fn agent_message_text(item: &Value) -> String {
    let text = item.get("text").and_then(Value::as_str).unwrap_or_default();
    let questions = item
        .get("questions")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or_default();
    if questions.is_empty() {
        return text.to_owned();
    }
    let mut sections = Vec::new();
    if !text.is_empty() {
        sections.push(text.to_owned());
    }
    let mut lines = vec!["Questions:".to_owned()];
    for (index, question) in questions.iter().enumerate() {
        let Some(title) = question.get("title").and_then(Value::as_str) else {
            continue;
        };
        if title.is_empty() {
            continue;
        }
        lines.push(format!("{}. {title}", index + 1));
        for option in question
            .get("options")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
        {
            lines.push(format!("   - {option}"));
        }
    }
    sections.push(lines.join("\n"));
    sections.join("\n\n")
}

fn reasoning_final(item: &Value, reasoning: &ReasoningState) -> String {
    let stream = reasoning.parts.join("\n\n");
    if reasoning.has_summary || !stream.trim().is_empty() {
        if stream.is_empty() {
            summary_of(item)
        } else {
            stream
        }
    } else {
        content_of(item)
    }
}

fn summary_of(item: &Value) -> String {
    item.get("summary")
        .and_then(Value::as_array)
        .map(|parts| {
            parts
                .iter()
                .filter_map(Value::as_str)
                .collect::<Vec<_>>()
                .join("\n\n")
        })
        .unwrap_or_default()
}

fn content_of(item: &Value) -> String {
    item.get("content")
        .and_then(Value::as_array)
        .map(|parts| {
            parts
                .iter()
                .filter_map(Value::as_str)
                .collect::<Vec<_>>()
                .join("\n\n")
        })
        .unwrap_or_default()
}
