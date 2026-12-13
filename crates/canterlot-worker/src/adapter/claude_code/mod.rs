pub mod broker;
pub mod catalog;
pub mod input;
pub mod limits;
pub mod mcp;
pub mod media;
pub mod parser;
pub mod process;
pub mod version;

use self::{
    broker::{Broker, BrokerEvent},
    input::{InputQueue, LaunchSettings, Next},
    limits::LimitTracker,
    media::ImageWatch,
    parser::{Parsed, Parser},
    process::{CliProcess, LaunchSpec, SessionArg, StdoutLine},
};
use crate::{
    adapter::*,
    config::ClaudeCodeConfig,
    containment::{Containment, Member},
};
use canterlot_proto::{
    goals::GoalAction,
    requests::{DecisionPayload, PermissionBehavior},
    worker::v1::{LimitObservation, LimitsSnapshot},
};
use serde_json::Value;
use std::{
    collections::{HashMap, HashSet, VecDeque},
    path::PathBuf,
    time::Duration,
};
use tokio::time::{Instant, timeout, timeout_at};
use uuid::Uuid;

/// Причина отказа по влитому сообщению, которое CLI снял с очереди до исполнения.
const STEER_CANCELLED: &str = "cli_cancelled";

/// Отказ вызову `approve`, чью карточку закрыло прерывание с неизвестным исходом.
const INTERRUPT_REFUSAL: &str = "The turn is being interrupted";

/// Отказ модели на `ExitPlanMode` в сессии `read_only`.
pub const READ_ONLY_EXIT_PLAN: &str = "This session is read-only by design and cannot leave plan mode. \
    Do not call ExitPlanMode; finish by writing your final answer as plain text.";

/// Сколько кнопочное сжатие ждёт `compact_boundary`, прежде чем признать отказ.
const COMPACT_TIMEOUT: Duration = Duration::from_secs(300);

/// Отказ провайдера по аккаунту или оплате. Вход тут в порядке, поэтому это не `auth_required`:
/// отключённую организацию CLI называет `unknown` со статусом 400, а подписку — `oauth_org_not_allowed`.
fn provider_refusal(kind: &str, text: &str) -> Option<&'static str> {
    let lower = text.to_lowercase();
    if kind == "account_on_hold"
        || lower.contains("organization has been disabled")
        || lower.contains("account has been disabled")
    {
        return Some("provider_account_disabled");
    }
    if matches!(kind, "oauth_org_not_allowed" | "billing_error")
        || lower.contains("payment is past due")
        || lower.contains("credit balance is too low")
    {
        return Some("provider_billing");
    }
    None
}

pub struct ClaudeCodeAdapter {
    cfg: ClaudeCodeConfig,
    exec_dir: PathBuf,
    deadline: Duration,
    /// Срок до первого `system/init`: CLI шлёт его после первого ввода и после подключения серверов MCP.
    ready_deadline: Duration,
    /// Первый срок пробы `--version`; повтор идёт с удвоенным сроком.
    cli_version_probe: Duration,
    /// Общий на процессы файл успешных проб: переживает смену сопровождения.
    cli_version_cache: Option<PathBuf>,
    stop_grace: Duration,
    cli: Option<CliProcess>,
    broker: Option<Broker>,
    parser: Parser,
    queue: Option<InputQueue>,
    images: ImageWatch,
    limits: LimitTracker,
    events: VecDeque<AdapterEvent>,
    native_id: String,
    permission_mode: String,
    workdir: PathBuf,
    instructions: InstructionSpec,
    approved: HashSet<String>,
    tools: HashMap<Uuid, AdapterEvent>,
    tool_ids: HashMap<String, Uuid>,
    tool_finals: HashMap<Uuid, AdapterEvent>,
    /// Модель главного агента, чей корневой блок уже отдан в события: буферизованный
    /// вызов другой модели ещё не объявил её хабу.
    progress_announced_model: Option<String>,
    /// Первый буферизованный корневой вызов новой модели: (блок, модель). Его сброс
    /// или первый фактический корневой блок той же модели освобождает замер.
    progress_candidate: Option<(Uuid, String)>,
    /// Удержанный замер той же модели: (блок-якорь, модель, токены).
    progress_pending: Option<(Uuid, String, u64)>,
    requests: HashMap<String, (String, Value)>,
    limits_calls: HashMap<Uuid, String>,
    /// Вводы, о которых `transmit` вернул `Undetermined` или `steer` вернул
    /// `Transmitting`: их позднее доказательство уходит событием `InputAccepted`.
    unconfirmed: HashSet<Uuid>,
    initialized: bool,
    /// Текущий процесс CLI уже прислал `system/init`; каждый запуск начинает с `false`.
    cli_ready: bool,
    /// Запуск с `--resume`: беседа записана, хотя этот CLI ещё ни разу не ответил.
    resumed: bool,
    /// Родитель свежего форка: до первого `system/init` перезапуск повторяет форк.
    fork_parent: Option<String>,
    /// Точка разреза нативной ветки: та же на всех перезапусках до первого ввода.
    fork_cut: Option<String>,
    /// Рецепт форка израсходован: ввод исполнения мог уйти ребёнку, перезапуск
    /// продолжает его родную сессию. Ставится по журналу сопровождения и приёмом.
    recipe_spent: bool,
    /// Хаб согласовал нативный форк: только тогда собираем точки разреза.
    fork_at: bool,
    /// Рабочий каталог источника ветки: там лежит запись для форка.
    source_workdir: Option<PathBuf>,
    /// Точки разреза принятых вводов: `parentUuid` записи сообщения в родной сессии.
    cuts: HashMap<Uuid, String>,
    /// Строки stdout, дочитанные во время остановки CLI: разбор ждёт конца дочитывания.
    drained: Vec<String>,
    eof: bool,
    exited: bool,
    start_attempted: bool,
    isolate_mcp: bool,
    /// Флаг подсказок для этого и всех перезапусков CLI исполнения.
    prompt_suggestions: bool,
    /// Выключение встроенной автопамяти для этого и всех перезапусков CLI исполнения.
    disable_auto_memory: bool,
    /// Подсказка DIL положена этому разговору (обычный разговор владельца).
    dil_hint: bool,
    /// `[execution].delegate_mcp_servers`: серверы владельца, разрешённые делегату.
    delegate_mcp: Vec<String>,
    /// Разрешённые серверы, которые попали в `mcp.json` этого исполнения.
    delegate_mcp_written: Vec<String>,
    /// `system/init` делегата назвал чужой сервер MCP: CLI убит, кадры больше не разбираются.
    isolation_broken: bool,
    relay_executable: Option<PathBuf>,
    /// Смена, для которой нужен перезапуск CLI, ждёт конца фоновой работы: перезапуск убил бы её.
    deferred: Option<SettingsChange>,
    /// `DeferredRestartDue` уже отдан; сбрасывается новым кадром CLI.
    deferred_due: bool,
    background_changed: Option<Instant>,
    /// Кнопка «Сжать контекст» отправила `/compact` и ждёт `compact_boundary`.
    compact_pending: Option<(Uuid, Instant)>,
    /// Граница сжатия прошла, служебный итог ещё нет: команда закрывается им, а не границей.
    compact_result_due: bool,
    compact_timeout: Duration,
}

impl ClaudeCodeAdapter {
    pub fn new(cfg: ClaudeCodeConfig, exec_dir: PathBuf, deadline: Duration) -> Self {
        Self {
            cfg,
            exec_dir,
            deadline,
            ready_deadline: deadline,
            cli_version_probe: crate::adapter::cli_version::DEFAULT_PROBE_DEADLINE,
            cli_version_cache: None,
            stop_grace: Duration::from_secs(5),
            cli: None,
            broker: None,
            parser: Parser::new(),
            queue: None,
            images: ImageWatch::new(),
            limits: LimitTracker::default(),
            events: VecDeque::new(),
            native_id: String::new(),
            permission_mode: String::new(),
            workdir: PathBuf::new(),
            instructions: InstructionSpec {
                mode: InstructionMode::Owner,
                text: String::new(),
                preset_id: None,
                revision: 0,
                title: String::new(),
            },
            approved: HashSet::new(),
            tools: HashMap::new(),
            tool_ids: HashMap::new(),
            tool_finals: HashMap::new(),
            progress_announced_model: None,
            progress_candidate: None,
            progress_pending: None,
            requests: HashMap::new(),
            limits_calls: HashMap::new(),
            unconfirmed: HashSet::new(),
            initialized: false,
            cli_ready: false,
            resumed: false,
            fork_parent: None,
            fork_cut: None,
            recipe_spent: false,
            fork_at: false,
            source_workdir: None,
            cuts: HashMap::new(),
            drained: Vec::new(),
            eof: false,
            exited: false,
            start_attempted: false,
            isolate_mcp: false,
            prompt_suggestions: false,
            disable_auto_memory: false,
            dil_hint: false,
            delegate_mcp: Vec::new(),
            delegate_mcp_written: Vec::new(),
            isolation_broken: false,
            relay_executable: None,
            deferred: None,
            deferred_due: false,
            background_changed: None,
            compact_pending: None,
            compact_result_due: false,
            compact_timeout: COMPACT_TIMEOUT,
        }
    }

    pub fn with_compact_timeout(mut self, compact_timeout: Duration) -> Self {
        self.compact_timeout = compact_timeout;
        self
    }

    pub fn with_ready_deadline(mut self, ready_deadline: Duration) -> Self {
        self.ready_deadline = ready_deadline;
        self
    }

    pub fn with_delegate_mcp_servers(mut self, names: &[String]) -> Self {
        self.delegate_mcp = crate::adapter::delegate_mcp_names(names);
        self
    }

    pub fn with_relay_executable(mut self, executable: PathBuf) -> Self {
        self.relay_executable = Some(executable);
        self
    }

    fn diagnostic(&mut self, kind: &'static str, required: bool) {
        self.events.push_back(AdapterEvent::Diagnostic {
            kind,
            event_type: kind.into(),
            required,
            field_names: Vec::new(),
        });
    }

    /// Как у Codex и OpenCode: делегат с серверами MCP владельца не работает ни хода.
    /// CLI убивается сразу, обязательная диагностика останавливает исполнение как `start_failed`.
    fn refuse_foreign_mcp(&mut self, foreign: &[String]) {
        tracing::warn!(
            kind = "mcp_isolation_failed",
            servers = foreign.len(),
            "delegated Claude Code session sees foreign MCP servers"
        );
        self.isolation_broken = true;
        if let Some(cli) = &self.cli {
            signal_group(cli.pid, process::Signal::Kill);
        }
        let allowed = std::iter::once("canterlot".to_owned())
            .chain(self.delegate_mcp_written.iter().cloned())
            .collect::<Vec<_>>()
            .join(", ");
        self.error_block(format!(
            "Запуск остановлен: делегированной сессии доступны чужие серверы MCP ({}), а разрешены только {allowed}.",
            foreign.join(", ")
        ));
        self.diagnostic("mcp_isolation_failed", true);
    }

    /// Разрешённые серверы владельца для `mcp.json` делегата; сессии владельца и пустой
    /// список файл владельца не читают. Пропущенное имя — необязательная диагностика.
    fn delegate_mcp_servers(&mut self, isolate_mcp: bool) -> serde_json::Map<String, Value> {
        if !isolate_mcp || self.delegate_mcp.is_empty() {
            return serde_json::Map::new();
        }
        let path = process::owner_user_config(&self.cfg);
        let found = process::read_owner_mcp_servers(path.as_deref(), &self.delegate_mcp);
        for name in found.missing {
            tracing::info!(
                kind = "delegate_mcp_missing",
                server = %name,
                "allowed MCP server is absent from the owner's Claude Code config"
            );
            self.events.push_back(AdapterEvent::Diagnostic {
                kind: "delegate_mcp_missing",
                event_type: "delegate_mcp_missing".into(),
                required: false,
                field_names: vec![name],
            });
        }
        found.servers
    }

    fn error_block(&mut self, text: String) {
        self.notice(BlockKind::Error, text);
    }

    fn notice(&mut self, kind: BlockKind, text: String) {
        let block_id = Uuid::now_v7();
        self.events.push_back(AdapterEvent::BlockStarted {
            main_assistant_text: false,
            block_id,
            kind,
            input_command_id: self
                .queue
                .as_ref()
                .and_then(|q| q.active().map(|a| a.command_id)),
            parent: None,
            agent: "main".into(),
            model: self
                .queue
                .as_ref()
                .map(|q| q.effective().model.clone())
                .unwrap_or_default(),
            tool_name: None,
            summary: None,
            approved_by: None,
        });
        self.events.push_back(AdapterEvent::BlockFinal {
            block_id,
            text,
            summary: None,
        });
    }

    fn feed(&mut self, line: StdoutLine) {
        match line {
            StdoutLine::Eof => self.eof = true,
            StdoutLine::Oversized(_) => self.diagnostic("oversized_frame", false),
            // CLI с чужими серверами MCP уже остановлен: его кадры не доходят до хода.
            StdoutLine::Line(_) if self.isolation_broken => {}
            StdoutLine::Line(line) => {
                self.deferred_due = false;
                // MCP status is launch metadata; the parser's Init contract stays unchanged.
                if let Ok(value) = serde_json::from_str::<Value>(&line) {
                    if value["type"] == "system"
                        && value["subtype"] == "init"
                        && self.isolate_mcp
                        && let Some(foreign) =
                            foreign_mcp_servers(&value["mcp_servers"], &self.delegate_mcp_written)
                    {
                        self.refuse_foreign_mcp(&foreign);
                        return;
                    }
                    if value["type"] == "system" && value["subtype"] == "init" {
                        let statuses: Vec<canterlot_proto::worker::v1::McpServerStatus> =
                            value["mcp_servers"]
                                .as_array()
                                .map(|servers| {
                                    servers
                                        .iter()
                                        .filter_map(|server| {
                                            Some(canterlot_proto::worker::v1::McpServerStatus {
                                                name: server["name"].as_str()?.to_owned(),
                                                status: server["status"].as_str()?.to_owned(),
                                            })
                                        })
                                        .collect()
                                })
                                .unwrap_or_default();
                        self.events
                            .push_back(AdapterEvent::McpServers { servers: statuses });
                        let connected = value["mcp_servers"].as_array().is_some_and(|servers| {
                            servers
                                .iter()
                                .any(|s| s["name"] == "canterlot" && s["status"] == "connected")
                        });
                        if !connected {
                            self.diagnostic("mcp_unavailable", true);
                        }
                    }
                    if value["type"] == "system" && value["subtype"] == "api_retry" {
                        self.events.push_back(AdapterEvent::Retry {
                            info: crate::adapter::retry::from_claude(&value),
                        });
                    }
                }
                if let Ok(value) = serde_json::from_str::<Value>(&line)
                    && value["required"] == true
                    && !matches!(
                        value["type"].as_str(),
                        Some(
                            "system"
                                | "stream_event"
                                | "assistant"
                                | "user"
                                | "result"
                                | "rate_limit_event"
                                | "control_response"
                                | "prompt_suggestion"
                                | "command_lifecycle"
                        )
                    )
                {
                    self.diagnostic("unknown_required_frame", true);
                }
                // Finish is emitted after the error/limit facts from the same result frame.
                // Один итог может закрыть две команды: пересылаются все концы, по порядку.
                let mut finished = Vec::new();
                for parsed in self.parser.feed(&line) {
                    if let Parsed::Event(AdapterEvent::RunFinished { .. }) = &parsed {
                        finished.push(parsed);
                        continue;
                    }
                    self.on_parsed(parsed);
                }
                for finish in finished {
                    self.on_parsed(finish);
                }
            }
        }
    }

    /// Модель исполнения для трекера лимитов: очередь хранит псевдоним, пока
    /// `system/init` не назвал точный id.
    fn sync_limits_model(&mut self) {
        if let Some(queue) = &self.queue {
            self.limits.set_model(&queue.effective().model);
        }
    }

    /// Модель корневого блока главного агента: только такой блок, отданный в события,
    /// объявляет хабу конкретную модель. Хаб признаёт доказательством модели ровно
    /// текст, рассуждение и вызов: потомок, результат, ошибка и синтетика — не они.
    fn progress_root_model(event: &AdapterEvent) -> Option<String> {
        match event {
            AdapterEvent::BlockStarted {
                parent: None,
                agent,
                model,
                kind,
                ..
            } if agent == "orchestrator"
                && !model.is_empty()
                && model != "<synthetic>"
                && matches!(
                    kind,
                    BlockKind::Text | BlockKind::Reasoning | BlockKind::ToolCall
                ) =>
            {
                Some(model.clone())
            }
            _ => None,
        }
    }

    /// Удержанный замер и его якорь не переживают смену процесса или ввода.
    fn drop_pending_progress(&mut self) {
        self.progress_pending = None;
        self.progress_candidate = None;
    }

    /// Корневой блок модели уже в событиях: замер той же модели уходит сразу за ним,
    /// замер чужой модели гасится, а якорь сброшен в любом случае. Вызывать после
    /// того, как сам блок уже положен в события.
    fn settle_progress_root(&mut self, model: &str) {
        self.progress_announced_model = Some(model.to_owned());
        if let Some((_, pending_model, context_tokens)) = self.progress_pending.take()
            && pending_model == model
        {
            self.events.push_back(AdapterEvent::ContextProgress {
                context_tokens,
                context_window_tokens: 0,
            });
        }
        self.progress_candidate = None;
        self.progress_pending = None;
    }

    fn on_parsed(&mut self, parsed: Parsed) {
        let mut accepted = None;
        if let Some(queue) = &mut self.queue
            && let Some(proof) = queue.on_parsed(&parsed)
        {
            accepted = Some((proof.command_id, queue.is_steered(proof.command_id)));
        }
        if let Some((command_id, steered)) = accepted {
            if !steered {
                self.record_cut(command_id);
            }
            if self.unconfirmed.remove(&command_id) {
                self.events
                    .push_back(AdapterEvent::InputAccepted { command_id });
            }
        }
        // CLI снял влитое сообщение с очереди, не начав исполнять: точный отказ вместо
        // «приём не подтверждён» по сроку простоя, дубля тут быть не может.
        let cancelled = self
            .queue
            .as_mut()
            .map(InputQueue::take_cancelled_steers)
            .unwrap_or_default();
        for command_id in cancelled {
            self.unconfirmed.remove(&command_id);
            self.events.push_back(AdapterEvent::InputRejected {
                command_id,
                reason: STEER_CANCELLED.into(),
            });
        }
        // Успешный `set_model` очередь уже применила: окно Fable винит только своя модель.
        if matches!(&parsed, Parsed::ControlResponse { .. }) {
            self.sync_limits_model();
        }
        match parsed {
            Parsed::Init {
                session_id,
                model,
                permission_mode,
                version,
            } => {
                if !model.is_empty() {
                    // `system/init` называет разрешённую модель, а не псевдоним запуска.
                    self.limits.set_model(&model);
                }
                if !version.is_empty()
                    && version::parse_version(&version)
                        .is_ok_and(|v| v < version::MIN_SUPPORTED_VERSION)
                {
                    self.diagnostic("cli_too_old", true);
                }
                self.initialized = true;
                self.cli_ready = true;
                self.permission_mode = permission_mode;
                if session_id != self.native_id {
                    self.diagnostic("session_id_mismatch", true);
                }
            }
            Parsed::Event(event) => {
                match &event {
                    AdapterEvent::BlockStarted {
                        block_id,
                        kind: BlockKind::ToolCall,
                        parent,
                        agent,
                        model,
                        ..
                    } => {
                        // Первый буферизованный корневой вызов новой модели станет
                        // якорем её замера: до сброса хаб эту модель ещё не видел.
                        if parent.is_none()
                            && agent == "orchestrator"
                            && !model.is_empty()
                            && model != "<synthetic>"
                            && self.progress_candidate.is_none()
                            && self
                                .progress_announced_model
                                .as_deref()
                                .is_some_and(|announced| announced != model.as_str())
                        {
                            self.progress_candidate = Some((*block_id, model.clone()));
                        }
                        self.tools.insert(*block_id, event);
                        return;
                    }
                    AdapterEvent::BlockFinal { block_id, .. }
                        if self.tools.contains_key(block_id) =>
                    {
                        self.tool_finals.insert(*block_id, event);
                        return;
                    }
                    AdapterEvent::BlockStarted {
                        kind: BlockKind::ToolResult,
                        parent: Some(parent),
                        ..
                    } => {
                        let mark = self
                            .tool_ids
                            .iter()
                            .find(|(_, block)| **block == *parent)
                            .and_then(|(id, _)| {
                                mcp::cli_policy_mark(&self.permission_mode, &self.approved, id)
                            });
                        self.flush_tool(*parent, mark);
                    }
                    AdapterEvent::ContextProgress { context_tokens, .. } => {
                        // Замер новой модели ждёт первого фактического корневого блока
                        // той же модели: раньше хаб припишет его прежней модели и погасит.
                        if let Some((block, model)) = self.progress_candidate.clone()
                            && self.tools.contains_key(&block)
                            && self.progress_announced_model.as_deref() != Some(model.as_str())
                        {
                            self.progress_pending = Some((block, model, *context_tokens));
                            return;
                        }
                    }
                    AdapterEvent::RunFinished { .. } | AdapterEvent::InterruptedRunEnded => {
                        let blocks: Vec<_> = self.tools.keys().copied().collect();
                        for block in blocks {
                            self.flush_tool(block, None);
                        }
                        // Неосвобождённый замер ходу не принадлежит.
                        self.drop_pending_progress();
                    }
                    AdapterEvent::BackgroundWork { .. } => {
                        self.background_changed = Some(Instant::now());
                    }
                    AdapterEvent::CompactionFinished { ok, .. }
                        if self.compact_pending.is_some() =>
                    {
                        // Граница прошла, служебный итог впереди: команду закрывает
                        // он, иначе ввод владельца влезет между ними и итог
                        // припишется чужому ходу. Отказ закрывает сразу: он и есть итог.
                        if *ok {
                            self.compact_result_due = true;
                        } else if self.compact_pending.take().is_some() {
                            self.compact_result_due = false;
                            self.events.push_back(AdapterEvent::Compacted { ok: *ok });
                        }
                        self.drop_pending_progress();
                    }
                    AdapterEvent::CompactionFinished { .. } => {
                        self.drop_pending_progress();
                    }
                    _ => {}
                }
                let root_model = Self::progress_root_model(&event);
                self.events.push_back(event);
                if let Some(model) = root_model {
                    self.settle_progress_root(&model);
                }
            }
            Parsed::CompactResultConsumed { ok } => {
                self.drop_pending_progress();
                if self.compact_pending.take().is_some() {
                    self.compact_result_due = false;
                    self.events.push_back(AdapterEvent::Compacted { ok });
                }
            }
            Parsed::Goal { goal } => self.events.push_back(AdapterEvent::Goal { goal }),
            Parsed::ToolCallComplete {
                block_id,
                tool_use_id,
                tool_name,
                input,
            } => {
                self.images
                    .on_tool_call(block_id, &tool_use_id, &tool_name, &input);
                self.tool_ids.insert(tool_use_id.clone(), block_id);
                if self.approved.contains(&tool_use_id)
                    || self.permission_mode == "bypassPermissions"
                    || matches!(tool_name.as_str(), "Agent" | "Task")
                {
                    self.flush_tool(block_id, None);
                }
            }
            Parsed::ToolResult {
                tool_use_id,
                content,
                is_error,
            } => {
                if let Some(event) = self.images.on_tool_result(&tool_use_id, &content, is_error) {
                    self.events.push_back(event);
                }
                self.tool_ids.remove(&tool_use_id);
                self.approved.remove(&tool_use_id);
            }
            Parsed::RateLimit(info) => self.events.extend(
                self.limits
                    .on_rate_limit(&info)
                    .into_iter()
                    .map(AdapterEvent::Limit),
            ),
            Parsed::CredentialExpiry(at) => {
                if let Some(fact) = self.limits.on_credential_expiry(&at) {
                    self.events.push_back(AdapterEvent::Limit(fact));
                }
            }
            Parsed::AssistantError { kind, status, text } => {
                if kind == "rate_limit" {
                    // `rate_limit_info` в этом кадре нет: упор считается тем же путём,
                    // что и 429 итога хода, и повтор с результатом не задваивается.
                    if let Some(fact) = self
                        .limits
                        .on_turn_error(status.or(Some(429)), Some("usage_limit_reached"))
                    {
                        self.events.push_back(AdapterEvent::Limit(fact));
                    }
                    return;
                }
                let detail = text.unwrap_or_default();
                let lower = detail.to_lowercase();
                if let Some(refusal) = provider_refusal(&kind, &detail) {
                    // Аккаунт или оплата: смена ключа и вход заново не помогут, ход не пройдёт.
                    self.diagnostic(refusal, true);
                } else if matches!(
                    kind.as_str(),
                    "authentication_failed" | "cloud_credential_error"
                ) || lower.contains("/login")
                    || lower.contains("log in")
                    || lower.contains("not logged in")
                {
                    self.diagnostic("auth_required", true);
                }
                let line = if detail.is_empty() {
                    format!("assistant error: {kind}")
                } else {
                    format!("{kind}: {detail}")
                };
                self.error_block(line);
            }
            Parsed::TurnError {
                status,
                error,
                terminal_reason,
                visible,
            } => {
                if terminal_reason
                    .as_deref()
                    .is_some_and(input::is_interrupt_reason)
                {
                    return;
                }
                let error = error.unwrap_or_else(|| "API error".into());
                let lower = error.to_lowercase();
                if let Some(refusal) = provider_refusal("", &error) {
                    // Тот же отказ, что и кадром `assistant`: статус и тип его не отличают.
                    self.diagnostic(refusal, true);
                } else if visible
                    && (status == Some(401)
                        || lower.contains("/login")
                        || lower.contains("log in")
                        || lower.contains("not logged in"))
                {
                    self.diagnostic("auth_required", true);
                }
                if let Some(fact) = self.limits.on_turn_error(status, Some(&error)) {
                    self.events.push_back(AdapterEvent::Limit(fact));
                }
                if !visible {
                    return;
                }
                let text = if status == Some(404) || lower.contains("model_not_found") {
                    "model not found".into()
                } else if let Some(status) = status {
                    format!("{status}: {error}")
                } else {
                    error
                };
                self.error_block(text);
            }
            _ => {}
        }
    }

    /// Ответ на запрос вернул агента к работе, а кадров до конца инструмента не будет.
    fn leave_request_phase(&mut self, phase: Phase) {
        if self.requests.is_empty() {
            self.events.push_back(AdapterEvent::Phase {
                phase,
                tool_name: None,
                summary: None,
            });
        }
    }

    fn flush_tool(&mut self, block_id: Uuid, mark: Option<&str>) {
        let mut flushed_model = None;
        if let Some(mut event) = self.tools.remove(&block_id) {
            if let AdapterEvent::BlockStarted { approved_by, .. } = &mut event {
                *approved_by = mark.map(str::to_owned);
            }
            flushed_model = Self::progress_root_model(&event);
            self.events.push_back(event);
        }
        if let Some(event) = self.tool_finals.remove(&block_id) {
            self.events.push_back(event);
        }
        // Замер уходит сразу за первым фактическим корневым блоком его модели — не раньше
        // и не заодно с результатом инструмента, который этот сброс вызвал.
        if let Some(model) = flushed_model {
            self.settle_progress_root(&model);
        }
    }

    /// Выход из плана в сессии `read_only` владелец не решает: разрешение сняло бы
    /// режим только для чтения, а отказ модели нужен сразу, иначе ход стоит на вопросе.
    fn read_only_exit_plan(&self, kind: &str, payload: &Value) -> bool {
        kind == "permission"
            && payload["tool_name"] == "ExitPlanMode"
            && self
                .queue
                .as_ref()
                .is_some_and(|queue| queue.effective().permission_mode == "read_only")
    }

    async fn broker_event(&mut self, event: BrokerEvent) {
        match event {
            BrokerEvent::Opened {
                request_id,
                kind,
                payload,
            } => {
                // Вызов прошёл через `approve`: карточка без отметки `cli_policy`, и отказ
                // canterlot выглядит как отказ владельца — ошибкой с текстом отказа.
                self.approved.insert(request_id.clone());
                if let Some(block) = self.tool_ids.get(&request_id).copied() {
                    self.flush_tool(block, None);
                }
                if self.read_only_exit_plan(kind, &payload) {
                    if let Some(broker) = self.broker.as_mut() {
                        broker.refuse(&request_id, READ_ONLY_EXIT_PLAN).await;
                    }
                    return;
                }
                self.requests
                    .insert(request_id.clone(), (kind.into(), payload.clone()));
                self.events.push_back(AdapterEvent::RequestOpened {
                    request_id,
                    kind: kind.into(),
                    payload,
                });
                self.events.push_back(AdapterEvent::Phase {
                    phase: if kind == "question" {
                        Phase::AwaitingAnswer
                    } else {
                        Phase::AwaitingPermission
                    },
                    tool_name: None,
                    summary: None,
                });
            }
            BrokerEvent::Cancelled { request_id } => {
                // Запрос, уже закрытый прерыванием или перезапуском, второй раз не закрывается.
                if self.requests.remove(&request_id).is_some() {
                    self.events.push_back(AdapterEvent::RequestClosed {
                        request_id,
                        reason: "cancelled".into(),
                    });
                    self.leave_request_phase(Phase::Generating);
                }
            }
            BrokerEvent::AgentTool {
                call_id,
                tool,
                arguments,
                ..
            } => {
                // Вызов пресетов уходит в хаб; итог вернётся через agent_call_result.
                self.events.push_back(AdapterEvent::AgentCall {
                    call_id,
                    tool: tool.to_owned(),
                    arguments,
                });
            }
            BrokerEvent::ShareFile { call_id, arguments } => {
                self.events
                    .push_back(AdapterEvent::ShareFile { call_id, arguments });
            }
            BrokerEvent::LimitsQuery { call_id } => {
                let snap = self.limits.snapshot();
                let current = [
                    (LimitWindow::FiveHour, snap.five_hour),
                    (LimitWindow::Weekly, snap.weekly),
                    (LimitWindow::WeeklyFable, snap.weekly_fable),
                ]
                .into_iter()
                .filter_map(|(window, observation)| {
                    observation.map(|(used, reset)| LimitObservation {
                        window: window.into(),
                        used_permille: used.into(),
                        resets_at_ms: reset.unwrap_or_default(),
                        ..Default::default()
                    })
                })
                .collect();
                let text = crate::adapter::canterlot_mcp::mcp::limits_tool_text(
                    &LimitsSnapshot {
                        provider: "claude".into(),
                        current,
                        ..Default::default()
                    },
                    "claude",
                    chrono::Utc::now(),
                );
                self.limits_calls.insert(call_id, text);
                self.events.push_back(AdapterEvent::Limits { call_id });
            }
        }
    }

    /// Аргумент беседы для нового процесса: `--resume` отказывает без записанной
    /// беседы («No conversation found»), повторный `--session-id` — при записанной
    /// («already in use»). Запись появляется только с первым ходом. Нативная ветка до
    /// передачи первого ввода повторяет форк с тем же id: один `--session-id` поднял бы
    /// пустую сессию без истории родителя. После возможной передачи (`recipe_spent`)
    /// источник не форкается снова: даже без `system/init` это уже своя сессия.
    fn relaunch_session(&self) -> SessionArg {
        match Uuid::parse_str(&self.native_id) {
            Ok(id) if !self.recipe_spent && !self.initialized && !self.resumed => {
                match &self.fork_parent {
                    Some(parent) => SessionArg::Fork {
                        parent: parent.clone(),
                        new_id: Some(id),
                        cut: self.fork_cut.clone(),
                    },
                    None => SessionArg::New(id),
                }
            }
            _ => SessionArg::Resume(self.native_id.clone()),
        }
    }

    /// Запомнить точку разреза принятого ввода: `parentUuid` его записи в родной сессии.
    /// Запись уже лежит в файле к моменту доказательства доставки.
    fn record_cut(&mut self, command_id: Uuid) {
        if !self.fork_at || self.cuts.contains_key(&command_id) {
            return;
        }
        if let Some(cut) = self.transcript_parent(&command_id.to_string()) {
            self.cuts.insert(command_id, cut);
        }
    }

    /// `parentUuid` записи сообщения N. Пустой или отсутствующий родитель значит, что N —
    /// первое сообщение родной сессии: точки разреза нет.
    fn transcript_parent(&self, command_id: &str) -> Option<String> {
        let path = crate::machine::claude_history::transcript(
            &self.workdir.to_string_lossy(),
            &self.config_dir(),
            &self.native_id,
        )?;
        parent_of_command(&path, command_id)
    }

    /// Каталог истории CLI: явный из конфигурации (тесты), иначе `CLAUDE_CONFIG_DIR`
    /// или `~/.claude`.
    fn config_dir(&self) -> PathBuf {
        if let Some(dir) = &self.cfg.config_dir {
            return dir.clone();
        }
        let home = std::env::home_dir().unwrap_or_else(|| PathBuf::from("/"));
        crate::config::claude_config_dir(&home, std::env::var_os("CLAUDE_CONFIG_DIR").as_deref())
    }

    /// Есть ли записанная беседа для resume: тот же поиск, что у проверки
    /// `resume_transcript_missing` в exec manager, чтобы решения совпадали.
    fn transcript_exists(&self, workdir: &std::path::Path, native: &str) -> bool {
        crate::machine::claude_history::transcript(
            &workdir.to_string_lossy(),
            &self.config_dir(),
            native,
        )
        .is_some()
    }

    /// Запись источника нативной ветки до первой доставки: ищем её по машине, как CLI
    /// для `--resume <id>`, и проверяем точку разреза. Ошибка — типизированный отказ
    /// форка, пока хаб ещё может повторить ветку текстом. Путь отдаём абсолютным: так
    /// CLI не выбирает между одинаковыми id в разных проектах, а берёт проверенную запись.
    fn branch_source(
        &self,
        workdir: &std::path::Path,
        fork: &ForkSpec,
    ) -> Result<String, AdapterError> {
        let cut = fork.cut.as_deref().unwrap_or_default();
        let config = self.config_dir();
        // Сначала точные каталоги: рабочий каталог ветки, затем записанный каталог
        // источника (соседняя рабочая копия живёт под своим слагом). Чужой проект с тем
        // же id CLI не предпочёл бы, а неоднозначность среди чужих — отказ.
        let exact = crate::machine::claude_history::transcript(
            &workdir.to_string_lossy(),
            &config,
            &fork.parent_native_id,
        )
        .or_else(|| {
            self.source_workdir.as_deref().and_then(|source| {
                crate::machine::claude_history::transcript(
                    &source.to_string_lossy(),
                    &config,
                    &fork.parent_native_id,
                )
            })
        });
        let path = match exact {
            Some(path) => path,
            None => match crate::machine::claude_history::find_transcript(
                &workdir.to_string_lossy(),
                &config,
                &fork.parent_native_id,
            ) {
                crate::machine::claude_history::TranscriptLookup::Found(path) => path,
                crate::machine::claude_history::TranscriptLookup::Missing
                | crate::machine::claude_history::TranscriptLookup::Ambiguous => {
                    tracing::warn!(
                        kind = "claude_branch_source_missing",
                        reason = "not_found",
                        "the branch source transcript is not available"
                    );
                    return Err(AdapterError::ForkFailed);
                }
            },
        };
        if !crate::machine::claude_history::contains_uuid(&path, cut) {
            tracing::warn!(
                kind = "claude_branch_source_missing",
                reason = "cut_not_found",
                "the branch cut is not in the source transcript"
            );
            return Err(AdapterError::ForkFailed);
        }
        path.into_os_string()
            .into_string()
            .map_err(|_| AdapterError::ForkFailed)
    }

    /// Остановить старый CLI для перезапуска между ходами: stdin EOF, до 5 с
    /// (`restart_after_eof`) ожидания с чтением stdout через разбор, затем SIGTERM группе
    /// процесса и до 2 с (`restart_after_term`), затем SIGKILL. После SIGKILL дочитывание stdout и ожидание
    /// выхода ограничены: вывод может держать процесс вне группы CLI (инструмент
    /// ведёт свою группу), а сам CLI может застрять в непрерываемом сне; тогда
    /// остатки дерева исполнения гасит контейнер. Открытые запросы закрываются
    /// как прерванные.
    async fn stop_old_cli(&mut self, group: &dyn Containment) {
        let Some(cli) = self.cli.as_mut() else {
            return;
        };
        cli.close_stdin();
        let timers = &self.cfg.timers;
        if !drain_until_exit(cli, &mut self.drained, timers.restart_after_eof).await {
            signal_group(cli.pid, process::Signal::Term);
            if !drain_until_exit(cli, &mut self.drained, timers.restart_after_term).await {
                signal_group(cli.pid, process::Signal::Kill);
                let drained = timeout(KILL_DRAIN, drain_to_eof(cli, &mut self.drained))
                    .await
                    .is_ok();
                if !drained || timeout(KILL_DRAIN, cli.wait()).await.is_err() {
                    // Новый CLI ещё не запущен: всё в контейнере принадлежит старому.
                    let _ = group.terminate(KILL_DRAIN).await;
                    let _ = timeout(KILL_DRAIN, cli.wait()).await;
                }
            }
        }
        self.feed_drained();
        self.cli = None;
        self.eof = false;
        self.exited = false;
        for request_id in self.requests.keys().cloned().collect::<Vec<_>>() {
            self.requests.remove(&request_id);
            self.events.push_back(AdapterEvent::RequestClosed {
                request_id,
                reason: "interrupted".into(),
            });
        }
    }

    /// Запустить CLI для перезапуска: мгновенно вышедший процесс считается
    /// неудачей запуска (init приходит только после первого ввода).
    async fn spawn_for_restart(
        &mut self,
        launch: &process::LaunchSpec<'_>,
        group: &dyn Containment,
    ) -> Option<CliProcess> {
        if version::check_with_cache(
            &self.cfg.executable,
            self.cli_version_probe,
            self.cli_version_cache.as_deref(),
        )
        .await
        .is_err()
        {
            return None;
        }
        if let Some(broker) = &self.broker {
            broker.arm();
        }
        let mut cli = match CliProcess::spawn(launch, &self.cfg, group).await {
            Ok(cli) => cli,
            Err(error) => {
                tracing::warn!(
                    kind = "cli_restart_failed",
                    reason = error.reason(),
                    "cli restart failed"
                );
                return None;
            }
        };
        if exited_early(&mut cli).await {
            if let Some(kind) = process::exit_cause(&cli.final_stderr().await) {
                self.diagnostic(kind, false);
            }
            return None;
        }
        Some(cli)
    }

    /// Перезапустить CLI между ходами с новыми инструкциями: новый процесс
    /// продолжает беседу и поднимается с флагами из действующих настроек с
    /// применённой сменой; ввод пишется только в новый процесс. Ошибка — запасной
    /// запуск со старыми настройками; его успех — отказ входа, провал — остановка.
    async fn restart_for_instructions(
        &mut self,
        change: &SettingsChange,
        group: &dyn Containment,
    ) -> Result<(), &'static str> {
        let next = change
            .instructions
            .clone()
            .ok_or("instructions_change_failed")?;
        let (model, effort, permission_mode) = match self.queue.as_ref() {
            Some(queue) => {
                let effective = queue.effective();
                (
                    change
                        .model
                        .clone()
                        .unwrap_or_else(|| effective.model.clone()),
                    change
                        .effort
                        .clone()
                        .unwrap_or_else(|| effective.effort.clone()),
                    change
                        .permission_mode
                        .clone()
                        .unwrap_or_else(|| effective.permission_mode.clone()),
                )
            }
            None => return Err("instructions_change_failed"),
        };
        let workdir = self.workdir.clone();
        let exec_dir = self.exec_dir.clone();
        let executable = self.cfg.executable.clone();
        // 1. Файл инструкций нового запуска (или удаление устаревшего).
        if process::write_instructions_file(&exec_dir, &next, self.dil_hint).is_err() {
            return Err("instructions_change_failed");
        }
        // 2. Остановить старый CLI.
        self.stop_old_cli(group).await;
        // 3. Сбросить состояние разбора, запустить новый CLI с той же беседой.
        self.parser.reset_process();
        self.drop_pending_progress();
        let launch = process::LaunchSpec {
            executable: &executable,
            exec_dir: &exec_dir,
            workdir: &workdir,
            session: self.relaunch_session(),
            model: &model,
            effort: &effort,
            permission_mode: &permission_mode,
            instructions: &next,
            isolate_mcp: self.isolate_mcp,
            dil_hint: self.dil_hint,
            prompt_suggestions: self.prompt_suggestions,
            disable_auto_memory: self.disable_auto_memory,
        };
        let spawned = self.spawn_for_restart(&launch, group).await;
        let Some(cli) = spawned else {
            return self.respawn_previous(group).await;
        };
        let started = (cli.pid, cli.start_ticks);
        self.cli = Some(cli);
        self.cli_ready = false;
        if let Some(queue) = self.queue.as_mut() {
            queue.apply_restarted(&model, &effort, &permission_mode);
        }
        self.limits.set_model(&model);
        self.instructions = next;
        self.events.push_back(AdapterEvent::CliRestarted {
            cli_pid: started.0,
            cli_start_ticks: started.1,
        });
        Ok(())
    }

    /// В stdin осталась оборванная строка: следующий кадр склеился бы с ней, ввод уходит
    /// только в новый процесс с той же беседой и действующими настройками.
    async fn restart_torn(&mut self, group: &dyn Containment) -> bool {
        tracing::warn!(
            kind = "cli_stdin_torn",
            "cli stdin torn, restarting the cli"
        );
        self.stop_old_cli(group).await;
        self.parser.reset_process();
        self.drop_pending_progress();
        let _ = self.respawn_previous(group).await;
        self.cli.is_some()
    }

    /// Запасной запуск со старыми инструкциями и настройками после неудачного
    /// перезапуска, аргумент беседы тот же, что у перезапуска. Успех — отказ
    /// входа; провал, в том числе невозвращённый файл прежних инструкций, —
    /// остановка исполнения с причиной `restart_failed`.
    async fn respawn_previous(&mut self, group: &dyn Containment) -> Result<(), &'static str> {
        let previous = self.instructions.clone();
        let (model, effort, permission_mode) = match self.queue.as_ref() {
            Some(queue) => {
                let effective = queue.effective();
                (
                    effective.model.clone(),
                    effective.effort.clone(),
                    effective.permission_mode.clone(),
                )
            }
            None => return Err("instructions_change_failed"),
        };
        // Без прежнего файла запасной CLI получил бы новый текст пресета,
        // а адаптер и хаб считали бы действующим старый.
        if process::write_instructions_file(&self.exec_dir, &previous, self.dil_hint).is_err() {
            self.diagnostic("restart_failed", true);
            return Err("instructions_change_failed");
        }
        let workdir = self.workdir.clone();
        let exec_dir = self.exec_dir.clone();
        let executable = self.cfg.executable.clone();
        let launch = process::LaunchSpec {
            executable: &executable,
            exec_dir: &exec_dir,
            workdir: &workdir,
            session: self.relaunch_session(),
            model: &model,
            effort: &effort,
            permission_mode: &permission_mode,
            instructions: &previous,
            isolate_mcp: self.isolate_mcp,
            dil_hint: self.dil_hint,
            prompt_suggestions: self.prompt_suggestions,
            disable_auto_memory: self.disable_auto_memory,
        };
        match self.spawn_for_restart(&launch, group).await {
            Some(cli) => {
                let started = (cli.pid, cli.start_ticks);
                self.cli = Some(cli);
                self.cli_ready = false;
                self.limits.set_model(&model);
                self.events.push_back(AdapterEvent::CliRestarted {
                    cli_pid: started.0,
                    cli_start_ticks: started.1,
                });
                Err("instructions_change_failed")
            }
            None => {
                self.diagnostic("restart_failed", true);
                Err("instructions_change_failed")
            }
        }
    }

    /// Перезапуск оборвал бы фоновую работу или ход, который CLI начал сам. Задача только что
    /// закончилась: её пробуждающий ход начнётся через миллисекунды, кадра ещё может не быть.
    /// Список задач должен не меняться `restart_settle` (2 с), прежде чем останавливать CLI:
    /// между концом задачи и `system/init` её пробуждающего хода в записанных сессиях
    /// проходило меньше 50 мс.
    fn background_busy(&self) -> bool {
        self.parser.background_running() > 0
            || self.parser.wake_turn_open()
            || self
                .background_changed
                .is_some_and(|at| at.elapsed() < self.cfg.timers.restart_settle)
    }

    /// Запомнить смену до конца фоновой работы. Новая смена поверх отложенной: поля новой главнее,
    /// а возврат к действующим инструкциям отменяет перезапуск.
    fn defer_restart(&mut self, change: SettingsChange) {
        match self.deferred.take() {
            Some(known) => {
                let change = merged(known, change);
                self.deferred =
                    process::needs_restart(&self.instructions, &change).then_some(change);
            }
            None => {
                self.deferred = Some(change);
                tracing::info!(
                    kind = "instructions_restart_deferred",
                    "instructions change waits for background work"
                );
                self.notice(BlockKind::Warning, DEFERRED_NOTICE.to_owned());
            }
        }
    }

    /// Отложенная смена дождалась своего часа и уходит вместе со сменой этого ввода, если она есть.
    fn take_deferred(&mut self, own: Option<&SettingsChange>) -> Option<SettingsChange> {
        let deferred = self.deferred.take()?;
        let change = match own {
            Some(own) => merged(deferred, own.clone()),
            None => deferred,
        };
        process::needs_restart(&self.instructions, &change).then_some(change)
    }

    /// Один проход доставки; `Undetermined` запоминается вызывающим.
    async fn transmit_once(
        &mut self,
        input: &Transmission,
        group: &dyn Containment,
    ) -> TransmitOutcome {
        if self.cli.is_none() || self.exited || self.eof {
            return TransmitOutcome::Undetermined;
        }
        if let Err(reason) = self.validate_transmission(input) {
            return TransmitOutcome::Rejected(reason.into());
        }
        if self.cli.as_ref().is_some_and(CliProcess::stdin_torn) && !self.restart_torn(group).await
        {
            return TransmitOutcome::Undetermined;
        }
        // Перезапуск между ходами со сменой инструкций — до постановки и записи ввода. Пока идёт
        // фоновая работа, ждёт только перезапуск. Модель, усилие и режим уходят управляющими
        // запросами перед сообщением: хаб покажет их сразу, и агент не должен работать шире
        // показанного.
        let own_restart = input
            .settings
            .as_ref()
            .is_some_and(|change| process::needs_restart(&self.instructions, change));
        let mut settings = input.settings.clone();
        let mut restart_later = None;
        if self.background_busy() {
            let pending = self.deferred.is_some();
            if let Some(change) = settings
                .as_mut()
                .filter(|change| own_restart || (pending && change.instructions.is_some()))
            {
                // Усилие уходит в CLI сразу (`apply_flag_settings`), а не с перезапуском: иначе
                // отложенный перезапуск поднял бы CLI с усилием, которое владелец уже сменил.
                restart_later = Some(SettingsChange {
                    instructions: change.instructions.take(),
                    ..SettingsChange::default()
                });
            }
        } else if let Some(change) = self
            .take_deferred(input.settings.as_ref())
            .or_else(|| input.settings.clone().filter(|_| own_restart))
        {
            let deferred = !own_restart;
            if let Err(reason) = self.restart_for_instructions(&change, group).await {
                if !deferred {
                    return TransmitOutcome::Rejected(reason.into());
                }
                self.error_block(DEFERRED_FAILED.to_owned());
                if self.cli.is_none() {
                    return TransmitOutcome::Undetermined;
                }
            }
        }
        self.deliver_queued(input, settings, &mut restart_later, true)
            .await
    }

    /// Запись ввода в очередь и ожидание доказательства — общий путь для сообщений
    /// владельца и служебных вводов (`/goal`). `note=false` у служебного ввода:
    /// предупреждение о лимите стало бы частью текста и сломало slash-команду.
    async fn deliver_queued(
        &mut self,
        input: &Transmission,
        settings: Option<SettingsChange>,
        restart_later: &mut Option<SettingsChange>,
        note: bool,
    ) -> TransmitOutcome {
        self.queue.as_mut().unwrap().enqueue(&Transmission {
            command_id: input.command_id,
            attempt: input.attempt,
            text: input.text.clone(),
            files: input.files.clone(),
            settings,
        });
        let weekly = note.then(|| self.limits.snapshot().weekly).flatten();
        let mut limit = Instant::now() + self.wait_bound();
        let mut written = false;
        let mut ready_seen = self.cli_ready;
        loop {
            // Срок запуска кончается с init: дальше ответ ждёт обычный срок передачи.
            if self.cli_ready && !ready_seen {
                ready_seen = true;
                if written {
                    limit = Instant::now() + self.deadline;
                }
            }
            let queue = self.queue.as_mut().unwrap();
            if queue.is_proven(input.command_id) {
                let kind = queue
                    .proof_kind(input.command_id)
                    .unwrap_or(input::PROOF_KIND);
                if self.cli_ready {
                    return Self::accepted(input.command_id, kind);
                }
                // Ход уже закончился без init: ждать нечего. Идущий ход ещё может получить init.
                if !queue.is_active(input.command_id) {
                    self.diagnostic("cli_init_missing", true);
                    return Self::accepted(input.command_id, kind);
                }
            }
            if let Some(reason) = queue.take_rejection(input.command_id) {
                return TransmitOutcome::Rejected(reason.into());
            }
            if self.eof || self.exited {
                return TransmitOutcome::Undetermined;
            }
            // CLI ведёт свой ход и держит сообщение в очереди: ждать доказательства здесь
            // значило бы держать сопровождение, а с ним и прерывание, до конца этого хода.
            if written
                && !queue.is_proven(input.command_id)
                && queue.queued_behind_cli_turn(input.command_id)
            {
                return TransmitOutcome::Transmitting;
            }
            // Ответ раньше init не отвергается: init может прийти следом, дольше срока его не ждут.
            if !queue.is_proven(input.command_id)
                && let Next::Write(line) = queue.next(weekly)
            {
                if let Some(active) = queue.active() {
                    // Очередь здесь взаймы у `self`: поля прогресса сбрасываются прямо,
                    // методом целого `self` это не выйдет.
                    self.progress_pending = None;
                    self.progress_candidate = None;
                    self.parser.set_input_command(active.command_id);
                    if active.command_id == input.command_id && !written {
                        written = true;
                        limit = Instant::now() + self.wait_bound();
                    }
                }
                // Отказ управляющего запроса отклоняет ввод целиком, перезапуск ждёт только принятый.
                if written && let Some(change) = restart_later.take() {
                    self.defer_restart(change);
                }
                if !matches!(
                    timeout_at(limit, self.cli.as_mut().unwrap().write_line(&line)).await,
                    Ok(Ok(()))
                ) {
                    return TransmitOutcome::Undetermined;
                }
                continue;
            }
            let until = queue.control_deadline().unwrap_or(limit).min(limit);
            if timeout_at(until, self.pump()).await.is_err() {
                if self.queue.as_ref().unwrap().control_deadline().is_some() {
                    self.queue.as_mut().unwrap().control_timed_out();
                    continue;
                }
                if !self.cli_ready && written {
                    self.diagnostic("cli_init_missing", true);
                }
                if written {
                    if let Some(kind) = self.queue.as_ref().unwrap().proof_kind(input.command_id) {
                        return Self::accepted(input.command_id, kind);
                    }
                    return TransmitOutcome::Undetermined;
                }
                self.queue.as_mut().unwrap().withdraw(input.command_id);
                return TransmitOutcome::Rejected("turn_active".into());
            }
        }
    }

    /// Проверка вливания: смена настроек между кадрами хода не применяется,
    /// хаб настроек и не присылает. Непустая смена — отказ, а не молчаливое
    /// вливание без неё.
    fn validate_steer(&self, input: &Transmission) -> Result<(), &'static str> {
        if input
            .settings
            .as_ref()
            .is_some_and(|change| *change != SettingsChange::default())
        {
            return Err("settings_unavailable");
        }
        Ok(())
    }

    fn accepted(command_id: Uuid, kind: &'static str) -> TransmitOutcome {
        TransmitOutcome::Accepted(Proof { command_id, kind })
    }

    /// Пока процесс не прислал init, ждут срок запуска; готовый процесс отвечает за срок передачи.
    fn wait_bound(&self) -> Duration {
        if self.cli_ready {
            self.deadline
        } else {
            self.ready_deadline.max(self.deadline)
        }
    }

    /// Причина встаёт перед событием выхода: после него сопровождение событий не читает.
    /// Событие уже в очереди, поэтому отмена этого ожидания его не теряет.
    async fn name_exit_cause(&mut self) {
        let Some(cli) = self.cli.as_mut() else {
            return;
        };
        if let Some(kind) = process::exit_cause(&cli.final_stderr().await) {
            let at = self.events.len().saturating_sub(1);
            self.events.insert(
                at,
                AdapterEvent::Diagnostic {
                    kind,
                    event_type: kind.into(),
                    required: false,
                    field_names: Vec::new(),
                },
            );
        }
    }

    // Every wait is cancellation-safe: the line reader retains partial bytes.
    async fn pump(&mut self) {
        if self.exited || self.cli.is_none() {
            std::future::pending::<()>().await;
            return;
        }
        let cli = self.cli.as_mut().unwrap();
        let broker = self.broker.as_mut().unwrap();
        if self.eof {
            tokio::select! {
                status = cli.wait() => {
                    self.exited = true;
                    self.events.push_back(status.map(process::exit_event).unwrap_or(AdapterEvent::ProcessExited { code: None, signal: None }));
                }
                event = broker.next() => self.broker_event(event).await,
            }
        } else {
            tokio::select! {
                biased;
                line = cli.next_line() => self.feed(line),
                event = broker.next() => self.broker_event(event).await,
                _ = tokio::time::sleep(Duration::from_millis(25)) => {
                    if let Some(status) = cli.try_wait().ok().flatten() {
                        self.exited = true;
                        self.events.push_back(process::exit_event(status));
                    }
                }
            }
        }
        if self.exited {
            self.name_exit_cause().await;
        }
    }
}

/// Предел дочитывания stdout и ожидания выхода после SIGKILL при перезапуске.
const KILL_DRAIN: Duration = Duration::from_secs(1);

const DEFERRED_NOTICE: &str = "Смена инструкций ждёт конца фоновой работы: перезапуск агента её бы остановил. Новые инструкции подействуют, как только задачи закончатся.";
const DEFERRED_FAILED: &str =
    "Отложенная смена инструкций не применилась: агент работает с прежними.";

fn merged(older: SettingsChange, newer: SettingsChange) -> SettingsChange {
    SettingsChange {
        model: newer.model.or(older.model),
        effort: newer.effort.or(older.effort),
        permission_mode: newer.permission_mode.or(older.permission_mode),
        instructions: newer.instructions.or(older.instructions),
    }
}

/// Ранний выход CLI сразу после запуска: процесс не прожил и секунды.
async fn exited_early(cli: &mut CliProcess) -> bool {
    let start = Instant::now();
    while start.elapsed() < Duration::from_secs(1) {
        match cli.try_wait() {
            Ok(Some(_)) => {
                let _ = cli.wait().await;
                return true;
            }
            Err(error) if reaped(&error) => return true,
            _ => {}
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    false
}

/// Имена серверов MCP из `system/init`, кроме canterlot и записанных в `mcp.json`
/// разрешённых; `None`, если чужих нет. Запись без имени тоже чужая: проверить её нельзя.
fn foreign_mcp_servers(servers: &Value, allowed: &[String]) -> Option<Vec<String>> {
    let foreign: Vec<String> = servers
        .as_array()?
        .iter()
        .filter(|server| {
            server["name"] != "canterlot"
                && !server["name"]
                    .as_str()
                    .is_some_and(|name| allowed.iter().any(|allowed| allowed == name))
        })
        .map(|server| {
            server["name"]
                .as_str()
                .map(|name| name.chars().filter(|c| !c.is_control()).take(64).collect())
                .unwrap_or_else(|| "?".to_owned())
        })
        .collect();
    (!foreign.is_empty()).then_some(foreign)
}

/// Сигнал группе процесса CLI (CLI запускается лидером своей группы).
fn signal_group(pid: u32, signal: process::Signal) {
    use rustix::process::{Pid, Signal as RSignal, kill_process_group};
    let Some(pid) = i32::try_from(pid).ok().and_then(Pid::from_raw) else {
        return;
    };
    let signal = match signal {
        process::Signal::Int => RSignal::INT,
        process::Signal::Term => RSignal::TERM,
        process::Signal::Kill => RSignal::KILL,
    };
    let _ = kill_process_group(pid, signal);
}

/// Читать stdout, пока процесс не выйдет или не кончится срок. Строки копятся для
/// разбора после дочитывания: их события (последний текст, итог хода) нужны журналу.
async fn drain_until_exit(cli: &mut CliProcess, lines: &mut Vec<String>, limit: Duration) -> bool {
    let start = Instant::now();
    loop {
        match cli.try_wait() {
            Ok(Some(_)) => {
                // Инструмент может держать чужой stdout и писать в него без конца.
                let _ = timeout(KILL_DRAIN, drain_available(cli, lines)).await;
                return true;
            }
            // Убран чужой проверкой: процесса нет, остаток stdout уже не прочитать.
            Err(error) if reaped(&error) => return true,
            _ => {}
        }
        if start.elapsed() >= limit {
            return false;
        }
        match timeout(Duration::from_millis(50), cli.next_line()).await {
            Ok(StdoutLine::Line(line)) => lines.push(line),
            // Конец stdout отвечает мгновенно, а процесс ещё жив.
            Ok(StdoutLine::Eof) => tokio::time::sleep(Duration::from_millis(50)).await,
            Ok(_) | Err(_) => {}
        }
    }
}

/// Добрать остаток stdout вышедшего процесса: в нём последние кадры хода.
async fn drain_available(cli: &mut CliProcess, lines: &mut Vec<String>) {
    loop {
        match timeout(Duration::from_millis(50), cli.next_line()).await {
            Ok(StdoutLine::Line(line)) => lines.push(line),
            _ => return,
        }
    }
}

/// Читать stdout до конца после SIGKILL.
async fn drain_to_eof(cli: &mut CliProcess, lines: &mut Vec<String>) {
    loop {
        match cli.next_line().await {
            StdoutLine::Line(line) => lines.push(line),
            _ => return,
        }
    }
}

impl ClaudeCodeAdapter {
    fn send_sigint(&self) -> std::io::Result<()> {
        match self.cli.as_ref() {
            Some(cli) => cli.signal(process::Signal::Int),
            None => Err(std::io::Error::other("no cli")),
        }
    }

    /// Кадры, дочитанные во время остановки CLI, проходят обычный разбор: последний
    /// текст, расход и конец хода не должны пропасть из журнала.
    fn feed_drained(&mut self) {
        for line in std::mem::take(&mut self.drained) {
            self.feed(StdoutLine::Line(line));
        }
    }

    /// Записать запрос прерывания и дождаться исхода хода.
    async fn interrupt_turn(&mut self, line: Value) -> InterruptOutcome {
        // Управляющий запрос останавливает ход, процесс жив: следующий ввод
        // уйдёт в тот же CLI без перезапуска. SIGINT — только запасной.
        let written = matches!(
            timeout(self.deadline, self.cli.as_mut().unwrap().write_line(&line)).await,
            Ok(Ok(()))
        );
        let mut sigint_sent = false;
        let mut until = Instant::now() + self.deadline;
        if !written {
            // stdin не принял запрос целиком: дальше только сигнал.
            if self.send_sigint().is_err() {
                return InterruptOutcome::Undetermined;
            }
            sigint_sent = true;
            until = Instant::now() + self.deadline;
        }
        loop {
            if self.queue.as_ref().unwrap().interrupt_acknowledged() {
                return InterruptOutcome::Acknowledged;
            }
            // Обычный итог после квитанции тоже закрывает ход: ждать нечего.
            if self.queue.as_ref().unwrap().turn_over() {
                return InterruptOutcome::Undetermined;
            }
            if self.eof {
                return InterruptOutcome::Undetermined;
            }
            if !sigint_sent && self.queue.as_ref().unwrap().interrupt_receipt_expired() {
                // Запасной путь: квитанции нет в срок, останавливаем ход сигналом.
                if self.send_sigint().is_err() {
                    return InterruptOutcome::Undetermined;
                }
                sigint_sent = true;
                // У сигнала своё окно: иначе его итог никто бы не дождался.
                until = Instant::now() + self.deadline;
            }
            // Пока квитанции нет, ожидание идёт до её срока, даже если срок
            // передачи короче: иначе запасной SIGINT никогда бы не наступил.
            let receipt = self
                .queue
                .as_ref()
                .unwrap()
                .interrupt_receipt_bound()
                .filter(|_| !sigint_sent);
            match receipt {
                Some(bound) => {
                    let _ = timeout_at(bound, self.pump()).await;
                }
                None => {
                    if timeout_at(until, self.pump()).await.is_err() {
                        return InterruptOutcome::Undetermined;
                    }
                }
            }
        }
    }

    /// Просроченное сжатие отпускает очередь, висеть вечно нельзя. Без границы это отказ;
    /// с границей сжатие удалось, ждался только служебный итог. Открытый эпизод закроет
    /// своя граница, если придёт: второй строки сжатия не будет.
    fn compact_timed_out(&mut self) -> bool {
        if self
            .compact_pending
            .is_some_and(|(_, until)| Instant::now() >= until)
        {
            self.compact_pending = None;
            self.parser.forget_compact();
            let boundary_seen = std::mem::take(&mut self.compact_result_due);
            self.events
                .push_back(AdapterEvent::Compacted { ok: boundary_seen });
            if !boundary_seen && !self.parser.compaction_open() {
                self.events.push_back(AdapterEvent::CompactionFinished {
                    manual: true,
                    ok: false,
                    pre_tokens: 0,
                    post_tokens: 0,
                });
            }
            return true;
        }
        false
    }
}

#[async_trait::async_trait]
impl Adapter for ClaudeCodeAdapter {
    fn isolates_mcp(&self) -> bool {
        true
    }

    /// Служебный `/compact` идёт вводом stream-json между ходами: итог чужого
    /// хода приписался бы вводу владельца без hold.
    fn holds_input_during_compaction(&self) -> bool {
        true
    }

    fn capabilities(&self) -> Capabilities {
        Capabilities {
            streaming: Support::Supported,
            resume: Support::Supported,
            interrupt: Support::Supported,
            approvals: Support::Supported,
            questions: Support::Supported,
            background_work: Support::Supported,
            interrupt_keeps_process: true,
        }
    }

    fn fork_cut(&self, command_id: Uuid) -> Option<String> {
        self.fork_at
            .then(|| self.cuts.get(&command_id).cloned())
            .flatten()
    }

    fn set_fork_at(&mut self, enabled: bool) {
        self.fork_at = enabled;
    }

    fn set_source_workdir(&mut self, workdir: Option<PathBuf>) {
        self.source_workdir = workdir;
    }

    fn retire_fork_recipe(&mut self) {
        self.recipe_spent = true;
    }

    /// Смена инструкций на первом вводе ветки: перезапуск нужен до намерения передачи,
    /// пока рецепт цел. Иначе процесс поднялся бы `--resume` ребёнка, у которого ещё нет
    /// записи, и записанный `q4b` отказ потерял бы первый ввод.
    async fn prepare_transmission(
        &mut self,
        input: &Transmission,
        group: &dyn Containment,
    ) -> Result<(), &'static str> {
        let Some(change) = input
            .settings
            .as_ref()
            .filter(|change| process::needs_restart(&self.instructions, change))
        else {
            return Ok(());
        };
        // Фоновая работа держит перезапуск до своего конца; к первой передаче ветки
        // её ещё нет, а отложенная смена безопасна: ход уже оставит запись.
        if self.background_busy() {
            return Ok(());
        }
        self.restart_for_instructions(change, group).await
    }

    fn supports_goals(&self) -> bool {
        true
    }

    /// `/goal` — локальная команда CLI, но она же начинает ход модели. Поэтому ввод
    /// идёт обычным путём очереди: свой `command_id`, доказательство доставки эхом
    /// и `RunFinished` по концу хода приписываются этой команде, а не предыдущей.
    /// Ответ synthetic-кадром разбирается в `Parsed::Goal`; снятие цели может обойтись
    /// без хода модели, поэтому доказательство ждётся и в этом случае.
    /// Пауза и продолжение у Claude Code доступны только агенту (PauseGoalTool),
    /// владельцу slash-команда их не даёт.
    async fn goal_command(
        &mut self,
        action: GoalAction,
        objective: Option<&str>,
        _token_budget: Option<i64>,
    ) -> GoalCommandOutcome {
        let command = match action {
            GoalAction::Set => match objective {
                Some(text) if !text.trim().is_empty() => format!("/goal {}", text.trim()),
                _ => return GoalCommandOutcome::NotApplicable,
            },
            GoalAction::Clear => "/goal clear".to_owned(),
            GoalAction::Pause | GoalAction::Resume => return GoalCommandOutcome::NotApplicable,
        };
        let busy = self
            .queue
            .as_ref()
            .is_some_and(|queue| queue.active().is_some())
            || self.parser.wake_turn_open();
        if busy {
            return GoalCommandOutcome::Busy;
        }
        if self.cli.is_none() || self.exited || self.eof || !self.cli_ready {
            return GoalCommandOutcome::Failed;
        }
        let input = Transmission {
            command_id: Uuid::now_v7(),
            attempt: 1,
            text: command,
            files: Vec::new(),
            settings: None,
        };
        let mut restart_later = None;
        let outcome = self
            .deliver_queued(&input, None, &mut restart_later, false)
            .await;
        if matches!(
            outcome,
            TransmitOutcome::Undetermined | TransmitOutcome::Transmitting
        ) {
            self.unconfirmed.insert(input.command_id);
        }
        match outcome {
            TransmitOutcome::Accepted(_)
            | TransmitOutcome::Undetermined
            | TransmitOutcome::Transmitting => GoalCommandOutcome::Applied,
            TransmitOutcome::Rejected(_) => GoalCommandOutcome::Failed,
        }
    }

    async fn start(
        &mut self,
        spec: &StartSpec,
        group: &dyn Containment,
    ) -> Result<Started, AdapterError> {
        if self.start_attempted {
            return Err(AdapterError::AlreadyStarted);
        }
        self.start_attempted = true;
        match version::check_with_cache(
            &self.cfg.executable,
            self.cli_version_probe,
            self.cli_version_cache.as_deref(),
        )
        .await
        {
            Ok(found) => {
                if spec.fork.as_ref().is_some_and(|fork| fork.is_branch())
                    && !version::supports_fork(&found)
                {
                    // Исполняемый файл мог смениться после рукопожатия: форк проверен
                    // только с этой версии, а отказ до передачи ещё даёт текстовую ветку.
                    return Err(AdapterError::ForkFailed);
                }
                if matches!(found, version::CliVersion::UntestedNewer(_)) {
                    self.diagnostic("untested_cli_version", false);
                }
                self.prompt_suggestions = spec.prompt_suggestions
                    && !spec.isolate_mcp
                    && version::supports_prompt_suggestions(&found);
            }
            Err(e) => {
                // Форк проверяется раньше общего порога CLI: ниже него ветка ещё может
                // уйти текстом, и хаб должен увидеть окончательный отказ форка, а не
                // обычный `cli_too_old`, который текстовый повтор тоже не поднимет.
                if spec.fork.as_ref().is_some_and(|fork| fork.is_branch())
                    && matches!(e, version::VersionError::BelowMinimum(_))
                {
                    return Err(AdapterError::ForkFailed);
                }
                return Err(AdapterError::StartFailed(match e {
                    version::VersionError::NotFound => "cli_not_found",
                    version::VersionError::BelowMinimum(_) => "cli_too_old",
                    version::VersionError::Timeout => "cli_version_timeout",
                    _ => "cli_version_failed",
                }));
            }
        }
        // Боковой чат: без своей записи или с пропавшей — свежий форк от родителя.
        // Запись могла пропасть между перезапусками; resume тогда невозможен, и хаб
        // покажет «Начато заново от свежей копии сессии».
        let (session, fresh_fork) = match (&spec.native_conversation_id, &spec.fork) {
            (Some(native), Some(fork)) if self.transcript_exists(&spec.workdir, native) => {
                (SessionArg::Resume(native.clone()), false)
            }
            (_, Some(fork)) => {
                // Нативная ветка: до запуска CLI проверяем сам источник и точку разреза.
                // Claude сообщает готовность сразу после spawn, и пропажа нашлась бы уже
                // на первом вводе — за границей безопасного текстового запасного пути.
                let parent = if fork.is_branch() {
                    self.branch_source(&spec.workdir, fork)?
                } else {
                    fork.parent_native_id.clone()
                };
                (
                    SessionArg::Fork {
                        parent,
                        // Пересоздание ветки до первого ввода сохраняет уже названный хабу
                        // родной id: иначе на каждый перезапуск появлялась бы новая сессия.
                        new_id: Some(
                            fork.cut
                                .as_ref()
                                .and(spec.native_conversation_id.as_deref())
                                .and_then(|native| Uuid::parse_str(native).ok())
                                .unwrap_or_else(Uuid::now_v7),
                        ),
                        cut: fork.cut.clone(),
                    },
                    true,
                )
            }
            (Some(native), None) => (SessionArg::Resume(native.clone()), false),
            (None, None) => (SessionArg::New(Uuid::now_v7()), false),
        };
        self.resumed = matches!(session, SessionArg::Resume(_));
        self.fork_parent = match &session {
            SessionArg::Fork { parent, .. } => Some(parent.clone()),
            _ => None,
        };
        self.fork_cut = spec.fork.as_ref().and_then(|fork| fork.cut.clone());
        self.native_id = match &session {
            SessionArg::New(id) => id.to_string(),
            SessionArg::Resume(id) => id.clone(),
            SessionArg::Fork { new_id, .. } => new_id
                .map(|id| id.to_string())
                .unwrap_or_else(|| Uuid::now_v7().to_string()),
        };
        let delegates = self.delegate_mcp_servers(spec.isolate_mcp);
        // Пресеты инструкций принимает все режимы: текст пишет хаб через StartSpec.
        let launch = LaunchSpec {
            executable: &self.cfg.executable,
            exec_dir: &self.exec_dir,
            workdir: &spec.workdir,
            session,
            model: &spec.model,
            effort: &spec.effort,
            permission_mode: &spec.permission_mode,
            instructions: &spec.instructions,
            isolate_mcp: spec.isolate_mcp,
            dil_hint: crate::adapter::dil_guidance::eligible(spec),
            prompt_suggestions: self.prompt_suggestions,
            disable_auto_memory: spec.disable_claude_auto_memory,
        };
        self.isolate_mcp = spec.isolate_mcp;
        self.dil_hint = crate::adapter::dil_guidance::eligible(spec);
        self.disable_auto_memory = spec.disable_claude_auto_memory;
        self.workdir = spec.workdir.clone();
        self.instructions = spec.instructions.clone();
        // The exec manager stages a named Task-1 profile before starting the supervisor.
        let broker = Broker::bind_with(
            &self.exec_dir,
            crate::adapter::canterlot_mcp::ToolSet::for_side(
                spec.fork.as_ref(),
                crate::adapter::canterlot_mcp::ToolSet::ApproveAndLimits,
            ),
            "claude",
        )
        .await?;
        process::write_exec_files_with(
            &launch,
            &self.cfg,
            &self
                .relay_executable
                .clone()
                .unwrap_or(std::env::current_exe()?),
            Some(broker.relay_secret()),
            &delegates,
        )
        .map_err(|error| AdapterError::StartFailed(error.reason()))?;
        self.delegate_mcp_written = delegates.keys().cloned().collect();
        drop(delegates);
        broker.arm();
        self.broker = Some(broker);
        self.queue = Some(
            InputQueue::new(LaunchSettings {
                model: spec.model.clone(),
                effort: spec.effort.clone(),
                permission_mode: spec.permission_mode.clone(),
            })
            .with_control_timeout(self.cfg.timers.control),
        );
        self.limits.set_model(&spec.model);
        let cli = CliProcess::spawn(&launch, &self.cfg, group)
            .await
            .map_err(|error| AdapterError::StartFailed(error.reason()))?;
        let started = Started {
            native_conversation_id: self.native_id.clone(),
            cli_pid: cli.pid,
            cli_start_ticks: cli.start_ticks,
            fresh_fork,
        };
        self.cli = Some(cli);
        Ok(started)
    }
    fn set_stop_grace(&mut self, grace: Duration) {
        self.stop_grace = grace;
    }
    fn set_cli_version_probe(&mut self, deadline: Duration) {
        self.cli_version_probe = deadline;
    }
    fn set_cli_version_cache(&mut self, cache: Option<PathBuf>) {
        self.cli_version_cache = cache;
    }
    fn validate_transmission(&self, input: &Transmission) -> Result<(), &'static str> {
        // Смена инструкций обрабатывается перезапуском CLI, а не управляющими запросами.
        if let Some(change) = input.settings.as_ref()
            && process::needs_restart(&self.instructions, change)
        {
            return Ok(());
        }
        self.queue
            .as_ref()
            .ok_or("cli_not_started")?
            .validate(input.settings.as_ref())
    }
    async fn transmit(&mut self, input: &Transmission, group: &dyn Containment) -> TransmitOutcome {
        let outcome = self.transmit_once(input, group).await;
        if let TransmitOutcome::Accepted(proof) = &outcome {
            let command_id = proof.command_id;
            self.record_cut(command_id);
            // Приём доказан: рецепт израсходован, даже если сопровождение не успело
            // назвать его до байта.
            self.recipe_spent = true;
        }
        if matches!(
            outcome,
            TransmitOutcome::Undetermined | TransmitOutcome::Transmitting
        ) {
            self.unconfirmed.insert(input.command_id);
        }
        outcome
    }
    async fn deliver_decision(
        &mut self,
        request_id: &str,
        decision: &DecisionPayload,
    ) -> DecisionOutcome {
        let Some((kind, payload)) = self.requests.get(request_id) else {
            return DecisionOutcome::NotApplied("request_not_pending".into());
        };
        if !valid_decision(kind, payload, decision) {
            return DecisionOutcome::NotApplied("decision_invalid".into());
        }
        let outcome = self
            .broker
            .as_mut()
            .unwrap()
            .answer(request_id, decision)
            .await;
        if matches!(outcome, DecisionOutcome::Applied(_)) {
            self.requests.remove(request_id);
            self.events.push_back(AdapterEvent::RequestClosed {
                request_id: request_id.into(),
                reason: "answered".into(),
            });
            let allowed = matches!(
                decision,
                DecisionPayload::Permission {
                    behavior: PermissionBehavior::Allow,
                    ..
                }
            );
            self.leave_request_phase(if allowed {
                Phase::RunningTool
            } else {
                Phase::Generating
            });
        }
        outcome
    }
    async fn refuse_request(&mut self, request_id: &str, message: &str) {
        if self.requests.remove(request_id).is_some()
            && let Some(broker) = self.broker.as_mut()
        {
            broker.refuse(request_id, message).await;
        }
    }
    async fn agent_call_result(&mut self, call_id: Uuid, result: AgentCallResult) {
        // Итог вызова пресетов уходит запросившему CLI; чужой итог брокер отбросит.
        let result = crate::adapter::limits_fallback(&mut self.limits_calls, call_id, result);
        if let Some(broker) = self.broker.as_mut() {
            broker.answer_agent_tool(call_id, &result).await;
        }
    }

    /// Сжатие по кнопке: `/compact` уходит вводом через stream-json между ходами,
    /// итог приходит границей `compact_boundary` и доводится `Compacted`.
    async fn compact(&mut self, command: Uuid) -> CompactOutcome {
        if self.compact_pending.is_some() {
            return CompactOutcome::NotApplicable;
        }
        let turn_busy = self
            .queue
            .as_ref()
            .is_some_and(|queue| queue.active().is_some())
            || self.parser.wake_turn_open();
        if turn_busy {
            return CompactOutcome::NotApplicable;
        }
        let Some(cli) = self.cli.as_mut() else {
            return CompactOutcome::Failed;
        };
        if self.exited || self.eof || !self.cli_ready {
            return CompactOutcome::Failed;
        }
        let line = serde_json::json!({
            "type": "user",
            "uuid": command.to_string(),
            "message": {"role": "user", "content": "/compact"},
            "parent_tool_use_id": serde_json::Value::Null,
        });
        if !matches!(
            timeout(self.deadline, cli.write_line(&line)).await,
            Ok(Ok(()))
        ) {
            return CompactOutcome::Failed;
        }
        self.parser.mark_compact_manual(command);
        self.compact_pending = Some((command, Instant::now() + self.compact_timeout));
        self.compact_result_due = false;
        CompactOutcome::Accepted
    }

    /// Влить ожидающее сообщение в идущий ход («Отправить сейчас»): `user`-кадр
    /// пишется между кадрами хода, CLI ставит его в очередь за текущим вызовом
    /// инструмента и отвечает тем же ходом. Живой прогон показал, что
    /// `interrupt(send_now:true)` для этого не годится: он останавливает ход и
    /// стартует влитое сообщение новым ходом (`send_now: "stopped"` в квитанции).
    /// Доказательство — кадр `command_lifecycle` CLI с UUID вливания.
    async fn steer(&mut self, input: &Transmission) -> SteerOutcome {
        if self.queue.as_mut().is_none() {
            return SteerOutcome::Undetermined;
        }
        {
            let queue = self.queue.as_ref().unwrap();
            if queue.is_steer_proven(input.command_id) {
                let kind = queue
                    .steer_proof_kind(input.command_id)
                    .unwrap_or(input::PROOF_KIND_STARTED);
                return SteerOutcome::Accepted(Proof {
                    command_id: input.command_id,
                    kind,
                });
            }
        }
        // Процесса нет или его stdin сломан: вливать некуда, сообщение уйдёт обычным вводом.
        if self.exited || self.eof || self.cli.as_ref().is_none_or(CliProcess::stdin_torn) {
            return SteerOutcome::NotApplicable("cli_unavailable".into());
        }
        if let Err(reason) = self.validate_steer(input) {
            return SteerOutcome::Rejected(reason.into());
        }
        let line = match self.queue.as_mut().unwrap().steer_frame(input) {
            Ok(line) => line,
            Err(_) => return SteerOutcome::Rejected("attachment_unreadable".into()),
        };
        // Разбор кадров никому не переназначается: итог хода принадлежит чужому вводу.
        let written_at = Instant::now();
        if !matches!(
            timeout_at(
                written_at + self.deadline,
                self.cli.as_mut().unwrap().write_line(&line)
            )
            .await,
            Ok(Ok(()))
        ) {
            self.queue.as_mut().unwrap().drop_steer(input.command_id);
            return SteerOutcome::Undetermined;
        }
        let until = written_at + self.deadline;
        loop {
            let queue = self.queue.as_mut().unwrap();
            if queue.is_steer_proven(input.command_id) {
                let kind = queue
                    .steer_proof_kind(input.command_id)
                    .unwrap_or(input::PROOF_KIND_STARTED);
                return SteerOutcome::Accepted(Proof {
                    command_id: input.command_id,
                    kind,
                });
            }
            if self.eof || self.exited {
                self.queue.as_mut().unwrap().drop_steer(input.command_id);
                return SteerOutcome::Undetermined;
            }
            if timeout_at(until, self.pump()).await.is_err() {
                // Кадр записан, процесс жив: доказательство придёт на границе
                // шага идущего хода. Это передача, а не неподтверждённый приём;
                // без доказательства после конца хода ввод станет неподтверждённым.
                // Уже отменённый CLI ввод доказательства не ждёт: отказ лежит в событиях.
                if self.queue.as_ref().unwrap().steer_pending(input.command_id) {
                    self.unconfirmed.insert(input.command_id);
                }
                return SteerOutcome::Transmitting;
            }
        }
    }

    async fn interrupt(&mut self) -> InterruptOutcome {
        if self.exited || self.eof || self.cli.is_none() {
            return InterruptOutcome::NotApplicable;
        }
        let Some(line) = self
            .queue
            .as_mut()
            .and_then(|queue| queue.interrupt_request())
        else {
            return InterruptOutcome::NotApplicable;
        };
        let open: Vec<String> = self.requests.keys().cloned().collect();
        for request_id in &open {
            self.events.push_back(AdapterEvent::RequestClosed {
                request_id: request_id.clone(),
                reason: "interrupted".into(),
            });
        }
        self.requests.clear();
        let outcome = self.interrupt_turn(line).await;
        // Исход неизвестен, карточки супервизор закрыл и решений больше не примет: если
        // ход на самом деле жив, вызовы `approve` не должны ждать вечно. Вызов, который
        // CLI уже отменил сам, брокер забыл, и отказ по нему — пустая операция.
        if matches!(outcome, InterruptOutcome::Undetermined)
            && let Some(broker) = self.broker.as_mut()
        {
            for request_id in &open {
                broker.refuse(request_id, INTERRUPT_REFUSAL).await;
            }
        }
        outcome
    }
    async fn next_event(&mut self) -> AdapterEvent {
        loop {
            self.compact_timed_out();
            if let Some(event) = self.events.pop_front() {
                return event;
            }
            if self.deferred.is_some()
                && !self.deferred_due
                && self.compact_pending.is_none()
                && !self.background_busy()
                && self.queue.as_ref().is_some_and(|q| q.active().is_none())
            {
                self.deferred_due = true;
                return AdapterEvent::DeferredRestartDue;
            }
            self.pump().await;
        }
    }
    async fn apply_deferred(&mut self, group: &dyn Containment) {
        // Перезапуск посреди `/compact` потерял бы сжатие.
        if self.background_busy()
            || self.compact_pending.is_some()
            || self.exited
            || self.eof
            || self.cli.is_none()
            || self.queue.as_ref().is_none_or(|q| q.active().is_some())
        {
            return;
        }
        if let Some(change) = self.take_deferred(None)
            && self.restart_for_instructions(&change, group).await.is_err()
        {
            self.error_block(DEFERRED_FAILED.to_owned());
        }
    }
    async fn close(
        &mut self,
        mode: CloseMode,
        group: &dyn Containment,
    ) -> Result<(), AdapterError> {
        if let Some(broker) = &mut self.broker {
            broker.shutdown().await;
        }
        let Some(cli) = &mut self.cli else {
            return Ok(());
        };
        cli.close_stdin();
        let grace = Duration::from_secs(2);
        let member = Member {
            pid: cli.pid,
            start_ticks: cli.start_ticks,
        };
        if !self.exited {
            // Мягко: EOF, затем SIGTERM (CLI сам гасит деревья Bash и выходит
            // с 143), затем срок stop_grace; SIGKILL — только после него. Stdout
            // читается и здесь: CLI на записи в полный pipe сигнал бы не обработал.
            let exited = match mode {
                CloseMode::Force => Ok(false),
                CloseMode::Graceful => {
                    if drain_until_exit(cli, &mut self.drained, grace).await {
                        Ok(true)
                    } else {
                        match group.signal_member(&member, rustix::process::Signal::TERM) {
                            Ok(_) => {
                                Ok(drain_until_exit(cli, &mut self.drained, self.stop_grace).await)
                            }
                            Err(error) => Err(error),
                        }
                    }
                }
            };
            // Дочитанное разбирается при любом исходе остановки, до возможной ошибки.
            self.feed_drained();
            let Some(cli) = &mut self.cli else {
                return Ok(());
            };
            if !exited? {
                group.signal_member(&member, rustix::process::Signal::KILL)?;
                timeout(grace, cli.wait())
                    .await
                    .map_err(|_| AdapterError::Deadline)??;
            }
            self.exited = true;
        }
        Ok(())
    }
}

/// `parentUuid` записи сообщения N в файле родной сессии. Пустой или отсутствующий
/// родитель значит, что N — первое сообщение сессии: точки разреза нет.
fn parent_of_command(path: &std::path::Path, command_id: &str) -> Option<String> {
    use std::io::BufRead;
    let file = std::fs::File::open(path).ok()?;
    for line in std::io::BufReader::new(file).lines().map_while(Result::ok) {
        let Ok(value) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        if value.get("type").and_then(Value::as_str) != Some("user")
            || value.get("uuid").and_then(Value::as_str) != Some(command_id)
        {
            continue;
        }
        return value
            .get("parentUuid")
            .and_then(Value::as_str)
            .filter(|parent| !parent.is_empty())
            .map(str::to_owned);
    }
    None
}

#[cfg(test)]
mod fork_cut_tests {
    use super::*;

    fn transcript(lines: &[&str]) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("session.jsonl");
        std::fs::write(&path, lines.join("\n")).unwrap();
        dir
    }

    #[test]
    fn the_cut_is_the_parent_of_the_command_record() {
        let dir = transcript(&[
            r#"{"type":"user","uuid":"first","parentUuid":null}"#,
            r#"{"type":"attachment","uuid":"attach","parentUuid":"first"}"#,
            r#"{"type":"user","uuid":"second","parentUuid":"attach"}"#,
        ]);
        let path = dir.path().join("session.jsonl");
        assert_eq!(parent_of_command(&path, "second"), Some("attach".into()));
        // Первое сообщение сессии точки не даёт.
        assert_eq!(parent_of_command(&path, "first"), None);
        // Чужой команды в записи нет.
        assert_eq!(parent_of_command(&path, "third"), None);
    }

    #[test]
    fn cuts_are_reported_only_with_the_negotiated_bit() {
        let mut adapter = ClaudeCodeAdapter::new(
            ClaudeCodeConfig::default(),
            PathBuf::from("/tmp/exec"),
            Duration::from_secs(1),
        );
        let command = Uuid::now_v7();
        adapter.cuts.insert(command, "cut".into());
        // Старый хаб бита не прислал: точку не собираем и не отдаём.
        assert_eq!(adapter.fork_cut(command), None);
        adapter.set_fork_at(true);
        assert_eq!(adapter.fork_cut(command), Some("cut".into()));
    }

    #[test]
    fn a_relaunch_before_the_first_turn_repeats_the_fork_and_after_it_resumes() {
        let mut adapter = ClaudeCodeAdapter::new(
            ClaudeCodeConfig::default(),
            PathBuf::from("/tmp/exec"),
            Duration::from_secs(1),
        );
        let child = Uuid::now_v7();
        adapter.native_id = child.to_string();
        adapter.fork_parent = Some("source".into());
        adapter.fork_cut = Some("cut".into());
        // До init беседа ещё не записана: повторяем тот же форк с тем же id.
        match adapter.relaunch_session() {
            SessionArg::Fork {
                parent,
                new_id,
                cut,
            } => {
                assert_eq!(parent, "source");
                assert_eq!(new_id, Some(child));
                assert_eq!(cut.as_deref(), Some("cut"));
            }
            _ => panic!("before the first turn the fork is repeated"),
        }
        // После init рецепт израсходован: продолжается своя сессия.
        adapter.initialized = true;
        assert!(matches!(
            adapter.relaunch_session(),
            SessionArg::Resume(id) if id == child.to_string()
        ));
        // Приём или намерение передачи до init тоже расходуют рецепт.
        adapter.initialized = false;
        adapter.retire_fork_recipe();
        assert!(matches!(
            adapter.relaunch_session(),
            SessionArg::Resume(id) if id == child.to_string()
        ));
    }
}

#[cfg(test)]
mod context_progress_order_tests {
    use super::*;
    use serde_json::json;

    fn feed(adapter: &mut ClaudeCodeAdapter, frame: Value) {
        adapter.feed(StdoutLine::Line(frame.to_string()));
    }

    fn drain(adapter: &mut ClaudeCodeAdapter) -> Vec<AdapterEvent> {
        adapter.events.drain(..).collect()
    }

    fn progress_at(events: &[AdapterEvent], tokens: u64) -> Option<usize> {
        events.iter().position(|event| {
            matches!(event, AdapterEvent::ContextProgress { context_tokens, .. } if *context_tokens == tokens)
        })
    }

    #[test]
    fn buffered_tool_root_releases_new_model_progress_on_flush() {
        let model_a = "claude-opus-5-5";
        let model_b = "claude-opus-5-6";
        let command_a = Uuid::parse_str("f9ec973c-53f4-4369-9109-786f38fcb361").unwrap();
        let command_b = Uuid::parse_str("22222222-2222-4222-8222-222222222222").unwrap();
        let mut adapter = ClaudeCodeAdapter::new(
            ClaudeCodeConfig::default(),
            PathBuf::from("/tmp/exec"),
            Duration::from_secs(1),
        );
        // Ход A: главный текстовый блок издан сразу, ход закрыт итогом.
        adapter.parser.set_input_command(command_a);
        for frame in [
            json!({"type":"stream_event","parent_tool_use_id":null,"event":{"type":"message_start","message":{"id":"msg_a","role":"assistant","model":model_a,"usage":{"input_tokens":1000}}}}),
            json!({"type":"stream_event","parent_tool_use_id":null,"event":{"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}}),
            json!({"type":"stream_event","parent_tool_use_id":null,"event":{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"A"}}}),
            json!({"type":"stream_event","parent_tool_use_id":null,"event":{"type":"content_block_stop","index":0}}),
            json!({"type":"result","subtype":"success","is_error":false,"user_message_uuids":[command_a.to_string()],"modelUsage":{model_a:{"contextWindow":200000}}}),
        ] {
            feed(&mut adapter, frame);
        }
        let a_events = drain(&mut adapter);
        assert!(
            a_events.iter().any(|event| matches!(
                event,
                AdapterEvent::BlockStarted { model, parent: None, .. } if model == model_a
            )),
            "A root block must be delivered: {a_events:?}"
        );

        // Ход B начинается с единственного вызова инструмента: адаптер держит его
        // до результата, а замер 50 000 новой модели не должен его обогнать.
        adapter.parser.set_input_command(command_b);
        feed(
            &mut adapter,
            json!({"type":"stream_event","parent_tool_use_id":null,"event":{"type":"message_start","message":{"id":"msg_b","role":"assistant","model":model_b,"usage":{"input_tokens":50000}}}}),
        );
        assert!(
            progress_at(&drain(&mut adapter), 50_000).is_none(),
            "new-model progress must wait for its root block"
        );
        for frame in [
            json!({"type":"stream_event","parent_tool_use_id":null,"event":{"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"toolu_b","name":"Bash","input":{}}}}),
            json!({"type":"stream_event","parent_tool_use_id":null,"event":{"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":"{\"command\":\"ls\"}"}}}),
            json!({"type":"stream_event","parent_tool_use_id":null,"event":{"type":"content_block_stop","index":0}}),
        ] {
            feed(&mut adapter, frame);
        }
        let buffered = drain(&mut adapter);
        assert!(
            progress_at(&buffered, 50_000).is_none(),
            "buffered tool root must not be overtaken by its progress: {buffered:?}"
        );
        assert!(
            !buffered.iter().any(|event| matches!(
                event,
                AdapterEvent::BlockStarted { model, kind: BlockKind::ToolCall, .. } if model == model_b
            )),
            "a buffered tool call must not be forced out early: {buffered:?}"
        );

        // Результат инструмента сбрасывает вызов: порядок — корень, прогресс, результат.
        feed(
            &mut adapter,
            json!({"type":"user","parent_tool_use_id":null,"message":{"content":[{"type":"tool_result","tool_use_id":"toolu_b","content":"ok"}]}}),
        );
        let flushed = drain(&mut adapter);
        let root_at = flushed.iter().position(|event| {
            matches!(event, AdapterEvent::BlockStarted {
                kind: BlockKind::ToolCall,
                parent: None,
                model,
                ..
            } if model == model_b)
        });
        let root_at = root_at.expect("flushed B tool root");
        let root_id = match &flushed[root_at] {
            AdapterEvent::BlockStarted { block_id, .. } => *block_id,
            _ => unreachable!(),
        };
        let progress = progress_at(&flushed, 50_000).expect("progress after the root flush");
        let result_at = flushed
            .iter()
            .position(|event| {
                matches!(event, AdapterEvent::BlockStarted {
                    kind: BlockKind::ToolResult,
                    parent: Some(parent),
                    ..
                } if *parent == root_id)
            })
            .expect("tool result of the B call");
        assert!(
            root_at < progress && progress < result_at,
            "root, then progress, then tool result: {flushed:?}"
        );
    }

    fn adapter_after_a_turn() -> ClaudeCodeAdapter {
        let model_a = "claude-opus-5-5";
        let command_a = Uuid::parse_str("f9ec973c-53f4-4369-9109-786f38fcb361").unwrap();
        let mut adapter = ClaudeCodeAdapter::new(
            ClaudeCodeConfig::default(),
            PathBuf::from("/tmp/exec"),
            Duration::from_secs(1),
        );
        adapter.parser.set_input_command(command_a);
        for frame in [
            json!({"type":"stream_event","parent_tool_use_id":null,"event":{"type":"message_start","message":{"id":"msg_a","role":"assistant","model":model_a,"usage":{"input_tokens":1000}}}}),
            json!({"type":"stream_event","parent_tool_use_id":null,"event":{"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}}),
            json!({"type":"stream_event","parent_tool_use_id":null,"event":{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"A"}}}),
            json!({"type":"stream_event","parent_tool_use_id":null,"event":{"type":"content_block_stop","index":0}}),
            json!({"type":"result","subtype":"success","is_error":false,"user_message_uuids":[command_a.to_string()],"modelUsage":{model_a:{"contextWindow":200000}}}),
        ] {
            feed(&mut adapter, frame);
        }
        drain(&mut adapter);
        adapter
    }

    #[test]
    fn text_root_before_buffered_tool_flush_releases_progress() {
        let model_b = "claude-opus-5-6";
        let command_b = Uuid::parse_str("22222222-2222-4222-8222-222222222222").unwrap();
        let mut adapter = adapter_after_a_turn();
        adapter.parser.set_input_command(command_b);
        feed(
            &mut adapter,
            json!({"type":"stream_event","parent_tool_use_id":null,"event":{"type":"message_start","message":{"id":"msg_b","role":"assistant","model":model_b,"usage":{"input_tokens":50000}}}}),
        );
        drain(&mut adapter);
        feed(
            &mut adapter,
            json!({"type":"stream_event","parent_tool_use_id":null,"event":{"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"toolu_b","name":"Bash","input":{}}}}),
        );
        assert!(progress_at(&drain(&mut adapter), 50_000).is_none());
        // Текстовый корень B доходит до вывода раньше сброса вызова: замер — за ним.
        feed(
            &mut adapter,
            json!({"type":"stream_event","parent_tool_use_id":null,"event":{"type":"content_block_start","index":1,"content_block":{"type":"text","text":""}}}),
        );
        let events = drain(&mut adapter);
        let text_at = events
            .iter()
            .position(|event| {
                matches!(event, AdapterEvent::BlockStarted {
                    kind: BlockKind::Text,
                    parent: None,
                    model,
                    ..
                } if model == model_b)
            })
            .expect("B text root reaches output before the tool flush");
        let progress = progress_at(&events, 50_000)
            .expect("progress released right after the first actual B root");
        assert!(text_at < progress, "text root, then progress: {events:?}");
        assert!(
            !events.iter().any(|event| matches!(
                event,
                AdapterEvent::BlockStarted { kind: BlockKind::ToolCall, model, .. } if model == model_b
            )),
            "the tool root is still buffered: {events:?}"
        );
        for frame in [
            json!({"type":"stream_event","parent_tool_use_id":null,"event":{"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":"{\"command\":\"ls\"}"}}}),
            json!({"type":"stream_event","parent_tool_use_id":null,"event":{"type":"content_block_stop","index":0}}),
            json!({"type":"user","parent_tool_use_id":null,"message":{"content":[{"type":"tool_result","tool_use_id":"toolu_b","content":"ok"}]}}),
        ] {
            feed(&mut adapter, frame);
        }
        let flushed = drain(&mut adapter);
        assert!(
            flushed.iter().any(|event| matches!(
                event,
                AdapterEvent::BlockStarted { kind: BlockKind::ToolCall, model, .. } if model == model_b
            )),
            "the tool root flushes on its result: {flushed:?}"
        );
        assert!(
            progress_at(&flushed, 50_000).is_none(),
            "the sample is emitted exactly once: {flushed:?}"
        );
    }

    #[test]
    fn compaction_clears_the_buffered_anchor_for_new_samples() {
        let model_b = "claude-opus-5-6";
        let command_b = Uuid::parse_str("22222222-2222-4222-8222-222222222222").unwrap();
        let mut adapter = adapter_after_a_turn();
        adapter.parser.set_input_command(command_b);
        feed(
            &mut adapter,
            json!({"type":"stream_event","parent_tool_use_id":null,"event":{"type":"message_start","message":{"id":"msg_b","role":"assistant","model":model_b,"usage":{"input_tokens":50000}}}}),
        );
        drain(&mut adapter);
        feed(
            &mut adapter,
            json!({"type":"stream_event","parent_tool_use_id":null,"event":{"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"toolu_b","name":"Bash","input":{}}}}),
        );
        assert!(progress_at(&drain(&mut adapter), 50_000).is_none());
        feed(
            &mut adapter,
            json!({"type":"system","subtype":"compact_boundary","uuid":"b1","compact_metadata":{"trigger":"auto","pre_tokens":50000,"post_tokens":10000}}),
        );
        let boundary = drain(&mut adapter);
        assert!(
            progress_at(&boundary, 50_000).is_none(),
            "the held sample must not survive compaction: {boundary:?}"
        );
        // Новый замер после границы не захватывается якорем до сжатия.
        feed(
            &mut adapter,
            json!({"type":"stream_event","parent_tool_use_id":null,"event":{"type":"message_delta","usage":{"input_tokens":15000}}}),
        );
        let after = drain(&mut adapter);
        assert!(
            progress_at(&after, 15_000).is_some(),
            "a post-compaction sample must not be captured by the stale anchor: {after:?}"
        );
        for frame in [
            json!({"type":"stream_event","parent_tool_use_id":null,"event":{"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":"{\"command\":\"ls\"}"}}}),
            json!({"type":"stream_event","parent_tool_use_id":null,"event":{"type":"content_block_stop","index":0}}),
            json!({"type":"user","parent_tool_use_id":null,"message":{"content":[{"type":"tool_result","tool_use_id":"toolu_b","content":"ok"}]}}),
        ] {
            feed(&mut adapter, frame);
        }
        let flushed = drain(&mut adapter);
        assert!(
            progress_at(&flushed, 50_000).is_none() && progress_at(&flushed, 15_000).is_none(),
            "no stale sample on the later flush: {flushed:?}"
        );
    }
}
