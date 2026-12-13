//! Протокол гейта Pi: разбор уведомлений и подтверждений, ожидающие решения
//! карточки и порядок отказа при сужении режима или прерывании.
//!
//! Уведомление гейта — единственный источник правды о вызове: оно приходит и
//! для вложенных вызовов codemode, у которых нет `toolcall_end` в ленте. Всё,
//! что не совпало по nonce, — чужой диалог расширения владельца.

use super::events::RunMode;
use crate::adapter::{TodoItem, TodoStatus};
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap};

pub const GATE_MARKER: &str = "canterlot.gate";
pub const DECISION_MARKER: &str = "canterlot.decision";
pub const QUESTION_MARKER: &str = "canterlot.question";
pub const ANSWER_MARKER: &str = "canterlot.answer";
/// Уведомление инструмента `todo_write`: проверенный полный список задач.
pub const TODO_MARKER: &str = "canterlot.todo";
pub const TODO_TOOL: &str = "todo_write";
pub const PERMISSION_TITLE_PREFIX: &str = "canterlot.permission:";
pub const QUESTION_TITLE_PREFIX: &str = "canterlot.question:";
/// Столько вопросов показывает карточка и принимает `valid_decision`.
pub const MAX_QUESTIONS: usize = 4;
/// Вариантов в карточке чужого `select`: больше не помещается в запрос к владельцу.
pub const MAX_SELECT_OPTIONS: usize = 50;
/// Потолок карточки вопроса: тот же запас, что у карточки разрешения.
pub const QUESTION_PAYLOAD_LIMIT: usize = 240_000;
/// Пределы списка задач — те же, что у супервизора (`supervisor::bounds`):
/// столько пунктов, столько байт текста и столько байт всей записи.
pub const MAX_TODO_ITEMS: usize = 256;
pub const MAX_TODO_TEXT_BYTES: usize = 4_096;
pub const MAX_TODO_BYTES: usize = 262_144;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GateDecision {
    Free,
    Ask,
    Deny,
}

#[derive(Clone, Debug, PartialEq)]
pub struct GateNotice {
    pub tool_call_id: String,
    pub parent_tool_call_id: Option<String>,
    pub tool_name: String,
    pub input: Value,
    pub decision: GateDecision,
    pub generation: u64,
    /// Экземпляр рантайма расширения: замена сессии сохраняет nonce и поколение.
    pub runtime: String,
    pub mode: RunMode,
    pub dialog_id: Option<String>,
}

/// Уведомление инструмента `ask_user`: вопросы, которые нужно показать владельцу.
#[derive(Clone, Debug, PartialEq)]
pub struct QuestionNotice {
    pub tool_call_id: String,
    pub questions: Vec<Value>,
    pub runtime: String,
}

/// Подтверждение гейта: ответы `ask_user` приняты.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct QuestionAck {
    pub tool_call_id: String,
    pub runtime: String,
}

/// Проверенный полный список задач от нашего `todo_write`. Приходит до конца
/// вызова; переводчик применяет его только к успешно завершённому вызову.
#[derive(Clone, Debug, PartialEq)]
pub struct TodoNotice {
    pub tool_call_id: String,
    pub items: Vec<TodoItem>,
    pub runtime: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DecisionAck {
    pub tool_call_id: String,
    pub allowed: bool,
    pub generation: u64,
    pub dialog_id: String,
    pub runtime: String,
}

/// Метод диалога расширения владельца: от него зависит форма ответа Pi.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ForeignMethod {
    Confirm,
    Select,
    Input,
    Editor,
}

/// Диалог чужого расширения в том виде, в каком Pi его прислал.
#[derive(Clone, Debug, PartialEq)]
pub struct ForeignDialog {
    pub method: ForeignMethod,
    pub title: String,
    pub message: String,
    pub options: Vec<String>,
    /// Кадр можно показать карточкой: у `select` есть непустые варианты.
    pub valid: bool,
}

/// Классификация кадра `extension_ui_request`.
#[derive(Clone, Debug, PartialEq)]
pub enum UiFrame {
    Notice(GateNotice),
    Decision(DecisionAck),
    Question(QuestionNotice),
    QuestionAnswer(QuestionAck),
    /// Полный список задач от нашего `todo_write`.
    Todo(TodoNotice),
    Confirm {
        ui_id: String,
        notice: GateNotice,
    },
    /// Диалог вопроса инструмента `ask_user`.
    QuestionDialog {
        ui_id: String,
    },
    /// Диалог чужого расширения: его надо превратить в карточку вопроса.
    ForeignDialog {
        ui_id: String,
        dialog: ForeignDialog,
    },
    /// Служебный кадр или чужое уведомление без диалога.
    Other,
}

fn as_nonempty_str(value: Option<&Value>) -> Option<String> {
    value
        .and_then(Value::as_str)
        .filter(|text| !text.is_empty())
        .map(str::to_owned)
}

fn runtime_of(value: &Value) -> String {
    as_nonempty_str(value.get("runtime")).unwrap_or_default()
}

fn parse_notice(message: &str, nonce: &str) -> Option<GateNotice> {
    let value: Value = serde_json::from_str(message).ok()?;
    if value.get("marker").and_then(Value::as_str) != Some(GATE_MARKER) {
        return None;
    }
    if value.get("nonce").and_then(Value::as_str) != Some(nonce) {
        return None;
    }
    let decision = match value.get("decision").and_then(Value::as_str)? {
        "free" => GateDecision::Free,
        "ask" => GateDecision::Ask,
        "deny" => GateDecision::Deny,
        _ => return None,
    };
    Some(GateNotice {
        tool_call_id: as_nonempty_str(value.get("toolCallId"))?,
        parent_tool_call_id: as_nonempty_str(value.get("parentToolCallId")),
        tool_name: as_nonempty_str(value.get("toolName"))?,
        input: value.get("input").cloned().unwrap_or(Value::Null),
        decision,
        generation: value.get("generation").and_then(Value::as_u64)?,
        runtime: runtime_of(&value),
        mode: RunMode::parse(value.get("mode").and_then(Value::as_str)?)?,
        dialog_id: as_nonempty_str(value.get("dialogId")),
    })
}

/// Полный список задач от нашего `todo_write`. Проверяется целиком: неверный
/// пункт или статус отбрасывает весь список, и прежний остаётся у владельца.
fn parse_todo(message: &str, nonce: &str) -> Option<TodoNotice> {
    let value: Value = serde_json::from_str(message).ok()?;
    if value.get("marker").and_then(Value::as_str) != Some(TODO_MARKER) {
        return None;
    }
    if value.get("nonce").and_then(Value::as_str) != Some(nonce) {
        return None;
    }
    if value.get("toolName").and_then(Value::as_str) != Some(TODO_TOOL) {
        return None;
    }
    let raw = value.get("items")?.as_array()?;
    if raw.len() > MAX_TODO_ITEMS {
        return None;
    }
    let mut items = Vec::with_capacity(raw.len());
    let mut bytes = 0usize;
    for entry in raw {
        let text = entry.get("content").and_then(Value::as_str)?;
        if text.trim().is_empty() || text.len() > MAX_TODO_TEXT_BYTES || text.contains('\0') {
            return None;
        }
        let status = match entry.get("status").and_then(Value::as_str)? {
            "pending" => TodoStatus::Pending,
            "in_progress" => TodoStatus::InProgress,
            "completed" => TodoStatus::Completed,
            "cancelled" => TodoStatus::Cancelled,
            _ => return None,
        };
        // Запас на теги protobuf и поля записи: потолок тот же, что у супервизора.
        bytes = bytes.saturating_add(text.len() + 32);
        if bytes > MAX_TODO_BYTES {
            return None;
        }
        items.push(TodoItem {
            text: text.to_owned(),
            status,
        });
    }
    Some(TodoNotice {
        tool_call_id: as_nonempty_str(value.get("toolCallId"))?,
        items,
        runtime: runtime_of(&value),
    })
}

fn parse_decision(message: &str, nonce: &str) -> Option<DecisionAck> {
    let value: Value = serde_json::from_str(message).ok()?;
    if value.get("marker").and_then(Value::as_str) != Some(DECISION_MARKER) {
        return None;
    }
    if value.get("nonce").and_then(Value::as_str) != Some(nonce) {
        return None;
    }
    Some(DecisionAck {
        tool_call_id: as_nonempty_str(value.get("toolCallId"))?,
        allowed: value.get("allowed").and_then(Value::as_bool)?,
        generation: value.get("generation").and_then(Value::as_u64)?,
        dialog_id: as_nonempty_str(value.get("dialogId"))?,
        runtime: runtime_of(&value),
    })
}

/// Список вопросов в форме `valid_decision`: непустые уникальные id, 1..=4.
fn valid_questions(questions: &[Value]) -> bool {
    if questions.is_empty() || questions.len() > MAX_QUESTIONS {
        return false;
    }
    let mut ids = std::collections::HashSet::new();
    questions.iter().all(|question| {
        let Some(id) = question
            .get("id")
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty())
        else {
            return false;
        };
        ids.insert(id)
            && question.get("text").and_then(Value::as_str).is_some()
            && question.get("options").and_then(Value::as_array).is_some()
    })
}

fn parse_question(message: &str, nonce: &str) -> Option<QuestionNotice> {
    let value: Value = serde_json::from_str(message).ok()?;
    if value.get("marker").and_then(Value::as_str) != Some(QUESTION_MARKER) {
        return None;
    }
    if value.get("nonce").and_then(Value::as_str) != Some(nonce) {
        return None;
    }
    let questions = value.get("questions").and_then(Value::as_array)?.clone();
    if !valid_questions(&questions) {
        return None;
    }
    Some(QuestionNotice {
        tool_call_id: as_nonempty_str(value.get("toolCallId"))?,
        questions,
        runtime: runtime_of(&value),
    })
}

fn parse_answer(message: &str, nonce: &str) -> Option<QuestionAck> {
    let value: Value = serde_json::from_str(message).ok()?;
    if value.get("marker").and_then(Value::as_str) != Some(ANSWER_MARKER) {
        return None;
    }
    if value.get("nonce").and_then(Value::as_str) != Some(nonce) {
        return None;
    }
    Some(QuestionAck {
        tool_call_id: as_nonempty_str(value.get("toolCallId"))?,
        runtime: runtime_of(&value),
    })
}

fn strings(value: Option<&Value>) -> Option<Vec<String>> {
    value?
        .as_array()?
        .iter()
        .map(|item| item.as_str().map(str::to_owned))
        .collect()
}

fn foreign_dialog(frame: &Value, method: &str) -> ForeignDialog {
    let title = frame
        .get("title")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let message = frame
        .get("message")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let options = strings(frame.get("options")).unwrap_or_default();
    let method = match method {
        "confirm" => ForeignMethod::Confirm,
        "select" => ForeignMethod::Select,
        "input" => ForeignMethod::Input,
        _ => ForeignMethod::Editor,
    };
    let valid = match method {
        ForeignMethod::Select => {
            !options.is_empty()
                && options.len() <= MAX_SELECT_OPTIONS
                && options.iter().all(|label| !label.trim().is_empty())
        }
        ForeignMethod::Confirm | ForeignMethod::Input => true,
        ForeignMethod::Editor => false,
    };
    ForeignDialog {
        method,
        title,
        message,
        options,
        valid,
    }
}

/// Разбирает кадр только со своим nonce. Остальные диалоги — чужие.
pub fn classify(frame: &Value, nonce: &str) -> UiFrame {
    if frame.get("type").and_then(Value::as_str) != Some("extension_ui_request") {
        return UiFrame::Other;
    }
    let method = frame.get("method").and_then(Value::as_str).unwrap_or("");
    let message = frame.get("message").and_then(Value::as_str);
    if method == "notify" {
        if let Some(message) = message {
            if let Some(notice) = parse_notice(message, nonce) {
                return UiFrame::Notice(notice);
            }
            if let Some(ack) = parse_decision(message, nonce) {
                return UiFrame::Decision(ack);
            }
            if let Some(question) = parse_question(message, nonce) {
                return UiFrame::Question(question);
            }
            if let Some(ack) = parse_answer(message, nonce) {
                return UiFrame::QuestionAnswer(ack);
            }
            if let Some(todo) = parse_todo(message, nonce) {
                return UiFrame::Todo(todo);
            }
        }
        return UiFrame::Other;
    }
    if !matches!(method, "confirm" | "select" | "input" | "editor") {
        return UiFrame::Other;
    }
    let Some(ui_id) = as_nonempty_str(frame.get("id")) else {
        return UiFrame::Other;
    };
    let title = frame.get("title").and_then(Value::as_str).unwrap_or("");
    if method == "confirm" {
        let wanted = format!("{PERMISSION_TITLE_PREFIX}{nonce}");
        if title == wanted
            && let Some(notice) = message.and_then(|message| parse_notice(message, nonce))
        {
            return UiFrame::Confirm { ui_id, notice };
        }
    }
    if method != "editor" && title == format!("{QUESTION_TITLE_PREFIX}{nonce}") {
        return UiFrame::QuestionDialog { ui_id };
    }
    UiFrame::ForeignDialog {
        ui_id,
        dialog: foreign_dialog(frame, method),
    }
}

/// Карточка разрешения в форме OpenCode: `bash` показывает команду, правка —
/// файл, остальные — весь вход. Полный вход остаётся в уведомлении гейта.
pub fn permission_payload(notice: &GateNotice) -> Value {
    // Полный вход остаётся в карточке: две записи одного файла с разным
    // содержимым иначе выглядели бы одинаково. `command` и `file_path` —
    // сводка, которую PWA читает первой.
    let mut payload = json!({
        "tool_name": notice.tool_name,
        "tool_use_id": notice.tool_call_id,
        "agent": "orchestrator",
        "deny_also_interrupts": false,
        // `input` ниже — полный вход инструмента, а не повтор сводки. PWA
        // показывает его остальные поля; у Codex флага нет.
        "input_full": true,
        "input": notice.input.clone(),
    });
    match notice.tool_name.as_str() {
        "bash" => {
            payload["command"] = match notice.input.get("command") {
                Some(Value::String(command)) => Value::String(command.clone()),
                Some(other) => other.clone(),
                None => notice.input.clone(),
            };
        }
        "edit" | "write" => {
            let path = notice.input.get("path").cloned().unwrap_or(Value::Null);
            payload["input"]["file_path"] = path;
        }
        _ => {}
    }
    payload
}

/// Карточка вопроса для диалога чужого расширения. `None` — кадр не показать:
/// редактор и `select` вне пределов вопроса остаются без карточки.
pub fn foreign_payload(dialog: &ForeignDialog) -> Option<Value> {
    if !dialog.valid {
        return None;
    }
    let question = match dialog.method {
        ForeignMethod::Confirm => json!({
            "id": "confirm",
            "text": if dialog.message.trim().is_empty() {
                dialog.title.clone()
            } else {
                dialog.message.clone()
            },
            "header": dialog.title.clone(),
            "options": [{"label": "Да"}, {"label": "Нет"}],
            "multi_select": false,
            "allow_custom": false,
        }),
        ForeignMethod::Select => json!({
            "id": "select",
            "text": dialog.title.clone(),
            "header": "",
            "options": dialog
                .options
                .iter()
                .map(|label| json!({"label": label}))
                .collect::<Vec<_>>(),
            "multi_select": false,
            "allow_custom": false,
        }),
        ForeignMethod::Input => json!({
            "id": "input",
            "text": dialog.title.clone(),
            "header": "",
            "options": [],
            "multi_select": false,
            "allow_custom": true,
        }),
        ForeignMethod::Editor => return None,
    };
    let payload = json!({
        "questions": [question],
        "tool_use_id": Value::Null,
        "agent": "extension",
    });
    let size = serde_json::to_vec(&payload).map(|bytes| bytes.len()).ok()?;
    (size <= QUESTION_PAYLOAD_LIMIT).then_some(payload)
}

/// Итог отказа от ожидающих подтверждений: кадры для Pi и запросы к закрытию.
#[derive(Debug, Default, PartialEq)]
pub struct Invalidate {
    pub frames: Vec<Value>,
    pub closed: Vec<String>,
}

impl Invalidate {
    fn push(&mut self, request_id: &str, ui_id: Option<&str>, cancelled: bool) {
        self.closed.push(request_id.to_owned());
        if let Some(ui_id) = ui_id {
            self.frames.push(if cancelled {
                json!({"type": "extension_ui_response", "id": ui_id, "cancelled": true})
            } else {
                json!({"type": "extension_ui_response", "id": ui_id, "confirmed": false})
            });
        }
    }

    /// Вопрос закрывается отменой всех его диалогов; запрос закрывается один раз.
    fn close_question(&mut self, request_id: &str, ui_ids: &[String]) {
        self.closed.push(request_id.to_owned());
        for ui_id in ui_ids {
            self.frames
                .push(json!({"type": "extension_ui_response", "id": ui_id, "cancelled": true}));
        }
    }
}

/// Что делать с уведомлением гейта.
#[derive(Debug, PartialEq, Eq)]
pub enum NoticeAction {
    /// Свободный вызов: карточка разрешена политикой режима.
    ReleaseFree,
    /// Отказ гейта: карточка остаётся без разрешения, текст отказа придёт результатом.
    ReleaseDenied,
    /// Вопрос владельцу: открыть запрос с этим id.
    Open(String),
    /// Повторное уведомление по уже открытому вызову: вторую карточку не открываем.
    Duplicate,
    /// Прерывание или неизвестный режим: ничего не открываем.
    Ignore,
}

/// Итог подтверждения.
#[derive(Debug, PartialEq, Eq)]
pub enum ConfirmAction {
    Attach(String),
    /// Подтверждение пришло во время прерывания: ответить отменой.
    RefuseCancelled,
    /// Политика ужесточилась после уведомления: ответить `confirmed:false`.
    RefuseStale,
    /// Нет открытого запроса: ответить `confirmed:false`, чтобы Pi не ждал.
    Unmatched,
}

/// Итог подтверждения гейта.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AckOutcome {
    /// Нет ожидающего ответа: не кэшируем.
    Ignored,
    Matched,
    Mismatch,
}

struct PendingAsk {
    tool_call_id: String,
    ui_id: Option<String>,
    dialog_id: Option<String>,
    generation: u64,
    answered: bool,
    expected_allowed: Option<bool>,
}

/// Открытый вопрос: `ask_user` (несколько диалогов по порядку) или чужой диалог
/// (один диалог, ответ зависит от метода).
#[derive(Clone, Debug)]
struct PendingQuestion {
    tool_call_id: Option<String>,
    foreign: Option<ForeignMethod>,
    questions: Vec<Value>,
    ui_ids: Vec<String>,
    answered: bool,
}

/// Что нужно `deliver_decision`, чтобы ответить на вопрос.
#[derive(Clone, Debug, PartialEq)]
pub struct QuestionTarget {
    pub tool_call_id: Option<String>,
    pub foreign: Option<ForeignMethod>,
    pub questions: Vec<Value>,
    pub count: usize,
    pub answered: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct StoredAck {
    generation: u64,
    dialog_id: String,
    allowed: bool,
}

pub struct Gate {
    nonce: String,
    mode: RunMode,
    generation: u64,
    /// Экземпляр рантайма расширения, от которого приняты кадры.
    runtime: String,
    pending: BTreeMap<String, PendingAsk>,
    calls: HashMap<String, String>,
    acks: HashMap<String, StoredAck>,
    mismatches: HashMap<String, String>,
    questions: BTreeMap<String, PendingQuestion>,
    question_calls: HashMap<String, String>,
    answer_acks: HashMap<String, ()>,
    aborting: bool,
    /// Номер последнего запроса исполнения: переживает смену процесса.
    counter: u64,
}

/// Строгость режима: чем меньше, тем уже.
fn rank(mode: RunMode) -> u8 {
    match mode {
        RunMode::ReadOnly => 0,
        RunMode::Ask => 1,
        RunMode::Owner | RunMode::Bypass => 2,
    }
}

fn stricter(current: RunMode, previous: RunMode) -> bool {
    rank(current) < rank(previous)
}

impl Gate {
    pub fn new(nonce: impl Into<String>, mode: RunMode, generation: u64) -> Self {
        Self {
            nonce: nonce.into(),
            mode,
            generation,
            runtime: String::new(),
            pending: BTreeMap::new(),
            calls: HashMap::new(),
            acks: HashMap::new(),
            mismatches: HashMap::new(),
            questions: BTreeMap::new(),
            question_calls: HashMap::new(),
            answer_acks: HashMap::new(),
            aborting: false,
            counter: 0,
        }
    }

    /// Гейт нового процесса того же исполнения: ожидающее решения забывается, а
    /// номер запросов продолжается. Сопровождение и хаб помнят id запроса всё
    /// исполнение и повтор молча не открывают — Pi ждал бы ответа вечно.
    pub fn next_process(&self, nonce: impl Into<String>, mode: RunMode, generation: u64) -> Self {
        Self {
            counter: self.counter,
            ..Self::new(nonce, mode, generation)
        }
    }

    pub fn nonce(&self) -> &str {
        &self.nonce
    }

    pub fn mode(&self) -> RunMode {
        self.mode
    }

    pub fn generation(&self) -> u64 {
        self.generation
    }

    pub fn aborting(&self) -> bool {
        self.aborting
    }

    pub fn runtime(&self) -> &str {
        &self.runtime
    }

    /// Кадр принадлежит уже привязанному экземпляру. До первой привязки
    /// принимаются и кадры старой версии гейта без runtime; после неё пустой
    /// runtime — это запоздавший кадр прежнего экземпляра, а не доказательство.
    pub fn belongs(&self, runtime: &str) -> bool {
        if self.runtime.is_empty() {
            return true;
        }
        !runtime.is_empty() && self.runtime == runtime
    }

    /// Смена экземпляра расширения: старые карточки и подтверждения больше не
    /// действуют, хотя nonce и поколение политики те же. Возвращает закрытые id.
    pub fn observe_runtime(&mut self, runtime: &str) -> Vec<String> {
        if runtime.is_empty() {
            return Vec::new();
        }
        if self.runtime.is_empty() {
            self.runtime = runtime.to_owned();
            return Vec::new();
        }
        if self.runtime == runtime {
            return Vec::new();
        }
        let mut closed: Vec<String> = self.pending.keys().cloned().collect();
        closed.extend(self.questions.keys().cloned());
        self.forget_pending();
        self.forget_questions();
        self.runtime = runtime.to_owned();
        closed
    }

    /// Кадр принадлежит текущему экземпляру. Пустой runtime — кадр старой
    /// версии гейта; такой не доказывает чужого происхождения.
    fn accepts(&mut self, runtime: &str) -> bool {
        if self.runtime.is_empty() {
            if !runtime.is_empty() {
                self.runtime = runtime.to_owned();
            }
            return true;
        }
        !runtime.is_empty() && self.runtime == runtime
    }

    /// Есть открытое подтверждение или вопрос: вливать в ход сейчас нельзя.
    pub fn has_open(&self) -> bool {
        !self.pending.is_empty() || self.questions.values().any(|question| !question.answered)
    }

    pub fn set_policy(&mut self, mode: RunMode, generation: u64) {
        self.mode = mode;
        self.generation = generation;
    }

    pub fn on_notice(&mut self, notice: &GateNotice) -> NoticeAction {
        if !self.accepts(&notice.runtime) {
            return NoticeAction::Ignore;
        }
        match notice.decision {
            GateDecision::Free => NoticeAction::ReleaseFree,
            GateDecision::Deny => NoticeAction::ReleaseDenied,
            GateDecision::Ask if !self.aborting => {
                // Повторное уведомление по уже открытому вызову не должно
                // порождать вторую карточку.
                if self
                    .calls
                    .get(&notice.tool_call_id)
                    .is_some_and(|request_id| self.pending.contains_key(request_id))
                {
                    return NoticeAction::Duplicate;
                }
                self.counter += 1;
                let request_id = format!("pi_permission_{}", self.counter);
                self.pending.insert(
                    request_id.clone(),
                    PendingAsk {
                        tool_call_id: notice.tool_call_id.clone(),
                        ui_id: None,
                        dialog_id: None,
                        generation: notice.generation,
                        answered: false,
                        expected_allowed: None,
                    },
                );
                self.calls
                    .insert(notice.tool_call_id.clone(), request_id.clone());
                NoticeAction::Open(request_id)
            }
            GateDecision::Ask => NoticeAction::Ignore,
        }
    }

    pub fn on_confirm(
        &mut self,
        tool_call_id: &str,
        ui_id: &str,
        notice: &GateNotice,
    ) -> ConfirmAction {
        if !self.accepts(&notice.runtime) {
            return ConfirmAction::Unmatched;
        }
        if self.aborting {
            return ConfirmAction::RefuseCancelled;
        }
        let Some(request_id) = self.calls.get(tool_call_id).cloned() else {
            return ConfirmAction::Unmatched;
        };
        let Some(pending) = self.pending.get_mut(&request_id) else {
            return ConfirmAction::Unmatched;
        };
        // Подтверждение из старого поколения при ужесточившейся политике
        // исполнять нельзя: владелец видел другие правила.
        if notice.generation < self.generation && stricter(self.mode, notice.mode) {
            return ConfirmAction::RefuseStale;
        }
        if pending.answered || pending.ui_id.is_some() {
            return ConfirmAction::Unmatched;
        }
        let Some(dialog_id) = notice.dialog_id.clone() else {
            return ConfirmAction::Unmatched;
        };
        pending.ui_id = Some(ui_id.to_owned());
        pending.dialog_id = Some(dialog_id);
        ConfirmAction::Attach(request_id)
    }

    /// Уведомление `ask_user`: открыть карточку вопроса. Повтор того же вызова
    /// вторую карточку не открывает.
    pub fn on_question_notice(&mut self, notice: &QuestionNotice) -> NoticeAction {
        if !self.accepts(&notice.runtime) {
            return NoticeAction::Ignore;
        }
        if self.aborting {
            return NoticeAction::Ignore;
        }
        if self
            .question_calls
            .get(&notice.tool_call_id)
            .is_some_and(|request_id| self.questions.contains_key(request_id))
        {
            return NoticeAction::Duplicate;
        }
        self.counter += 1;
        let request_id = format!("pi_question_{}", self.counter);
        self.questions.insert(
            request_id.clone(),
            PendingQuestion {
                tool_call_id: Some(notice.tool_call_id.clone()),
                foreign: None,
                questions: notice.questions.clone(),
                ui_ids: Vec::new(),
                answered: false,
            },
        );
        self.question_calls
            .insert(notice.tool_call_id.clone(), request_id.clone());
        NoticeAction::Open(request_id)
    }

    /// Диалог `ask_user`: вопросы идут по порядку, поэтому привязка — первая
    /// открытая карточка, которой ещё не хватает диалога.
    pub fn on_question_dialog(&mut self, ui_id: &str) -> Option<String> {
        if self.aborting {
            return None;
        }
        let (request_id, question) = self.questions.iter_mut().find(|(_, question)| {
            question.tool_call_id.is_some() && question.ui_ids.len() < question.questions.len()
        })?;
        question.ui_ids.push(ui_id.to_owned());
        Some(request_id.clone())
    }

    /// Чужой диалог уже пришёл единственным кадром: карточка открывается сразу
    /// с привязанным ответом.
    pub fn on_foreign_dialog(
        &mut self,
        dialog: &ForeignDialog,
        payload: &Value,
        ui_id: &str,
    ) -> Option<String> {
        let questions = payload.get("questions")?.as_array()?.clone();
        self.counter += 1;
        let request_id = format!("pi_question_{}", self.counter);
        self.questions.insert(
            request_id.clone(),
            PendingQuestion {
                tool_call_id: None,
                foreign: Some(dialog.method),
                questions,
                ui_ids: vec![ui_id.to_owned()],
                answered: false,
            },
        );
        Some(request_id)
    }

    pub fn question_target(&self, request_id: &str) -> Result<QuestionTarget, &'static str> {
        let question = self
            .questions
            .get(request_id)
            .filter(|question| !question.answered)
            .ok_or("request_not_pending")?;
        Ok(QuestionTarget {
            tool_call_id: question.tool_call_id.clone(),
            foreign: question.foreign,
            questions: question.questions.clone(),
            count: question.questions.len(),
            answered: question.answered,
        })
    }

    pub fn question_ui(&self, request_id: &str, index: usize) -> Option<String> {
        self.questions.get(request_id)?.ui_ids.get(index).cloned()
    }

    pub fn mark_question_answered(&mut self, request_id: &str) {
        if let Some(question) = self.questions.get_mut(request_id) {
            question.answered = true;
        }
    }

    pub fn remove_question(&mut self, request_id: &str) {
        if let Some(question) = self.questions.remove(request_id)
            && let Some(tool_call_id) = question.tool_call_id
            && self.question_calls.get(&tool_call_id).map(String::as_str) == Some(request_id)
        {
            self.question_calls.remove(&tool_call_id);
            self.answer_acks.remove(&tool_call_id);
        }
    }

    pub fn on_question_answer(&mut self, ack: QuestionAck) {
        if !self.accepts(&ack.runtime) {
            return;
        }
        if self
            .question_calls
            .get(&ack.tool_call_id)
            .is_some_and(|request_id| self.questions.contains_key(request_id))
        {
            self.answer_acks.insert(ack.tool_call_id, ());
        }
    }

    /// Подтверждение ответов `ask_user`: карточка закрывается только по нему.
    pub fn take_answer_ack(&mut self, request_id: &str) -> bool {
        let Some(tool_call_id) = self
            .questions
            .get(request_id)
            .and_then(|question| question.tool_call_id.clone())
        else {
            return false;
        };
        self.answer_acks.remove(&tool_call_id).is_some()
    }

    /// Диалоги закрытого вопроса: прерывание или отказ без владельца.
    pub fn question_dialogs(&self, request_id: &str) -> Vec<String> {
        self.questions
            .get(request_id)
            .map(|question| question.ui_ids.clone())
            .unwrap_or_default()
    }

    /// Подтверждение принимается только для ожидающего ответа и только с тем же
    /// диалогом и решением. Всё прочее — не наше доказательство.
    pub fn on_decision(&mut self, ack: DecisionAck) -> AckOutcome {
        if !self.accepts(&ack.runtime) {
            return AckOutcome::Ignored;
        }
        let Some(request_id) = self.calls.get(&ack.tool_call_id) else {
            return AckOutcome::Ignored;
        };
        let Some(pending) = self.pending.get(request_id) else {
            return AckOutcome::Ignored;
        };
        let (Some(expected), Some(dialog_id)) =
            (pending.expected_allowed, pending.dialog_id.as_deref())
        else {
            return AckOutcome::Ignored;
        };
        if !pending.answered {
            return AckOutcome::Ignored;
        }
        if ack.generation < pending.generation {
            self.mismatches.insert(
                ack.tool_call_id,
                "decision acknowledgement is older than the request".into(),
            );
            return AckOutcome::Mismatch;
        }
        if ack.dialog_id != dialog_id || ack.allowed != expected {
            self.mismatches.insert(
                ack.tool_call_id,
                "decision acknowledgement does not match the response".into(),
            );
            return AckOutcome::Mismatch;
        }
        self.acks.insert(
            ack.tool_call_id,
            StoredAck {
                generation: ack.generation,
                dialog_id: ack.dialog_id,
                allowed: ack.allowed,
            },
        );
        AckOutcome::Matched
    }

    /// Забирает подтверждение только при совпадении диалога и решения.
    pub fn take_ack(&mut self, tool_call_id: &str, dialog_id: &str, allowed: bool) -> bool {
        self.acks
            .remove(tool_call_id)
            .is_some_and(|ack| ack.dialog_id == dialog_id && ack.allowed == allowed)
    }

    pub fn take_mismatch(&mut self, tool_call_id: &str) -> Option<String> {
        self.mismatches.remove(tool_call_id)
    }

    /// Цель ответа: id вызова, id диалога Pi и ожидаемый ответ.
    pub fn target(
        &self,
        request_id: &str,
    ) -> Result<(String, Option<String>, Option<String>), &'static str> {
        let pending = self
            .pending
            .get(request_id)
            .filter(|pending| !pending.answered)
            .ok_or("request_not_pending")?;
        Ok((
            pending.tool_call_id.clone(),
            pending.ui_id.clone(),
            pending.dialog_id.clone(),
        ))
    }

    pub fn request_for_call(&self, tool_call_id: &str) -> Option<String> {
        self.calls.get(tool_call_id).cloned()
    }

    pub fn ui_of(&self, request_id: &str) -> Option<String> {
        self.pending
            .get(request_id)
            .and_then(|pending| pending.ui_id.clone())
    }

    pub fn dialog_of(&self, request_id: &str) -> Option<String> {
        self.pending
            .get(request_id)
            .and_then(|pending| pending.dialog_id.clone())
    }

    pub fn mark_answered(&mut self, request_id: &str, allowed: bool) {
        if let Some(pending) = self.pending.get_mut(request_id) {
            pending.answered = true;
            pending.expected_allowed = Some(allowed);
        }
    }

    /// Терминальный запрос больше не участвует в инвалидации и не ждёт ответа.
    pub fn remove(&mut self, request_id: &str) {
        if let Some(pending) = self.pending.remove(request_id) {
            if self.calls.get(&pending.tool_call_id).map(String::as_str) == Some(request_id) {
                self.calls.remove(&pending.tool_call_id);
            }
            self.acks.remove(&pending.tool_call_id);
            self.mismatches.remove(&pending.tool_call_id);
        }
    }

    /// Прерывание: погасить все открытые подтверждения и вопросы отменой.
    pub fn begin_abort(&mut self) -> Invalidate {
        self.aborting = true;
        let mut out = Invalidate::default();
        for (request_id, pending) in &self.pending {
            out.push(request_id, pending.ui_id.as_deref(), true);
        }
        for (request_id, question) in &self.questions {
            if !question.answered {
                out.close_question(request_id, &question.ui_ids);
            }
        }
        self.forget_pending();
        self.forget_questions();
        out
    }

    pub fn end_abort(&mut self) {
        self.aborting = false;
    }

    /// Сужение режима: отказать открытым подтверждениям до записи нового режима.
    /// Новую политику ставит [`Gate::set_policy`], уже после отправки кадров.
    /// Вопросы не несут смысла разрешения и остаются открытыми.
    pub fn tighten(&mut self) -> Invalidate {
        let mut out = Invalidate::default();
        for (request_id, pending) in &self.pending {
            out.push(request_id, pending.ui_id.as_deref(), false);
        }
        self.forget_pending();
        out
    }

    fn forget_pending(&mut self) {
        self.pending.clear();
        self.calls.clear();
        self.acks.clear();
        self.mismatches.clear();
    }

    fn forget_questions(&mut self) {
        self.questions.clear();
        self.question_calls.clear();
        self.answer_acks.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NONCE: &str = "0123456789abcdef0123456789abcdef";

    fn notify(value: Value) -> Value {
        json!({
            "type": "extension_ui_request",
            "id": "n1",
            "method": "notify",
            "notifyType": "info",
            "message": value.to_string(),
        })
    }

    fn notice_value(tool_call_id: &str, nonce: &str, decision: &str) -> Value {
        json!({
            "marker": GATE_MARKER,
            "nonce": nonce,
            "toolCallId": tool_call_id,
            "parentToolCallId": null,
            "toolName": "bash",
            "input": {"command": "printf hi"},
            "decision": decision,
            "generation": 3,
            "mode": "ask",
            "dialogId": "dialog-1",
        })
    }

    fn confirm(tool_call_id: &str, nonce: &str) -> Value {
        json!({
            "type": "extension_ui_request",
            "id": "ui-1",
            "method": "confirm",
            "title": format!("{PERMISSION_TITLE_PREFIX}{nonce}"),
            "message": notice_value(tool_call_id, nonce, "ask").to_string(),
        })
    }

    fn ask_notice(tool_call_id: &str) -> GateNotice {
        GateNotice {
            tool_call_id: tool_call_id.into(),
            parent_tool_call_id: None,
            tool_name: "bash".into(),
            input: json!({"command": "printf hi"}),
            decision: GateDecision::Ask,
            generation: 3,
            runtime: "runtime-1".into(),
            mode: RunMode::Ask,
            dialog_id: Some("dialog-1".into()),
        }
    }

    #[test]
    fn notice_with_another_nonce_is_foreign() {
        let frame = notify(notice_value("call_1", "another", "ask"));
        assert_eq!(classify(&frame, NONCE), UiFrame::Other);

        let frame = confirm("call_1", "another");
        assert!(matches!(
            classify(&frame, NONCE),
            UiFrame::ForeignDialog { dialog, .. } if dialog.method == ForeignMethod::Confirm
        ));
    }

    #[test]
    fn own_notice_and_confirm_are_recognised() {
        let frame = notify(notice_value("call_1", NONCE, "ask"));
        match classify(&frame, NONCE) {
            UiFrame::Notice(notice) => assert_eq!(notice.tool_call_id, "call_1"),
            other => panic!("{other:?}"),
        }
        match classify(&confirm("call_1", NONCE), NONCE) {
            UiFrame::Confirm { ui_id, notice } => {
                assert_eq!(ui_id, "ui-1");
                assert_eq!(notice.decision, GateDecision::Ask);
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn decision_ack_matches_by_tool_call_id() {
        let frame = notify(json!({
            "marker": DECISION_MARKER,
            "nonce": NONCE,
            "generation": 3,
            "runtime": "runtime-1",
            "dialogId": "dialog-1",
            "toolCallId": "call_1",
            "allowed": true,
        }));
        let UiFrame::Decision(ack) = classify(&frame, NONCE) else {
            panic!("expected decision");
        };
        let mut gate = Gate::new(NONCE, RunMode::Ask, 3);
        let NoticeAction::Open(request_id) = gate.on_notice(&ask_notice("call_1")) else {
            panic!("request must open");
        };
        assert_eq!(
            gate.on_confirm("call_1", "ui-1", &ask_notice("call_1")),
            ConfirmAction::Attach(request_id.clone())
        );
        gate.mark_answered(&request_id, true);
        assert_eq!(gate.on_decision(ack), AckOutcome::Matched);
        assert!(gate.take_ack("call_1", "dialog-1", true));
        assert!(!gate.take_ack("call_1", "dialog-1", true));
    }

    #[test]
    fn payload_shape_follows_the_tool() {
        let mut notice = ask_notice("call_1");
        let payload = permission_payload(&notice);
        assert_eq!(payload["tool_name"], "bash");
        assert_eq!(payload["tool_use_id"], "call_1");
        assert_eq!(payload["command"], "printf hi");
        assert_eq!(payload["deny_also_interrupts"], false);

        notice.tool_name = "write".into();
        notice.input = json!({"path": "/srv/file.txt", "content": "hello"});
        let payload = permission_payload(&notice);
        assert_eq!(payload["input"]["file_path"], "/srv/file.txt");
        assert_eq!(payload["input"]["content"], "hello");
        assert!(payload.get("command").is_none());

        notice.tool_name = "edit".into();
        notice.input = json!({
            "path": "/srv/file.txt",
            "edits": [{"oldText": "old", "newText": "new"}],
        });
        let payload = permission_payload(&notice);
        assert_eq!(payload["input"]["file_path"], "/srv/file.txt");
        assert_eq!(payload["input"]["edits"][0]["oldText"], "old");
        assert_eq!(payload["input"]["edits"][0]["newText"], "new");

        notice.tool_name = "read".into();
        notice.input = json!({"path": "/srv/file.txt"});
        let payload = permission_payload(&notice);
        assert_eq!(payload["input"]["path"], "/srv/file.txt");
        assert!(payload.get("command").is_none());
    }

    #[test]
    fn tightening_denies_before_the_mode_changes() {
        let mut gate = Gate::new(NONCE, RunMode::Ask, 3);
        let NoticeAction::Open(request_id) = gate.on_notice(&ask_notice("call_1")) else {
            panic!("request must open");
        };
        assert_eq!(
            gate.on_confirm("call_1", "ui-1", &ask_notice("call_1")),
            ConfirmAction::Attach(request_id.clone())
        );

        let out = gate.tighten();
        assert_eq!(out.closed, vec![request_id.clone()]);
        assert_eq!(out.frames.len(), 1);
        assert_eq!(out.frames[0]["confirmed"], false);
        // До set_policy гейт ещё в старом режиме: запись файла идёт после кадров.
        assert_eq!(gate.mode(), RunMode::Ask);
        gate.set_policy(RunMode::ReadOnly, 4);
        assert_eq!(gate.mode(), RunMode::ReadOnly);
        assert!(gate.target(&request_id).is_err());
    }

    #[test]
    fn aborting_refuses_late_confirms_and_opens_nothing() {
        let mut gate = Gate::new(NONCE, RunMode::Ask, 3);
        let _ = gate.begin_abort();
        assert_eq!(
            gate.on_confirm("call_1", "ui-1", &ask_notice("call_1")),
            ConfirmAction::RefuseCancelled
        );
        assert_eq!(gate.on_notice(&ask_notice("call_2")), NoticeAction::Ignore);
        gate.end_abort();
        assert_eq!(
            gate.on_confirm("call_2", "ui-2", &ask_notice("call_2")),
            ConfirmAction::Unmatched
        );
    }

    #[test]
    fn duplicate_notice_does_not_open_a_second_card() {
        let mut gate = Gate::new(NONCE, RunMode::Ask, 3);
        assert!(matches!(
            gate.on_notice(&ask_notice("call_1")),
            NoticeAction::Open(_)
        ));
        assert_eq!(
            gate.on_notice(&ask_notice("call_1")),
            NoticeAction::Duplicate
        );
    }

    #[test]
    fn ack_with_another_decision_or_dialog_is_a_mismatch() {
        let mut gate = Gate::new(NONCE, RunMode::Ask, 3);
        let NoticeAction::Open(request_id) = gate.on_notice(&ask_notice("call_1")) else {
            panic!("request must open");
        };
        let _ = gate.on_confirm("call_1", "ui-1", &ask_notice("call_1"));
        gate.mark_answered(&request_id, true);

        let wrong_decision = DecisionAck {
            tool_call_id: "call_1".into(),
            allowed: false,
            generation: 3,
            dialog_id: "dialog-1".into(),
            runtime: "runtime-1".into(),
        };
        assert_eq!(gate.on_decision(wrong_decision), AckOutcome::Mismatch);
        assert!(!gate.take_ack("call_1", "dialog-1", true));

        let wrong_dialog = DecisionAck {
            tool_call_id: "call_1".into(),
            allowed: true,
            generation: 3,
            dialog_id: "dialog-2".into(),
            runtime: "runtime-1".into(),
        };
        assert_eq!(gate.on_decision(wrong_dialog), AckOutcome::Mismatch);
    }

    #[test]
    fn ack_without_an_outstanding_response_is_ignored() {
        let mut gate = Gate::new(NONCE, RunMode::Ask, 3);
        let ack = DecisionAck {
            tool_call_id: "call_1".into(),
            allowed: true,
            generation: 3,
            dialog_id: "dialog-1".into(),
            runtime: "runtime-1".into(),
        };
        assert_eq!(gate.on_decision(ack), AckOutcome::Ignored);
        assert!(!gate.take_ack("call_1", "dialog-1", true));
    }

    #[test]
    fn a_confirm_from_an_older_generation_is_refused_after_tightening() {
        let mut gate = Gate::new(NONCE, RunMode::Ask, 3);
        let _ = gate.on_notice(&ask_notice("call_1"));
        gate.set_policy(RunMode::ReadOnly, 4);
        assert_eq!(
            gate.on_confirm("call_1", "ui-1", &ask_notice("call_1")),
            ConfirmAction::RefuseStale
        );
    }

    #[test]
    fn a_terminal_request_is_gone_and_a_reused_call_id_opens_a_new_one() {
        let mut gate = Gate::new(NONCE, RunMode::Ask, 3);
        let NoticeAction::Open(first) = gate.on_notice(&ask_notice("call_1")) else {
            panic!("request must open");
        };
        let _ = gate.on_confirm("call_1", "ui-1", &ask_notice("call_1"));
        gate.mark_answered(&first, true);
        gate.remove(&first);
        assert_eq!(gate.tighten().closed, Vec::<String>::new());
        assert!(gate.target(&first).is_err());

        let NoticeAction::Open(second) = gate.on_notice(&ask_notice("call_1")) else {
            panic!("a reused call id must open a new request");
        };
        assert_ne!(first, second);
    }

    #[test]
    fn confirm_before_the_request_is_answered_with_false() {
        let mut gate = Gate::new(NONCE, RunMode::Ask, 3);
        assert_eq!(
            gate.on_confirm("call_1", "ui-1", &ask_notice("call_1")),
            ConfirmAction::Unmatched
        );
    }

    fn question_value() -> Value {
        json!({
            "marker": QUESTION_MARKER,
            "nonce": NONCE,
            "toolCallId": "call_q",
            "questions": [{
                "id": "q0",
                "text": "Which one?",
                "header": "",
                "options": [{"label": "A"}, {"label": "B"}],
                "multi_select": false,
                "allow_custom": false,
            }],
            "agent": "orchestrator",
        })
    }

    fn question_notice() -> QuestionNotice {
        QuestionNotice {
            tool_call_id: "call_q".into(),
            questions: question_value()["questions"].as_array().unwrap().clone(),
            runtime: "runtime-1".into(),
        }
    }

    #[test]
    fn ask_user_notice_opens_one_question_with_ordered_dialogs() {
        let UiFrame::Question(notice) = classify(&notify(question_value()), NONCE) else {
            panic!("question notice");
        };
        assert_eq!(notice.tool_call_id, "call_q");
        let mut gate = Gate::new(NONCE, RunMode::Ask, 3);
        let NoticeAction::Open(request_id) = gate.on_question_notice(&notice) else {
            panic!("question must open");
        };
        assert!(gate.has_open());
        assert_eq!(
            gate.on_question_dialog("ui-q0").as_deref(),
            Some(request_id.as_str())
        );
        assert!(gate.question_ui(&request_id, 0).is_some());
        assert_eq!(gate.on_question_dialog("ui-late"), None);
        assert_eq!(
            gate.question_target(&request_id).unwrap().foreign,
            None,
            "ask_user has no foreign method"
        );
        gate.on_question_answer(QuestionAck {
            tool_call_id: "call_q".into(),
            runtime: "runtime-1".into(),
        });
        assert!(gate.take_answer_ack(&request_id));
        assert!(!gate.take_answer_ack(&request_id));
    }

    #[test]
    fn a_question_notice_with_another_nonce_is_foreign() {
        let mut value = question_value();
        value["nonce"] = json!("another");
        assert_eq!(classify(&notify(value), NONCE), UiFrame::Other);
    }

    #[test]
    fn a_foreign_select_becomes_a_question_card_with_its_options() {
        let frame = json!({
            "type": "extension_ui_request",
            "id": "ui-9",
            "method": "select",
            "title": "Pick a branch",
            "options": ["main", "release"],
        });
        let UiFrame::ForeignDialog { ui_id, dialog } = classify(&frame, NONCE) else {
            panic!("foreign select");
        };
        assert_eq!(ui_id, "ui-9");
        let payload = foreign_payload(&dialog).expect("payload");
        assert_eq!(payload["questions"][0]["text"], "Pick a branch");
        assert_eq!(payload["questions"][0]["options"][1]["label"], "release");
        assert_eq!(payload["questions"][0]["allow_custom"], false);
    }

    #[test]
    fn a_foreign_confirm_is_a_yes_no_card_and_input_is_free_text() {
        let confirm = json!({
            "type": "extension_ui_request",
            "id": "ui-1",
            "method": "confirm",
            "title": "Deploy?",
            "message": "Push to production",
        });
        let UiFrame::ForeignDialog { dialog, .. } = classify(&confirm, NONCE) else {
            panic!("foreign confirm");
        };
        let payload = foreign_payload(&dialog).expect("confirm payload");
        assert_eq!(payload["questions"][0]["header"], "Deploy?");
        assert_eq!(payload["questions"][0]["text"], "Push to production");
        assert_eq!(payload["questions"][0]["options"][0]["label"], "Да");

        let input = json!({
            "type": "extension_ui_request",
            "id": "ui-2",
            "method": "input",
            "title": "Commit message",
            "placeholder": "message",
        });
        let UiFrame::ForeignDialog { dialog, .. } = classify(&input, NONCE) else {
            panic!("foreign input");
        };
        assert_eq!(dialog.method, ForeignMethod::Input);
        let payload = foreign_payload(&dialog).expect("input payload");
        assert_eq!(payload["questions"][0]["text"], "Commit message");
        assert_eq!(payload["questions"][0]["allow_custom"], true);
    }

    #[test]
    fn an_oversized_or_empty_foreign_select_is_refused() {
        let many = json!({
            "type": "extension_ui_request",
            "id": "ui-1",
            "method": "select",
            "title": "Too many",
            "options": (0..=MAX_SELECT_OPTIONS).map(|n| format!("option {n}")).collect::<Vec<_>>(),
        });
        let UiFrame::ForeignDialog { dialog, .. } = classify(&many, NONCE) else {
            panic!("foreign select");
        };
        assert_eq!(foreign_payload(&dialog), None);

        let empty = json!({
            "type": "extension_ui_request",
            "id": "ui-2",
            "method": "select",
            "title": "Nothing",
            "options": [],
        });
        let UiFrame::ForeignDialog { dialog, .. } = classify(&empty, NONCE) else {
            panic!("foreign select");
        };
        assert_eq!(foreign_payload(&dialog), None);
    }

    #[test]
    fn an_editor_is_a_foreign_dialog_without_a_payload() {
        let frame = json!({
            "type": "extension_ui_request",
            "id": "ui-1",
            "method": "editor",
            "title": "Edit",
            "prefill": "text",
        });
        let UiFrame::ForeignDialog { dialog, .. } = classify(&frame, NONCE) else {
            panic!("foreign editor");
        };
        assert_eq!(foreign_payload(&dialog), None);
    }

    #[test]
    fn aborting_cancels_every_open_question_dialog() {
        let mut gate = Gate::new(NONCE, RunMode::Ask, 3);
        let NoticeAction::Open(request_id) = gate.on_question_notice(&question_notice()) else {
            panic!("question must open");
        };
        let _ = gate.on_question_dialog("ui-q0");
        let out = gate.begin_abort();
        assert_eq!(out.frames.len(), 1);
        assert_eq!(out.frames[0]["cancelled"], true);
        assert_eq!(gate.question_dialogs(&request_id), Vec::<String>::new());
        assert_eq!(
            gate.question_target(&request_id).unwrap_err(),
            "request_not_pending"
        );
    }

    fn todo_value(tool_call_id: &str, items: Value) -> Value {
        json!({
            "marker": TODO_MARKER,
            "nonce": NONCE,
            "toolName": "todo_write",
            "toolCallId": tool_call_id,
            "items": items,
        })
    }

    #[test]
    fn todo_notice_carries_the_checked_full_list() {
        let frame = notify(todo_value(
            "call_todo",
            json!([
                {"content": "Прочитать вход", "status": "completed"},
                {"content": "Написать тест", "status": "in_progress"},
                {"content": "Отменить лишнее", "status": "cancelled"},
                {"content": "Отправить отчёт", "status": "pending"},
            ]),
        ));
        let UiFrame::Todo(notice) = classify(&frame, NONCE) else {
            panic!("expected a todo notice");
        };
        assert_eq!(notice.tool_call_id, "call_todo");
        assert_eq!(
            notice.items,
            vec![
                TodoItem {
                    text: "Прочитать вход".into(),
                    status: TodoStatus::Completed,
                },
                TodoItem {
                    text: "Написать тест".into(),
                    status: TodoStatus::InProgress,
                },
                TodoItem {
                    text: "Отменить лишнее".into(),
                    status: TodoStatus::Cancelled,
                },
                TodoItem {
                    text: "Отправить отчёт".into(),
                    status: TodoStatus::Pending,
                },
            ]
        );
    }

    #[test]
    fn an_empty_todo_notice_clears_the_list() {
        let UiFrame::Todo(notice) = classify(&notify(todo_value("call_todo", json!([]))), NONCE)
        else {
            panic!("expected a todo notice");
        };
        assert!(notice.items.is_empty());
    }

    #[test]
    fn a_todo_notice_with_another_nonce_is_foreign() {
        let mut value = todo_value(
            "call_todo",
            json!([{"content": "Пункт", "status": "pending"}]),
        );
        value["nonce"] = json!("another");
        assert_eq!(classify(&notify(value), NONCE), UiFrame::Other);
    }

    #[test]
    fn a_todo_list_is_rejected_whole_when_any_field_is_wrong() {
        let cases = [
            json!([{"content": "", "status": "pending"}]),
            json!([{"content": "   ", "status": "pending"}]),
            json!([{"content": "Пункт", "status": "blocked"}]),
            json!([{"content": "Пункт"}]),
            json!([{"status": "pending"}]),
            json!(["Пункт"]),
            json!({"content": "Пункт", "status": "pending"}),
        ];
        for items in cases {
            assert_eq!(
                classify(&notify(todo_value("call_todo", items.clone())), NONCE),
                UiFrame::Other,
                "{items}"
            );
        }
    }

    #[test]
    fn an_oversized_todo_list_is_rejected_whole() {
        let long = "a".repeat(MAX_TODO_TEXT_BYTES + 1);
        let too_many = Value::Array(
            (0..=MAX_TODO_ITEMS)
                .map(|_| json!({"content": "Пункт", "status": "pending"}))
                .collect(),
        );
        for items in [json!([{"content": long, "status": "pending"}]), too_many] {
            assert_eq!(
                classify(&notify(todo_value("call_todo", items.clone())), NONCE),
                UiFrame::Other,
                "{items}"
            );
        }
    }

    #[test]
    fn todo_blank_uses_rust_whitespace() {
        // U+0085 Rust считает пробелом, JS trim — нет; U+FEFF наоборот.
        for blank in ["\u{0085}", " \u{0085} ", "\u{00a0}", "\u{3000}"] {
            let frame = notify(todo_value(
                "call_todo",
                json!([{"content": blank, "status": "pending"}]),
            ));
            assert_eq!(classify(&frame, NONCE), UiFrame::Other, "{blank:?}");
        }
        let UiFrame::Todo(notice) = classify(
            &notify(todo_value(
                "call_todo",
                json!([{"content": "\u{feff}", "status": "pending"}]),
            )),
            NONCE,
        ) else {
            panic!("U+FEFF is text, not whitespace");
        };
        assert_eq!(notice.items[0].text, "\u{feff}");
    }

    #[test]
    fn a_todo_notice_with_another_tool_name_is_foreign() {
        let mut value = todo_value("call_todo", json!([]));
        value["toolName"] = json!("todowrite");
        assert_eq!(classify(&notify(value), NONCE), UiFrame::Other);
    }

    #[test]
    fn a_todo_notice_without_a_call_id_is_foreign() {
        let mut value = todo_value("call_todo", json!([]));
        value["toolCallId"] = json!("");
        assert_eq!(classify(&notify(value), NONCE), UiFrame::Other);
    }

    #[test]
    fn tightening_leaves_questions_open() {
        let mut gate = Gate::new(NONCE, RunMode::Ask, 3);
        let NoticeAction::Open(request_id) = gate.on_question_notice(&question_notice()) else {
            panic!("question must open");
        };
        let _ = gate.on_question_dialog("ui-q0");
        let out = gate.tighten();
        assert!(out.frames.is_empty());
        assert!(gate.question_target(&request_id).is_ok());
    }
    fn ask_notice_with(tool_call_id: &str, runtime: &str, dialog_id: &str) -> GateNotice {
        let mut notice = ask_notice(tool_call_id);
        notice.runtime = runtime.into();
        notice.dialog_id = Some(dialog_id.into());
        notice
    }

    #[test]
    fn a_runtime_replacement_closes_pending_and_ignores_the_old_ack() {
        let mut gate = Gate::new(NONCE, RunMode::Ask, 3);
        let NoticeAction::Open(first) = gate.on_notice(&ask_notice("call_1")) else {
            panic!("request must open");
        };
        let _ = gate.on_confirm("call_1", "ui-1", &ask_notice("call_1"));
        gate.mark_answered(&first, true);
        assert_eq!(
            gate.observe_runtime("runtime-2"),
            vec![first.clone()],
            "a new runtime closes the old card"
        );
        assert!(gate.target(&first).is_err());
        let old_ack = DecisionAck {
            tool_call_id: "call_1".into(),
            allowed: true,
            generation: 3,
            dialog_id: "dialog-1".into(),
            runtime: "runtime-1".into(),
        };
        assert_eq!(gate.on_decision(old_ack), AckOutcome::Ignored);
        assert!(!gate.take_ack("call_1", "dialog-1", true));
    }

    #[test]
    fn a_reused_call_id_after_replacement_opens_a_new_card_and_the_old_ack_is_inert() {
        let mut gate = Gate::new(NONCE, RunMode::Ask, 3);
        let NoticeAction::Open(first) =
            gate.on_notice(&ask_notice_with("call_1", "runtime-1", "dialog-1"))
        else {
            panic!("request must open");
        };
        let _ = gate.on_confirm(
            "call_1",
            "ui-1",
            &ask_notice_with("call_1", "runtime-1", "dialog-1"),
        );
        gate.mark_answered(&first, true);
        gate.observe_runtime("runtime-2");

        let next = ask_notice_with("call_1", "runtime-2", "dialog-2");
        let NoticeAction::Open(second) = gate.on_notice(&next) else {
            panic!("a reused call id after replacement must open a new request");
        };
        assert_ne!(first, second);
        assert_eq!(
            gate.on_confirm("call_1", "ui-2", &next),
            ConfirmAction::Attach(second.clone())
        );
        gate.mark_answered(&second, true);

        let old_ack = DecisionAck {
            tool_call_id: "call_1".into(),
            allowed: true,
            generation: 3,
            dialog_id: "dialog-1".into(),
            runtime: "runtime-1".into(),
        };
        assert_eq!(gate.on_decision(old_ack), AckOutcome::Ignored);
        assert!(!gate.take_ack("call_1", "dialog-2", true));

        let wrong_dialog = DecisionAck {
            tool_call_id: "call_1".into(),
            allowed: true,
            generation: 3,
            dialog_id: "dialog-1".into(),
            runtime: "runtime-2".into(),
        };
        assert_eq!(gate.on_decision(wrong_dialog), AckOutcome::Mismatch);
        assert!(!gate.take_ack("call_1", "dialog-2", true));

        let own_ack = DecisionAck {
            tool_call_id: "call_1".into(),
            allowed: true,
            generation: 3,
            dialog_id: "dialog-2".into(),
            runtime: "runtime-2".into(),
        };
        assert_eq!(gate.on_decision(own_ack), AckOutcome::Matched);
        assert!(gate.take_ack("call_1", "dialog-2", true));
    }

    #[test]
    fn a_notice_or_question_from_the_old_runtime_is_ignored_after_replacement() {
        let mut gate = Gate::new(NONCE, RunMode::Ask, 3);
        gate.observe_runtime("runtime-2");
        assert_eq!(
            gate.on_notice(&ask_notice_with("call_1", "runtime-1", "dialog-1")),
            NoticeAction::Ignore
        );
        let mut question = question_notice();
        question.runtime = "runtime-1".into();
        assert_eq!(gate.on_question_notice(&question), NoticeAction::Ignore);
        let mut ack = question_notice();
        ack.runtime = "runtime-2".into();
        assert!(matches!(
            gate.on_question_notice(&ack),
            NoticeAction::Open(_)
        ));
        let mut old_answer = QuestionAck {
            tool_call_id: "call_q".into(),
            runtime: "runtime-1".into(),
        };
        gate.on_question_answer(old_answer.clone());
        assert!(!gate.answer_acks.contains_key("call_q"));
        old_answer.runtime = "runtime-2".into();
        gate.on_question_answer(old_answer);
        assert!(gate.answer_acks.contains_key("call_q"));
    }
    #[test]
    fn a_frame_without_runtime_is_rejected_after_binding() {
        let mut gate = Gate::new(NONCE, RunMode::Ask, 3);
        gate.observe_runtime("runtime-1");
        assert!(gate.belongs("runtime-1"));
        assert!(!gate.belongs(""));
        assert!(!gate.belongs("runtime-2"));

        let mut notice = ask_notice("call_1");
        notice.runtime.clear();
        assert_eq!(gate.on_notice(&notice), NoticeAction::Ignore);
        let mut ack = DecisionAck {
            tool_call_id: "call_1".into(),
            allowed: true,
            generation: 3,
            dialog_id: "dialog-1".into(),
            runtime: String::new(),
        };
        assert_eq!(gate.on_decision(ack.clone()), AckOutcome::Ignored);
        ack.runtime = "runtime-1".into();
        assert_eq!(gate.on_decision(ack), AckOutcome::Ignored);
    }

    #[test]
    fn an_ack_older_than_the_request_is_a_mismatch_and_a_newer_one_is_accepted() {
        let mut gate = Gate::new(NONCE, RunMode::Ask, 3);
        let NoticeAction::Open(request_id) = gate.on_notice(&ask_notice("call_1")) else {
            panic!("request must open");
        };
        let _ = gate.on_confirm("call_1", "ui-1", &ask_notice("call_1"));
        gate.mark_answered(&request_id, true);

        let stale = DecisionAck {
            tool_call_id: "call_1".into(),
            allowed: true,
            generation: 2,
            dialog_id: "dialog-1".into(),
            runtime: "runtime-1".into(),
        };
        assert_eq!(gate.on_decision(stale), AckOutcome::Mismatch);
        assert!(!gate.take_ack("call_1", "dialog-1", true));

        let broadened = DecisionAck {
            tool_call_id: "call_1".into(),
            allowed: true,
            generation: 4,
            dialog_id: "dialog-1".into(),
            runtime: "runtime-1".into(),
        };
        assert_eq!(gate.on_decision(broadened), AckOutcome::Matched);
        assert!(gate.take_ack("call_1", "dialog-1", true));
    }
}
