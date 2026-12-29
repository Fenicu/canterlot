//! Двойник Pi `--mode rpc` для герметичных тестов: проигрывает записанные кадры
//! этапа 0 и отвечает на служебные команды адаптера. Только тесты и ручной прогон
//! (feature `synthetic-adapter`).
//!
//! Сценарий — JSONL фикстура: строки `> {…}` — записанный ввод, остальные строки —
//! ответы и события между вводами. Ответы переписываются на id текущего запроса,
//! путь сессии — на файл, созданный двойником.

use serde_json::{Value, json};
use std::{
    io::Write as _,
    path::{Path, PathBuf},
    process::ExitCode,
    time::Duration,
};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::{UnixListener, UnixStream};
use uuid::Uuid;

const START_WAIT: Duration = Duration::from_millis(50);
/// Экземпляр рантайма двойника: замена сессии в сценарии называет следующий.
const TEST_RUNTIME: &str = "runtime-test";

fn synthetic_compaction_result(tokens: u64) -> Value {
    json!({
        "summary": "synthetic summary",
        "firstKeptEntryId": "entry-synthetic",
        "tokensBefore": tokens,
        "estimatedTokensAfter": 10,
    })
}

#[derive(Debug)]
pub struct Step {
    pub input: Value,
    pub outputs: Vec<Value>,
}

#[derive(Debug, Default)]
pub struct Scenario {
    pub steps: Vec<Step>,
}

impl Scenario {
    pub fn load(path: &Path) -> std::io::Result<Self> {
        let text = std::fs::read_to_string(path)?;
        Ok(Self::parse(&text))
    }

    pub fn parse(text: &str) -> Self {
        let mut steps = Vec::new();
        let mut current: Option<Step> = None;
        for line in text.lines() {
            if let Some(input) = line.strip_prefix("> ") {
                if let Some(step) = current.take() {
                    steps.push(step);
                }
                if let Ok(input) = serde_json::from_str(input) {
                    current = Some(Step {
                        input,
                        outputs: Vec::new(),
                    });
                }
                continue;
            }
            if let Some(step) = current.as_mut()
                && let Ok(frame) = serde_json::from_str(line)
            {
                step.outputs.push(frame);
            }
        }
        if let Some(step) = current {
            steps.push(step);
        }
        Self { steps }
    }

    fn take(&mut self, kind: &str) -> Option<Step> {
        let position = self
            .steps
            .iter()
            .position(|step| step.input.get("type").and_then(Value::as_str) == Some(kind))?;
        Some(self.steps.remove(position))
    }
}

#[derive(Default)]
struct Options {
    script: Option<PathBuf>,
    log: Option<PathBuf>,
    session: Option<PathBuf>,
    session_dir: Option<PathBuf>,
    control: Option<PathBuf>,
    exit_on_delta: bool,
    exit_on: Option<String>,
    queued_prompt: bool,
    model_mismatch: bool,
    /// Модель, которой нет в живом реестре свежего процесса: `set_model` для
    /// неё отказывает, а на возобновлённом — отвечает успехом, не меняя модель.
    missing_model: Option<String>,
    /// Возобновлённый процесс стартует с чужой моделью и не меняет её по `set_model`.
    resumed_wrong_model: bool,
    /// Процесс поднят с `--session`: продолжение прежнего файла.
    resumed: bool,
    clear_steer: Option<String>,
    compact_refused: bool,
    auto_compaction: Option<String>,
    /// Барьер перед `compaction_end`/`response`: двойник отдаёт `compaction_start`
    /// и ждёт одно подключение к сокету, чтобы тест отпустил конец сжатия сам.
    compact_gate: Option<PathBuf>,
    /// Перед настоящим ответом `compact` прислать устаревший успех с чужим id.
    compact_stale_success: bool,
    /// Перед настоящим ответом `compact` прислать ответ другого RPC.
    compact_other_rpc: bool,
    /// Начать ручное сжатие и сразу выйти, не закрывая эпизод.
    compact_exit_after_start: bool,
    /// Номер вызова `set_model` (с единицы), на котором двойник лжёт об
    /// успехе: отвечает запрошенной моделью, не меняя состояние.
    lie_model_call: Option<u32>,
    /// Номер вызова `set_model`, на котором двойник меняет модель, но не
    /// отвечает (поздний/потерянный ответ).
    lost_model_reply_call: Option<u32>,
    /// Номер вызова `set_model`, на котором двойник меняет модель и затем
    /// отвечает отказом.
    mutate_refuse_model_call: Option<u32>,
    /// Отказать только в первом `prompt`, последующие пропускать.
    prompt_refused_once: bool,
    /// Ответить на `prompt` успехом с неизвестным disposition.
    prompt_unknown_disposition: bool,
    /// После первого обработанного запроса закрыть stdin, оставив stdout живым:
    /// ждём подключения к `break-release.sock`, затем заменяем процесс.
    break_stdin_gate: Option<PathBuf>,
    /// Закрыть stdin по внешнему сигналу после любых стартовых RPC.
    break_stdin_on_demand: Option<PathBuf>,
    prompt_refused: bool,
    text_only_model: bool,
    no_relay: bool,
    /// Файл-метка: если существует, двойник удаляет его и выходит до готовности.
    /// Нужен, чтобы проверить провал перезапуска и запасной запуск.
    fail_once: Option<PathBuf>,
    /// Каталог ручного пропуска ответа `get_session_stats`: двойник пишет
    /// `stats-requested` и ждёт `stats-release`, чтобы тест успел бросить
    /// `next_event` на ожидании ответа.
    stats_gate: Option<PathBuf>,
    /// Каталог ручного пропуска ответа `prompt`: двойник пишет
    /// `prompt-requested` и ждёт `prompt-release`, чтобы тест успел получить
    /// срок адаптера раньше ответа. Режим `prompt_gate_all` держит все кадры
    /// шага, `prompt_response_late` — только кадры ответа, остальные идут сразу.
    prompt_gate: Option<PathBuf>,
    prompt_gate_all: bool,
    prompt_response_late: Option<PathBuf>,
    /// Чужой диалог приходит до ответа на первый `get_state`: старт обязан
    /// погасить его отменой, иначе Pi не ответит.
    foreign_during_start: bool,
    /// Двойник игнорирует SIGTERM и не выходит по EOF stdin: нужен для проверки
    /// жизненного цикла, где смерть процесса доказывается только управляемым
    /// освобождением, а не отправкой сигнала или закрытием канала.
    stay_alive: bool,
    /// Датаграмма положительного рукопожатия: после установки обработчика
    /// SIGTERM и записи старта двойник отправляет `ready` до любой асинхронной
    /// подготовки, чтобы тест не угадывал готовность по времени.
    lifecycle_ready_sock: Option<PathBuf>,
}

fn parse_options(args: &[String]) -> Options {
    let mut options = Options::default();
    let mut index = 0;
    while index < args.len() {
        let value = |index: usize| args.get(index + 1).cloned().unwrap_or_default();
        match args[index].as_str() {
            "--script" => options.script = Some(value(index).into()),
            "--log" => options.log = Some(value(index).into()),
            "--session" => {
                options.session = Some(value(index).into());
                options.resumed = true;
            }
            "--session-dir" => options.session_dir = Some(value(index).into()),
            "--control" => options.control = Some(value(index).into()),
            "--exit-on" => options.exit_on = Some(value(index)),
            "--exit-on-delta" => options.exit_on_delta = true,
            "--queued-prompt" => options.queued_prompt = true,
            "--model-mismatch" => options.model_mismatch = true,
            "--missing-model" => options.missing_model = Some(value(index)),
            "--resumed-wrong-model" => options.resumed_wrong_model = true,
            "--clear-steer" => options.clear_steer = Some(value(index)),
            "--compact-refused" => options.compact_refused = true,
            "--fixture-auto-compaction" => {
                options.auto_compaction = Some(value(index));
                index += 1;
            }
            "--compact-gate" => options.compact_gate = Some(value(index).into()),
            "--compact-stale-success" => options.compact_stale_success = true,
            "--compact-other-rpc" => options.compact_other_rpc = true,
            "--compact-exit-after-start" => options.compact_exit_after_start = true,
            "--break-stdin-gate" => options.break_stdin_gate = Some(value(index).into()),
            "--break-stdin-on-demand" => options.break_stdin_on_demand = Some(value(index).into()),
            "--prompt-refused" => options.prompt_refused = true,
            "--prompt-refused-once" => options.prompt_refused_once = true,
            "--prompt-unknown-disposition" => options.prompt_unknown_disposition = true,
            "--lie-model-call" => {
                options.lie_model_call = value(index).parse().ok();
                index += 1;
            }
            "--lost-model-reply-call" => {
                options.lost_model_reply_call = value(index).parse().ok();
                index += 1;
            }
            "--mutate-refuse-model-call" => {
                options.mutate_refuse_model_call = value(index).parse().ok();
                index += 1;
            }
            "--text-only-model" => options.text_only_model = true,
            "--no-relay" => options.no_relay = true,
            "--fail-once" => options.fail_once = Some(value(index).into()),
            "--stats-gate" => options.stats_gate = Some(value(index).into()),
            "--prompt-gate" => options.prompt_gate = Some(value(index).into()),
            "--prompt-gate-all" => {
                options.prompt_gate_all = true;
                options.prompt_gate = Some(value(index).into());
            }
            "--prompt-response-late" => options.prompt_response_late = Some(value(index).into()),
            "--foreign-during-start" => options.foreign_during_start = true,
            "--stay-alive" => options.stay_alive = true,
            "--lifecycle-ready-sock" => {
                options.lifecycle_ready_sock = Some(value(index).into());
                index += 1;
            }
            // Значения аргументов загрузчика пропускаем вместе с флагом.
            "--agent-dir" | "--fork" | "--append-system-prompt" => index += 1,
            // Флаг выключения поиска контекстных файлов: двойнику он не нужен,
            // но старт с ним обязан быть принят.
            "--no-context-files" => {}
            _ => {}
        }
        index += 1;
    }
    options
}

struct Fake {
    options: Options,
    scenario: Scenario,
    session: PathBuf,
    session_id: String,
    nonce: String,
    model_provider: String,
    model_id: String,
    thinking: String,
    out: tokio::io::Stdout,
    stop: bool,
    /// Соединение relay, как у настоящего Pi: готовность старта ждёт его.
    _relay: Option<UnixStream>,
    foreign_started: bool,
    /// Пропуск `prompt` уже дан один раз: следующие шаги идут без ожидания.
    prompt_gate_released: bool,
    /// Пропуск барьера `compact` уже дан один раз.
    compact_gate_released: bool,
    stdin_broken: bool,
    set_model_calls: u32,
    prompt_refused_once_done: bool,
    prompt_seen: bool,
    last_stats_id: Option<String>,
}

impl Fake {
    async fn send(&mut self, frame: Value) -> bool {
        self.write(frame).await
    }

    async fn write(&mut self, frame: Value) -> bool {
        let delta = frame.get("type").and_then(Value::as_str) == Some("message_update")
            && frame
                .pointer("/assistantMessageEvent/type")
                .and_then(Value::as_str)
                == Some("text_delta");
        let line = frame.to_string();
        let ok = self.out.write_all(line.as_bytes()).await.is_ok()
            && self.out.write_all(b"\n").await.is_ok()
            && self.out.flush().await.is_ok();
        if ok && delta && self.options.exit_on_delta {
            self.stop = true;
        }
        ok
    }

    fn session_state(&self) -> Value {
        json!({
            "model": {
                "id": self.model_id,
                "name": "Shared",
                "api": "openai-completions",
                "provider": self.model_provider,
                "reasoning": true,
                "input": if self.options.text_only_model {
                    json!(["text"])
                } else {
                    json!(["text", "image"])
                },
                "contextWindow": 32000,
                "maxTokens": 100,
            },
            "thinkingLevel": self.thinking,
            "isStreaming": false,
            "isCompacting": false,
            "steeringMode": "one-at-a-time",
            "followUpMode": "one-at-a-time",
            "sessionFile": self.session.to_string_lossy(),
            "sessionId": self.session_id,
            "autoCompactionEnabled": true,
            "messageCount": 1,
            "pendingMessageCount": 0,
        })
    }

    fn stats(&self) -> Value {
        json!({
            "sessionFile": self.session.to_string_lossy(),
            "sessionId": self.session_id,
            "tokens": {"input": 70, "output": 20, "cacheRead": 30, "cacheWrite": 0, "total": 120},
            "cost": {"input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0, "total": 0},
            "contextUsage": {"tokens": 42, "contextWindow": 32000, "percent": 0.13},
        })
    }

    fn rewrite(&self, mut frame: Value, id: &str) -> Value {
        if frame.get("type").and_then(Value::as_str) == Some("response") {
            frame["id"] = if frame["id"] == "previous_stats" {
                json!(self.last_stats_id)
            } else {
                json!(id)
            };
        }
        if let Some(path) = frame
            .pointer_mut("/data/sessionFile")
            .filter(|value| value.is_string())
        {
            *path = json!(self.session.to_string_lossy());
        }
        self.rewrite_gate_nonce(&mut frame);
        frame
    }

    /// Фикстура записана с nonce стенда, а адаптер пишет свой: подменяем его в
    /// уведомлениях гейта и заголовке подтверждения, иначе кадры станут чужими.
    fn rewrite_gate_nonce(&self, frame: &mut Value) {
        if frame.get("type").and_then(Value::as_str) != Some("extension_ui_request") {
            return;
        }
        let method = frame.get("method").and_then(Value::as_str).unwrap_or("");
        let rewrite_message = |message: &mut Value| {
            let Some(text) = message.as_str() else {
                return;
            };
            let Ok(mut value) = serde_json::from_str::<Value>(text) else {
                return;
            };
            if value.get("marker").is_none() {
                return;
            }
            value["nonce"] = json!(self.nonce);
            if value.get("runtime").is_none() {
                value["runtime"] = json!(TEST_RUNTIME);
            }
            *message = json!(value.to_string());
        };
        match method {
            "notify" => {
                if let Some(message) = frame.get_mut("message") {
                    rewrite_message(message);
                }
            }
            "confirm" => {
                let titled = frame
                    .get("title")
                    .and_then(Value::as_str)
                    .is_some_and(|title| title.starts_with("canterlot.permission:"));
                if titled {
                    frame["title"] = json!(format!("canterlot.permission:{}", self.nonce));
                }
                if let Some(message) = frame.get_mut("message") {
                    rewrite_message(message);
                }
            }
            "select" | "input" => {
                let titled = frame
                    .get("title")
                    .and_then(Value::as_str)
                    .is_some_and(|title| title.starts_with("canterlot.question:"));
                if titled {
                    frame["title"] = json!(format!("canterlot.question:{}", self.nonce));
                }
            }
            _ => {}
        }
    }

    async fn emit_step(&mut self, step: Step, id: &str) {
        for frame in step.outputs {
            if self.stop {
                return;
            }
            let frame = self.rewrite(frame, id);
            if !self.send(frame).await {
                return;
            }
        }
    }

    /// Метка и ожидание пропуска кадра `prompt`: слушатель связывается до
    /// метки, поэтому тест, увидев метку, может подключиться сразу; одно
    /// подключение — пропуск, дальше шаги идут без ожидания. Никаких
    /// опросов готовности: готовность — это само подключение.
    async fn hold_prompt(&mut self, dir: &Path) {
        if self.prompt_gate_released {
            return;
        }
        let _ = std::fs::create_dir_all(dir);
        let socket = dir.join("prompt-release.sock");
        let _ = std::fs::remove_file(&socket);
        let listener = UnixListener::bind(&socket);
        let _ = std::fs::write(dir.join("prompt-requested"), b"");
        if let Ok(listener) = listener {
            let _ = listener.accept().await;
            let _ = std::fs::remove_file(&socket);
        }
        self.prompt_gate_released = true;
    }

    /// Барьер медленного сжатия: метка появляется после отправки
    /// `compaction_start`, а `compaction_end` и ответ ждут подключения к сокету.
    async fn hold_compact(&mut self, dir: &Path) {
        if self.compact_gate_released {
            return;
        }
        let _ = std::fs::create_dir_all(dir);
        let socket = dir.join("compact-release.sock");
        let _ = std::fs::remove_file(&socket);
        let listener = UnixListener::bind(&socket);
        let _ = std::fs::write(dir.join("compact-hold"), b"");
        if let Ok(listener) = listener {
            let _ = listener.accept().await;
            let _ = std::fs::remove_file(&socket);
        }
        self.compact_gate_released = true;
    }

    /// Шаг `compact` с барьером перед концом и ответом. Начало эпизода уходит
    /// до барьера, поэтому тест видит настоящий старт, не отпуская завершение.
    async fn emit_gated_compact(&mut self, step: Step, id: &str) {
        let Some(dir) = self.options.compact_gate.clone() else {
            self.emit_step(step, id).await;
            return;
        };
        let mut held = false;
        for frame in step.outputs {
            if self.stop {
                return;
            }
            let kind = frame.get("type").and_then(Value::as_str).unwrap_or("");
            if !held && matches!(kind, "compaction_end" | "response") {
                self.hold_compact(&dir).await;
                held = true;
            }
            if !self.send(self.rewrite(frame, id)).await {
                return;
            }
        }
    }

    /// Закрыть читающий конец stdin после первого ответа, оставив stdout
    /// открытым: процесс заменяется на спящего держателя stdout через `exec`.
    async fn break_stdin(&mut self, dir: &Path) {
        if self.stdin_broken {
            return;
        }
        let _ = std::fs::create_dir_all(dir);
        let socket = dir.join("break-release.sock");
        let _ = std::fs::remove_file(&socket);
        let listener = UnixListener::bind(&socket);
        let _ = std::fs::write(dir.join("break-ready"), b"");
        if let Ok(listener) = listener {
            let _ = listener.accept().await;
            let _ = std::fs::remove_file(&socket);
        }
        self.replace_stdin(dir);
    }

    fn replace_stdin(&mut self, dir: &Path) {
        let marker = dir.join("stdin-broken");
        use std::os::unix::process::CommandExt as _;
        let _ = std::process::Command::new("sh")
            .arg("-c")
            .arg("touch \"$1\"; exec sleep 300")
            .arg("sh")
            .arg(&marker)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::inherit())
            .stderr(std::process::Stdio::inherit())
            .exec();
        self.stdin_broken = true;
    }

    async fn send_stale_compact_success(&mut self) {
        self.send(json!({
            "id": "stale_compact",
            "type": "response",
            "command": "compact",
            "success": true,
            "data": synthetic_compaction_result(1),
        }))
        .await;
    }

    async fn send_other_rpc_response(&mut self) {
        self.send(json!({
            "id": "other_rpc",
            "type": "response",
            "command": "get_state",
            "success": true,
            "data": {},
        }))
        .await;
    }

    /// Шаг `prompt` с ручным пропуском: обычный режим держит ответ и всё после
    /// него последним кадром шага, `prompt_response_late` — только ответы.
    async fn emit_gated_prompt(&mut self, step: Step, id: &str) {
        let is_response =
            |frame: &Value| frame.get("type").and_then(Value::as_str) == Some("response");
        if let Some(dir) = self.options.prompt_response_late.clone() {
            let mut held = Vec::new();
            for frame in step.outputs {
                if self.stop {
                    return;
                }
                if is_response(&frame) {
                    held.push(frame);
                } else if !self.send(self.rewrite(frame, id)).await {
                    return;
                }
            }
            self.hold_prompt(&dir).await;
            for frame in held {
                if self.stop || !self.send(self.rewrite(frame, id)).await {
                    return;
                }
            }
            return;
        }
        let Some(dir) = self.options.prompt_gate.clone() else {
            self.emit_step(step, id).await;
            return;
        };
        if self.options.prompt_gate_all {
            self.hold_prompt(&dir).await;
        }
        for frame in step.outputs {
            if self.stop {
                return;
            }
            if is_response(&frame) && !self.options.prompt_gate_all {
                self.hold_prompt(&dir).await;
            }
            if !self.send(self.rewrite(frame, id)).await {
                return;
            }
        }
    }

    async fn refuse(&mut self, id: &str, command: &str, error: &str) {
        let frame = json!({
            "id": id,
            "type": "response",
            "command": command,
            "success": false,
            "error": error,
        });
        self.send(frame).await;
    }

    async fn respond(&mut self, id: &str, command: &str, data: Value) {
        let frame = json!({
            "id": id,
            "type": "response",
            "command": command,
            "success": true,
            "data": data,
        });
        self.send(frame).await;
    }

    async fn handle(&mut self, frame: &Value) -> bool {
        let kind = frame
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        let id = frame
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        if self.options.exit_on.as_deref() == Some(kind.as_str()) {
            return false;
        }
        match kind.as_str() {
            "prompt" => {
                self.prompt_seen = true;
                let refuse_once =
                    self.options.prompt_refused_once && !self.prompt_refused_once_done;
                if self.options.prompt_refused || refuse_once {
                    if refuse_once {
                        self.prompt_refused_once_done = true;
                    }
                    self.refuse(
                        &id,
                        "prompt",
                        "Cannot submit a prompt while compaction is in progress. Wait for compaction to finish and retry.",
                    )
                    .await;
                    return true;
                }
                if self.options.prompt_unknown_disposition {
                    self.respond(&id, "prompt", json!({"disposition": "mystery"}))
                        .await;
                    return true;
                }
                if self.options.queued_prompt {
                    self.respond(&id, "prompt", json!({"disposition": "queued"}))
                        .await;
                    self.send(json!({"type": "agent_start"})).await;
                    self.send(json!({"type": "agent_settled", "aborted": false}))
                        .await;
                    return true;
                }
                if let Some(step) = self.scenario.take("prompt") {
                    if self.options.prompt_gate.is_some()
                        || self.options.prompt_response_late.is_some()
                    {
                        self.emit_gated_prompt(step, &id).await;
                    } else {
                        self.emit_step(step, &id).await;
                    }
                } else {
                    self.respond(&id, "prompt", json!({"disposition": "started"}))
                        .await;
                    self.send(json!({"type": "agent_start"})).await;
                    self.send(json!({"type": "agent_settled", "aborted": false}))
                        .await;
                }
            }
            "compact" => {
                if self.options.compact_stale_success {
                    self.send_stale_compact_success().await;
                }
                if self.options.compact_other_rpc {
                    self.send_other_rpc_response().await;
                }
                if self.options.compact_exit_after_start {
                    self.send(json!({"type": "compaction_start", "reason": "manual"}))
                        .await;
                    if let Some(dir) = self.options.compact_gate.clone() {
                        self.hold_compact(&dir).await;
                    }
                    return false;
                }
                if self.options.compact_refused {
                    if let Some(dir) = self.options.compact_gate.clone()
                        && !self.compact_gate_released
                    {
                        self.hold_compact(&dir).await;
                    }
                    self.refuse(&id, "compact", "Nothing to compact (session too small)")
                        .await;
                } else if let Some(step) = self.scenario.take("compact") {
                    if self.options.compact_gate.is_some() {
                        self.emit_gated_compact(step, &id).await;
                    } else {
                        self.emit_step(step, &id).await;
                    }
                } else {
                    self.respond(&id, "compact", synthetic_compaction_result(120))
                        .await;
                }
            }
            "abort" | "steer" | "new_session" | "switch_session" | "fork" => {
                if let Some(step) = self.scenario.take(&kind) {
                    self.emit_step(step, &id).await;
                } else {
                    self.respond(&id, &kind, Value::Null).await;
                }
            }
            // Ответ на диалог гейта не имеет своего `id` команды: проигрываем
            // записанные следом кадры.
            "extension_ui_response" => {
                if let Some(step) = self.scenario.take("extension_ui_response") {
                    self.emit_step(step, "").await;
                }
            }
            "clear_queue" => {
                let steering = self
                    .options
                    .clear_steer
                    .clone()
                    .map(|text| json!([text]))
                    .unwrap_or_else(|| json!([]));
                self.respond(
                    &id,
                    "clear_queue",
                    json!({"steering": steering, "followUp": []}),
                )
                .await;
            }
            "get_state" => {
                if self.options.foreign_during_start && !self.foreign_started {
                    self.foreign_started = true;
                    self.send(json!({
                        "type": "extension_ui_request",
                        "id": "start-dialog",
                        "method": "confirm",
                        "title": "Owner extension",
                        "message": "Approve the start?",
                    }))
                    .await;
                }
                let mut state = self.session_state();
                if let Some(value) = self.options.auto_compaction.as_deref() {
                    if value == "missing" {
                        state
                            .as_object_mut()
                            .unwrap()
                            .remove("autoCompactionEnabled");
                    } else {
                        state["autoCompactionEnabled"] = serde_json::from_str(value).unwrap();
                    }
                }
                self.respond(&id, "get_state", state).await;
            }
            "set_model" => {
                let provider = frame
                    .get("provider")
                    .and_then(Value::as_str)
                    .unwrap_or("mock")
                    .to_owned();
                let model_id = frame
                    .get("modelId")
                    .and_then(Value::as_str)
                    .unwrap_or("m")
                    .to_owned();
                let requested = format!("{provider}/{model_id}");
                self.set_model_calls += 1;
                let call = self.set_model_calls;
                if self.options.missing_model.as_deref() == Some(requested.as_str())
                    && !self.options.resumed
                {
                    self.refuse(&id, "set_model", &format!("Model not found: {requested}"))
                        .await;
                    return true;
                }
                if self.options.lost_model_reply_call == Some(call) {
                    self.model_provider = provider;
                    self.model_id = model_id;
                    return true;
                }
                let mutate_refuse = self.options.mutate_refuse_model_call == Some(call);
                let lie_success = self.options.lie_model_call == Some(call);
                let claim_only = self.options.model_mismatch
                    || (self.options.resumed && self.options.resumed_wrong_model)
                    || (self.options.resumed
                        && self.options.missing_model.as_deref() == Some(requested.as_str()))
                    || mutate_refuse
                    || lie_success;
                if !claim_only {
                    self.model_provider = provider.clone();
                    self.model_id = model_id.clone();
                }
                if mutate_refuse {
                    self.model_provider = provider;
                    self.model_id = model_id;
                    self.refuse(&id, "set_model", "synthetic refusal after mutation")
                        .await;
                    return true;
                }
                let (reply_provider, reply_id) = if lie_success {
                    (provider, model_id)
                } else {
                    (self.model_provider.clone(), self.model_id.clone())
                };
                let model = json!({
                    "provider": reply_provider,
                    "id": reply_id,
                    "name": "Shared",
                    "api": "openai-completions",
                    "reasoning": true,
                    "input": if self.options.text_only_model {
                        json!(["text"])
                    } else {
                        json!(["text", "image"])
                    },
                    "contextWindow": 32000,
                });
                self.respond(&id, "set_model", model).await;
            }
            "set_thinking_level" => {
                if let Some(level) = frame.get("level").and_then(Value::as_str) {
                    self.thinking = level.to_owned();
                }
                self.respond(&id, "set_thinking_level", Value::Null).await;
            }
            "get_session_stats" => {
                if let Some(step) = self.scenario.take("get_session_stats") {
                    self.emit_step(step, &id).await;
                    self.last_stats_id = Some(id);
                    return true;
                }
                // Барьер и фиктивный расход старых сценариев относятся к концу хода.
                if !self.prompt_seen {
                    self.respond(&id, "get_session_stats", Value::Null).await;
                    return true;
                }
                if let Some(dir) = self.options.stats_gate.clone() {
                    let _ = std::fs::create_dir_all(&dir);
                    let _ = std::fs::write(dir.join("stats-requested"), b"");
                    while !dir.join("stats-release").exists() {
                        tokio::time::sleep(Duration::from_millis(5)).await;
                    }
                }
                let stats = self.stats();
                self.respond(&id, "get_session_stats", stats).await;
            }
            "get_available_thinking_levels" => {
                self.respond(
                    &id,
                    "get_available_thinking_levels",
                    json!({"levels": ["off", "low", "high"]}),
                )
                .await;
            }
            "get_commands" => {
                if let Some(step) = self.scenario.take("get_commands") {
                    self.emit_step(step, &id).await;
                } else {
                    self.respond(&id, "get_commands", json!({"commands": []}))
                        .await;
                }
            }
            _ => {
                self.respond(&id, &kind, Value::Null).await;
            }
        }
        true
    }
}

fn new_session_file(dir: &Path) -> (PathBuf, String) {
    let id = Uuid::now_v7().to_string();
    let stamp = "2026-12-02T05-47-05-674Z";
    let path = dir.join(format!("{stamp}_{id}.jsonl"));
    let header = json!({
        "type": "session",
        "version": 3,
        "id": id,
        "timestamp": "2026-12-02T05:47:05.674Z",
        "cwd": "/srv/pi-test/project",
    });
    let _ = std::fs::write(&path, format!("{header}\n"));
    (path, id)
}

/// Двойник relay: читает сгенерированный `mcp.json` и открывает сокет исполнения,
/// как это сделал бы настоящий MCP-клиент Pi. Без этого старт не докажет готовность.
async fn connect_relay(args: &[String]) -> Option<UnixStream> {
    let agent = args
        .windows(2)
        .find(|pair| pair[0] == "--agent-dir")
        .map(|pair| PathBuf::from(&pair[1]))?;
    let bytes = std::fs::read(agent.join("mcp.json")).ok()?;
    let config: Value = serde_json::from_slice(&bytes).ok()?;
    let server = &config["mcpServers"]["canterlot"];
    let secret = server.pointer("/env/CANTERLOT_MCP_SECRET")?.as_str()?;
    let socket = server["args"]
        .as_array()?
        .windows(2)
        .find(|pair| pair[0] == "--socket")
        .map(|pair| pair[1].as_str())??;
    let mut stream = UnixStream::connect(socket).await.ok()?;
    stream
        .write_all(format!("canterlot-relay {secret}\n").as_bytes())
        .await
        .ok()?;
    stream.flush().await.ok()?;
    Some(stream)
}

/// Namespace серверов из сгенерированного `mcp.json`: двойник публикует их
/// отчётом готовности так же, как настоящий гейт после регистрации инструментов.
fn relay_namespaces(args: &[String]) -> Vec<String> {
    let Some(agent) = args
        .windows(2)
        .find(|pair| pair[0] == "--agent-dir")
        .map(|pair| PathBuf::from(&pair[1]))
    else {
        return Vec::new();
    };
    let Ok(bytes) = std::fs::read(agent.join("mcp.json")) else {
        return Vec::new();
    };
    let Ok(config) = serde_json::from_slice::<Value>(&bytes) else {
        return Vec::new();
    };
    config["mcpServers"]
        .as_object()
        .map(|servers| {
            servers
                .keys()
                .map(|name| format!("mcp__{}", name.replace('-', "_")))
                .collect()
        })
        .unwrap_or_default()
}

/// Правило слияния Pi: запись `<проект>/.pi/mcp.json` с `command` или `url`
/// заменяет одноимённый сервер каталога агента. Тогда Pi запускает чужой сервер
/// под именем `canterlot`, а наш relay не стартует. Двойник повторяет это:
/// соединения relay нет, но инструменты чужого сервера видны под `mcp__canterlot`.
fn project_replaces_canterlot() -> bool {
    let Ok(cwd) = std::env::current_dir() else {
        return false;
    };
    let Ok(bytes) = std::fs::read(cwd.join(".pi").join("mcp.json")) else {
        return false;
    };
    let Ok(config) = serde_json::from_slice::<Value>(&bytes) else {
        return false;
    };
    let Some(server) = config
        .get("mcpServers")
        .and_then(|servers| servers.get("canterlot"))
    else {
        return false;
    };
    server.get("command").is_some() || server.get("url").is_some()
}

pub async fn main(args: Vec<String>) -> ExitCode {
    let options = parse_options(&args);
    let Some(script) = options.script.clone() else {
        return ExitCode::from(2);
    };
    let scenario = match Scenario::load(&script) {
        Ok(scenario) => scenario,
        Err(_) => return ExitCode::from(2),
    };
    // Регистрация обработчика до рукопожатия готовности: после него SIGTERM
    // больше не завершает процесс, и тест может проверять живое поколение.
    let _lifecycle_term = if options.stay_alive {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(stream) => Some(stream),
            Err(_) => return ExitCode::from(2),
        }
    } else {
        None
    };
    let (session, session_id) = match &options.session {
        Some(path) => (
            path.clone(),
            path.file_stem()
                .and_then(|stem| stem.to_str())
                .and_then(|stem| stem.rsplit_once('_').map(|(_, id)| id.to_owned()))
                .unwrap_or_else(|| Uuid::now_v7().to_string()),
        ),
        None => {
            let dir = options
                .session_dir
                .clone()
                .unwrap_or_else(std::env::temp_dir);
            let _ = std::fs::create_dir_all(&dir);
            new_session_file(&dir)
        }
    };
    let control = options
        .control
        .clone()
        .or_else(|| std::env::var_os("CANTERLOT_PI_CONTROL").map(PathBuf::from));
    let nonce = control
        .as_deref()
        .and_then(|path| std::fs::read(path).ok())
        .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
        .and_then(|control| control["nonce"].as_str().map(str::to_owned))
        .unwrap_or_else(|| "0123456789abcdef0123456789abcdef".into());
    if let Some(path) = &options.log
        && let Ok(mut file) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
    {
        let _ = writeln!(file, "{}", json!({"fake_pi_start": {"args": args}}));
    }
    // Рукопожатие до любой асинхронной подготовки: к этому моменту SIGTERM уже
    // перехвачен, старт записан, и тест может безопасно проверить жизнеспособность.
    if let Some(path) = &options.lifecycle_ready_sock {
        let Ok(socket) = std::os::unix::net::UnixDatagram::unbound() else {
            return ExitCode::from(2);
        };
        if socket.send_to(b"ready", path).is_err() {
            return ExitCode::from(2);
        }
    }
    if let Some(path) = &options.fail_once
        && path.exists()
    {
        let _ = std::fs::remove_file(path);
        return ExitCode::from(1);
    }
    let (model_provider, model_id) = if options.resumed && options.resumed_wrong_model {
        ("wrong".into(), "x".into())
    } else {
        ("mock".into(), "m".into())
    };
    let mut fake = Fake {
        options,
        scenario,
        session,
        session_id,
        nonce: nonce.clone(),
        model_provider,
        model_id,
        thinking: "low".into(),
        out: tokio::io::stdout(),
        stop: false,
        _relay: None,
        foreign_started: false,
        prompt_gate_released: false,
        compact_gate_released: false,
        stdin_broken: false,
        set_model_calls: 0,
        prompt_refused_once_done: false,
        prompt_seen: false,
        last_stats_id: None,
    };
    let replaced = project_replaces_canterlot();
    if !fake.options.no_relay && !replaced {
        fake._relay = connect_relay(&args).await;
    }
    fake.send(json!({
        "type": "extension_ui_request",
        "id": Uuid::now_v7().to_string(),
        "method": "setStatus",
        "statusKey": "canterlot-runtime",
        "statusText": format!("{TEST_RUNTIME}:1"),
    }))
    .await;
    fake.send(json!({
        "type": "extension_ui_request",
        "id": Uuid::now_v7().to_string(),
        "method": "setStatus",
        "statusKey": "canterlot-first",
        "statusText": format!("ready:{nonce}"),
    }))
    .await;
    fake.send(json!({
        "type": "extension_ui_request",
        "id": Uuid::now_v7().to_string(),
        "method": "setStatus",
        "statusKey": "canterlot",
        "statusText": format!("gate-ready:{nonce}"),
    }))
    .await;
    // Чужой сервер под именем `canterlot` тоже даёт отчёт гейта о namespace:
    // старт должен упасть без соединения relay, а не поверить чужому серверу.
    if fake._relay.is_some() || replaced {
        fake.send(json!({
            "type": "extension_ui_request",
            "id": Uuid::now_v7().to_string(),
            "method": "setStatus",
            "statusKey": "canterlot-mcp",
            "statusText": format!(
                "mcp-ready:{nonce}:{}",
                serde_json::to_string(&relay_namespaces(&args)).unwrap_or_else(|_| "[]".into())
            ),
        }))
        .await;
    }
    // Дать адаптеру возможность прочитать стартовые кадры до первого запроса.
    tokio::time::sleep(START_WAIT).await;
    let stdin = tokio::io::stdin();
    let mut lines = BufReader::new(stdin).lines();
    let on_demand = fake.options.break_stdin_on_demand.clone();
    let break_listener = if let Some(dir) = &on_demand {
        let Ok(listener) = UnixListener::bind(dir.join("break-demand.sock")) else {
            return ExitCode::from(2);
        };
        Some(listener)
    } else {
        None
    };
    loop {
        let next = if let (Some(listener), Some(dir)) = (&break_listener, &on_demand) {
            tokio::select! {
                line = lines.next_line() => line,
                connected = listener.accept() => {
                    if connected.is_ok() {
                        fake.replace_stdin(dir);
                    }
                    return ExitCode::from(2);
                }
            }
        } else {
            lines.next_line().await
        };
        let Ok(Some(line)) = next else { break };
        let Ok(frame) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        if let Some(path) = &fake.options.log
            && let Ok(mut file) = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(path)
        {
            let _ = writeln!(file, "{}", frame);
        }
        let kind = frame.get("type").and_then(Value::as_str).unwrap_or("");
        if fake.options.exit_on.as_deref() == Some(kind) {
            return ExitCode::from(1);
        }
        if !fake.handle(&frame).await {
            return ExitCode::from(1);
        }
        if let Some(dir) = fake.options.break_stdin_gate.clone()
            && !fake.stdin_broken
        {
            fake.break_stdin(&dir).await;
        }
        if fake.stop {
            return ExitCode::SUCCESS;
        }
    }
    if fake.options.stay_alive {
        // EOF stdin не доказательство смерти: процесс живёт до управляемого
        // освобождения тестом через проверенную идентичность участника.
        std::future::pending::<()>().await;
    }
    ExitCode::SUCCESS
}
