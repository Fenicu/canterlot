//! Адаптер Pi: RPC-процесс через загрузчик canterlot, перевод ленты, ввод с живым
//! доказательством, прерывание и продолжение по файлу сессии.
//!
//! Гейт разрешений — расширение Pi, загружаемое последним: в `ask` он спрашивает
//! владельца, в `read_only` закрывает несвободные вызовы. Адаптер сопоставляет
//! уведомления гейта с карточками, ведёт подтверждения и гасит их при прерывании.

pub mod agentdir;
pub mod assets;
pub mod catalog;
pub mod events;
pub mod failure;
pub mod gate;
pub mod input;
pub mod install;
pub mod process;
#[cfg(feature = "synthetic-adapter")]
pub mod replay;
pub mod rpc;
pub mod sessions;
pub mod version;

pub use assets::{PiAssets, launch_command, write_assets};
pub use catalog::{PiCatalog, PiModel, PiProbeError};
pub use install::{PiInstall, PiInstallError, owner_agent_dir, resolve};

use self::{
    events::{RunMode, Translator},
    gate::{ConfirmAction, Gate, NoticeAction, UiFrame},
    process::{ExecLayout, PiProcess},
    sessions::{ResumeError, check_resume},
};
use crate::adapter::{
    Adapter, AdapterError, AdapterEvent, BlockKind, Capabilities, CloseMode, CompactOutcome,
    DecisionOutcome, DecisionProof, InterruptOutcome, Phase, Proof, SettingsChange, StartSpec,
    Started, SteerOutcome, Support, Transmission, TransmitOutcome, canterlot_mcp::MODE_FREE_TOOLS,
};
use crate::config::PiConfig;
use crate::containment::Containment;
use canterlot_proto::requests::{DecisionPayload, PermissionBehavior};
use serde_json::{Value, json};
use std::{
    collections::VecDeque,
    ffi::OsString,
    fs, io,
    os::unix::fs::PermissionsExt as _,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};
use uuid::Uuid;

const READY_WAIT: Duration = Duration::from_secs(20);
const STOP_GRACE: Duration = Duration::from_secs(5);
const CONTROL_FILE: &str = "pi-control.json";
/// Сколько ждать подтверждение владельца после ответа на диалог Pi.
const DECISION_WAIT: Duration = Duration::from_secs(10);
/// Сколько ждать, пока Pi пришлёт кадр подтверждения для уже открытой карточки.
const CONFIRM_WAIT: Duration = Duration::from_secs(5);

pub struct PiAdapter {
    cfg: PiConfig,
    exec_dir: PathBuf,
    deadline: Duration,
    ready_wait: Duration,
    stop_grace: Duration,
    /// Каталог данных воркера для долговечного корня сессий; по умолчанию выводится из `exec_dir`.
    data_dir: Option<PathBuf>,
    /// Замены окружения для тестов: временный HOME и XDG.
    env_overrides: Vec<(OsString, OsString)>,
    start_attempted: bool,
    proc: Option<PiProcess>,
    assets: Option<PiAssets>,
    translator: Option<Translator>,
    events: VecDeque<AdapterEvent>,
    spec: Option<StartSpec>,
    mode: RunMode,
    model: String,
    effort: String,
    running: bool,
    exited: bool,
    /// Свободные вызовы режима: список пишет воркер, политику держит он, не гейт.
    free_tools: Vec<Value>,
    /// Каталоги, чтение из которых свободный вызов не делает свободным.
    protected_paths: Vec<PathBuf>,
    gate: Gate,
    /// Дополнительные аргументы загрузчика: живые тесты подключают расширения через `-e`.
    extra_args: Vec<OsString>,
}

impl PiAdapter {
    pub fn new(cfg: PiConfig, exec_dir: PathBuf, deadline: Duration) -> Self {
        Self {
            cfg,
            exec_dir,
            deadline,
            ready_wait: READY_WAIT,
            stop_grace: STOP_GRACE,
            data_dir: None,
            env_overrides: Vec::new(),
            start_attempted: false,
            proc: None,
            assets: None,
            translator: None,
            events: VecDeque::new(),
            spec: None,
            mode: RunMode::Owner,
            model: String::new(),
            effort: String::new(),
            running: false,
            exited: false,
            free_tools: Vec::new(),
            protected_paths: Vec::new(),
            gate: Gate::new("", RunMode::Owner),
            extra_args: Vec::new(),
        }
    }

    pub fn with_ready_wait(mut self, wait: Duration) -> Self {
        self.ready_wait = wait;
        self
    }

    /// Явный каталог данных: живые тесты кладут сессии во временный корень.
    pub fn with_data_dir(mut self, dir: PathBuf) -> Self {
        self.data_dir = Some(dir);
        self
    }

    /// Замены окружения процесса: живые тесты не должны касаться настоящего HOME.
    pub fn with_env(mut self, env: Vec<(OsString, OsString)>) -> Self {
        self.env_overrides = env;
        self
    }

    /// Дополнительные аргументы загрузчика: только для живых тестов с `-e`.
    pub fn with_extra_args(mut self, args: Vec<OsString>) -> Self {
        self.extra_args = args;
        self
    }

    fn env(&self, name: &str) -> Option<OsString> {
        self.env_overrides
            .iter()
            .rev()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.clone())
            .or_else(|| std::env::var_os(name))
    }

    fn data_root(&self) -> PathBuf {
        self.data_dir.clone().unwrap_or_else(|| {
            let parent = self.exec_dir.parent();
            match parent.and_then(Path::file_name) {
                Some(name) if name == "executions" => parent
                    .and_then(Path::parent)
                    .unwrap_or(&self.exec_dir)
                    .to_path_buf(),
                _ => self.exec_dir.clone(),
            }
        })
    }

    fn diagnostic(&mut self, kind: &'static str, required: bool) {
        self.events.push_back(AdapterEvent::Diagnostic {
            kind,
            event_type: kind.into(),
            required,
            field_names: Vec::new(),
        });
    }

    fn write_control(&self, mode: RunMode) -> io::Result<()> {
        let path = self
            .assets
            .as_ref()
            .map(|assets| assets.control.clone())
            .unwrap_or_else(|| self.exec_dir.join(CONTROL_FILE));
        let mut control: Value = fs::read(&path)
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_else(|| json!({"version": 1, "nonce": Uuid::new_v4().simple().to_string()}));
        control["version"] = json!(1);
        control["mode"] = json!(mode.as_str());
        control["free_tools"] = Value::Array(self.free_tools.clone());
        control["protected_paths"] = json!(
            self.protected_paths
                .iter()
                .map(|path| path.to_string_lossy().into_owned())
                .collect::<Vec<_>>()
        );
        let temporary = path.with_file_name(format!(".{CONTROL_FILE}.tmp-{}", std::process::id()));
        fs::write(&temporary, control.to_string())?;
        fs::set_permissions(&temporary, fs::Permissions::from_mode(0o600))?;
        fs::rename(&temporary, &path)
    }

    /// Список свободных вызовов режима: встроенные инструменты чтения Pi 1.7.0 и
    /// инструменты canterlot без вопроса. Имя без источника ничего не значит:
    /// гейт сверяет его с `sourceInfo` из `pi.getAllTools()`.
    fn free_tools() -> Vec<Value> {
        let mut tools: Vec<Value> = ["read", "ls", "grep", "find"]
            .into_iter()
            .map(|name| json!({"name": name, "source": format!("builtin:{name}")}))
            .collect();
        for tool in MODE_FREE_TOOLS {
            tools.push(json!({
                "name": format!("mcp__canterlot__{tool}"),
                "source": "builtin:mcp",
            }));
        }
        tools
    }

    fn canonical(path: &Path) -> PathBuf {
        fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
    }

    fn control_nonce(&self) -> String {
        self.assets
            .as_ref()
            .and_then(|assets| fs::read(&assets.control).ok())
            .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
            .and_then(|control| control["nonce"].as_str().map(str::to_owned))
            .unwrap_or_default()
    }

    fn split_model(model: &str) -> Option<(&str, &str)> {
        model.split_once('/')
    }

    async fn request(&mut self, kind: &str, body: Value) -> Result<Value, rpc::RpcError> {
        let proc = self.proc.as_mut().ok_or(rpc::RpcError::Closed)?;
        proc.channel().request(kind, body, self.deadline).await
    }

    async fn request_with_id(
        &mut self,
        id: &str,
        kind: &str,
        body: Value,
    ) -> Result<Value, rpc::RpcError> {
        let proc = self.proc.as_mut().ok_or(rpc::RpcError::Closed)?;
        proc.channel()
            .request_with_id(id, kind, body, self.deadline)
            .await
    }

    async fn get_state(&mut self) -> Result<Value, rpc::RpcError> {
        self.request("get_state", json!({})).await
    }

    async fn handshake(&mut self, nonce: &str) -> Result<(), AdapterError> {
        let wanted = format!("gate-ready:{nonce}");
        let deadline = Instant::now() + self.ready_wait;
        while Instant::now() < deadline {
            let frame = {
                let Some(proc) = self.proc.as_mut() else {
                    return Err(AdapterError::StartFailed("pi_gate_unavailable"));
                };
                match tokio::time::timeout(
                    deadline.saturating_duration_since(Instant::now()),
                    proc.channel().next_event(),
                )
                .await
                {
                    Ok(frame) => frame,
                    Err(_) => break,
                }
            };
            let Some(frame) = frame else {
                break;
            };
            if frame.get("type").and_then(Value::as_str) == Some("extension_ui_request")
                && frame.get("method").and_then(Value::as_str) == Some("setStatus")
                && frame.get("statusKey").and_then(Value::as_str) == Some("canterlot")
                && frame.get("statusText").and_then(Value::as_str) == Some(wanted.as_str())
            {
                return Ok(());
            }
        }
        Err(AdapterError::StartFailed("pi_gate_unavailable"))
    }

    async fn apply_start_settings(
        &mut self,
        spec: &StartSpec,
        mut state: Value,
    ) -> Result<Value, AdapterError> {
        let current = format!(
            "{}/{}",
            state
                .pointer("/model/provider")
                .and_then(Value::as_str)
                .unwrap_or(""),
            state
                .pointer("/model/id")
                .and_then(Value::as_str)
                .unwrap_or(""),
        );
        if !spec.model.is_empty() && current != spec.model {
            let Some((provider, model_id)) = Self::split_model(&spec.model) else {
                return Err(AdapterError::StartFailed("settings_not_applied"));
            };
            self.request(
                "set_model",
                json!({"provider": provider, "modelId": model_id}),
            )
            .await
            .map_err(|_| AdapterError::StartFailed("settings_not_applied"))?;
        }
        if !spec.effort.is_empty()
            && state.get("thinkingLevel").and_then(Value::as_str) != Some(spec.effort.as_str())
        {
            self.request("set_thinking_level", json!({"level": spec.effort}))
                .await
                .map_err(|_| AdapterError::StartFailed("settings_not_applied"))?;
            state = self
                .get_state()
                .await
                .map_err(|_| AdapterError::StartFailed("pi_not_ready"))?;
        }
        self.model = spec.model.clone();
        self.effort = state
            .get("thinkingLevel")
            .and_then(Value::as_str)
            .unwrap_or(&spec.effort)
            .to_owned();
        Ok(state)
    }

    fn session_of(state: &Value) -> Option<String> {
        state
            .get("sessionFile")
            .and_then(Value::as_str)
            .filter(|path| !path.is_empty())
            .map(str::to_owned)
    }

    async fn spawn_process(
        &mut self,
        spec: &StartSpec,
        group: &dyn Containment,
    ) -> Result<Started, AdapterError> {
        let home = self
            .env("HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|| self.exec_dir.clone());
        let (install, owner) = {
            let env = |name: &str| self.env(name);
            (
                resolve(&self.cfg, &home, &env)
                    .map_err(|error| AdapterError::StartFailed(failure::start_code(&error)))?,
                owner_agent_dir(&self.cfg, &home, &env),
            )
        };
        let layout = ExecLayout::new(self.exec_dir.clone(), spec.workdir.clone());
        let assets = write_assets(&self.exec_dir)
            .map_err(|_| AdapterError::StartFailed("exec_dir_failed"))?;
        self.assets = Some(assets);
        let owner_trust =
            spec.instructions.mode == crate::adapter::InstructionMode::Owner && !spec.isolate_mcp;
        agentdir::assemble(
            &owner,
            &layout,
            &agentdir::AgentDirPlan {
                owner_trust,
                instructions: spec.instructions.clone(),
                settings_allowlist: agentdir::SETTINGS_ALLOWLIST,
            },
        )
        .map_err(|_| AdapterError::StartFailed("agent_dir_failed"))?;
        // Каталоги уже существуют: realpath защищённых путей совпадёт с тем, что
        // увидит гейт, разрешая путь аргумента.
        self.free_tools = Self::free_tools();
        self.protected_paths = vec![Self::canonical(&layout.agent_dir), Self::canonical(&owner)];
        self.write_control(self.mode)
            .map_err(|_| AdapterError::StartFailed("exec_dir_failed"))?;
        let nonce = self.control_nonce();
        self.gate = Gate::new(nonce.clone(), self.mode);
        let root = sessions::session_root(&self.data_root(), &spec.execution_id.to_string());
        fs::create_dir_all(&root).map_err(|_| AdapterError::StartFailed("session_root_failed"))?;
        let mut args: Vec<OsString> = vec![
            OsString::from("--agent-dir"),
            layout.agent_dir.clone().into_os_string(),
            OsString::from("--session-dir"),
            root.into_os_string(),
        ];
        if !owner_trust {
            args.push(OsString::from("--no-approve"));
        }
        let fresh_fork = match &spec.fork {
            Some(fork) => {
                args.push(OsString::from("--fork"));
                args.push(fork.parent_native_id.clone().into());
                true
            }
            None => {
                if let Some(native) = &spec.native_conversation_id {
                    check_resume(Path::new(native)).map_err(|error| match error {
                        ResumeError::Missing | ResumeError::Empty | ResumeError::HeaderMismatch => {
                            AdapterError::StartFailed("native_session_missing")
                        }
                    })?;
                    args.push(OsString::from("--session"));
                    args.push(native.clone().into());
                }
                false
            }
        };
        args.extend(self.extra_args.iter().cloned());
        let assets = self
            .assets
            .clone()
            .ok_or(AdapterError::StartFailed("exec_dir_failed"))?;
        let proc = PiProcess::spawn_contained(
            &install,
            &assets,
            args,
            &layout,
            group,
            &self.env_overrides,
        )
        .await
        .map_err(|error| AdapterError::StartFailed(failure::process_start_code(&error)))?;
        let pid = proc.pid;
        let start_ticks = proc.start_ticks;
        self.proc = Some(proc);
        let state = self
            .get_state()
            .await
            .map_err(|_| AdapterError::StartFailed("pi_not_ready"))?;
        self.handshake(&nonce).await?;
        let state = self.apply_start_settings(spec, state).await?;
        let state = if state.get("sessionFile").is_none() {
            self.get_state()
                .await
                .map_err(|_| AdapterError::StartFailed("pi_not_ready"))?
        } else {
            state
        };
        let session =
            Self::session_of(&state).ok_or(AdapterError::StartFailed("pi_no_session_file"))?;
        if spec.native_conversation_id.is_some() {
            check_resume(Path::new(&session))
                .map_err(|_| AdapterError::StartFailed("native_session_missing"))?;
        }
        let mut translator = Translator::new(&session, &self.model);
        translator.set_mode(self.mode);
        self.translator = Some(translator);
        self.spec = Some(spec.clone());
        Ok(Started {
            native_conversation_id: session,
            cli_pid: pid,
            cli_start_ticks: start_ticks,
            fresh_fork,
        })
    }

    async fn apply_settings(
        &mut self,
        change: Option<&SettingsChange>,
    ) -> Result<(), &'static str> {
        let Some(change) = change else {
            return Ok(());
        };
        if let Some(mode) = change.permission_mode.as_deref() {
            let parsed = RunMode::parse(mode).ok_or("settings_not_applied")?;
            if self.mode.tightens_to(parsed) {
                // Сначала отказ открытым подтверждениям, только потом новый режим:
                // иначе владелец мог бы разрешить вызов уже по новым правилам.
                self.invalidate_open(false).await;
            }
            self.write_control(parsed)
                .map_err(|_| "settings_not_applied")?;
            self.mode = parsed;
            self.gate.commit_mode(parsed);
            if let Some(translator) = self.translator.as_mut() {
                translator.set_mode(parsed);
            }
        }
        if let Some(change_instructions) = change.instructions.as_ref() {
            let applied = self
                .spec
                .as_ref()
                .map(|spec| &spec.instructions)
                .is_some_and(|current| current.same_effect(change_instructions));
            if !applied {
                return Err("instructions_change_failed");
            }
        }
        let model = change.model.clone().unwrap_or_else(|| self.model.clone());
        let effort = change.effort.clone().unwrap_or_else(|| self.effort.clone());
        let model_moved = !model.is_empty() && model != self.model;
        if model_moved {
            let (provider, model_id) = Self::split_model(&model).ok_or("settings_not_applied")?;
            let provider = provider.to_owned();
            let model_id = model_id.to_owned();
            let reply = self
                .request(
                    "set_model",
                    json!({"provider": provider, "modelId": model_id}),
                )
                .await
                .map_err(|_| "settings_not_applied")?;
            let got = format!(
                "{}/{}",
                reply.get("provider").and_then(Value::as_str).unwrap_or(""),
                reply.get("id").and_then(Value::as_str).unwrap_or(""),
            );
            if got != model {
                return Err("settings_not_applied");
            }
            self.model = model.clone();
            if let Some(translator) = self.translator.as_mut() {
                translator.set_model(&model);
            }
        }
        if !effort.is_empty() && (effort != self.effort || model_moved) {
            self.request("set_thinking_level", json!({"level": effort}))
                .await
                .map_err(|_| "settings_not_applied")?;
            let state = self.get_state().await.map_err(|_| "settings_not_applied")?;
            let effective = state
                .get("thinkingLevel")
                .and_then(Value::as_str)
                .unwrap_or(&effort);
            if effective != effort {
                self.warning(format!(
                    "Pi принял уровень рассуждений «{effective}» вместо «{effort}»."
                ));
            }
            self.effort = effective.to_owned();
        }
        Ok(())
    }

    fn warning(&mut self, text: String) {
        let block_id = Uuid::now_v7();
        self.events.push_back(AdapterEvent::BlockStarted {
            block_id,
            kind: BlockKind::Warning,
            input_command_id: None,
            parent: None,
            agent: "orchestrator".into(),
            model: self.model.clone(),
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

    async fn transmit_inner(&mut self, input: &Transmission) -> TransmitOutcome {
        if let Err(reason) = self.apply_settings(input.settings.as_ref()).await {
            return TransmitOutcome::Rejected(reason.into());
        }
        let body = match input::prompt_frame(input) {
            Ok(body) => body,
            Err(reason) => return TransmitOutcome::Rejected(reason.into()),
        };
        let id = input::proof_id(input.command_id, input.attempt);
        if let Some(translator) = self.translator.as_mut() {
            translator.begin_run(input.command_id);
        }
        match self.request_with_id(&id, "prompt", body).await {
            Ok(reply) => {
                let disposition = reply
                    .get("disposition")
                    .and_then(Value::as_str)
                    .unwrap_or("started");
                match disposition {
                    "started" => {
                        self.running = true;
                        TransmitOutcome::Accepted(Proof {
                            command_id: input.command_id,
                            kind: "pi_prompt_started",
                        })
                    }
                    "handled" => {
                        self.running = false;
                        if let Some(translator) = self.translator.as_mut() {
                            self.events.extend(translator.handled(input.command_id));
                        }
                        TransmitOutcome::Accepted(Proof {
                            command_id: input.command_id,
                            kind: "pi_prompt_handled",
                        })
                    }
                    "queued" => {
                        self.running = true;
                        self.diagnostic("prompt_queued", false);
                        TransmitOutcome::Accepted(Proof {
                            command_id: input.command_id,
                            kind: "pi_prompt_queued",
                        })
                    }
                    _ => {
                        if let Some(translator) = self.translator.as_mut() {
                            translator.abandon_run();
                        }
                        TransmitOutcome::Rejected("pi_disposition_unknown".into())
                    }
                }
            }
            Err(rpc::RpcError::Refused(text)) => {
                if let Some(translator) = self.translator.as_mut() {
                    translator.abandon_run();
                }
                TransmitOutcome::Rejected(text)
            }
            Err(rpc::RpcError::Timeout) => {
                // Ввод мог быть принят, но ответ потерян: живого доказательства нет.
                self.running = true;
                TransmitOutcome::Undetermined
            }
            Err(_) => {
                if let Some(translator) = self.translator.as_mut() {
                    translator.abandon_run();
                }
                TransmitOutcome::Undetermined
            }
        }
    }

    async fn session_stats(&mut self) -> (u64, u64) {
        let Ok(data) = self.request("get_session_stats", json!({})).await else {
            return (0, 0);
        };
        let tokens = data
            .pointer("/contextUsage/tokens")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let window = data
            .pointer("/contextUsage/contextWindow")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        (tokens, window)
    }

    async fn handle_frame(&mut self, frame: Value) {
        if frame.get("type").and_then(Value::as_str) == Some("extension_ui_request") {
            let nonce = self.gate.nonce().to_owned();
            match gate::classify(&frame, &nonce) {
                UiFrame::Notice(notice) => {
                    let events = match self.translator.as_mut() {
                        Some(translator) => translator.on_gate_notice(&notice),
                        None => Vec::new(),
                    };
                    let action = self.gate.on_notice(&notice);
                    self.absorb(events).await;
                    if let NoticeAction::Open(request_id) = action {
                        let payload = gate::permission_payload(&notice);
                        self.events.push_back(AdapterEvent::RequestOpened {
                            request_id,
                            kind: "permission".into(),
                            payload,
                        });
                        self.events.push_back(AdapterEvent::Phase {
                            phase: Phase::AwaitingPermission,
                            tool_name: None,
                            summary: None,
                        });
                    }
                    return;
                }
                UiFrame::Decision(ack) => {
                    self.gate.on_decision(ack);
                    return;
                }
                UiFrame::Confirm { ui_id, notice } => {
                    match self.gate.on_confirm(&notice.tool_call_id, &ui_id) {
                        ConfirmAction::Attach(_) => {}
                        ConfirmAction::RefuseCancelled => {
                            self.answer_confirm(&ui_id, None).await;
                        }
                        ConfirmAction::Unmatched => {
                            self.answer_confirm(&ui_id, Some(false)).await;
                            self.diagnostic("gate_confirm_unmatched", false);
                        }
                    }
                    return;
                }
                UiFrame::ForeignDialog { ui_id, .. } => {
                    // Диалог чужого расширения в фазах A–B: отменяем, чтобы не завис.
                    self.answer_confirm(&ui_id, None).await;
                    self.diagnostic("foreign_dialog", false);
                    return;
                }
                UiFrame::Other => {}
            }
        }
        let events = match self.translator.as_mut() {
            Some(translator) => translator.on_frame(&frame),
            None => Vec::new(),
        };
        self.absorb(events).await;
    }

    /// Разложить события перевода по очереди и закрыть ход, если он кончился.
    async fn absorb(&mut self, events: Vec<AdapterEvent>) {
        for event in events {
            match event {
                AdapterEvent::RunFinished {
                    input_command_id,
                    usage,
                    end,
                    ..
                } => {
                    let (context_tokens, context_window_tokens) = self.session_stats().await;
                    self.running = false;
                    self.gate.end_abort();
                    self.events.push_back(AdapterEvent::RunFinished {
                        input_command_id,
                        usage,
                        context_tokens,
                        context_window_tokens,
                        end,
                    });
                }
                other => self.events.push_back(other),
            }
        }
        // Вызов исполнился без решения гейта: останавливаем ход. Карточка уже
        // вышла без пометки разрешения.
        if self
            .translator
            .as_mut()
            .and_then(Translator::take_protocol_violation)
            .is_some()
            && !self.gate.aborting()
        {
            let _ = self.interrupt().await;
        }
    }

    /// Ответ на диалог Pi. `None` в `confirmed` — отмена; иначе явное да/нет.
    async fn answer_confirm(&mut self, id: &str, confirmed: Option<bool>) {
        let frame = match confirmed {
            Some(confirmed) => json!({
                "type": "extension_ui_response",
                "id": id,
                "confirmed": confirmed,
            }),
            None => json!({
                "type": "extension_ui_response",
                "id": id,
                "cancelled": true,
            }),
        };
        let Some(proc) = self.proc.as_mut() else {
            return;
        };
        let _ = proc.channel().write_raw(&frame);
        // `write_raw` только буферизует: без сброса Pi не увидит ответ.
        let _ = proc.channel().flush().await;
    }

    /// Отказ от открытых подтверждений и закрытие их карточек.
    async fn invalidate_open(&mut self, cancelled: bool) {
        let out = if cancelled {
            self.gate.begin_abort()
        } else {
            self.gate.tighten()
        };
        for frame in &out.frames {
            let Some(proc) = self.proc.as_mut() else {
                break;
            };
            let _ = proc.channel().write_raw(frame);
        }
        if let Some(proc) = self.proc.as_mut() {
            let _ = proc.channel().flush().await;
        }
        for request_id in out.closed {
            self.events.push_back(AdapterEvent::RequestClosed {
                request_id,
                reason: if cancelled {
                    "interrupted".into()
                } else {
                    "mode_changed".into()
                },
            });
        }
    }

    /// Дождаться кадра подтверждения для уже открытой карточки.
    async fn wait_confirm(&mut self, request_id: &str) -> Option<String> {
        let deadline = Instant::now() + CONFIRM_WAIT;
        loop {
            if let Some(ui_id) = self.gate.ui_of(request_id) {
                return Some(ui_id);
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return None;
            }
            let frame = match self.proc.as_mut() {
                Some(proc) => {
                    match tokio::time::timeout(remaining, proc.channel().next_event()).await {
                        Ok(frame) => frame,
                        Err(_) => return None,
                    }
                }
                None => return None,
            };
            self.handle_frame(frame?).await;
        }
    }

    fn is_idle(&self) -> bool {
        !self.running
    }
}

#[async_trait::async_trait]
impl Adapter for PiAdapter {
    fn capabilities(&self) -> Capabilities {
        Capabilities {
            streaming: Support::Supported,
            resume: Support::Supported,
            interrupt: Support::Supported,
            approvals: Support::Supported,
            questions: Support::Unsupported,
            background_work: Support::Unsupported,
            interrupt_keeps_process: true,
        }
    }

    fn isolates_mcp(&self) -> bool {
        false
    }

    fn validate_transmission(&self, input: &Transmission) -> Result<(), &'static str> {
        input::prompt_frame(input).map(|_| ())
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
        self.mode = RunMode::parse(&spec.permission_mode)
            .ok_or(AdapterError::StartFailed("unknown_permission_mode"))?;
        self.spawn_process(spec, group).await
    }

    async fn transmit(
        &mut self,
        input: &Transmission,
        _group: &dyn Containment,
    ) -> TransmitOutcome {
        if self.proc.is_none() || self.exited {
            return TransmitOutcome::Undetermined;
        }
        self.transmit_inner(input).await
    }

    async fn deliver_decision(
        &mut self,
        request_id: &str,
        decision: &DecisionPayload,
    ) -> DecisionOutcome {
        if self.proc.is_none() || self.exited {
            return DecisionOutcome::NotApplied("request_not_pending".into());
        }
        let allowed = match decision {
            DecisionPayload::Permission {
                behavior: PermissionBehavior::Allow,
                ..
            } => true,
            DecisionPayload::Permission { .. } => false,
            DecisionPayload::Question { .. } => {
                return DecisionOutcome::NotApplied("permission_not_supported".into());
            }
        };
        let Ok((tool_call_id, ui_id)) = self.gate.target(request_id) else {
            return DecisionOutcome::NotApplied("request_not_pending".into());
        };
        let ui_id = match ui_id {
            Some(ui_id) => ui_id,
            None => match self.wait_confirm(request_id).await {
                Some(ui_id) => ui_id,
                None => return DecisionOutcome::Undetermined,
            },
        };
        self.gate.mark_answered(request_id);
        self.answer_confirm(&ui_id, Some(allowed)).await;
        // Доказательство — подтверждение гейта по тому же `toolCallId`, а не
        // запись в stdin: она лишь буферизуется и может потеряться.
        let deadline = Instant::now() + DECISION_WAIT;
        loop {
            if let Some(ack_allowed) = self.gate.take_ack(&tool_call_id) {
                self.events.push_back(AdapterEvent::Phase {
                    phase: if allowed && ack_allowed {
                        Phase::RunningTool
                    } else {
                        Phase::Generating
                    },
                    tool_name: None,
                    summary: None,
                });
                return DecisionOutcome::Applied(DecisionProof {
                    proof_kind: "pi_permission_ack".into(),
                    payload: json!({
                        "request_id": request_id,
                        "tool_call_id": tool_call_id,
                        "decision_kind": if allowed { "allow" } else { "deny" },
                    }),
                });
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return DecisionOutcome::Undetermined;
            }
            let frame = match self.proc.as_mut() {
                Some(proc) => {
                    match tokio::time::timeout(remaining, proc.channel().next_event()).await {
                        Ok(frame) => frame,
                        Err(_) => return DecisionOutcome::Undetermined,
                    }
                }
                None => return DecisionOutcome::Undetermined,
            };
            let Some(frame) = frame else {
                return DecisionOutcome::Undetermined;
            };
            self.handle_frame(frame).await;
        }
    }

    async fn interrupt(&mut self) -> InterruptOutcome {
        if self.is_idle() || self.proc.is_none() || self.exited {
            return InterruptOutcome::NotApplicable;
        }
        // Сначала отказ открытым и будущим подтверждениям гейта, затем `abort`:
        // Pi разрешает confirm отменой, а новый confirm до `agent_settled` тоже
        // должен получить отмену, а не ждать владельца.
        self.invalidate_open(true).await;
        if self.request("clear_queue", json!({})).await.is_err() {
            return InterruptOutcome::Undetermined;
        }
        match self.request("abort", json!({})).await {
            Ok(_) => InterruptOutcome::Acknowledged,
            Err(_) => InterruptOutcome::Undetermined,
        }
    }

    async fn steer(&mut self, _input: &Transmission) -> SteerOutcome {
        SteerOutcome::NotApplicable("steer_not_supported".into())
    }

    async fn compact(&mut self, _command: Uuid) -> CompactOutcome {
        CompactOutcome::NotApplicable
    }

    async fn next_event(&mut self) -> AdapterEvent {
        loop {
            if let Some(event) = self.events.pop_front() {
                if matches!(event, AdapterEvent::RunFinished { .. }) {
                    self.running = false;
                }
                return event;
            }
            let frame = match self.proc.as_mut() {
                Some(proc) => proc.channel().next_event().await,
                None => None,
            };
            match frame {
                Some(frame) => self.handle_frame(frame).await,
                None => {
                    if self.exited {
                        self.events.push_back(AdapterEvent::ProcessExited {
                            code: None,
                            signal: None,
                        });
                        continue;
                    }
                    self.exited = true;
                    let stderr = self
                        .proc
                        .as_ref()
                        .map(process::PiProcess::stderr_tail)
                        .unwrap_or_default();
                    if let Some(kind) = failure::exit_cause(&stderr) {
                        self.diagnostic(kind, false);
                    }
                    let status = match self.proc.as_mut() {
                        Some(proc) => proc.wait().await,
                        None => None,
                    };
                    use std::os::unix::process::ExitStatusExt as _;
                    self.events.push_back(AdapterEvent::ProcessExited {
                        code: status.and_then(|status| status.code()),
                        signal: status.and_then(|status| status.signal()),
                    });
                }
            }
        }
    }

    fn set_stop_grace(&mut self, grace: Duration) {
        self.stop_grace = grace;
    }

    async fn close(
        &mut self,
        mode: CloseMode,
        _group: &dyn Containment,
    ) -> Result<(), AdapterError> {
        let Some(proc) = self.proc.take() else {
            return Ok(());
        };
        proc.close(mode, self.stop_grace).await;
        self.exited = true;
        Ok(())
    }
}
