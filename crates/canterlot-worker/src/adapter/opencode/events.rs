//! Перевод `/api/event` в события адаптера. Переводчик синхронен и не паникует;
//! события чужих сессий отбрасываются, неизвестный тип даёт одну диагностику.

use super::{
    super::{
        AdapterEvent, BackgroundKind, BackgroundState, BackgroundTask, BlockKind, MediaSource,
        ModelUsage, Phase, TodoItem, TodoStatus,
    },
    failure,
    requests::GLOBAL_SESSION,
};
use crate::adapter::RunEnd;
use crate::adapter::frame_names::object_field_names;
use crate::adapter::labels::{command_label, cut_end, path_tail};
use canterlot_proto::limits::BLOCK_FINAL_INLINE_MAX_BYTES;
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    fmt,
};
use uuid::Uuid;

const MAIN_AGENT: &str = "orchestrator";
const TODO_TOOL: &str = "todowrite";
/// Code Mode OpenCode: его вложенные вызовы сервер несёт в `metadata.toolCalls`.
const EXECUTE_TOOL: &str = "execute";
/// Сводка фазы при повторе запроса: дальше номер попытки, подпись строит PWA.
pub const RETRY_SUMMARY: &str = "retry";
/// Потомок из списка сессий: как его зовут, скажет его первый шаг.
const UNNAMED_CHILD: &str = "subagent";
const MAX_UNKNOWN_TYPES: usize = 64;
const MAX_TYPE_CHARS: usize = 64;
/// Шаг живого расхода контекста между записями `ContextProgress`.
const CONTEXT_PROGRESS_STEP: u64 = 10_000;
const SUMMARY_BYTES: usize = 240;
const BLOCK_NAMESPACE: Uuid = Uuid::from_u128(0x7c1e_52a0_9d3b_4f6e_8a21_3b5d_c04e_91f7);

// Служебные события и то, что разбирают следующие срезы адаптера.
const KNOWN: &[&str] = &[
    "agent.updated",
    "artifact.updated",
    "command.updated",
    "experimental.job.updated",
    "experimental.mcp.event",
    "integration.updated",
    "location.shutdown",
    "mcp.resources.changed",
    "mcp.status.changed",
    "mcp.tools.changed",
    "model.updated",
    "plugin.updated",
    "project.updated",
    "provider.updated",
    "reference.updated",
    "server.connected",
    "session.agent.selected",
    "session.compaction.delta",
    "session.created",
    "session.deleted",
    "session.inbox.cancelled",
    "session.instructions.updated",
    "session.model.selected",
    "session.permissions",
    "session.step.first-token",
    "session.step.streamed",
    "session.synthetic",
    "session.tool.input.ended",
    "session.usage.updated",
    "shell.deleted",
    "shell.exited",
    "skill.updated",
    "websearch.updated",
];

/// Стабильный идентификатор блока: живые события и сверка по проекции дают один и тот же.
pub fn block_id(session: &str, message: &str, kind: &str, part: &str) -> Uuid {
    Uuid::new_v5(
        &BLOCK_NAMESPACE,
        format!("{session}\0{message}\0{kind}\0{part}").as_bytes(),
    )
}

#[derive(Clone)]
pub struct RunFailure {
    pub kind: String,
    pub message: String,
    /// HTTP-статус отказа: у части типов `provider.*` его нет.
    pub status: Option<u16>,
    /// Сколько просил подождать провайдер.
    pub retry_after_ms: Option<u64>,
    /// Провайдер отверг запрос как слишком длинный: свой повтор со сжатием сервер уже сделал.
    pub overflow: bool,
    /// Провайдер прямо назвал пустой баланс API, а не исчерпание окна подписки.
    pub credit_balance_exhausted: bool,
}

impl RunFailure {
    /// `error` из `session.execution.failed` и из проекции: одна форма `SessionError`.
    pub fn from_error(error: Option<&Value>) -> Self {
        let field = |pointer: &str| {
            error
                .and_then(|error| error.pointer(pointer))
                .and_then(Value::as_str)
        };
        let kind = field("/type").unwrap_or("unknown").to_owned();
        let message = field("/message").unwrap_or_default().to_owned();
        let body = field("/response/body").unwrap_or_default();
        let overflow = failure::is_overflow(&kind, &message, body);
        let credit_balance_exhausted =
            failure::is_credit_balance_exhausted_with_code(&kind, &message, body, field("/code"));
        Self {
            kind,
            message,
            status: error
                .and_then(|error| error.get("status"))
                .and_then(Value::as_u64)
                .and_then(|status| u16::try_from(status).ok()),
            retry_after_ms: error
                .and_then(|error| error.get("retryAfterMs"))
                .and_then(Value::as_u64),
            overflow,
            credit_balance_exhausted,
        }
    }

    /// Категория для хаба: тип ошибки, иначе статус; текст не покидает воркер.
    pub fn category(&self) -> Option<&'static str> {
        crate::adapter::retry::from_opencode_failure_evidence(
            &self.kind,
            self.status,
            &self.message,
            self.credit_balance_exhausted,
        )
    }
}

impl fmt::Debug for RunFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RunFailure")
            .field("kind", &self.kind)
            .finish_non_exhaustive()
    }
}

#[derive(Debug)]
pub enum RunOutcome {
    Succeeded,
    Failed(RunFailure),
    Interrupted,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RequestKind {
    Permission,
    Form,
}

/// Запрос сервера. Ответ идёт на путь его сессии: у потомка она своя.
pub struct PendingRequest {
    pub kind: RequestKind,
    pub id: String,
    pub session: String,
    pub item: Option<String>,
    pub agent: String,
    /// Кадр запроса: команды, файлы и текст вопросов.
    pub raw: Value,
}

impl fmt::Debug for PendingRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PendingRequest")
            .field("kind", &self.kind)
            .field("id", &self.id)
            .finish_non_exhaustive()
    }
}

#[derive(Debug)]
pub enum Translated {
    Event(AdapterEvent),
    /// Ввод с этим идентификатором записан сервером; `delivered`: стал видимым сообщением.
    InboxSeen {
        id: String,
        delivered: bool,
    },
    RunStarted,
    RunEnded(RunOutcome),
    /// Сервер запустил фоновую команду: её `pid` есть только в `GET /api/shell`.
    ShellStarted,
    /// Начало вызова: уходит сразу по готовности входа, пометка «Разрешено правилами CLI»
    /// решится на результате — запрос, если ему быть, приходит раньше конца вызова.
    ToolCall {
        item: String,
        block: Uuid,
        event: AdapterEvent,
    },
    /// Инструмент уже работает: запроса разрешения по нему больше не будет.
    ToolRunning(String),
    ToolDone(String),
    Request(PendingRequest),
    /// Сервер закрыл запрос с этим идентификатором.
    RequestSettled(String),
    /// Сжатие контекста закончилось. `failed`: отказ.
    /// `manual`: запрошено через `POST .../compact`, а не самим сервером.
    CompactionEnded {
        failed: Option<RunFailure>,
        manual: bool,
        input_id: Option<String>,
    },
}

#[derive(Clone, Copy)]
enum TextKind {
    Text,
    Reasoning,
}

impl TextKind {
    fn name(self) -> &'static str {
        match self {
            Self::Text => "text",
            Self::Reasoning => "reasoning",
        }
    }

    fn block(self) -> BlockKind {
        match self {
            Self::Text => BlockKind::Text,
            Self::Reasoning => BlockKind::Reasoning,
        }
    }
}

/// Имя есть только у `session.tool.input.started`, вход — у `session.tool.called`.
struct ToolState {
    name: String,
    block: Uuid,
    input: Value,
    open: bool,
    child: bool,
    /// Порядок открытия: по нему шапка выбирает инструмент, пока другой уже закрылся.
    start_seq: u64,
    /// Вложенные вызовы скрипта `execute` в порядке `metadata.toolCalls`.
    nested: Vec<NestedTool>,
}

/// Вложенный вызов скрипта: сервер не даёт ему id, только место в списке.
struct NestedTool {
    block: Uuid,
    name: String,
    input: Value,
    done: bool,
}

/// Открытый текстовый блок: хаб сверяет финал с тем, что получил дельтами.
#[derive(Default)]
struct OpenText {
    text: String,
    /// Часть дельт потеряна в разрыве: новые не помогут, остаток даст конец блока.
    gapped: bool,
    child: bool,
    /// Сессия, открывшая блок: чужая не дописывает и не закрывает его.
    session: String,
}

/// Сессия субагента. Связь с вызовом приходит `session.tool.progress`, сервер публикует её
/// раньше первого ввода потомка. После разрыва связь может быть неизвестна.
struct Child {
    lane: Option<Uuid>,
    agent: String,
    /// Своё исполнение потомка идёт: сервер шлёт `session.execution.*` его сессии.
    running: bool,
    /// Потомок уже был назван фоновой работой: его нельзя скрывать новым ходом родителя.
    background: bool,
    /// Последний точный итог исполнения: повтор того же кадра не новый итог.
    outcome: Option<BackgroundState>,
    /// Итог ещё не назван в полном списке фоновой работы.
    ended: Option<BackgroundState>,
}

struct Step {
    model: String,
    child: bool,
}

#[derive(Default)]
struct Tally {
    input: u64,
    output: u64,
    cache_read: u64,
    cache_write: u64,
    /// Микродолларов от сервера; `None`, пока ни один шаг не назвал цену.
    cost_micro_usd: Option<u64>,
    /// Шаги без цены: при цене у других шагов сумма выше — лишь известная часть.
    unpriced_steps: u32,
}

impl Tally {
    // `cost` шага сервер считает сам, в долларах; бесплатная модель даёт 0, а не пропуск.
    fn add_cost(&mut self, data: &Value) {
        let Some(usd) = data
            .get("cost")
            .and_then(Value::as_f64)
            .filter(|usd| usd.is_finite() && *usd >= 0.0)
        else {
            self.unpriced_steps = self.unpriced_steps.saturating_add(1);
            return;
        };
        let micro = (usd * 1_000_000.0).round() as u64;
        self.cost_micro_usd = Some(self.cost_micro_usd.unwrap_or(0).saturating_add(micro));
    }

    // `input` уже без кэша, `output` без рассуждений: так их записывает сервер.
    fn add(&mut self, tokens: &Value) {
        let count = |pointer: &str| tokens.pointer(pointer).and_then(Value::as_u64).unwrap_or(0);
        self.input += count("/input");
        self.output += count("/output") + count("/reasoning");
        self.cache_read += count("/cache/read");
        self.cache_write += count("/cache/write");
    }
}

pub struct Translator {
    root: String,
    children: HashMap<String, Child>,
    command: Option<Uuid>,
    /// Фоновый потомок работает и между ходами: его блоки приписаны последней команде.
    last_command: Option<Uuid>,
    /// Модель шага: `session.step.started` единственный источник.
    steps: HashMap<String, Step>,
    model: String,
    open: HashMap<Uuid, OpenText>,
    /// Закрытые блоки: после разрыва и сервер, и проекция покажут их ещё раз.
    finished: HashSet<Uuid>,
    /// Шаги в расходе, по той же причине.
    counted: HashSet<String>,
    /// Повтор после подписки не открывает эпизод заново и не добавляет расход.
    compaction_frames: HashSet<u64>,
    /// Был разрыв: блок, начало которого не видели, потерял и часть дельт.
    gap: bool,
    /// `id` вызова уникален только в шаге, поэтому ключ — пара с сообщением.
    tools: HashMap<String, ToolState>,
    /// Порядок открытия вызовов: «кто позже» для фазы, пока другие ещё идут.
    tool_seq: u64,
    /// Ключ — пара (модель, агент).
    usage: BTreeMap<(String, String), Tally>,
    context_tokens: u64,
    /// Живой расход, уже отданный `ContextProgress`.
    progress_sent: u64,
    windows: HashMap<String, u64>,
    unknown: HashSet<String>,
    /// Последнее отданное сопровождению состояние фоновых потомков и признак «фон идёт».
    background_sent: Vec<BackgroundTask>,
    background_on: bool,
    /// Папка исполнения из кадров: у команды она показывает, где её запустили.
    cwd: Option<String>,
    /// Категория ошибки, с которой кончится ход: `finish_run` забирает её.
    error_category: Option<&'static str>,
}

/// Текст результата инструмента без исполнения: сервер умер раньше ответа.
const ORPHANED: &str = "Инструмент прерван: сервер остановился раньше его ответа.";

fn string_field<'a>(data: &'a Value, key: &str) -> &'a str {
    data.get(key).and_then(Value::as_str).unwrap_or_default()
}

/// Явная сессия строки или части: `None` — поля нет, `Some(None)` — поле есть,
/// но идентификатор пустой или не строка. Отсутствие нельзя путать с порчей.
fn explicit_session(value: &Value) -> Option<Option<&str>> {
    match value.get("sessionID") {
        None => None,
        Some(Value::String(id)) if !id.is_empty() => Some(Some(id.as_str())),
        Some(_) => Some(None),
    }
}

fn parts_of(message: &Value) -> impl Iterator<Item = &Value> {
    message
        .get("content")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
}

fn part_kind(part: &Value) -> &str {
    string_field(part, "type")
}

fn part_text(part: &Value) -> &str {
    string_field(part, "text")
}

/// Части ответов с номером внутри своего вида: так считает `ordinal` сервер. Признак `last` —
/// за частью в сообщении больше ничего нет: только она может ещё расти.
fn assistant_parts(messages: &[Value]) -> impl Iterator<Item = (&str, u64, &Value, bool)> {
    messages
        .iter()
        .filter(|item| item.get("type").and_then(Value::as_str) == Some("assistant"))
        .flat_map(|message| {
            let id = string_field(message, "id");
            let count = parts_of(message).count();
            let mut seen = 0;
            let mut ordinals: HashMap<&str, u64> = HashMap::new();
            parts_of(message).map(move |part| {
                let ordinal = ordinals.entry(part_kind(part)).or_default();
                let number = *ordinal;
                *ordinal += 1;
                seen += 1;
                (id, number, part, seen == count)
            })
        })
}

/// Часть проекции закончена, только если её закрыл сервер. Своей отметки о конце у текста нет:
/// 2.4.6 отдаёт недописанную часть непустой (накладывает на неё живой текст), 2.4.1 — пустой,
/// поэтому непустой текст больше не значит «конец». Конец шага (`time.streamed` — ответ
/// провайдера закрыт, `time.completed` — шаг закончен) закрывает все его части; следующая
/// часть закрывает предыдущую; у рассуждения есть и своя отметка `time.completed`.
fn part_finished(message: &Value, part: &Value, last: bool) -> bool {
    let step_finished =
        message.pointer("/time/streamed").is_some() || message.pointer("/time/completed").is_some();
    step_finished || !last || part.pointer("/time/completed").is_some()
}

fn model_label(model: &Value) -> Option<String> {
    let provider = model.get("providerID")?.as_str()?;
    let id = model.get("id")?.as_str()?;
    Some(format!("{provider}/{id}"))
}

pub fn tool_key(message: &str, id: &str) -> String {
    format!("{message}/{id}")
}

fn tool_summary(name: &str, input: &Value) -> String {
    let text = |key: &str| input.get(key).and_then(Value::as_str);
    let argument = if let Some(command) = text("command") {
        command_label(command).to_owned()
    } else if let Some(path) = text("path").or_else(|| text("filePath")) {
        path_tail(path, SUMMARY_BYTES.saturating_sub(name.len() + 2))
    } else {
        ["pattern", "query", "url", "description"]
            .iter()
            .find_map(|key| text(key))
            .unwrap_or_default()
            .to_owned()
    };
    let summary = if argument.is_empty() {
        name.to_owned()
    } else {
        format!("{name}: {argument}")
    };
    cut_end(&summary, SUMMARY_BYTES)
}

// Текст вызова: команда как есть; описание и папка идут входом, чтобы карточка их прочла.
fn call_text(input: &Value) -> String {
    let Some(command) = input.get("command").and_then(Value::as_str) else {
        return if input.is_null() {
            String::new()
        } else {
            input.to_string()
        };
    };
    let described = input
        .get("description")
        .and_then(Value::as_str)
        .filter(|text| !text.is_empty());
    let cwd = ["cwd", "workdir", "workingDirectory"]
        .iter()
        .find_map(|key| input.get(*key).and_then(Value::as_str))
        .filter(|dir| !dir.is_empty());
    if described.is_none() && cwd.is_none() {
        return command.to_owned();
    }
    let mut shown = json!({"command": command});
    if let Some(text) = described {
        shown["description"] = Value::String(text.to_owned());
    }
    if let Some(dir) = cwd {
        shown["cwd"] = Value::String(dir.to_owned());
    }
    shown.to_string()
}

fn content_text(data: &Value) -> String {
    data.get("content")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|part| part.get("text").and_then(Value::as_str))
        .collect::<Vec<_>>()
        .join("\n")
}

// Байты лежат прямо в событии; декодирует подготовка картинки, а не цикл супервизора.
fn pictures(data: &Value) -> Vec<String> {
    data.get("content")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(|part| part.get("type").and_then(Value::as_str) == Some("file"))
        .filter_map(|part| part.get("uri")?.as_str())
        .filter_map(|uri| {
            let (_, encoded) = uri.strip_prefix("data:image/")?.split_once(";base64,")?;
            Some(encoded.to_owned())
        })
        .collect()
}

// Своего события у списка нет: полный список лежит в результате `todowrite`.
fn todo_items(data: &Value) -> Option<Vec<TodoItem>> {
    let items = data.pointer("/metadata/todos")?.as_array()?;
    Some(
        items
            .iter()
            .filter_map(|item| {
                Some(TodoItem {
                    text: item.get("content")?.as_str()?.to_owned(),
                    status: match item.get("status").and_then(Value::as_str) {
                        Some("in_progress") => TodoStatus::InProgress,
                        Some("completed") => TodoStatus::Completed,
                        Some("cancelled") => TodoStatus::Cancelled,
                        _ => TodoStatus::Pending,
                    },
                })
            })
            .collect(),
    )
}

// Финал крупнее порога хаб собирает только из дельт: без них блок останется пустым.
fn finish_block(block_id: Uuid, text: String, summary: Option<String>, out: &mut Vec<Translated>) {
    if text.len() > BLOCK_FINAL_INLINE_MAX_BYTES {
        out.push(Translated::Event(AdapterEvent::BlockDelta {
            block_id,
            append: text.clone(),
        }));
    }
    out.push(Translated::Event(AdapterEvent::BlockFinal {
        block_id,
        text,
        summary,
    }));
}

fn ordinal(data: &Value) -> String {
    data.get("ordinal")
        .and_then(Value::as_u64)
        .unwrap_or_default()
        .to_string()
}

/// Состояние вложенного вызова словами ленты: сервер пишет `completed`, `ok` и ошибки.
fn nested_status(status: &str) -> &str {
    match status {
        "" | "running" => "running",
        "ok" | "success" | "completed" => "completed",
        "cancelled" | "canceled" | "aborted" => "interrupted",
        other => other,
    }
}

fn nested_error(call: &Value) -> String {
    match call.get("error") {
        Some(Value::String(text)) => text.clone(),
        Some(error) => error
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned(),
        None => String::new(),
    }
}

/// Закрывает вложенный вызов и его результат. Своего id у вызова нет, поэтому результат
/// получает id от скрипта и места в списке.
#[allow(clippy::too_many_arguments)]
fn finish_nested(
    root: &str,
    message: &str,
    outer: &str,
    index: usize,
    nested: &NestedTool,
    command: Option<Uuid>,
    agent: &str,
    model: &str,
    status: &str,
    error: String,
    out: &mut Vec<Translated>,
) {
    let result = block_id(root, message, "nested_result", &format!("{outer}/{index}"));
    out.push(Translated::Event(AdapterEvent::BlockStarted {
        main_assistant_text: false,
        block_id: result,
        kind: BlockKind::ToolResult,
        input_command_id: command,
        parent: Some(nested.block),
        agent: agent.to_owned(),
        model: model.to_owned(),
        tool_name: None,
        summary: None,
        approved_by: None,
    }));
    let finished = status == "completed";
    if error.is_empty() && !finished {
        finish_block(result, status.to_owned(), Some(status.to_owned()), out);
    } else {
        finish_block(
            result,
            error,
            Some(if finished { status } else { "error" }.to_owned()),
            out,
        );
    }
    let mut summary = tool_summary(&nested.name, &nested.input);
    summary.push_str(", ");
    summary.push_str(status);
    finish_block(nested.block, call_text(&nested.input), Some(summary), out);
}

impl Translator {
    pub fn new(root: &str, windows: HashMap<String, u64>) -> Self {
        Self {
            root: root.to_owned(),
            children: HashMap::new(),
            command: None,
            last_command: None,
            steps: HashMap::new(),
            model: String::new(),
            open: HashMap::new(),
            finished: HashSet::new(),
            counted: HashSet::new(),
            compaction_frames: HashSet::new(),
            gap: false,
            tools: HashMap::new(),
            tool_seq: 0,
            usage: BTreeMap::new(),
            context_tokens: 0,
            progress_sent: 0,
            windows,
            unknown: HashSet::new(),
            background_sent: Vec::new(),
            background_on: false,
            cwd: None,
            error_category: None,
        }
    }

    /// Своя сессия или её потомок; ответы на запросы идут на путь этой сессии.
    pub fn owns(&self, session: &str) -> bool {
        session == self.root || self.children.contains_key(session)
    }

    /// Поток оборвался: дельты открытых блоков уже неполны.
    pub fn on_gap(&mut self) {
        self.gap = true;
        for block in self.open.values_mut() {
            block.gapped = true;
        }
    }

    /// Потомок из списка сессий: события о его рождении потеряны.
    pub fn add_child(&mut self, session: String) {
        self.children.entry(session).or_insert_with(|| Child {
            lane: None,
            agent: UNNAMED_CHILD.to_owned(),
            running: false,
            background: false,
            outcome: None,
            ended: None,
        });
    }

    /// Запрос из проекции: тот же путь, что у живого события.
    pub fn pending_permission(&mut self, request: &Value) -> Vec<Translated> {
        self.on_permission(request)
    }

    pub fn pending_form(&mut self, form: &Value) -> Vec<Translated> {
        let item = form
            .pointer("/metadata/tool")
            .map(|tool| tool_key(string_field(tool, "messageID"), string_field(tool, "id")));
        self.request("form.created", RequestKind::Form, form, item)
    }

    /// Есть работа, которую переводчик не видел: блоки или инструменты вне закрытых.
    pub fn has_unseen(&self, messages: &[Value]) -> bool {
        assistant_parts(messages).any(|(message, ordinal, part, _)| {
            let id = match part_kind(part) {
                "text" | "reasoning" if !part_text(part).is_empty() => {
                    block_id(&self.root, message, part_kind(part), &ordinal.to_string())
                }
                "tool" => block_id(&self.root, message, "tool_result", string_field(part, "id")),
                _ => return false,
            };
            !self.finished.contains(&id)
        })
    }

    /// Отмечает завершённые сообщения снимка виденными без событий: те же части,
    /// что отдал бы `replay` без расхода, только молча. Незавершённое не трогает:
    /// живой ход ещё может его закончить.
    pub fn seed_seen(&mut self, messages: &[Value]) {
        for message in messages
            .iter()
            .filter(|item| item.get("type").and_then(Value::as_str) == Some("assistant"))
        {
            let id = string_field(message, "id");
            if message.pointer("/time/completed").is_some() {
                self.counted.insert(id.to_owned());
            }
            for (_, ordinal, part, last) in assistant_parts(std::slice::from_ref(message)) {
                match part_kind(part) {
                    "tool" => {
                        let status = part
                            .pointer("/state/status")
                            .and_then(Value::as_str)
                            .unwrap_or_default();
                        if matches!(status, "completed" | "error") {
                            self.finished.insert(block_id(
                                &self.root,
                                id,
                                "tool_result",
                                string_field(part, "id"),
                            ));
                        }
                    }
                    "text" | "reasoning"
                        if !part_text(part).is_empty() && part_finished(message, part, last) =>
                    {
                        self.finished.insert(block_id(
                            &self.root,
                            id,
                            part_kind(part),
                            &ordinal.to_string(),
                        ));
                    }
                    _ => {}
                }
            }
        }
    }

    /// Блоки из проекции. Проходит теми же обработчиками, что и живые события, поэтому ключи
    /// те же, а всё уже закрытое пропускается. `orphans`: исполнения нет, инструменту в
    /// `running` никто не ответит. `usage`: расход идёт текущему ходу, после падения хода нет.
    pub fn replay(&mut self, messages: &[Value], orphans: bool, usage: bool) -> Vec<Translated> {
        let mut out = Vec::new();
        for message in messages
            .iter()
            .filter(|item| item.get("type").and_then(Value::as_str) == Some("assistant"))
        {
            let id = string_field(message, "id");
            if let Some(model) = message.get("model").and_then(model_label) {
                self.remember_step(id, model.clone(), false);
                self.model = model;
            }
            for (_, ordinal, part, last) in assistant_parts(std::slice::from_ref(message)) {
                let kind = part_kind(part);
                if kind == "tool" {
                    self.replay_tool(id, part, orphans, &mut out);
                    continue;
                }
                let text = part_text(part);
                // Пустой текст: блок ещё идёт, конец придёт событием или не придёт вовсе.
                // Непустой 2.4.6 отдаёт и у идущей части, поэтому конец проверяется отдельно.
                if text.is_empty() || !part_finished(message, part, last) {
                    continue;
                }
                // Проекция — снимок корневой сессии, но явная чужая сессия в строке
                // или части важнее умолчания. Конфликт двух явных сессий и порча
                // идентификатора не доказывают корень.
                let session = match (explicit_session(message), explicit_session(part)) {
                    (Some(None), _) | (_, Some(None)) => String::new(),
                    (Some(Some(outer)), Some(Some(part))) if outer == part => outer.to_owned(),
                    (Some(Some(_)), Some(Some(_))) => String::new(),
                    (Some(Some(session)), _) | (_, Some(Some(session))) => session.to_owned(),
                    (None, None) => self.root.clone(),
                };
                let data = json!({"sessionID": session, "assistantMessageID": id,
                    "ordinal": ordinal, "text": text});
                match kind {
                    "text" => out.extend(self.on_ended(TextKind::Text, &data)),
                    "reasoning" => out.extend(self.on_ended(TextKind::Reasoning, &data)),
                    _ => {}
                }
            }
            if message.pointer("/time/completed").is_some() {
                if usage {
                    let data = json!({
                        "assistantMessageID": id,
                        "tokens": message.get("tokens").cloned().unwrap_or(Value::Null),
                    });
                    self.on_step_finished(&data);
                } else {
                    // Следующий разрыв прочитает этот шаг снова, уже с учётом расхода.
                    self.counted.insert(id.to_owned());
                }
            }
        }
        out
    }

    fn replay_tool(
        &mut self,
        message: &str,
        part: &Value,
        orphans: bool,
        out: &mut Vec<Translated>,
    ) {
        let id = string_field(part, "id");
        let empty = Value::Null;
        let state = part.get("state").unwrap_or(&empty);
        let status = string_field(state, "status");
        // Вход ещё пишется: вызова как такового пока нет.
        if status == "streaming" || status.is_empty() {
            return;
        }
        let input = state.get("input").cloned().unwrap_or(Value::Null);
        let data = json!({
            "assistantMessageID": message,
            "id": id,
            "name": string_field(part, "name"),
            "input": input,
            "content": state.get("content").cloned().unwrap_or(Value::Null),
            "metadata": state.get("metadata").cloned().unwrap_or(Value::Null),
            "error": state.get("error").cloned().unwrap_or(Value::Null),
        });
        self.on_tool_declared(&data);
        out.extend(self.on_tool_called(&data));
        match status {
            "completed" => out.extend(self.on_tool_success(&data)),
            "error" => out.extend(self.on_tool_failed(&data)),
            _ if orphans => out.extend(self.on_tool_failed(&json!({
                "assistantMessageID": message,
                "id": id,
                "error": {"type": "aborted", "message": ORPHANED},
            }))),
            _ => {}
        }
    }

    /// Потомки сессии: у каждого своя копия правил.
    pub fn children(&self) -> impl Iterator<Item = &str> {
        self.children.keys().map(String::as_str)
    }

    /// Команда следующих блоков. Расход не сбрасывается: запуск без ввода, в который влился
    /// ввод, считается вместе с ним. Возвращает переход фона: уже показанные потомки
    /// остаются в полном списке и во время нового хода родителя.
    pub fn begin_run(&mut self, command: Option<Uuid>) -> Vec<Translated> {
        self.command = command;
        self.last_command = command.or(self.last_command);
        self.report_background()
    }

    /// Переход фона после конца хода или отмены запуска. Отдельно от `begin_run` и
    /// `finish_run`: сопровождение шлёт его сразу за итогом хода.
    pub fn background_events(&mut self) -> Vec<Translated> {
        self.report_background()
    }

    fn child_view(&self, session: &str, child: &Child) -> BackgroundTask {
        BackgroundTask {
            task_id: session.to_owned(),
            kind: BackgroundKind::Agent,
            block_id: child.lane,
            parent_task_id: None,
            description: child.agent.clone(),
            state: if child.running {
                BackgroundState::Running
            } else {
                child
                    .ended
                    .or(child.outcome)
                    .unwrap_or(BackgroundState::Stopped)
            },
        }
    }

    /// Фон — уже показанные работающие потомки. Во время следующего хода родителя они
    /// остаются в полном списке: пустой список хаб понял бы как остановку живой задачи.
    /// Список полный: закончившийся потомок уходит в нём со своим состоянием один раз.
    fn report_background(&mut self) -> Vec<Translated> {
        let idle = self.command.is_none();
        let mut tasks: Vec<BackgroundTask> = self
            .children
            .iter()
            .filter(|(_, child)| {
                (idle || child.background) && (child.running || child.ended.is_some())
            })
            .map(|(session, child)| self.child_view(session, child))
            .collect();
        tasks.sort_by(|a, b| a.task_id.cmp(&b.task_id));
        // Задача, попавшая в полный список, уже известна хабу: во время следующего
        // хода родителя её нельзя скрывать, иначе хаб остановит живую задачу.
        for child in self.children.values_mut() {
            if (idle || child.background) && (child.running || child.ended.is_some()) {
                child.background = true;
            }
        }
        let on = idle
            && tasks
                .iter()
                .any(|task| task.state == BackgroundState::Running);
        if self.background_sent == tasks && self.background_on == on {
            for child in self.children.values_mut() {
                child.ended = None;
            }
            return Vec::new();
        }
        if tasks.is_empty()
            && !self
                .background_sent
                .iter()
                .any(|task| task.state == BackgroundState::Running)
        {
            // Прошлый список уже не содержал работающих задач: пустой полный
            // список ничего не остановит и не должен множить записи.
            for child in self.children.values_mut() {
                child.ended = None;
            }
            return Vec::new();
        }
        self.background_sent = tasks.clone();
        self.background_on = on;
        for child in self.children.values_mut() {
            child.ended = None;
        }
        vec![Translated::Event(AdapterEvent::BackgroundWork {
            tasks,
            wake_turn: false,
        })]
    }

    /// `session.execution.*` потомка: фон идёт, пока идёт его исполнение, а не ход родителя.
    fn on_child_execution(&mut self, kind: &str, data: &Value) -> Vec<Translated> {
        let idle = self.command.is_none();
        let Some(child) = self.children.get_mut(string_field(data, "sessionID")) else {
            return Vec::new();
        };
        let terminal = match kind {
            "session.execution.started" => {
                if !child.running {
                    // Новый запуск той же сессии заново решает, станет ли он
                    // фоновым: иначе работа целиком внутри хода унаследует старую.
                    child.background = false;
                    child.outcome = None;
                }
                child.running = true;
                child.ended = None;
                None
            }
            "session.execution.succeeded" => Some(BackgroundState::Completed),
            "session.execution.failed" => Some(BackgroundState::Failed),
            "session.execution.interrupted" => Some(BackgroundState::Stopped),
            _ => return Vec::new(),
        };
        if let Some(state) = terminal {
            // Установленный итог исполнения окончателен до нового `started`: повтор
            // или другой терминальный кадр без запуска не даёт нового исхода.
            if !child.running && child.outcome.is_some() {
                return Vec::new();
            }
            child.running = false;
            child.outcome = Some(state);
            // Итог потомка целиком внутри хода родителя фоном не становится; уже
            // показанный фоновый потомок сохраняет свой итог и во время хода.
            child.ended = (idle || child.background).then_some(state);
        }
        self.report_background()
    }

    pub fn finish_run(&mut self, command: Uuid, end: RunEnd) -> AdapterEvent {
        self.command = None;
        let error_category = if end == RunEnd::Failed {
            self.error_category.take()
        } else {
            self.error_category = None;
            None
        };
        // Живой учёт следующего хода начинается заново: итог ушёл в `RunFinished`.
        self.progress_sent = 0;
        // Фоновый потомок работает дальше: его блоки и инструменты ещё закончатся.
        self.steps.retain(|_, step| step.child);
        self.open.retain(|_, block| block.child);
        self.tools.retain(|_, tool| tool.child);
        self.gap = false;
        let usage = std::mem::take(&mut self.usage)
            .into_iter()
            .map(|((model, agent), tally)| ModelUsage {
                model,
                agent,
                input_tokens: tally.input,
                output_tokens: tally.output,
                cache_read_tokens: tally.cache_read,
                cache_write_tokens: tally.cache_write,
                cost_micro_usd: tally.cost_micro_usd,
                cost_partial: tally.cost_micro_usd.is_some() && tally.unpriced_steps > 0,
            })
            .collect();
        AdapterEvent::RunFinished {
            input_command_id: command,
            usage,
            context_tokens: std::mem::take(&mut self.context_tokens),
            context_window_tokens: self.windows.get(&self.model).copied().unwrap_or_default(),
            end,
            error_category,
        }
    }

    // Категория финального отказа: `finish_run` забирает её.
    pub fn note_error_category(&mut self, failure: &RunFailure) {
        self.error_category = failure.category();
    }

    pub fn feed(&mut self, event: &Value) -> Vec<Translated> {
        let Some(kind) = event.get("type").and_then(Value::as_str) else {
            return vec![Self::diagnostic(
                "unparsed_event",
                "unparsed_event",
                false,
                event,
            )];
        };
        let empty = Value::Null;
        let data = event.get("data").unwrap_or(&empty);
        if let Some(dir) = event
            .pointer("/location/directory")
            .and_then(Value::as_str)
            .filter(|dir| !dir.is_empty())
        {
            self.cwd = Some(dir.to_owned());
        }
        if kind == "session.created" {
            self.on_created(data);
            return Vec::new();
        }
        if kind == "permission.asked" {
            return self.on_permission(data);
        }
        if kind == "form.created" {
            return self.on_form(data);
        }
        if matches!(
            kind,
            "permission.replied" | "form.replied" | "form.cancelled"
        ) {
            return self.on_settled(kind, data);
        }
        let session = data.get("sessionID").and_then(Value::as_str);
        let terminal = kind.starts_with("session.execution.");
        if terminal && session.is_none() {
            return vec![Self::diagnostic("unknown_event", kind, true, data)];
        }
        if let Some(out) = self.on_work(kind, data) {
            return out;
        }
        // Исполнение потомка — единственный признак того, что фон ещё работает между ходами.
        if kind.starts_with("session.execution.") && self.is_child(data) {
            return self.on_child_execution(kind, data);
        }
        if session.is_some_and(|session| session != self.root) {
            return Vec::new();
        }
        if matches!(
            kind,
            "session.compaction.started" | "session.compaction.ended" | "session.compaction.failed"
        ) {
            let aggregate = event.pointer("/durable/aggregateID");
            if session != Some(self.root.as_str())
                || aggregate.is_some_and(|id| id.as_str() != session)
            {
                return Vec::new();
            }
            if aggregate.is_some()
                && let Some(seq) = event.pointer("/durable/seq").and_then(Value::as_u64)
                && !self.compaction_frames.insert(seq)
            {
                return Vec::new();
            }
        }
        match kind {
            "session.execution.succeeded" => {
                vec![Translated::RunEnded(RunOutcome::Succeeded)]
            }
            "session.execution.interrupted" => {
                vec![Translated::RunEnded(RunOutcome::Interrupted)]
            }
            "session.execution.failed" => {
                vec![Translated::RunEnded(RunOutcome::Failed(
                    RunFailure::from_error(data.get("error")),
                ))]
            }
            "session.execution.started" => vec![Translated::RunStarted],
            "session.inbox.enqueued" | "session.inbox.delivered" => {
                vec![Translated::InboxSeen {
                    id: string_field(data, "inboxID").to_owned(),
                    delivered: kind == "session.inbox.delivered",
                }]
            }
            "session.retry.scheduled" => Self::on_retry(data),
            "session.compaction.started" => {
                // Кнопка для OpenCode шлёт `POST .../compact` с `reason: manual`.
                let manual = string_field(data, "reason") == "manual";
                vec![
                    Self::phase(Phase::ContextMaintenance, None),
                    Translated::Event(AdapterEvent::CompactionStarted { manual }),
                ]
            }
            "session.compaction.ended" | "session.compaction.failed" => {
                self.on_compaction_ended(kind, data)
            }
            "shell.created" => vec![Translated::ShellStarted],
            _ if KNOWN.contains(&kind) => Vec::new(),
            _ if terminal => vec![Self::diagnostic("unknown_event", kind, true, data)],
            _ => self.on_unknown(kind, data),
        }
    }

    // Работа агента, основного или потомка. Сессия уже проверена владельцем только у основного.
    fn on_work(&mut self, kind: &str, data: &Value) -> Option<Vec<Translated>> {
        let session = data.get("sessionID").and_then(Value::as_str);
        if session.is_some_and(|session| !self.owns(session)) {
            return None;
        }
        Some(match kind {
            "session.step.started" => self.on_step_started(data),
            "session.step.ended" | "session.step.failed" => self.on_step_finished(data),
            "session.text.started" => self.on_started(TextKind::Text, data),
            "session.text.delta" => self.on_delta(TextKind::Text, data),
            "session.text.ended" => self.on_ended(TextKind::Text, data),
            "session.reasoning.started" => self.on_started(TextKind::Reasoning, data),
            "session.reasoning.delta" => self.on_delta(TextKind::Reasoning, data),
            "session.reasoning.ended" => self.on_ended(TextKind::Reasoning, data),
            "session.tool.input.started" => self.on_tool_declared(data),
            "session.tool.called" => self.on_tool_called(data),
            "session.tool.progress" => self.on_tool_progress(data),
            "session.tool.success" => self.on_tool_success(data),
            "session.tool.failed" => self.on_tool_failed(data),
            _ => return None,
        })
    }

    fn phase(phase: Phase, summary: Option<String>) -> Translated {
        Translated::Event(AdapterEvent::Phase {
            phase,
            tool_name: None,
            summary,
        })
    }

    // Запрос к модели повторяет сам сервер, ввод не отправляется заново. Подпись строит PWA.
    fn on_retry(data: &Value) -> Vec<Translated> {
        let now_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |since| since.as_millis() as u64);
        vec![Translated::Event(AdapterEvent::Retry {
            info: crate::adapter::retry::from_opencode(data, now_ms),
        })]
    }

    // Сжатие тратит токены отдельно от шагов. Форма кадров: `live/compaction.jsonl`.
    fn on_compaction_ended(&mut self, kind: &str, data: &Value) -> Vec<Translated> {
        if let Some(tokens) = data.get("tokens").filter(|tokens| tokens.is_object()) {
            let model = data
                .get("model")
                .and_then(model_label)
                .unwrap_or_else(|| self.model.clone());
            let tally = self
                .usage
                .entry((model, MAIN_AGENT.to_owned()))
                .or_default();
            tally.add(tokens);
        }
        let failed = (kind == "session.compaction.failed")
            .then(|| RunFailure::from_error(data.get("error")));
        let manual = string_field(data, "reason") == "manual";
        // После сжатия расход начинается заново: старые проценты не должны пережить границу.
        self.context_tokens = 0;
        self.progress_sent = 0;
        vec![
            Self::phase(Phase::Generating, None),
            Translated::Event(AdapterEvent::CompactionFinished {
                manual,
                ok: failed.is_none(),
                // Кадры дают расход самого вызова сжатия, а не размер до него: цифры нет.
                pre_tokens: 0,
                post_tokens: 0,
            }),
            Translated::CompactionEnded {
                failed,
                manual,
                input_id: data["inputID"]
                    .as_str()
                    .filter(|id| !id.is_empty())
                    .map(str::to_owned),
            },
        ]
    }

    fn is_child(&self, data: &Value) -> bool {
        self.children.contains_key(string_field(data, "sessionID"))
    }

    /// Текст доказан как ответ основного агента только точной корневой сессией:
    /// умолчание `lane_of` для чужой или пропавшей сессии доказательством не является.
    fn main_text_proven(&self, kind: TextKind, data: &Value) -> bool {
        matches!(kind, TextKind::Text)
            && string_field(data, "sessionID") == self.root
            && !string_field(data, "assistantMessageID").is_empty()
    }

    /// Родитель верхнего блока и имя агента по сессии события.
    fn lane_of(&self, data: &Value) -> (Option<Uuid>, String) {
        match self.children.get(string_field(data, "sessionID")) {
            Some(child) => (child.lane, child.agent.clone()),
            None => (None, MAIN_AGENT.to_owned()),
        }
    }

    fn command_of(&self, data: &Value) -> Option<Uuid> {
        if self.is_child(data) {
            self.command.or(self.last_command)
        } else {
            self.command
        }
    }

    fn remember_step(&mut self, message: &str, model: String, child: bool) {
        self.steps.insert(message.to_owned(), Step { model, child });
    }

    fn model_of(&self, data: &Value) -> String {
        self.steps
            .get(string_field(data, "assistantMessageID"))
            .map_or(&self.model, |step| &step.model)
            .clone()
    }

    /// `shape` — неизвестный кадр или его данные: от него берутся имена ключей.
    fn diagnostic(
        kind: &'static str,
        event_type: &str,
        required: bool,
        shape: &Value,
    ) -> Translated {
        Translated::Event(AdapterEvent::Diagnostic {
            kind,
            event_type: event_type.to_owned(),
            required,
            field_names: object_field_names(shape),
        })
    }

    fn on_unknown(&mut self, kind: &str, data: &Value) -> Vec<Translated> {
        let name: String = kind.chars().take(MAX_TYPE_CHARS).collect();
        if self.unknown.len() >= MAX_UNKNOWN_TYPES || !self.unknown.insert(name.clone()) {
            return Vec::new();
        }
        vec![Self::diagnostic("unknown_event", &name, false, data)]
    }

    fn on_created(&mut self, data: &Value) {
        let parent = string_field(data, "parentID");
        if parent.is_empty() || !self.owns(parent) {
            return;
        }
        let id = string_field(data, "sessionID").to_owned();
        self.add_child(id.clone());
        self.name_child(&id, data);
    }

    fn name_child(&mut self, session: &str, data: &Value) {
        if let (Some(child), Some(agent)) = (
            self.children.get_mut(session),
            data.get("agent").and_then(Value::as_str),
        ) {
            // Хаб отличает основной агент по имени: потомок с именем основного
            // был бы принят за его итог. Такой потомок остаётся безымянным.
            if agent == MAIN_AGENT {
                child.agent = UNNAMED_CHILD.to_owned();
            } else {
                agent.clone_into(&mut child.agent);
            }
        }
    }

    // Вызов `subagent` называет свою сессию: этот блок и есть дорожка потомка.
    fn link_child(&mut self, data: &Value) {
        let Some(session) = data.pointer("/metadata/sessionID").and_then(Value::as_str) else {
            return;
        };
        let call = block_id(
            &self.root,
            string_field(data, "assistantMessageID"),
            "tool",
            string_field(data, "id"),
        );
        self.add_child(session.to_owned());
        if let Some(child) = self.children.get_mut(session) {
            child.lane = Some(call);
        }
    }

    // Фазу задаёт основной агент: потомок работает внутри его вызова.
    fn on_step_started(&mut self, data: &Value) -> Vec<Translated> {
        let child = self.is_child(data);
        if child {
            self.name_child(string_field(data, "sessionID"), data);
        }
        if let Some(model) = data.get("model").and_then(model_label) {
            let step = string_field(data, "assistantMessageID");
            self.remember_step(step, model.clone(), child);
            if !child {
                self.model = model;
            }
        }
        if child {
            return Vec::new();
        }
        vec![Translated::Event(AdapterEvent::Phase {
            phase: Phase::Generating,
            tool_name: None,
            summary: None,
        })]
    }

    fn on_step_finished(&mut self, data: &Value) -> Vec<Translated> {
        let child = self.is_child(data);
        let model = self.model_of(data);
        let step = string_field(data, "assistantMessageID");
        if child {
            self.steps.remove(step);
        }
        let Some(tokens) = data.get("tokens").filter(|tokens| tokens.is_object()) else {
            return Vec::new();
        };
        if !self.counted.insert(step.to_owned()) {
            return Vec::new();
        }
        let (_, agent) = self.lane_of(data);
        let tally = self.usage.entry((model, agent)).or_default();
        tally.add(tokens);
        tally.add_cost(data);
        // У потомка своё окно: контекст разговора считает только основной агент.
        if !child {
            let count =
                |pointer: &str| tokens.pointer(pointer).and_then(Value::as_u64).unwrap_or(0);
            self.context_tokens = count("/input") + count("/cache/read") + count("/cache/write");
            // Живой расход в ходу: реже журнала, иначе болтливый ход зальёт хаб.
            if self.context_tokens >= self.progress_sent + CONTEXT_PROGRESS_STEP {
                self.progress_sent = self.context_tokens;
                return vec![Translated::Event(AdapterEvent::ContextProgress {
                    context_tokens: self.context_tokens,
                    context_window_tokens: self
                        .windows
                        .get(&self.model)
                        .copied()
                        .unwrap_or_default(),
                })];
            }
        }
        Vec::new()
    }

    // Без идентификатора ответить нельзя, а вызов будет ждать вечно.
    fn request(
        &self,
        event: &str,
        kind: RequestKind,
        raw: &Value,
        item: Option<String>,
    ) -> Vec<Translated> {
        let session = string_field(raw, "sessionID");
        let id = string_field(raw, "id");
        if session.is_empty() || id.is_empty() {
            return vec![Self::diagnostic("unparsed_event", event, true, raw)];
        }
        let global = kind == RequestKind::Form && session == GLOBAL_SESSION;
        if !global && !self.owns(session) {
            return Vec::new();
        }
        vec![Translated::Request(PendingRequest {
            kind,
            id: id.to_owned(),
            session: session.to_owned(),
            item,
            agent: self
                .children
                .get(session)
                .map_or(MAIN_AGENT, |child| child.agent.as_str())
                .to_owned(),
            raw: raw.clone(),
        })]
    }

    fn on_permission(&mut self, data: &Value) -> Vec<Translated> {
        let item = data.get("source").map(|source| {
            tool_key(
                string_field(source, "messageID"),
                string_field(source, "id"),
            )
        });
        self.request("permission.asked", RequestKind::Permission, data, item)
    }

    fn on_form(&mut self, data: &Value) -> Vec<Translated> {
        let empty = Value::Null;
        let form = data.get("form").unwrap_or(&empty);
        let item = form
            .pointer("/metadata/tool")
            .map(|tool| tool_key(string_field(tool, "messageID"), string_field(tool, "id")));
        self.request("form.created", RequestKind::Form, form, item)
    }

    fn on_settled(&self, kind: &str, data: &Value) -> Vec<Translated> {
        let key = if kind == "permission.replied" {
            "requestID"
        } else {
            "id"
        };
        if !self.owns(string_field(data, "sessionID")) {
            return Vec::new();
        }
        vec![Translated::RequestSettled(
            string_field(data, key).to_owned(),
        )]
    }

    fn tool_of(&mut self, data: &Value) -> (String, &mut ToolState) {
        let message = string_field(data, "assistantMessageID");
        let id = string_field(data, "id");
        let key = tool_key(message, id);
        let block = block_id(&self.root, message, "tool", id);
        let child = self.children.contains_key(string_field(data, "sessionID"));
        let state = self.tools.entry(key.clone()).or_insert_with(|| ToolState {
            name: "tool".to_owned(),
            block,
            input: Value::Null,
            open: false,
            child,
            start_seq: 0,
            nested: Vec::new(),
        });
        (key, state)
    }

    fn on_tool_declared(&mut self, data: &Value) -> Vec<Translated> {
        if self.tool_finished(data) {
            return Vec::new();
        }
        let (_, state) = self.tool_of(data);
        if let Some(name) = data.get("name").and_then(Value::as_str) {
            state.name = name.to_owned();
        }
        Vec::new()
    }

    // Начало блока ждёт входа: сводка без него пуста.
    fn open_tool(&mut self, data: &Value, out: &mut Vec<Translated>) {
        let model = self.model_of(data);
        let (parent, agent) = self.lane_of(data);
        let command = self.command_of(data);
        let seq = self.tool_seq;
        let (item, state) = self.tool_of(data);
        if std::mem::replace(&mut state.open, true) {
            return;
        }
        let block = state.block;
        state.start_seq = seq;
        let name = state.name.clone();
        let summary = tool_summary(&state.name, &state.input);
        self.tool_seq = self.tool_seq.saturating_add(1);
        let event = AdapterEvent::BlockStarted {
            main_assistant_text: false,
            block_id: block,
            kind: BlockKind::ToolCall,
            input_command_id: command,
            parent,
            agent,
            model,
            tool_name: Some(name),
            summary: Some(summary),
            approved_by: None,
        };
        out.push(Translated::ToolCall { item, block, event });
    }

    fn tool_finished(&self, data: &Value) -> bool {
        self.finished.contains(&block_id(
            &self.root,
            string_field(data, "assistantMessageID"),
            "tool_result",
            string_field(data, "id"),
        ))
    }

    fn on_tool_called(&mut self, data: &Value) -> Vec<Translated> {
        if self.tool_finished(data) {
            return Vec::new();
        }
        let cwd = self.cwd.clone();
        let (_, state) = self.tool_of(data);
        state.input = data.get("input").cloned().unwrap_or(Value::Null);
        // Карточка команды берёт папку и описание из входа, поэтому кладём их рядом с командой.
        if matches!(state.name.as_str(), "shell" | "bash")
            && let Value::Object(input) = &mut state.input
        {
            let named = ["cwd", "workdir", "workingDirectory"]
                .iter()
                .any(|key| input.contains_key(*key));
            if !named && let Some(dir) = cwd {
                input.insert("cwd".to_owned(), Value::String(dir));
            }
        }
        let (name, summary) = (state.name.clone(), tool_summary(&state.name, &state.input));
        let mut out = Vec::new();
        self.open_tool(data, &mut out);
        if !self.is_child(data) {
            out.push(Translated::Event(AdapterEvent::Phase {
                phase: Phase::RunningTool,
                tool_name: Some(name),
                summary: Some(summary),
            }));
        }
        out
    }

    fn on_tool_progress(&mut self, data: &Value) -> Vec<Translated> {
        self.link_child(data);
        if self.tool_finished(data) {
            return Vec::new();
        }
        let mut out = Vec::new();
        self.nested_updates(data, None, &mut out);
        let (item, _) = self.tool_of(data);
        out.push(Translated::ToolRunning(item));
        out
    }

    /// Вложенные вызовы скрипта: сервер перечисляет их в `metadata.toolCalls` без id —
    /// имя, вход и состояние. Порядок списка и есть порядок запуска, поэтому ключ — место.
    /// `final_status` закрывает то, что ещё идёт, когда кончился сам скрипт.
    fn nested_updates(
        &mut self,
        data: &Value,
        final_status: Option<&str>,
        out: &mut Vec<Translated>,
    ) {
        let Some(calls) = data
            .pointer("/metadata/toolCalls")
            .and_then(Value::as_array)
        else {
            return;
        };
        let message = string_field(data, "assistantMessageID").to_owned();
        let outer = string_field(data, "id").to_owned();
        let key = tool_key(&message, &outer);
        if self
            .tools
            .get(&key)
            .is_none_or(|state| state.name != EXECUTE_TOOL || !state.open)
        {
            return;
        }
        let root = self.root.clone();
        let model = self.model_of(data);
        let command = self.command_of(data);
        let (_, agent) = self.lane_of(data);
        let Some(state) = self.tools.get_mut(&key) else {
            return;
        };
        let parent = state.block;
        for (index, call) in calls.iter().enumerate() {
            let name = string_field(call, "tool").to_owned();
            // Список пополняется с конца: дыра значит незнакомую форму, а не вызов.
            if name.is_empty() || index > state.nested.len() {
                continue;
            }
            let input = call.get("input").cloned().unwrap_or(Value::Null);
            let status = string_field(call, "status");
            let running = status.is_empty() || status == "running";
            if index == state.nested.len() {
                let block = block_id(&root, &message, "nested_tool", &format!("{outer}/{index}"));
                state.nested.push(NestedTool {
                    block,
                    name: name.clone(),
                    input: input.clone(),
                    done: false,
                });
                out.push(Translated::Event(AdapterEvent::BlockStarted {
                    main_assistant_text: false,
                    block_id: block,
                    kind: BlockKind::ToolCall,
                    input_command_id: command,
                    parent: Some(parent),
                    agent: agent.clone(),
                    model: model.clone(),
                    tool_name: Some(name.clone()),
                    summary: Some(tool_summary(&name, &input)),
                    approved_by: None,
                }));
            }
            let nested = &mut state.nested[index];
            if nested.done {
                continue;
            }
            nested.name = name;
            nested.input = input;
            if running {
                continue;
            }
            let status = nested_status(status);
            finish_nested(
                &root,
                &message,
                &outer,
                index,
                nested,
                command,
                &agent,
                &model,
                status,
                nested_error(call),
                out,
            );
            nested.done = true;
        }
        if let Some(status) = final_status {
            for (index, nested) in state.nested.iter_mut().enumerate() {
                if nested.done {
                    continue;
                }
                finish_nested(
                    &root,
                    &message,
                    &outer,
                    index,
                    nested,
                    command,
                    &agent,
                    &model,
                    nested_status(status),
                    String::new(),
                    out,
                );
                nested.done = true;
            }
        }
    }

    fn finish_tool(&mut self, data: &Value, text: String, status: &str) -> Vec<Translated> {
        let mut out = Vec::new();
        self.link_child(data);
        if self.tool_finished(data) {
            return out;
        }
        self.open_tool(data, &mut out);
        let model = self.model_of(data);
        let (_, agent) = self.lane_of(data);
        let message = string_field(data, "assistantMessageID");
        let id = string_field(data, "id");
        let item = tool_key(message, id);
        let result = block_id(&self.root, message, "tool_result", id);
        let Some(state) = self.tools.remove(&item) else {
            return out;
        };
        self.finished.insert(result);
        out.push(Translated::ToolDone(item));
        out.extend(pictures(data).into_iter().map(|encoded| {
            Translated::Event(AdapterEvent::Media {
                block_id: state.block,
                source: MediaSource::Base64(encoded),
            })
        }));
        out.push(Translated::Event(AdapterEvent::BlockStarted {
            main_assistant_text: false,
            block_id: result,
            kind: BlockKind::ToolResult,
            input_command_id: self.command_of(data),
            parent: Some(state.block),
            agent,
            model,
            tool_name: None,
            summary: None,
            approved_by: None,
        }));
        finish_block(result, text, None, &mut out);
        let mut summary = tool_summary(&state.name, &state.input);
        summary.push_str(", ");
        summary.push_str(status);
        finish_block(
            state.block,
            call_text(&state.input),
            Some(summary),
            &mut out,
        );
        if !state.child {
            out.push(Translated::Event(self.phase_after_tool_end()));
        }
        out
    }

    /// Фаза после закрытия вызова: пока идёт другой, шапка называет его, а не генерацию.
    /// Вложенный вызов скрипта закрывается раньше самого скрипта, поэтому без этого
    /// на время скрипта она показывала бы «генерирует».
    fn phase_after_tool_end(&self) -> AdapterEvent {
        let running = self
            .tools
            .values()
            .filter(|tool| tool.open && !tool.child)
            .max_by_key(|tool| tool.start_seq);
        match running {
            Some(tool) => AdapterEvent::Phase {
                phase: Phase::RunningTool,
                tool_name: Some(tool.name.clone()),
                summary: Some(tool_summary(&tool.name, &tool.input)),
            },
            None => AdapterEvent::Phase {
                phase: Phase::Generating,
                tool_name: None,
                summary: None,
            },
        }
    }

    // Упавшая команда приходит как `success` с `metadata.exit`.
    fn on_tool_success(&mut self, data: &Value) -> Vec<Translated> {
        if self.tool_finished(data) {
            return Vec::new();
        }
        let status = match data.pointer("/metadata/exit").and_then(Value::as_i64) {
            Some(code) => format!("exit {code}"),
            None => "completed".to_owned(),
        };
        let list = self.todo_update(data);
        let mut out = Vec::new();
        self.open_tool(data, &mut out);
        self.nested_updates(data, Some("completed"), &mut out);
        out.extend(self.finish_tool(data, content_text(data), &status));
        out.extend(list);
        out
    }

    fn todo_update(&self, data: &Value) -> Option<Translated> {
        let key = tool_key(
            string_field(data, "assistantMessageID"),
            string_field(data, "id"),
        );
        if self.tool_finished(data) || self.tools.get(&key)?.name != TODO_TOOL {
            return None;
        }
        let items = todo_items(data)?;
        let lane = match self.children.get(string_field(data, "sessionID")) {
            None => None,
            Some(child) if child.lane.is_some() => child.lane,
            Some(_) => {
                return Some(Self::diagnostic(
                    "todo_lane_unknown",
                    "todo_lane_unknown",
                    false,
                    &Value::Null,
                ));
            }
        };
        Some(Translated::Event(AdapterEvent::TodoUpdated { lane, items }))
    }

    fn on_tool_failed(&mut self, data: &Value) -> Vec<Translated> {
        if self.tool_finished(data) {
            return Vec::new();
        }
        let status = if data
            .pointer("/metadata/interrupted")
            .and_then(Value::as_bool)
            == Some(true)
        {
            "interrupted"
        } else {
            match data.pointer("/error/type").and_then(Value::as_str) {
                Some("permission.rejected") => "declined",
                Some("aborted") => "interrupted",
                _ => "failed",
            }
        };
        let message = data
            .pointer("/error/message")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let content = content_text(data);
        let text = if content.is_empty() {
            message.to_owned()
        } else {
            format!("{content}\n{message}")
        };
        let mut out = Vec::new();
        self.open_tool(data, &mut out);
        self.nested_updates(data, Some(status), &mut out);
        out.extend(self.finish_tool(data, text, status));
        out
    }

    fn id_of(&self, kind: TextKind, data: &Value) -> Uuid {
        block_id(
            &self.root,
            string_field(data, "assistantMessageID"),
            kind.name(),
            &ordinal(data),
        )
    }

    // Блоки не вложены: `reasoning.ended` приходит после `text.started`, поэтому у каждого
    // своё состояние, а не стек.
    fn ensure_open(&mut self, kind: TextKind, data: &Value, out: &mut Vec<Translated>) -> Uuid {
        let block_id = self.id_of(kind, data);
        if !self.open.contains_key(&block_id) {
            let child = self.is_child(data);
            self.open.insert(
                block_id,
                OpenText {
                    child,
                    session: string_field(data, "sessionID").to_owned(),
                    ..OpenText::default()
                },
            );
            let (parent, agent) = self.lane_of(data);
            out.push(Translated::Event(AdapterEvent::BlockStarted {
                main_assistant_text: self.main_text_proven(kind, data),
                block_id,
                kind: kind.block(),
                input_command_id: self.command_of(data),
                parent,
                agent,
                model: self.model_of(data),
                tool_name: None,
                summary: None,
                approved_by: None,
            }));
        }
        block_id
    }

    fn on_started(&mut self, kind: TextKind, data: &Value) -> Vec<Translated> {
        let mut out = Vec::new();
        if !self.finished.contains(&self.id_of(kind, data)) {
            self.ensure_open(kind, data, &mut out);
        }
        out
    }

    // Дельта без начала после разрыва: первые куски потеряны, текст даст конец блока.
    fn on_delta(&mut self, kind: TextKind, data: &Value) -> Vec<Translated> {
        let mut out = Vec::new();
        let id = self.id_of(kind, data);
        if self.finished.contains(&id) {
            return out;
        }
        if self
            .open
            .get(&id)
            .is_some_and(|block| block.session.as_str() != string_field(data, "sessionID"))
        {
            return out;
        }
        let unseen = self.gap && !self.open.contains_key(&id);
        let block_id = self.ensure_open(kind, data, &mut out);
        let delta = string_field(data, "delta");
        if let Some(block) = self.open.get_mut(&block_id) {
            block.gapped |= unseen;
            if block.gapped {
                return out;
            }
            block.text.push_str(delta);
        }
        out.push(Translated::Event(AdapterEvent::BlockDelta {
            block_id,
            append: delta.to_owned(),
        }));
        out
    }

    fn on_ended(&mut self, kind: TextKind, data: &Value) -> Vec<Translated> {
        let mut out = Vec::new();
        let id = self.id_of(kind, data);
        if self.finished.contains(&id) {
            return out;
        }
        if self
            .open
            .get(&id)
            .is_some_and(|block| block.session.as_str() != string_field(data, "sessionID"))
        {
            return out;
        }
        let block_id = self.ensure_open(kind, data, &mut out);
        let seen = self.open.remove(&block_id).unwrap_or_default();
        self.finished.insert(block_id);
        let text = string_field(data, "text").to_owned();
        if seen.text.is_empty() {
            finish_block(block_id, text, None, &mut out);
            return out;
        }
        // Хаб сверяет финал с дельтами: потерянный хвост доходит дельтой же.
        if seen.gapped
            && let Some(rest) = text
                .strip_prefix(&seen.text)
                .filter(|rest| !rest.is_empty())
        {
            out.push(Translated::Event(AdapterEvent::BlockDelta {
                block_id,
                append: rest.to_owned(),
            }));
        }
        out.push(Translated::Event(AdapterEvent::BlockFinal {
            block_id,
            text,
            summary: None,
        }));
        out
    }
}
