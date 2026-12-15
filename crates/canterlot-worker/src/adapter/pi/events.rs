//! Перевод кадров Pi `--mode rpc` в события адаптера.
//!
//! Перевод синхронен и не паникует: неизвестный тип даёт одну диагностику, чужие
//! служебные кадры пропускаются. Блоки получают UUIDv5 в пространстве (файл
//! сессии, процесс CLI): внутри процесса id стабилен, а после продолжения того же
//! файла не повторяется, хотя счётчик сообщений начинается заново. Id вызова от
//! провайдера не уникален (бывает номером внутри сообщения или диалога), поэтому
//! id блоков инструментов никогда не строятся из него одного.

use super::failure::{self, ProviderFailure};
use super::rpc::DIAGNOSTIC_TYPE;
use crate::adapter::frame_names::object_field_names;
use crate::adapter::held_tool::HeldTools;
use crate::adapter::{
    AdapterEvent, BlockKind, LimitFact, MediaSource, ModelUsage, Phase, RunEnd, TodoItem, retry,
};
use canterlot_proto::limits::BLOCK_FINAL_INLINE_MAX_BYTES;
use canterlot_proto::worker::v1::RetryInfo;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use uuid::Uuid;

/// Агент ленты: у Pi нет подагентов, вся работа идёт от оркестратора.
const AGENT: &str = "orchestrator";
/// Служебные кадры, которые переводчик знает и намеренно не превращает в события.
const KNOWN: &[&str] = &[
    "agent_end",
    "agent_start",
    "auto_retry_end",
    "auto_retry_start",
    "compaction_delta",
    "extension_error",
    "message_end",
    "message_start",
    "message_update",
    "queue_update",
    "session_shutdown",
    "session_start",
    "thinking_level_changed",
    "tool_execution_end",
    "tool_execution_start",
    "tool_execution_update",
    "turn_end",
    "turn_start",
];
const BLOCK_NAMESPACE: Uuid = Uuid::from_u128(0x0f8d_65a1_4c3e_5b97_a2d4_61c8_0e37_9b52);
const ERROR_TEXT_BYTES: usize = 4096;

/// Идентичность результата `CompactionResult`: размер до сжатия и SHA-256
/// канонического JSON. Сырые сводка и детали не удерживаются и наружу не идут.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct CompactionIdentity {
    pub tokens_before: u64,
    digest: [u8; 32],
}

/// Обязательные поля `CompactionResult` Pi: сводка и id записи — строки,
/// `tokensBefore` — неотрицательное целое.
pub(super) fn compaction_result_identity(value: &Value) -> Option<CompactionIdentity> {
    let result = value.as_object()?;
    result.get("summary")?.as_str()?;
    let first_kept = result.get("firstKeptEntryId")?.as_str()?;
    if first_kept.is_empty() {
        return None;
    }
    let tokens_before = result.get("tokensBefore")?.as_u64()?;
    let bytes = serde_json::to_vec(value).ok()?;
    let digest: [u8; 32] = Sha256::digest(bytes).into();
    Some(CompactionIdentity {
        tokens_before,
        digest,
    })
}

/// Разбор `compaction_end`: успех только при валидном результате, явном
/// `aborted:false` и отсутствии `errorMessage`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct CompactionEndFact {
    pub manual: bool,
    pub ok: bool,
    pub pre_tokens: u64,
    pub identity: Option<CompactionIdentity>,
}

pub(super) fn compaction_end_fact(frame: &Value) -> CompactionEndFact {
    let manual = frame.get("reason").and_then(Value::as_str) == Some("manual");
    let aborted = frame.get("aborted").and_then(Value::as_bool);
    let result = frame.get("result").filter(|result| !result.is_null());
    let identity = result.and_then(compaction_result_identity);
    let ok = identity.is_some() && aborted == Some(false) && frame.get("errorMessage").is_none();
    CompactionEndFact {
        manual,
        ok,
        pre_tokens: identity.map_or(0, |identity| identity.tokens_before),
        identity: identity.filter(|_| ok),
    }
}

/// Режим разрешений. В `ask` и `read_only` карточка вызова ждёт уведомления
/// гейта; в `owner` и `bypass` она выходит сразу с пометкой политики CLI.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RunMode {
    Owner,
    Ask,
    Bypass,
    ReadOnly,
}

impl RunMode {
    pub fn parse(mode: &str) -> Option<Self> {
        match mode {
            "owner" => Some(Self::Owner),
            "ask" => Some(Self::Ask),
            "bypass" => Some(Self::Bypass),
            "read_only" => Some(Self::ReadOnly),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Owner => "owner",
            Self::Ask => "ask",
            Self::Bypass => "bypass",
            Self::ReadOnly => "read_only",
        }
    }

    /// Режим, в котором гейт спрашивает или отказывает.
    pub fn is_gated(self) -> bool {
        matches!(self, Self::Ask | Self::ReadOnly)
    }

    /// Сужение: переход от более широкого режима к `ask`/`read_only`.
    /// `owner` и `bypass` одинаково широкие для гейта: в обоих он молчит.
    pub fn tightens_to(self, next: Self) -> bool {
        let rank = |mode: Self| match mode {
            Self::ReadOnly => 0,
            Self::Ask => 1,
            Self::Owner | Self::Bypass => 2,
        };
        next.is_gated() && rank(next) < rank(self)
    }
}

#[derive(Default)]
struct Tally {
    input: u64,
    output: u64,
    cache_read: u64,
    cache_write: u64,
    cost_micro_usd: Option<u64>,
    unpriced_steps: u32,
}

impl Tally {
    fn add_usage(&mut self, usage: &Value) {
        let count = |key: &str| usage.get(key).and_then(Value::as_u64).unwrap_or(0);
        self.input = self.input.saturating_add(count("input"));
        // `reasoning` входит в `output`: так его считает Pi.
        self.output = self.output.saturating_add(count("output"));
        self.cache_read = self.cache_read.saturating_add(count("cacheRead"));
        self.cache_write = self.cache_write.saturating_add(count("cacheWrite"));
        if let Some(usd) = usage
            .get("cost")
            .and_then(|cost| cost.get("total"))
            .and_then(Value::as_f64)
            .filter(|usd| usd.is_finite() && *usd >= 0.0)
        {
            let micro = (usd * 1_000_000.0).round() as u64;
            self.cost_micro_usd = Some(self.cost_micro_usd.unwrap_or(0).saturating_add(micro));
        } else {
            self.unpriced_steps = self.unpriced_steps.saturating_add(1);
        }
    }
}

struct BlockState {
    id: Uuid,
    text: String,
    finished: bool,
    /// Блок доказан как основной видимый текст при открытии.
    trusted: bool,
}

/// Вливание, ждущее пользовательского сообщения на границе шага.
struct PendingSteer {
    command: Uuid,
    text: String,
}

struct ToolState {
    call_block: Uuid,
    name: String,
    args: Value,
    result_block: Option<Uuid>,
    result_text: String,
    /// Режим на момент начала вызова: сужение посреди хода не превращает
    /// уже пропущенный вызов в нарушение протокола.
    gated: bool,
    /// Гейт или владелец отказали именно в разрешении, а не в исполнении.
    denied: bool,
    /// Порядок запуска среди одновременно исполняемых вызовов: по нему
    /// выбирается фаза, когда закрывается вложенный вызов. `None` — вызов ещё
    /// не начал исполняться.
    start_seq: Option<u64>,
}

pub struct Translator {
    session: String,
    /// Пространство имён блоков этого процесса: см. `Translator::new`.
    blocks_namespace: Uuid,
    model: String,
    mode: RunMode,
    command: Option<Uuid>,
    /// Номер сообщения ассистента в сессии; не сбрасывается между ходами, иначе
    /// идентификаторы блоков двух ходов совпали бы.
    message_index: u64,
    current: Option<u64>,
    blocks: HashMap<(u64, u32), BlockState>,
    tools: HashMap<String, ToolState>,
    /// Счётчик запусков вызовов за жизнь переводчика: даёт порядок «кто позже».
    tool_seq: u64,
    held: HeldTools,
    /// Уведомления гейта, пришедшие по вызовам текущего хода.
    noticed: HashSet<String>,
    /// Проверенные списки `todo_write`, ждущие успешного конца своего вызова.
    pending_todos: HashMap<String, Vec<TodoItem>>,
    /// Прерывание уже началось: новые списки не принимаются до следующего хода.
    todos_stopped: bool,
    /// Вызовы, которые уже начали исполняться: повторный `tool_execution_start`
    /// с тем же id — нарушение протокола.
    started_calls: HashSet<String>,
    violation: Option<&'static str>,
    usage: BTreeMap<String, Tally>,
    last_error: Option<String>,
    last_stop: Option<String>,
    unknown: HashSet<String>,
    /// Собственное сообщение хода уже видели: следующее пользовательское — влитое.
    prompt_message_seen: bool,
    /// Вливания этого процесса в порядке постановки в очередь.
    steers: VecDeque<PendingSteer>,
    /// Категория последней ошибки API: `finish_run` забирает её у упавшего хода.
    error_category: Option<&'static str>,
}

/// Трёхзначный код ошибки только на своём месте: в начале сообщения или сразу
/// после `status`, `HTTP`, `code`, `Error`. Число внутри слова (`req_ab529cd`),
/// время и счётчик (`after 500 ms`, `512 tokens`) статусом не считаются.
fn http_status(message: &str) -> Option<u16> {
    const LEADS: [&str; 4] = ["status", "http", "code", "error"];
    const UNITS: [&str; 11] = [
        "ms", "s", "sec", "secs", "second", "seconds", "token", "tokens", "chars", "bytes", "kb",
    ];
    let word = |raw: &str| {
        raw.trim_matches(|c: char| !c.is_ascii_alphanumeric())
            .to_ascii_lowercase()
    };
    let tokens: Vec<&str> = message.split_whitespace().collect();
    for (index, raw) in tokens.iter().enumerate() {
        let token = word(raw);
        if token.len() != 3 || !token.bytes().all(|byte| byte.is_ascii_digit()) {
            continue;
        }
        let at_start = index == 0;
        let after_lead = index > 0 && LEADS.contains(&word(tokens[index - 1]).as_str());
        if !at_start && !after_lead {
            continue;
        }
        if tokens
            .get(index + 1)
            .is_some_and(|next| UNITS.contains(&word(next).as_str()))
        {
            continue;
        }
        let status: u16 = token.parse().ok()?;
        if (400..=599).contains(&status) {
            return Some(status);
        }
    }
    None
}

impl Translator {
    /// `process` отличает процессы CLI на одном файле сессии. Pi не называет
    /// сообщения в кадрах RPC, а номер сообщения начинается с нуля в каждом
    /// процессе: без этой части первый ответ после продолжения получил бы id
    /// давнего блока, и хаб молча отбросил бы его. Номер из файла сессии не
    /// годится: Pi пишет сообщение в файл на `message_end`, и оборванного гибелью
    /// процесса там нет, а его блоки у хаба остались.
    pub fn new(session: &str, process: Uuid, model: &str) -> Self {
        Self {
            session: session.to_owned(),
            blocks_namespace: Uuid::new_v5(
                &BLOCK_NAMESPACE,
                format!("{session}\0{process}").as_bytes(),
            ),
            model: model.to_owned(),
            mode: RunMode::Owner,
            command: None,
            message_index: 0,
            current: None,
            blocks: HashMap::new(),
            tools: HashMap::new(),
            tool_seq: 0,
            held: HeldTools::default(),
            noticed: HashSet::new(),
            pending_todos: HashMap::new(),
            todos_stopped: false,
            started_calls: HashSet::new(),
            violation: None,
            usage: BTreeMap::new(),
            last_error: None,
            last_stop: None,
            unknown: HashSet::new(),
            prompt_message_seen: false,
            steers: VecDeque::new(),
            error_category: None,
        }
    }

    /// Файл сессии этого процесса: перезапуск продолжает его же.
    pub fn session(&self) -> &str {
        &self.session
    }

    pub fn set_model(&mut self, model: &str) {
        self.model = model.to_owned();
    }

    pub fn set_mode(&mut self, mode: RunMode) {
        self.mode = mode;
    }

    /// Нарушение протокола гейта: вызов исполнился без уведомления.
    pub fn take_protocol_violation(&mut self) -> Option<&'static str> {
        self.violation.take()
    }

    /// Уведомление гейта: снять карточку вызова или оставить её ждать владельца.
    pub fn on_gate_notice(&mut self, notice: &super::gate::GateNotice) -> Vec<AdapterEvent> {
        let mut out = VecDeque::new();
        self.noticed.insert(notice.tool_call_id.clone());
        if let Some(tool) = self.tools.get_mut(&notice.tool_call_id) {
            // Карточка показывает окончательный вход: расширения могли изменить его
            // после `tool_execution_start`.
            tool.args = notice.input.clone();
        }
        match notice.decision {
            super::gate::GateDecision::Free => {
                self.held
                    .release(&notice.tool_call_id, Some("cli_policy"), &mut out);
            }
            super::gate::GateDecision::Deny => {
                if let Some(tool) = self.tools.get_mut(&notice.tool_call_id) {
                    tool.denied = true;
                }
                self.held.release(&notice.tool_call_id, None, &mut out);
            }
            // Вызов уже готов: ждёт решения владельца, а не генерации входа.
            super::gate::GateDecision::Ask => {
                self.held.release(&notice.tool_call_id, None, &mut out);
            }
        }
        out.into()
    }

    /// Проверенный список `todo_write`: запоминается до конца вызова и выходит
    /// одним `TodoUpdated` только после успешного завершения. У Pi нет
    /// подагентов, поэтому вложенный вызов codemode остаётся в основной дорожке.
    pub fn on_todo_notice(&mut self, notice: &super::gate::TodoNotice) {
        if self.todos_stopped {
            return;
        }
        self.pending_todos
            .insert(notice.tool_call_id.clone(), notice.items.clone());
    }

    /// Прерывание: списки, ещё не подтверждённые концом вызова, отбрасываются,
    /// а новые не принимаются до следующего хода. Уже вышедшие остаются.
    pub fn stop_todos(&mut self) {
        self.todos_stopped = true;
        self.pending_todos.clear();
    }

    /// Подтверждённый ответ владельца отличает отказ от ошибки исполнения.
    pub fn on_gate_decision(&mut self, decision: &super::gate::DecisionAck) {
        if !decision.allowed
            && let Some(tool) = self.tools.get_mut(&decision.tool_call_id)
        {
            tool.denied = true;
        }
    }

    /// Ввод принят: события блока приписываются этой команде.
    pub fn begin_run(&mut self, command: Uuid) {
        self.command = Some(command);
        self.error_category = None;
        self.prompt_message_seen = false;
        self.steers.clear();
        self.usage.clear();
        self.last_error = None;
        self.last_stop = None;
        self.held = HeldTools::default();
        self.blocks.clear();
        self.tools.clear();
        self.noticed.clear();
        self.pending_todos.clear();
        self.todos_stopped = false;
        self.started_calls.clear();
        self.violation = None;
        self.current = None;
    }

    /// Ввод не принят: ход не открывался, расход прошлых ходов не трогаем.
    pub fn abandon_run(&mut self) {
        self.command = None;
        self.error_category = None;
        self.prompt_message_seen = false;
        self.steers.clear();
        self.held = HeldTools::default();
        self.blocks.clear();
        self.tools.clear();
        self.noticed.clear();
        self.pending_todos.clear();
        self.todos_stopped = false;
        self.started_calls.clear();
        self.violation = None;
        self.current = None;
    }

    /// Вливание поставлено в очередь. Доказательство придёт пользовательским
    /// сообщением; порядок очереди — порядок постановки.
    pub fn steer_queued(&mut self, command: Uuid, text: &str) {
        self.steers.push_back(PendingSteer {
            command,
            text: text.to_owned(),
        });
    }

    /// Кадр вливания не принят: запись из очереди убирается без доказательства.
    pub fn steer_dropped(&mut self, command: Uuid) {
        self.steers.retain(|steer| steer.command != command);
    }

    /// `clear_queue` вернул тексты, которые Pi не доставит: убрать совпавшие
    /// записи. Возвращает число снятых из очереди, а не число возвращённых Pi.
    pub fn steer_cleared(&mut self, returned: &[String]) -> usize {
        let mut dropped = 0;
        for text in returned {
            if let Some(position) = self.steers.iter().position(|steer| steer.text == *text) {
                self.steers.remove(position);
                dropped += 1;
            }
        }
        dropped
    }

    /// Процесс больше не пришлёт доказательств: очередь вливаний забывается.
    pub fn drop_steers(&mut self) {
        self.steers.clear();
    }

    /// `handled`: команда расширения поглотила ввод, хода и `agent_settled` не будет.
    pub fn handled(&mut self, command: Uuid) -> Vec<AdapterEvent> {
        self.handled_with(command, RunEnd::Completed)
    }

    /// `handled` с явной ошибкой той же команды во время ожидания ввода:
    /// ход закрывается отказом, но текст ошибки наружу не идёт — он остаётся
    /// только в диагностике кадра, как у остальных `extension_error`.
    pub fn handled_failed(&mut self, command: Uuid) -> Vec<AdapterEvent> {
        self.handled_with(command, RunEnd::Failed)
    }

    fn handled_with(&mut self, command: Uuid, end: RunEnd) -> Vec<AdapterEvent> {
        self.command = Some(command);
        let mut out = VecDeque::new();
        self.finish_run(&mut out, end);
        out.into()
    }

    pub fn on_frame(&mut self, frame: &Value) -> Vec<AdapterEvent> {
        let mut out = VecDeque::new();
        let kind = frame.get("type").and_then(Value::as_str).unwrap_or("");
        match kind {
            DIAGNOSTIC_TYPE => {
                out.push_back(AdapterEvent::Diagnostic {
                    kind: "pi_rpc_diagnostic",
                    event_type: DIAGNOSTIC_TYPE.into(),
                    required: false,
                    field_names: Vec::new(),
                });
            }
            "message_start" => self.on_message_start(frame, &mut out),
            "message_update" => self.on_message_update(frame, &mut out),
            "message_end" => self.on_message_end(frame, &mut out),
            "tool_execution_start" => self.on_tool_start(frame, &mut out),
            "tool_execution_update" => self.on_tool_update(frame, &mut out),
            "tool_execution_end" => self.on_tool_end(frame, &mut out),
            "compaction_start" => self.on_compaction_start(frame, &mut out),
            "compaction_end" => self.on_compaction_end(frame, &mut out),
            "agent_settled" => self.on_settled(frame, &mut out),
            "auto_retry_start" => self.on_retry(frame, &mut out),
            "extension_error" => {
                out.push_back(self.diagnostic("extension_error", "extension_error", false, frame))
            }
            "extension_ui_request" => self.on_ui_request(frame, &mut out),
            other if KNOWN.contains(&other) => {}
            other => {
                if self.unknown.insert(other.to_owned()) {
                    out.push_back(self.diagnostic("unknown_event", other, false, frame));
                }
            }
        }
        out.into()
    }

    fn diagnostic(
        &self,
        kind: &'static str,
        event_type: &str,
        required: bool,
        frame: &Value,
    ) -> AdapterEvent {
        AdapterEvent::Diagnostic {
            kind,
            event_type: event_type.to_owned(),
            required,
            field_names: object_field_names(frame),
        }
    }

    fn on_message_start(&mut self, frame: &Value, out: &mut VecDeque<AdapterEvent>) {
        let role = frame
            .pointer("/message/role")
            .and_then(Value::as_str)
            .unwrap_or("");
        if role == "assistant" {
            self.current = Some(self.message_index);
            self.message_index += 1;
            return;
        }
        // Чужой старт обрывает привязку: запоздавшее приращение прежнего
        // ассистента не должно доказать текст основного ответа.
        self.current = None;
        if role != "user" {
            return;
        }
        // Первое пользовательское сообщение хода — собственный ввод. Всё
        // следующее в том же ходе — вливания на границах шагов.
        if !self.prompt_message_seen {
            self.prompt_message_seen = true;
            return;
        }
        let text = user_text(frame.get("message").unwrap_or(&Value::Null));
        let Some(front) = self.steers.front() else {
            return;
        };
        if front.text == text {
            let command = front.command;
            self.steers.pop_front();
            out.push_back(AdapterEvent::InputAccepted {
                command_id: command,
            });
        } else {
            // Не сдвигать очередь: иначе чужой текст доказал бы следующее вливание.
            out.push_back(self.diagnostic("steer_proof_mismatch", "message_start", false, frame));
        }
    }

    fn on_compaction_start(&mut self, frame: &Value, out: &mut VecDeque<AdapterEvent>) {
        let manual = frame.get("reason").and_then(Value::as_str) == Some("manual");
        out.push_back(AdapterEvent::Phase {
            phase: Phase::ContextMaintenance,
            tool_name: None,
            summary: None,
        });
        out.push_back(AdapterEvent::CompactionStarted { manual });
    }

    fn on_compaction_end(&mut self, frame: &Value, out: &mut VecDeque<AdapterEvent>) {
        let fact = compaction_end_fact(frame);
        out.push_back(AdapterEvent::Phase {
            phase: Phase::Generating,
            tool_name: None,
            summary: None,
        });
        out.push_back(AdapterEvent::CompactionFinished {
            manual: fact.manual,
            ok: fact.ok,
            pre_tokens: fact.pre_tokens,
            post_tokens: 0,
        });
    }

    fn block_id(&self, message: u64, kind: &str, index: u32) -> Uuid {
        Uuid::new_v5(
            &self.blocks_namespace,
            format!("{message}\0{kind}\0{index}").as_bytes(),
        )
    }

    fn emit(&mut self, out: &mut VecDeque<AdapterEvent>, event: AdapterEvent) {
        if let Some(event) = self.held.capture(event) {
            out.push_back(event);
        }
    }

    /// Команда открытого хода: запоздалое доказательство должно совпасть
    /// именно с ней, а не с каким-то прежним вводом этого процесса.
    pub fn command(&self) -> Option<Uuid> {
        self.command
    }

    fn started_event(
        &self,
        block_id: Uuid,
        kind: BlockKind,
        tool_name: Option<String>,
        parent: Option<Uuid>,
        main_assistant_text: bool,
    ) -> AdapterEvent {
        AdapterEvent::BlockStarted {
            main_assistant_text,
            block_id,
            kind,
            input_command_id: self.command(),
            parent,
            agent: AGENT.into(),
            model: self.model.clone(),
            tool_name,
            summary: None,
            approved_by: None,
        }
    }

    /// Начать блок, если его ещё нет. `None` — блок уже был.
    #[allow(clippy::too_many_arguments)]
    fn ensure_block(
        &mut self,
        message: u64,
        index: u32,
        kind_name: &str,
        kind: BlockKind,
        tool_name: Option<String>,
        call_id: Option<&str>,
        main_assistant_text: bool,
        out: &mut VecDeque<AdapterEvent>,
    ) -> Option<Uuid> {
        let key = (message, index);
        if self.blocks.contains_key(&key) {
            return None;
        }
        let id = self.block_id(message, kind_name, index);
        self.blocks.insert(
            key,
            BlockState {
                id,
                text: String::new(),
                finished: false,
                trusted: main_assistant_text,
            },
        );
        if kind == BlockKind::ToolCall
            && let Some(call_id) = call_id
        {
            // Тот же id у вызова, который не исполнился (сообщение оборвалось, и
            // провайдер повторил его): прежняя карточка закрывается здесь, иначе
            // уведомление гейта и запуск достались бы ей, а не новой.
            if let Some(stale) = self.tools.remove(call_id) {
                self.held.release(call_id, None, out);
                self.close_unfinished(stale, out);
            }
            self.tools.insert(
                call_id.to_owned(),
                ToolState {
                    call_block: id,
                    name: tool_name.clone().unwrap_or_default(),
                    args: Value::Null,
                    result_block: None,
                    result_text: String::new(),
                    gated: self.mode.is_gated(),
                    denied: false,
                    start_seq: None,
                },
            );
            self.held.hold(
                call_id.to_owned(),
                id,
                self.started_event(id, kind, tool_name, None, false),
            );
            return Some(id);
        }
        out.push_back(self.started_event(id, kind, tool_name, None, main_assistant_text));
        Some(id)
    }

    fn on_message_update(&mut self, frame: &Value, out: &mut VecDeque<AdapterEvent>) {
        let Some(message) = self.current else {
            return;
        };
        let Some(event) = frame.get("assistantMessageEvent") else {
            return;
        };
        let kind = event.get("type").and_then(Value::as_str).unwrap_or("");
        // Номер части обязателен для конца размышления: без него нельзя доказать,
        // что кадр относится к блоку размышления, а не к тексту или вызову по тому
        // же индексу. Такой кадр не создаёт и не закрывает ничего — ждём message_end.
        let content_index = event
            .get("contentIndex")
            .and_then(Value::as_u64)
            .and_then(|index| u32::try_from(index).ok());
        let index = match content_index {
            Some(index) => index,
            None if kind == "thinking_end" => return,
            None => 0,
        };
        let (kind_name, block_kind) = match kind {
            "text_start" | "text_delta" | "text_end" => ("text", BlockKind::Text),
            "thinking_start" | "thinking_delta" | "thinking_end" => {
                ("reasoning", BlockKind::Reasoning)
            }
            "toolcall_start" | "toolcall_delta" | "toolcall_end" => {
                ("toolcall", BlockKind::ToolCall)
            }
            _ => return,
        };
        if !kind.ends_with("_start") && !kind.ends_with("_delta") && !kind.ends_with("_end") {
            return;
        }
        let tool_name = event
            .get("toolName")
            .and_then(Value::as_str)
            .map(str::to_owned);
        let call_id = event.get("id").and_then(Value::as_str).map(str::to_owned);
        // Привязка к текущему сообщению ассистента доказана выше; текстом ответа
        // считается только текстовая часть с доказанным номером, не размышление
        // и не вызов. Кадр без номера остаётся обычным Markdown.
        let main_assistant_text = content_index.is_some() && block_kind == BlockKind::Text;
        if kind.ends_with("_start") {
            self.ensure_block(
                message,
                index,
                kind_name,
                block_kind,
                tool_name,
                call_id.as_deref(),
                main_assistant_text,
                out,
            );
            return;
        }
        let id = self.block_id(message, kind_name, index);
        if !self.blocks.contains_key(&(message, index)) {
            self.ensure_block(
                message,
                index,
                kind_name,
                block_kind,
                tool_name.clone(),
                call_id.as_deref(),
                main_assistant_text,
                out,
            );
        }
        match kind {
            "text_delta" | "thinking_delta" | "toolcall_delta" => {
                let delta = event
                    .get("delta")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned();
                let Some(block) = self.blocks.get_mut(&(message, index)) else {
                    return;
                };
                // Номер части общий для видов: приращение чужого вида не имеет
                // права дописывать текст доказанного блока. Кадр без номера не
                // правит уже доказанный текст по умолчанию нулевого индекса.
                if block.id != id || block.finished || (content_index.is_none() && block.trusted) {
                    return;
                }
                block.text.push_str(&delta);
                if !delta.is_empty() {
                    self.emit(
                        out,
                        AdapterEvent::BlockDelta {
                            block_id: id,
                            append: delta,
                        },
                    );
                }
            }
            "thinking_end" => {
                let Some(content) = event.get("content").and_then(Value::as_str) else {
                    return;
                };
                if self.reasoning_end_is_complete(message, index, content) {
                    self.finish_text_block(message, index, content, true, out);
                }
            }
            "toolcall_end" => {
                if let Some(call) = event.get("toolCall") {
                    self.remember_tool_call(call);
                }
            }
            _ => {}
        }
    }

    /// `thinking_end.content` — авторитетный видимый текст блока (так его называет
    /// контракт Pi): он может отличаться от дельт хвостовыми разделителями частей
    /// сводки. Ключ блоков — только сообщение и номер, поэтому сначала доказываем,
    /// что по этому номеру лежит именно размышление. Пустой, обрезанный или чужой
    /// кадр не закрываем: `message_end` ещё может принести полный текст, и неполный
    /// не должен заменить его навсегда.
    fn reasoning_end_is_complete(&self, message: u64, index: u32, content: &str) -> bool {
        let Some(block) = self.blocks.get(&(message, index)) else {
            return false;
        };
        if block.id != self.block_id(message, "reasoning", index) || content.trim().is_empty() {
            return false;
        }
        !block
            .text
            .strip_prefix(content)
            .is_some_and(|rest| !rest.trim().is_empty())
    }

    fn remember_tool_call(&mut self, call: &Value) {
        let Some(id) = call.get("id").and_then(Value::as_str) else {
            return;
        };
        let args = call.get("arguments").cloned().unwrap_or(Value::Null);
        if let Some(tool) = self.tools.get_mut(id) {
            tool.args = args;
            if let Some(name) = call.get("name").and_then(Value::as_str) {
                tool.name = name.to_owned();
            }
        }
    }

    fn on_message_end(&mut self, frame: &Value, out: &mut VecDeque<AdapterEvent>) {
        let Some(message) = frame.get("message") else {
            return;
        };
        let role = message.get("role").and_then(Value::as_str).unwrap_or("");
        if role != "assistant" {
            self.current = None;
            return;
        }
        // Без `message_start` номер выделяется заново, а не берётся у прежнего
        // сообщения: такой текст не доказан, остаётся обычным Markdown и не
        // закрывает уже открытый доверенный блок.
        let bound = self.current.is_some();
        let index = match self.current.take() {
            Some(index) => index,
            None => {
                let index = self.message_index;
                self.message_index += 1;
                index
            }
        };
        if let Some(usage) = message.get("usage") {
            let model = format!(
                "{}/{}",
                message
                    .get("provider")
                    .and_then(Value::as_str)
                    .unwrap_or("unknown"),
                message
                    .get("model")
                    .and_then(Value::as_str)
                    .unwrap_or("unknown"),
            );
            self.usage.entry(model).or_default().add_usage(usage);
        }
        let stop = message
            .get("stopReason")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        self.last_stop = Some(stop.clone());
        if stop == "error" {
            self.last_error = Some(
                message
                    .get("errorMessage")
                    .and_then(Value::as_str)
                    .unwrap_or("unknown error")
                    .to_owned(),
            );
        }
        let content = message
            .get("content")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let mut seen = HashSet::new();
        for (position, part) in content.iter().enumerate() {
            let position = u32::try_from(position).unwrap_or(u32::MAX);
            // Картинка ассистента сама по себе: ей нужен блок, к которому
            // сопровождение привяжет загруженное вложение.
            if part.get("type").and_then(Value::as_str) == Some("image") {
                self.ensure_block(
                    index,
                    position,
                    "image",
                    BlockKind::Text,
                    None,
                    None,
                    false,
                    out,
                );
                if let Some(data) = part.get("data").and_then(Value::as_str) {
                    out.push_back(AdapterEvent::Media {
                        block_id: self.block_id(index, "image", position),
                        source: MediaSource::Base64(data.to_owned()),
                    });
                }
                continue;
            }
            let (kind_name, block_kind, final_text) =
                match part.get("type").and_then(Value::as_str).unwrap_or("") {
                    "text" => (
                        "text",
                        BlockKind::Text,
                        part.get("text").and_then(Value::as_str),
                    ),
                    "thinking" => (
                        "reasoning",
                        BlockKind::Reasoning,
                        part.get("thinking").and_then(Value::as_str),
                    ),
                    "toolCall" => ("toolcall", BlockKind::ToolCall, None),
                    _ => continue,
                };
            seen.insert((index, position));
            let reasoning = block_kind == BlockKind::Reasoning;
            let main_assistant_text = bound && block_kind == BlockKind::Text;
            let tool_name = if block_kind == BlockKind::ToolCall {
                part.get("name").and_then(Value::as_str).map(str::to_owned)
            } else {
                None
            };
            self.ensure_block(
                index,
                position,
                kind_name,
                block_kind,
                tool_name,
                part.get("id").and_then(Value::as_str),
                main_assistant_text,
                out,
            );
            if let Some(call) =
                (part.get("type").and_then(Value::as_str) == Some("toolCall")).then_some(part)
            {
                self.remember_tool_call(call);
            }
            let Some(final_text) = final_text else {
                continue;
            };
            self.finish_text_block(index, position, final_text, reasoning, out);
        }
        // Части, которых не было в живых дельтах, закрываем накопленным текстом.
        let leftovers: Vec<(u64, u32)> = self
            .blocks
            .keys()
            .filter(|key| key.0 == index && !seen.contains(*key))
            .copied()
            .collect();
        for key in leftovers {
            if let Some(block) = self.blocks.get_mut(&key)
                && !block.finished
            {
                finish_block(block.id, block.text.clone(), None, out);
                block.finished = true;
            }
        }
    }

    fn finish_text_block(
        &mut self,
        message: u64,
        index: u32,
        final_text: &str,
        reasoning: bool,
        out: &mut VecDeque<AdapterEvent>,
    ) {
        let kind_name = if reasoning { "reasoning" } else { "text" };
        let expected = self.block_id(message, kind_name, index);
        let Some(block) = self.blocks.get_mut(&(message, index)) else {
            return;
        };
        if block.id != expected || block.finished {
            return;
        }
        let id = block.id;
        let seen = block.text.clone();
        block.finished = true;
        if seen != final_text {
            if let Some(rest) = final_text.strip_prefix(&seen)
                && !rest.is_empty()
            {
                let append = rest.to_owned();
                self.emit(
                    out,
                    AdapterEvent::BlockDelta {
                        block_id: id,
                        append,
                    },
                );
            } else if !seen.is_empty()
                && !(reasoning
                    && seen
                        .strip_prefix(final_text)
                        .is_some_and(|rest| rest.trim().is_empty()))
            {
                // У размышления только хвостовые разделители частей сводки — не
                // расхождение: итог кадра конца авторитетнее накопленных дельт.
                // Для обычного текста это по-прежнему расхождение.
                out.push_back(self.diagnostic(
                    "final_mismatch",
                    "message_end",
                    false,
                    &Value::Null,
                ));
            }
        }
        let text = final_text.to_owned();
        self.emit(
            out,
            AdapterEvent::BlockFinal {
                block_id: id,
                text,
                summary: None,
            },
        );
    }

    fn on_tool_start(&mut self, frame: &Value, out: &mut VecDeque<AdapterEvent>) {
        let Some(id) = frame.get("toolCallId").and_then(Value::as_str) else {
            return;
        };
        // Повтор id не наследует уведомление прошлого запуска.
        self.pending_todos.remove(id);
        let name = frame
            .get("toolName")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        if !self.started_calls.insert(id.to_owned()) {
            if self.violation.is_none() {
                self.violation = Some("tool_call_id_reused");
            }
            out.push_back(self.diagnostic(
                "tool_call_id_reused",
                "tool_execution_start",
                false,
                frame,
            ));
            return;
        }
        let args = frame.get("args").cloned().unwrap_or(Value::Null);
        let start_seq = self.tool_seq;
        self.tool_seq += 1;
        match self.tools.get_mut(id) {
            Some(tool) => {
                tool.args = args;
                if !name.is_empty() {
                    tool.name = name;
                }
            }
            None => {
                // Номер запуска различает повторы: id вложенного вызова Pi строит
                // из id родителя, а тот провайдер может повторить.
                let block = Uuid::new_v5(
                    &self.blocks_namespace,
                    format!("tool\0{start_seq}\0{id}").as_bytes(),
                );
                // Вложенный вызов codemode приходит без `toolcall_end`: родитель
                // известен только по `parentToolCallId`.
                let parent = frame
                    .get("parentToolCallId")
                    .and_then(Value::as_str)
                    .and_then(|parent| self.tools.get(parent))
                    .map(|tool| tool.call_block);
                let gated = self.mode.is_gated();
                self.tools.insert(
                    id.to_owned(),
                    ToolState {
                        call_block: block,
                        name: name.clone(),
                        args,
                        result_block: None,
                        result_text: String::new(),
                        gated,
                        denied: false,
                        start_seq: None,
                    },
                );
                self.held.hold(
                    id.to_owned(),
                    block,
                    self.started_event(block, BlockKind::ToolCall, Some(name), parent, false),
                );
            }
        };
        if let Some(tool) = self.tools.get_mut(id) {
            tool.start_seq = Some(start_seq);
        }
        if !self.mode.is_gated() {
            self.held.release(id, Some("cli_policy"), out);
        }
        out.push_back(AdapterEvent::Phase {
            phase: Phase::RunningTool,
            tool_name: Some(
                self.tools
                    .get(id)
                    .map(|tool| tool.name.clone())
                    .unwrap_or_default(),
            ),
            summary: None,
        });
    }

    fn content_text(content: &Value) -> String {
        content
            .get("content")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter(|part| part.get("type").and_then(Value::as_str) == Some("text"))
            .filter_map(|part| part.get("text").and_then(Value::as_str))
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn content_images(content: &Value) -> Vec<String> {
        content
            .get("content")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter(|part| part.get("type").and_then(Value::as_str) == Some("image"))
            .filter_map(|part| part.get("data").and_then(Value::as_str))
            .map(str::to_owned)
            .collect()
    }

    fn result_block(&mut self, tool: &mut ToolState, out: &mut VecDeque<AdapterEvent>) -> Uuid {
        if let Some(block) = tool.result_block {
            return block;
        }
        // Из блока вызова, а не из id вызова: блок вызова уже уникален.
        let block = Uuid::new_v5(
            &self.blocks_namespace,
            format!("tool_result\0{}", tool.call_block).as_bytes(),
        );
        tool.result_block = Some(block);
        let parent = tool.call_block;
        let command = self.command();
        let model = self.model.clone();
        out.push_back(AdapterEvent::BlockStarted {
            main_assistant_text: false,
            block_id: block,
            kind: BlockKind::ToolResult,
            input_command_id: command,
            parent: Some(parent),
            agent: AGENT.into(),
            model,
            tool_name: None,
            summary: None,
            approved_by: None,
        });
        block
    }

    fn on_tool_update(&mut self, frame: &Value, out: &mut VecDeque<AdapterEvent>) {
        let Some(id) = frame
            .get("toolCallId")
            .and_then(Value::as_str)
            .map(str::to_owned)
        else {
            return;
        };
        let Some(partial) = frame.get("partialResult") else {
            return;
        };
        let Some(mut tool) = self.tools.remove(&id) else {
            return;
        };
        let block = self.result_block(&mut tool, out);
        let text = Self::content_text(partial);
        if let Some(rest) = text.strip_prefix(&tool.result_text)
            && !rest.is_empty()
        {
            out.push_back(AdapterEvent::BlockDelta {
                block_id: block,
                append: rest.to_owned(),
            });
            tool.result_text = text;
        }
        for encoded in Self::content_images(partial) {
            out.push_back(AdapterEvent::Media {
                block_id: block,
                source: MediaSource::Base64(encoded),
            });
        }
        self.tools.insert(id, tool);
    }

    fn on_tool_end(&mut self, frame: &Value, out: &mut VecDeque<AdapterEvent>) {
        let Some(id) = frame
            .get("toolCallId")
            .and_then(Value::as_str)
            .map(str::to_owned)
        else {
            return;
        };
        // Список забираем и без известного вызова: иначе он всплыл бы у чужого.
        let todo = self.pending_todos.remove(&id);
        let Some(mut tool) = self.tools.remove(&id) else {
            return;
        };
        // Карточка, которую гейт не снял (вызов закрыт раньше или уведомления не
        // было), выходит без пометки разрешения.
        self.held.release(&id, None, out);
        self.started_calls.remove(&id);
        let noticed = self.noticed.remove(&id);
        let executed = frame.get("durationMs").is_some();
        if tool.gated && executed && !noticed {
            if self.violation.is_none() {
                self.violation = Some("gate_notice_missing");
            }
            out.push_back(self.diagnostic(
                "gate_notice_missing",
                "tool_execution_end",
                false,
                frame,
            ));
        }
        let result = frame.get("result").cloned().unwrap_or(Value::Null);
        let text = Self::content_text(&result);
        let block = self.result_block(&mut tool, out);
        if let Some(rest) = text.strip_prefix(&tool.result_text)
            && !rest.is_empty()
        {
            out.push_back(AdapterEvent::BlockDelta {
                block_id: block,
                append: rest.to_owned(),
            });
        }
        for encoded in Self::content_images(&result) {
            out.push_back(AdapterEvent::Media {
                block_id: block,
                source: MediaSource::Base64(encoded),
            });
        }
        let failed = frame.get("isError").and_then(Value::as_bool) == Some(true);
        let status = if failed && tool.denied {
            "declined".to_owned()
        } else if failed {
            "failed".to_owned()
        } else {
            match result
                .get("structuredContent")
                .and_then(|value| value.get("exit_code").or_else(|| value.get("exitCode")))
                .and_then(Value::as_i64)
            {
                Some(code) => format!("exit {code}"),
                None => "completed".to_owned(),
            }
        };
        // Общая лента узнаёт ошибку по сводке результата `error`, а отказ —
        // по статусу `declined` в сводке вызова, как у остальных адаптеров.
        let result_status = if failed {
            "error".to_owned()
        } else {
            status.clone()
        };
        finish_block(block, text, Some(result_status), out);
        let call_text = if tool.args.is_null() {
            String::new()
        } else {
            tool.args.to_string()
        };
        let summary = if tool.name.is_empty() {
            status
        } else {
            format!("{}, {status}", tool.name)
        };
        let key = self
            .blocks
            .iter()
            .find(|(_, block)| block.id == tool.call_block)
            .map(|(key, _)| *key);
        if let Some(key) = key
            && let Some(block) = self.blocks.get_mut(&key)
        {
            block.finished = true;
        }
        finish_block(tool.call_block, call_text, Some(summary), out);
        // Полный список выходит один раз и только у успешного `todo_write`:
        // упавший, прерванный или неполный вызов прежний список не трогает.
        if let Some(items) = todo {
            let frame_name = frame.get("toolName").and_then(Value::as_str);
            let identity = tool.name == super::gate::TODO_TOOL
                && frame_name.is_none_or(|name| name == super::gate::TODO_TOOL);
            if !failed && executed && !tool.denied && identity && !self.todos_stopped {
                out.push_back(AdapterEvent::TodoUpdated { lane: None, items });
            }
        }
        let parent = frame.get("parentToolCallId").and_then(Value::as_str);
        out.push_back(self.phase_after_tool_end(parent));
    }

    /// Фаза после закрытия вызова. Пока исполняется другой вызов, шапка
    /// показывает его, а не генерацию: вложенный вызов codemode закрывается
    /// раньше своего скрипта. Родитель закрытого вызова важнее прочих, иначе
    /// берём самый поздно начатый из ещё исполняемых.
    fn phase_after_tool_end(&self, parent: Option<&str>) -> AdapterEvent {
        let running = parent
            .and_then(|id| self.tools.get(id))
            .filter(|tool| tool.start_seq.is_some())
            .or_else(|| {
                self.tools
                    .values()
                    .filter_map(|tool| tool.start_seq.map(|seq| (seq, tool)))
                    .max_by_key(|(seq, _)| *seq)
                    .map(|(_, tool)| tool)
            });
        match running {
            Some(tool) => AdapterEvent::Phase {
                phase: Phase::RunningTool,
                tool_name: Some(tool.name.clone()),
                summary: None,
            },
            None => AdapterEvent::Phase {
                phase: Phase::Generating,
                tool_name: None,
                summary: None,
            },
        }
    }

    /// Категория терминального отказа Pi по `errorMessage`: только она решает о конце
    /// хода, ранний повтор ничего не добавляет. Переполнение и квота известны
    /// классификатору; HTTP-статус берётся первым отдельным трёхзначным числом и решает
    /// сам (`400` — не временный отказ, сколько бы цифр ни стояло дальше); без статуса
    /// остаются слова, которые Pi пишет в сообщении.
    fn terminal_category(message: &str) -> Option<&'static str> {
        match failure::classify(message) {
            Some(ProviderFailure::Limit) => return Some("rate_limit"),
            Some(ProviderFailure::Context) => return Some("max_output_tokens"),
            None => {}
        }
        if let Some(status) = http_status(message) {
            return retry::category_for_status(status);
        }
        let text = message.to_lowercase();
        if [
            "authentication",
            "unauthorized",
            "invalid api key",
            "invalid_api_key",
            "not logged in",
            "please log in",
            "run /login",
        ]
        .iter()
        .any(|phrase| text.contains(phrase))
        {
            return Some("authentication_failed");
        }
        if text.contains("overloaded") {
            return Some("overloaded");
        }
        if [
            "internal server error",
            "server error",
            "service unavailable",
            "bad gateway",
            "gateway timeout",
        ]
        .iter()
        .any(|phrase| text.contains(phrase))
        {
            return Some("server_error");
        }
        None
    }

    fn on_retry(&mut self, frame: &Value, out: &mut VecDeque<AdapterEvent>) {
        let count = |key: &str| {
            frame
                .get(key)
                .and_then(Value::as_u64)
                .map_or(0, |value| value.min(u64::from(u32::MAX)) as u32)
        };
        let category = retry::category(frame.get("errorMessage").and_then(Value::as_str));
        let info = RetryInfo {
            attempt: count("attempt"),
            max_retries: count("maxAttempts"),
            delay_ms: frame.get("delayMs").and_then(Value::as_u64).unwrap_or(0),
            http_status: 0,
            category: category.into(),
            no_response_waited_ms: 0,
        };
        out.push_back(AdapterEvent::Retry { info });
    }

    fn on_ui_request(&mut self, frame: &Value, out: &mut VecDeque<AdapterEvent>) {
        let method = frame.get("method").and_then(Value::as_str).unwrap_or("");
        if method != "notify" {
            return;
        }
        let level = frame
            .get("notifyType")
            .and_then(Value::as_str)
            .unwrap_or("");
        if !matches!(level, "warning" | "error") {
            return;
        }
        let text = frame
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        if text.is_empty() {
            return;
        }
        self.warning(text, out);
    }

    fn warning(&mut self, text: String, out: &mut VecDeque<AdapterEvent>) {
        self.notice(BlockKind::Warning, text, out);
    }

    fn notice(&mut self, kind: BlockKind, text: String, out: &mut VecDeque<AdapterEvent>) {
        let id = Uuid::now_v7();
        out.push_back(self.started_event(id, kind, None, None, false));
        out.push_back(AdapterEvent::BlockFinal {
            block_id: id,
            text,
            summary: None,
        });
    }

    fn on_settled(&mut self, frame: &Value, out: &mut VecDeque<AdapterEvent>) {
        let aborted = frame.get("aborted").and_then(Value::as_bool) == Some(true)
            || self.last_stop.as_deref() == Some("aborted");
        let end = if aborted {
            RunEnd::Interrupted
        } else if self.last_stop.as_deref() == Some("error") {
            RunEnd::Failed
        } else {
            RunEnd::Completed
        };
        if end == RunEnd::Failed {
            let message = self
                .last_error
                .clone()
                .unwrap_or_else(|| "unknown error".to_owned());
            // Категорию даёт только терминальное сообщение: квота, контекст или
            // нераспознанный отказ не наследуют категорию раннего повтора 529.
            self.error_category = Self::terminal_category(&message);
            // Признак лимита или контекста нужен хабу до конца хода: по нему он
            // ставит очередь на паузу и показывает существующие карточки.
            match failure::classify(&message) {
                Some(ProviderFailure::Limit) => {
                    out.push_back(AdapterEvent::Limit(LimitFact::Reached {
                        window: failure::limit_window(&message),
                        resets_at_ms: None,
                    }));
                    out.push_back(AdapterEvent::Diagnostic {
                        kind: "provider_failure",
                        event_type: "limit".into(),
                        required: false,
                        field_names: Vec::new(),
                    });
                }
                Some(ProviderFailure::Context) => {
                    out.push_back(AdapterEvent::ContextExhausted);
                    out.push_back(AdapterEvent::Diagnostic {
                        kind: "provider_failure",
                        event_type: "context".into(),
                        required: false,
                        field_names: Vec::new(),
                    });
                }
                None => {}
            }
            let mut text = format!("Ошибка Pi: {message}");
            text.truncate(text.floor_char_boundary(ERROR_TEXT_BYTES));
            // Терминальный отказ — блок ошибки, а не уведомление: хаб берёт из него
            // подпись отказа. Уведомления Pi остаются предупреждениями.
            self.notice(BlockKind::Error, text, out);
        }
        self.finish_run(out, end);
    }

    /// Вызов, который уже не получит `tool_execution_end`: закрыть его блоки.
    fn close_unfinished(&mut self, mut tool: ToolState, out: &mut VecDeque<AdapterEvent>) {
        let block = self.result_block(&mut tool, out);
        finish_block(
            block,
            tool.result_text.clone(),
            Some("interrupted".into()),
            out,
        );
        let text = if tool.args.is_null() {
            String::new()
        } else {
            tool.args.to_string()
        };
        let finished = self
            .blocks
            .values()
            .any(|block| block.id == tool.call_block && block.finished);
        if !finished {
            finish_block(tool.call_block, text, Some("interrupted".into()), out);
        }
    }

    fn finish_run(&mut self, out: &mut VecDeque<AdapterEvent>, end: RunEnd) {
        self.held.release_all(out);
        let tools: Vec<ToolState> = self.tools.drain().map(|(_, tool)| tool).collect();
        for tool in tools {
            self.close_unfinished(tool, out);
        }
        let usage = self.take_usage();
        let command = self.command.take().unwrap_or_else(Uuid::nil);
        let error_category = if end == RunEnd::Failed {
            self.error_category.take()
        } else {
            self.error_category = None;
            None
        };
        out.push_back(AdapterEvent::RunFinished {
            input_command_id: command,
            usage,
            context_tokens: 0,
            context_window_tokens: 0,
            end,
            error_category,
        });
        self.current = None;
        self.blocks.clear();
        self.noticed.clear();
        self.pending_todos.clear();
        // Ход кончился: запоздавшее уведомление этого хода уже не применится.
        self.todos_stopped = true;
        self.started_calls.clear();
        self.steers.clear();
        self.prompt_message_seen = false;
        self.last_error = None;
        self.last_stop = None;
    }

    fn take_usage(&mut self) -> Vec<ModelUsage> {
        std::mem::take(&mut self.usage)
            .into_iter()
            .map(|(model, tally)| ModelUsage {
                model,
                agent: AGENT.into(),
                input_tokens: tally.input,
                output_tokens: tally.output,
                cache_read_tokens: tally.cache_read,
                cache_write_tokens: tally.cache_write,
                cost_micro_usd: tally.cost_micro_usd,
                cost_partial: tally.cost_micro_usd.is_some() && tally.unpriced_steps > 0,
            })
            .collect()
    }
}

/// Текст пользовательского сообщения: строка или блоки `text` через перевод строки.
fn user_text(message: &Value) -> String {
    match message.get("content") {
        Some(Value::String(text)) => text.clone(),
        Some(Value::Array(parts)) => parts
            .iter()
            .filter(|part| part.get("type").and_then(Value::as_str) == Some("text"))
            .filter_map(|part| part.get("text").and_then(Value::as_str))
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

/// Финал крупнее порога хаб собирает только из дельт: без них блок останется пустым.
fn finish_block(
    block_id: Uuid,
    text: String,
    summary: Option<String>,
    out: &mut VecDeque<AdapterEvent>,
) {
    if text.len() > BLOCK_FINAL_INLINE_MAX_BYTES {
        out.push_back(AdapterEvent::BlockDelta {
            block_id,
            append: text.clone(),
        });
    }
    out.push_back(AdapterEvent::BlockFinal {
        block_id,
        text,
        summary,
    });
}

/// Путь записи этапа 0: её проигрывают тесты и двойник `fake-pi`.
pub fn evidence_path(name: &str) -> std::path::PathBuf {
    std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../docs/stage0/evidence/pi")
        .join(format!("{name}.jsonl"))
}

/// Кадры фикстуры без строк ввода (`> `): только то, что Pi писал в stdout.
pub fn fixture_frames(name: &str) -> Vec<Value> {
    let path = evidence_path(name);
    let text = std::fs::read_to_string(path).expect("evidence file");
    text.lines()
        .filter(|line| !line.starts_with("> "))
        .filter_map(|line| serde_json::from_str(line).ok())
        .collect()
}

/// Заголовок сессии из фикстуры: нужен тестам продолжения.
pub fn session_header(id: &str) -> Value {
    json!({
        "type": "session",
        "version": 3,
        "id": id,
        "timestamp": "2026-12-02T05:47:05.674Z",
        "cwd": "/srv/pi-test/project",
    })
}
