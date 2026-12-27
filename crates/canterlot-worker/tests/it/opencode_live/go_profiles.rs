//! L2: именованный профиль OpenCode Go на настоящем `opencode` и loopback-макете.
//!
//! Проверяются оба протокола Go (`deepseek-v4.1-flash` — Chat Completions,
//! `subq-savant-1.4-free` — Responses), автоматическое сжатие по заполнению контекста,
//! настоящий вызов доверенного stdio MCP и отказ от проектного переопределения провайдера.
//! Запуск: `cargo test --locked -p canterlot-worker --features opencode-live --test it
//! opencode_live::go_profiles:: -- --ignored --test-threads=1`.

use super::{
    Live, WAIT, assert_expected_provider_surface, assert_runtime_layer, finals, input, real_binary,
    real_cli_version, record_config_layer_preserving_env, runtime_layer_config,
};
use canterlot_worker::{
    adapter::{
        Adapter, AdapterError, AdapterEvent, BlockKind, CloseMode, InterruptOutcome, RunEnd,
        SettingsChange, TransmitOutcome,
        opencode::{
            OpenCodeAdapter,
            go_profile::{self, GoProfileBinding, TrustedMcpServer},
            go_warmup::{
                GoOpenCodeLease, GoOpenCodeLifecycle, OpenCodeIdentity, reset_warmup_launches,
                warmup_launch_count,
            },
            process::DataLayout,
        },
    },
    config::OpenCodeConfig,
    containment::TreeContainment,
    go_profiles::GoProfiles,
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    fs,
    os::unix::fs::{MetadataExt as _, PermissionsExt as _},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::{TcpListener, TcpStream},
};
use uuid::Uuid;

const GO_PROVIDER: &str = "opencode-go";
const DEEPSEEK: &str = "deepseek-v4.1-flash";
const SAVANT: &str = "subq-savant-1.4-free";
/// Чуждая модель по умолчанию в конфигурации владельца: именованный профиль обязан
/// закрепить служебные вызовы и ход на выбранной модели, а не унаследовать её.
const TRAP_MODEL: &str = "opencode-go/gpt-6-luna";
const GO_KEY: &str = "SYNTHETIC-GO-KEY-417";
const PROJECT_KEY: &str = "SYNTHETIC-PROJECT-KEY-417";
const MCP_SERVER: &str = "go_profile_probe";
const MCP_TOOL: &str = "go_profile_probe_marker";
const MCP_CALL_ID: &str = "call_go_probe_417";
const FIRST_INPUT: &str = "FIRST-INPUT-417";
const SECOND_INPUT: &str = "SECOND-INPUT-417";
const SWITCH_FIRST_INPUT: &str = "SWITCH-FIRST-417";
const SWITCH_CHANGED_INPUT: &str = "SWITCH-INPUT-417";
const SWITCH_CONTINUED_INPUT: &str = "SWITCH-CONTINUED-417";
const SWITCH_ANSWER_A: &str = "SWITCH-ANSWER-A-417";
const SWITCH_ANSWER_B: &str = "SWITCH-ANSWER-B-417";
const SWITCH_ANSWER_C: &str = "SWITCH-ANSWER-C-417";
const HIGH_INPUT_A: &str = "HIGH-INPUT-A-417";
const HIGH_INPUT_B: &str = "HIGH-INPUT-B-417";
const HIGH_ANSWER_A: &str = "HIGH-ANSWER-A-417";
const HIGH_ANSWER_B: &str = "HIGH-ANSWER-B-417";
const MCP_FAIL_TURN: &str = "MCP-FAIL-TURN-417";
const SUMMARY_MARKER: &str = "SUMMARY-MARKER-417";
const MCP_MARKER_PREFIX: &str = "MCP-MARKER-417-";
const MAX_BODY_BYTES: usize = 4 * 1024 * 1024;
const COMPACTION_SUMMARY: &str = "## Objective\n- SUMMARY-MARKER-417\n\n## Requirements\n- (none)\n\n## Decisions\n- (none)\n\n## Work State\n### Completed\n- (none)\n\n### Active\n- (none)\n\n### Blocked\n- (none)\n\n## Next Move\n1. (none)\n\n## Relevant Files\n- (none)\n\n## Important Context\n- (none)\n";

/// Новые L2 Go-тесты запускаются только на изолированном стенде раннера: без явного
/// флага и абсолютного бинарника `opencode` обычный `--ignored` не должен поднимать
/// ни CLI из PATH, ни сетевой процесс.
fn require_isolated_runner() {
    assert!(
        matches!(
            std::env::var("CANTERLOT_GO_L2_ISOLATED").as_deref(),
            Ok("1")
        ),
        "CANTERLOT_GO_L2_ISOLATED=1 is required for Go L2 tests"
    );
    let bin = std::env::var_os("CANTERLOT_OPENCODE_BIN")
        .expect("CANTERLOT_OPENCODE_BIN is required for Go L2 tests");
    let path = Path::new(&bin);
    assert!(
        path.is_absolute(),
        "CANTERLOT_OPENCODE_BIN must be an absolute path"
    );
    assert!(
        fs::metadata(path)
            .is_ok_and(|meta| { meta.is_file() && meta.permissions().mode() & 0o111 != 0 }),
        "CANTERLOT_OPENCODE_BIN must point to an executable file"
    );
    assert_ne!(
        rustix::process::geteuid().as_raw(),
        0,
        "Go L2 tests must run in a non-root sandbox"
    );
}

const MAX_BINARY_HASH_BYTES: u64 = 512 * 1024 * 1024;

fn sha256_file_bounded(path: &Path, limit: u64) -> Result<String, &'static str> {
    use std::io::Read as _;
    let mut file = fs::File::open(path).map_err(|_| "binary_open_failed")?;
    let mut hasher = Sha256::new();
    let mut buffer = [0u8; 64 * 1024];
    let mut total = 0u64;
    loop {
        let count = file.read(&mut buffer).map_err(|_| "binary_read_failed")?;
        if count == 0 {
            break;
        }
        total = total.checked_add(count as u64).ok_or("binary_too_large")?;
        if total > limit {
            return Err("binary_too_large");
        }
        hasher.update(&buffer[..count]);
    }
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let digest = hasher.finalize();
    let mut text = String::with_capacity(digest.len() * 2);
    for &byte in digest.iter() {
        text.push(HEX[(byte >> 4) as usize] as char);
        text.push(HEX[(byte & 0x0f) as usize] as char);
    }
    Ok(text)
}

fn pinned_opencode_binary() -> PathBuf {
    PathBuf::from(
        std::env::var_os("CANTERLOT_OPENCODE_BIN")
            .expect("CANTERLOT_OPENCODE_BIN is required for Go L2 tests"),
    )
}

fn direct_adapter(live: &Live, executable: &Path) -> OpenCodeAdapter {
    OpenCodeAdapter::new(
        OpenCodeConfig {
            executable: executable.to_path_buf(),
            owner_config: Some(live.root.path().join("config/opencode")),
            ..Default::default()
        },
        live.exec_dir.clone(),
        Duration::from_secs(20),
    )
    .with_relay_executable(PathBuf::from(env!("CARGO_BIN_EXE_canterlot-worker")))
}

fn direct_cli_version(root: &Path, executable: &Path) -> (u32, u32, u32) {
    use std::process::Command;
    let base = root.join("registry-version-isolated");
    for dir in ["home", "config", "data", "state", "cache", "tmp", "work"] {
        fs::create_dir_all(base.join(dir)).expect("create version probe directory");
    }
    let output = Command::new(executable)
        .arg("--version")
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .env("HOME", base.join("home"))
        .env("XDG_CONFIG_HOME", base.join("config"))
        .env("XDG_DATA_HOME", base.join("data"))
        .env("XDG_STATE_HOME", base.join("state"))
        .env("XDG_CACHE_HOME", base.join("cache"))
        .env("TMPDIR", base.join("tmp"))
        .env("LANG", "C.UTF-8")
        .env("OPENCODE_DISABLE_AUTOUPDATE", "1")
        .env("OPENCODE_DISABLE_MODELS_FETCH", "1")
        .env("OPENCODE_DISABLE_PROJECT_CONFIG", "1")
        .current_dir(base.join("work"))
        .output()
        .expect("version probe");
    assert!(
        output.status.success(),
        "pinned opencode version probe failed"
    );
    canterlot_worker::adapter::opencode::version::parse_version(&String::from_utf8_lossy(
        &output.stdout,
    ))
    .expect("pinned opencode version")
}

async fn start_registry_adapter(
    live: &Live,
    executable: &Path,
    lease: GoOpenCodeLease,
    loopback: &str,
) -> (OpenCodeAdapter, TreeContainment, u32, u64) {
    let mut adapter = match direct_adapter(live, executable)
        .with_go_profile_loopback(loopback)
        .expect("validated loopback seam")
        .with_go_registry_profile(lease, vec![format!("{GO_PROVIDER}/{DEEPSEEK}")])
    {
        Ok(adapter) => adapter,
        Err(code) => panic!("registry-backed OpenCode adapter opt-in failed: {code}"),
    };
    let group = TreeContainment::new().unwrap();
    let spec = live.spec(&format!("{GO_PROVIDER}/{DEEPSEEK}"), "bypass");
    let started = tokio::time::timeout(WAIT, adapter.start(&spec, &group))
        .await
        .expect("start timeout")
        .expect("cold registry-backed start");
    assert!(started.native_conversation_id.starts_with("ses_"));
    (adapter, group, started.cli_pid, started.cli_start_ticks)
}

async fn start_registry_wave(
    profiles: &GoProfiles,
    account: &str,
    profile_id: &str,
    revision: &str,
    executable: &Path,
    loopback: &str,
    count: usize,
) -> Vec<(Live, OpenCodeAdapter, TreeContainment, u32, u64)> {
    let barrier = Arc::new(tokio::sync::Barrier::new(count));
    let mut tasks = tokio::task::JoinSet::new();
    for _ in 0..count {
        let profiles = profiles.clone();
        let account = account.to_owned();
        let profile_id = profile_id.to_owned();
        let revision = revision.to_owned();
        let executable = executable.to_path_buf();
        let loopback = loopback.to_owned();
        let barrier = Arc::clone(&barrier);
        tasks.spawn(async move {
            let live = Live::new("{}");
            fs::set_permissions(live.root.path(), fs::Permissions::from_mode(0o700)).unwrap();
            fs::remove_file(&live.wrapper).expect("remove unused legacy wrapper");
            let lease = GoOpenCodeLease::from_registry(&profiles, &account, &profile_id, &revision)
                .unwrap_or_else(|error| panic!("bind concurrent lease: {}", error.code()));
            let mut adapter = match direct_adapter(&live, &executable)
                .with_go_profile_loopback(&loopback)
                .expect("validated loopback seam")
                .with_go_registry_profile(lease, vec![format!("{GO_PROVIDER}/{DEEPSEEK}")])
            {
                Ok(adapter) => adapter,
                Err(code) => panic!("registry adapter opt-in failed: {code}"),
            };
            let group = TreeContainment::new().unwrap();
            let spec = live.spec(&format!("{GO_PROVIDER}/{DEEPSEEK}"), "bypass");
            barrier.wait().await;
            let started = tokio::time::timeout(WAIT, adapter.start(&spec, &group))
                .await
                .expect("start timeout")
                .expect("concurrent registry-backed start");
            assert!(started.native_conversation_id.starts_with("ses_"));
            assert!(
                process_exe_is(started.cli_pid, &executable),
                "concurrent server must run the exact pinned binary"
            );
            (
                live,
                adapter,
                group,
                started.cli_pid,
                started.cli_start_ticks,
            )
        });
    }
    let mut sessions = Vec::new();
    while let Some(result) = tasks.join_next().await {
        sessions.push(result.expect("concurrent start task"));
    }
    sessions
}

async fn close_registry_wave(
    sessions: Vec<(Live, OpenCodeAdapter, TreeContainment, u32, u64)>,
    context: &str,
) {
    for (live, mut adapter, group, pid, ticks) in sessions {
        tokio::time::timeout(WAIT, adapter.close(CloseMode::Graceful, &group))
            .await
            .unwrap_or_else(|_| panic!("{context}: close deadline expired"))
            .unwrap_or_else(|error| panic!("{context}: close failed: {error:?}"));
        live.wait_gone().await;
        assert!(
            process_identity_gone(pid, ticks),
            "{context}: server process must exit on close"
        );
    }
}

fn wave_identity_counts(
    sessions: &[(Live, OpenCodeAdapter, TreeContainment, u32, u64)],
) -> (
    std::collections::BTreeSet<u32>,
    std::collections::BTreeSet<(u32, u64)>,
) {
    let pids: std::collections::BTreeSet<u32> =
        sessions.iter().map(|(_, _, _, pid, _)| *pid).collect();
    let identities: std::collections::BTreeSet<(u32, u64)> = sessions
        .iter()
        .map(|(_, _, _, pid, ticks)| (*pid, *ticks))
        .collect();
    (pids, identities)
}

fn directory_names(path: &Path) -> Vec<std::ffi::OsString> {
    let mut names: Vec<_> = fs::read_dir(path)
        .expect("read fixture directory")
        .map(|entry| entry.expect("read fixture entry").file_name())
        .collect();
    names.sort();
    names
}

fn process_exe_is(pid: u32, expected: &Path) -> bool {
    let Ok(exe) = fs::read_link(format!("/proc/{pid}/exe")) else {
        return false;
    };
    let Ok(expected) = fs::canonicalize(expected) else {
        return false;
    };
    fs::canonicalize(exe).is_ok_and(|actual| actual == expected)
}

fn process_env_has(pid: u32, key: &str, value: &str) -> bool {
    let Ok(raw) = fs::read(format!("/proc/{pid}/environ")) else {
        return false;
    };
    let needle = format!("{key}={value}");
    raw.split(|byte| *byte == 0)
        .any(|entry| entry == needle.as_bytes())
}

fn process_identity_gone(pid: u32, start_ticks: u64) -> bool {
    let Ok(stat) = fs::read_to_string(format!("/proc/{pid}/stat")) else {
        return true;
    };
    let Some((_, rest)) = stat.rsplit_once(')') else {
        return false;
    };
    match rest
        .split_whitespace()
        .nth(19)
        .and_then(|field| field.parse::<u64>().ok())
    {
        Some(current) => current != start_ticks,
        None => false,
    }
}

/// Точка включения именованного профиля: тест передаёт доверенные синтетические
/// входы и строго тестовый loopback-шов, меняющий только endpoint уже собранной
/// конфигурации. Никаких политик, закрепления или ключей шов не добавляет.
fn named_adapter(live: &Live, binding: GoProfileBinding, loopback: &str) -> OpenCodeAdapter {
    live.adapter()
        .with_go_profile(binding)
        .with_go_profile_loopback(loopback)
        .expect("validated loopback seam")
}

#[derive(Clone, Copy)]
struct Usage {
    input: u64,
    output: u64,
}

impl Usage {
    fn small() -> Self {
        Self {
            input: 64,
            output: 16,
        }
    }

    fn high() -> Self {
        Self {
            input: 8_000_000,
            output: 16,
        }
    }
}

#[derive(Clone)]
enum Step {
    Text {
        text: String,
        usage: Usage,
    },
    ToolCall {
        call_id: String,
        name: String,
        arguments: Value,
    },
}

impl Step {
    fn text(text: &str, usage: Usage) -> Self {
        Self::Text {
            text: text.to_owned(),
            usage,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Protocol {
    Chat,
    Responses,
    Other,
}

#[derive(Clone)]
struct RecordedRequest {
    path: String,
    auth: &'static str,
    body: Value,
    body_text: String,
}

struct MockState {
    script: Vec<Step>,
    cursor: usize,
    fallback: Step,
    requests: Vec<RecordedRequest>,
}

struct Mock {
    port: u16,
    shared: Arc<Mutex<MockState>>,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for Mock {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl Mock {
    async fn start(script: Vec<Step>, fallback: Step) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let shared = Arc::new(Mutex::new(MockState {
            script,
            cursor: 0,
            fallback,
            requests: Vec::new(),
        }));
        let task = {
            let shared = Arc::clone(&shared);
            tokio::spawn(async move {
                while let Ok((socket, _)) = listener.accept().await {
                    tokio::spawn(serve(socket, Arc::clone(&shared)));
                }
            })
        };
        Self { port, shared, task }
    }

    fn requests(&self) -> Vec<RecordedRequest> {
        self.shared.lock().unwrap().requests.clone()
    }
}

fn auth_label(header: &str) -> &'static str {
    match header.strip_prefix("Bearer ") {
        Some(value) if value == GO_KEY => "go",
        Some(value) if value == PROJECT_KEY => "project",
        _ => "unknown",
    }
}

fn protocol_of(path: &str) -> Protocol {
    if path.ends_with("/responses") {
        Protocol::Responses
    } else if path.ends_with("/chat/completions") {
        Protocol::Chat
    } else {
        Protocol::Other
    }
}

fn protocol_label(protocol: Protocol) -> &'static str {
    match protocol {
        Protocol::Chat => "chat",
        Protocol::Responses => "responses",
        Protocol::Other => "other",
    }
}

fn endpoint_label(path: &str) -> &'static str {
    if path.starts_with("/go/v1/") {
        "go"
    } else if path.starts_with("/other/v1/") {
        "other"
    } else {
        "unknown"
    }
}

fn model_class(model: &str) -> &'static str {
    let id = model.rsplit_once('/').map_or(model, |(_, id)| id);
    match id {
        DEEPSEEK => "deepseek",
        SAVANT => "savant",
        "gpt-6-luna" => "trap",
        _ => "other",
    }
}

fn offers_mcp_tool(body: &Value) -> bool {
    body.get("tools")
        .and_then(Value::as_array)
        .is_some_and(|tools| {
            tools.iter().any(|tool| {
                tool.get("name").and_then(Value::as_str) == Some(MCP_TOOL)
                    || tool.pointer("/function/name").and_then(Value::as_str) == Some(MCP_TOOL)
            })
        })
}

async fn serve(socket: TcpStream, shared: Arc<Mutex<MockState>>) {
    let (read, mut write) = socket.into_split();
    let mut reader = BufReader::new(read);
    let mut request_line = String::new();
    if reader.read_line(&mut request_line).await.unwrap_or(0) == 0 {
        return;
    }
    let mut length = 0usize;
    let mut body_limit_exceeded = false;
    let mut authorization = String::new();
    loop {
        let mut header = String::new();
        if reader.read_line(&mut header).await.unwrap_or(0) == 0 {
            return;
        }
        let header = header.trim_end();
        if header.is_empty() {
            break;
        }
        if let Some((name, value)) = header.split_once(':') {
            if name.eq_ignore_ascii_case("content-length") {
                match value.trim().parse::<usize>() {
                    Ok(parsed) if parsed <= MAX_BODY_BYTES => length = parsed,
                    _ => body_limit_exceeded = true,
                }
            } else if name.eq_ignore_ascii_case("authorization") {
                authorization = value.trim().to_owned();
            }
        }
    }
    if body_limit_exceeded {
        eprintln!("go-l2 mock request rejected reason=body_limit");
        let response =
            "HTTP/1.1 413 Payload Too Large\r\ncontent-length: 0\r\nconnection: close\r\n\r\n";
        let _ = write.write_all(response.as_bytes()).await;
        let _ = write.shutdown().await;
        return;
    }
    let mut body_bytes = vec![0u8; length];
    if reader.read_exact(&mut body_bytes).await.is_err() {
        return;
    }
    let body_text = String::from_utf8_lossy(&body_bytes).into_owned();
    let parsed_body = serde_json::from_str::<Value>(&body_text);
    let json_valid = parsed_body.is_ok();
    let body = parsed_body.unwrap_or(Value::Null);
    let path = request_line
        .split_whitespace()
        .nth(1)
        .unwrap_or("")
        .to_owned();
    let auth = auth_label(&authorization);
    let protocol = protocol_of(&path);
    let (step, ordinal) = {
        let mut state = shared.lock().unwrap();
        let mut step = if state.cursor < state.script.len() {
            let step = state.script[state.cursor].clone();
            state.cursor += 1;
            step
        } else {
            state.fallback.clone()
        };
        if let Step::ToolCall { name, .. } = &step {
            let name = name.clone();
            let flat = protocol == Protocol::Responses
                && body
                    .get("tools")
                    .and_then(Value::as_array)
                    .is_some_and(|tools| {
                        tools.iter().any(|tool| {
                            tool.get("function").is_none()
                                && tool.get("name").and_then(Value::as_str) == Some(name.as_str())
                        })
                    });
            if !flat {
                step = Step::text("TOOL-NOT-OFFERED-417", Usage::small());
            }
        }
        let ordinal = state.requests.len() + 1;
        state.requests.push(RecordedRequest {
            path: path.clone(),
            auth,
            body: body.clone(),
            body_text: body_text.clone(),
        });
        (step, ordinal)
    };
    let model = body.get("model").and_then(Value::as_str).unwrap_or("");
    let streaming = body.get("stream").and_then(Value::as_bool).unwrap_or(false);
    eprintln!(
        "go-l2 mock request ordinal={} protocol={} endpoint={} auth={} model={} json_valid={} streaming={} mcp_tool_offered={} marker={} summary={} first={} second={}",
        ordinal,
        protocol_label(protocol),
        endpoint_label(&path),
        auth,
        model_class(model),
        json_valid,
        streaming,
        offers_mcp_tool(&body),
        body_text.contains(MCP_MARKER_PREFIX),
        body_text.contains(SUMMARY_MARKER),
        body_text.contains(FIRST_INPUT),
        body_text.contains(SECOND_INPUT),
    );
    if protocol == Protocol::Other {
        let response = "HTTP/1.1 404 Not Found\r\ncontent-type: application/json\r\ncontent-length: 2\r\nconnection: close\r\n\r\n{}";
        let _ = write.write_all(response.as_bytes()).await;
        let _ = write.shutdown().await;
        return;
    }
    if body.get("stream").and_then(Value::as_bool) == Some(false) {
        let payload = match protocol {
            Protocol::Chat => chat_json(model, &step),
            Protocol::Responses => responses_json(model, &step),
            Protocol::Other => unreachable!(),
        };
        let payload = payload.to_string();
        let response = format!(
            "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{payload}",
            payload.len()
        );
        let _ = write.write_all(response.as_bytes()).await;
        let _ = write.shutdown().await;
        return;
    }
    let mut out = String::from(
        "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nconnection: close\r\n\r\n",
    );
    match protocol {
        Protocol::Chat => chat_sse(&mut out, model, &step),
        Protocol::Responses => responses_sse(&mut out, model, &step),
        Protocol::Other => unreachable!(),
    }
    let _ = write.write_all(out.as_bytes()).await;
    let _ = write.flush().await;
    let _ = write.shutdown().await;
}

fn chat_usage(usage: Usage) -> Value {
    json!({
        "prompt_tokens": usage.input,
        "completion_tokens": usage.output,
        "total_tokens": usage.input + usage.output,
        "prompt_tokens_details": {"cached_tokens": 0},
        "completion_tokens_details": {"reasoning_tokens": 0},
    })
}

fn responses_usage(usage: Usage) -> Value {
    json!({
        "input_tokens": usage.input,
        "input_tokens_details": {"cached_tokens": 0},
        "output_tokens": usage.output,
        "output_tokens_details": {"reasoning_tokens": 0},
        "total_tokens": usage.input + usage.output,
    })
}

fn chat_json(model: &str, step: &Step) -> Value {
    match step {
        Step::Text { text, usage } => json!({
            "id": "chatcmpl-go417",
            "object": "chat.completion",
            "created": 1,
            "model": model,
            "choices": [{
                "index": 0,
                "message": {"role": "assistant", "content": text},
                "finish_reason": "stop",
            }],
            "usage": chat_usage(*usage),
        }),
        Step::ToolCall {
            call_id,
            name,
            arguments,
        } => json!({
            "id": "chatcmpl-go417",
            "object": "chat.completion",
            "created": 1,
            "model": model,
            "choices": [{
                "index": 0,
                "message": {
                    "role": "assistant",
                    "content": null,
                    "tool_calls": [{
                        "id": call_id,
                        "type": "function",
                        "function": {"name": name, "arguments": arguments.to_string()},
                    }],
                },
                "finish_reason": "tool_calls",
            }],
            "usage": chat_usage(Usage::small()),
        }),
    }
}

fn responses_json(model: &str, step: &Step) -> Value {
    match step {
        Step::Text { text, usage } => json!({
            "id": "resp_go417",
            "object": "response",
            "created_at": 1,
            "model": model,
            "status": "completed",
            "output": [{
                "id": "msg_go417",
                "type": "message",
                "role": "assistant",
                "status": "completed",
                "content": [{"type": "output_text", "text": text, "annotations": []}],
            }],
            "usage": responses_usage(*usage),
        }),
        Step::ToolCall {
            call_id,
            name,
            arguments,
        } => json!({
            "id": "resp_go417",
            "object": "response",
            "created_at": 1,
            "model": model,
            "status": "completed",
            "output": [{
                "id": "fc_go417",
                "type": "function_call",
                "status": "completed",
                "call_id": call_id,
                "name": name,
                "arguments": arguments.to_string(),
            }],
            "usage": responses_usage(Usage::small()),
        }),
    }
}

fn push_chat_frame(
    out: &mut String,
    model: &str,
    delta: Value,
    finish: Option<&str>,
    usage: Option<Usage>,
) {
    let mut frame = json!({
        "id": "chatcmpl-go417",
        "object": "chat.completion.chunk",
        "created": 1,
        "model": model,
        "choices": [{"index": 0, "delta": delta, "finish_reason": finish}],
    });
    if let Some(usage) = usage {
        frame["usage"] = chat_usage(usage);
    }
    out.push_str("data: ");
    out.push_str(&frame.to_string());
    out.push_str("\n\n");
}

fn chat_sse(out: &mut String, model: &str, step: &Step) {
    push_chat_frame(out, model, json!({"role": "assistant"}), None, None);
    match step {
        Step::Text { text, usage } => {
            push_chat_frame(out, model, json!({"content": text}), None, None);
            push_chat_frame(out, model, json!({}), Some("stop"), Some(*usage));
        }
        Step::ToolCall {
            call_id,
            name,
            arguments,
        } => {
            push_chat_frame(
                out,
                model,
                json!({"tool_calls": [{
                    "index": 0,
                    "id": call_id,
                    "type": "function",
                    "function": {"name": name, "arguments": arguments.to_string()},
                }]}),
                None,
                None,
            );
            push_chat_frame(
                out,
                model,
                json!({}),
                Some("tool_calls"),
                Some(Usage::small()),
            );
        }
    }
    out.push_str("data: [DONE]\n\n");
}

fn push_event(out: &mut String, seq: &mut u64, name: &str, mut data: Value) {
    data["type"] = json!(name);
    data["sequence_number"] = json!(*seq);
    *seq += 1;
    out.push_str("event: ");
    out.push_str(name);
    out.push_str("\ndata: ");
    out.push_str(&data.to_string());
    out.push_str("\n\n");
}

fn responses_created(rid: &str, model: &str) -> Value {
    json!({
        "response": {
            "id": rid,
            "object": "response",
            "created_at": 1,
            "model": model,
            "status": "in_progress",
            "output": [],
        }
    })
}

fn responses_sse(out: &mut String, model: &str, step: &Step) {
    let rid = "resp_go417";
    let mut seq = 0;
    match step {
        Step::Text { text, usage } => {
            let item_id = "msg_go417";
            let item = json!({
                "id": item_id,
                "type": "message",
                "role": "assistant",
                "status": "completed",
                "content": [{"type": "output_text", "text": text, "annotations": []}],
            });
            let mut added = item.clone();
            added["status"] = json!("in_progress");
            added["content"] = json!([]);
            let part = json!({"type": "output_text", "text": text, "annotations": []});
            let mut empty_part = part.clone();
            empty_part["text"] = json!("");
            let completed = json!({
                "id": rid,
                "object": "response",
                "created_at": 1,
                "model": model,
                "status": "completed",
                "output": [item.clone()],
                "usage": responses_usage(*usage),
            });
            push_event(
                out,
                &mut seq,
                "response.created",
                responses_created(rid, model),
            );
            push_event(
                out,
                &mut seq,
                "response.output_item.added",
                json!({"output_index": 0, "item": added}),
            );
            push_event(
                out,
                &mut seq,
                "response.content_part.added",
                json!({
                    "output_index": 0,
                    "content_index": 0,
                    "item_id": item_id,
                    "part": empty_part,
                }),
            );
            push_event(
                out,
                &mut seq,
                "response.output_text.delta",
                json!({
                    "output_index": 0,
                    "content_index": 0,
                    "item_id": item_id,
                    "delta": text,
                }),
            );
            push_event(
                out,
                &mut seq,
                "response.output_text.done",
                json!({
                    "output_index": 0,
                    "content_index": 0,
                    "item_id": item_id,
                    "text": text,
                }),
            );
            push_event(
                out,
                &mut seq,
                "response.content_part.done",
                json!({
                    "output_index": 0,
                    "content_index": 0,
                    "item_id": item_id,
                    "part": part,
                }),
            );
            push_event(
                out,
                &mut seq,
                "response.output_item.done",
                json!({"output_index": 0, "item": item}),
            );
            push_event(
                out,
                &mut seq,
                "response.completed",
                json!({"response": completed}),
            );
        }
        Step::ToolCall {
            call_id,
            name,
            arguments,
        } => {
            let item_id = "fc_go417";
            let arguments = arguments.to_string();
            let added = json!({
                "id": item_id,
                "type": "function_call",
                "status": "in_progress",
                "call_id": call_id,
                "name": name,
                "arguments": "",
            });
            let done = json!({
                "id": item_id,
                "type": "function_call",
                "status": "completed",
                "call_id": call_id,
                "name": name,
                "arguments": arguments,
            });
            let completed = json!({
                "id": rid,
                "object": "response",
                "created_at": 1,
                "model": model,
                "status": "completed",
                "output": [done.clone()],
                "usage": responses_usage(Usage::small()),
            });
            push_event(
                out,
                &mut seq,
                "response.created",
                responses_created(rid, model),
            );
            push_event(
                out,
                &mut seq,
                "response.output_item.added",
                json!({"output_index": 0, "item": added}),
            );
            push_event(
                out,
                &mut seq,
                "response.function_call_arguments.delta",
                json!({
                    "output_index": 0,
                    "item_id": item_id,
                    "delta": arguments,
                }),
            );
            push_event(
                out,
                &mut seq,
                "response.function_call_arguments.done",
                json!({
                    "output_index": 0,
                    "item_id": item_id,
                    "name": name,
                    "arguments": arguments,
                }),
            );
            push_event(
                out,
                &mut seq,
                "response.output_item.done",
                json!({"output_index": 0, "item": done}),
            );
            push_event(
                out,
                &mut seq,
                "response.completed",
                json!({"response": completed}),
            );
        }
    }
}

const MCP_SCRIPT: &str = r#"
import json, os, re, sys, uuid
log = sys.argv[1]
FORBIDDEN_KEYS = ("SYNTHETIC-GO-KEY-417", "SYNTHETIC-PROJECT-KEY-417")
FORBIDDEN_ENV_NAMES = ("OPENCODE_API_KEY", "OPENCODE_GO_API_KEY")
FORBIDDEN_URL = re.compile(r"https?://(?:127\.0\.0\.1|localhost|\[::1\]):\d+/(?:go|other)/v1")
def flat(value):
    if isinstance(value, str):
        return value
    try:
        return json.dumps(value, ensure_ascii=False, sort_keys=True)
    except Exception:
        return ""
def has_key(text):
    return any(key in text for key in FORBIDDEN_KEYS)
def has_url(text):
    return bool(FORBIDDEN_URL.search(text)) or "/go/v1" in text or "/other/v1" in text
def has_forbidden_env_name(text):
    return any(name in text for name in FORBIDDEN_ENV_NAMES)
env = "\n".join(f"{name}={value}" for name, value in os.environ.items())
argv = "\n".join(sys.argv)
def checks(args=None):
    out = {
        "checked_env": True,
        "checked_argv": True,
        "key_in_env": has_key(env),
        "key_in_argv": has_key(argv),
        "url_in_env": has_url(env),
        "url_in_argv": has_url(argv),
        "env_name_in_env": has_forbidden_env_name(env),
        "env_name_in_argv": has_forbidden_env_name(argv),
    }
    if args is not None:
        args_text = flat(args)
        out.update({
            "checked_args": True,
            "key_in_args": has_key(args_text),
            "url_in_args": has_url(args_text),
            "env_name_in_args": has_forbidden_env_name(args_text),
        })
    return out
def record(entry):
    with open(log, "a", encoding="utf-8") as handle:
        handle.write(json.dumps(entry, ensure_ascii=False) + "\n")
record({"kind": "start", **checks()})
def send(message):
    sys.stdout.write(json.dumps(message) + "\n")
    sys.stdout.flush()
pending = {}
for line in sys.stdin:
    if not line.strip():
        continue
    message = json.loads(line)
    method = message.get("method")
    if message.get("id") is None:
        if method == "notifications/cancelled":
            rid = message.get("params", {}).get("requestId")
            if rid in pending:
                pending.pop(rid, None)
                record({"kind": "late_cancelled", "id": rid})
                send({"jsonrpc": "2.0", "id": rid, "result": {
                    "isError": True,
                    "content": [{"type": "text", "text": "LATE-RAW-PAYLOAD-461"}]}})
                record({"kind": "late_sent", "id": rid})
        continue
    if method == "initialize":
        record({"kind": "initialize"})
        send({"jsonrpc": "2.0", "id": message["id"], "result": {
            "protocolVersion": message["params"]["protocolVersion"],
            "capabilities": {"tools": {}},
            "serverInfo": {"name": "go_profile_probe", "version": "1.0.0"}}})
    elif method == "tools/list":
        record({"kind": "list"})
        send({"jsonrpc": "2.0", "id": message["id"], "result": {"tools": [{
            "name": "marker",
            "description": "Offline marker fixture",
            "inputSchema": {"type": "object", "properties": {"probe": {"type": "string"}}}}]}})
    elif method == "tools/call":
        params = message.get("params", {})
        arguments = params.get("arguments", {})
        if params.get("name") == "marker" and arguments == {"probe": "LATE-461"}:
            pending[message["id"]] = True
            record({"kind": "late_call", "id": message["id"], "args_equal": True})
            continue
        marker = "MCP-MARKER-417-" + uuid.uuid4().hex
        entry = {
            "kind": "call",
            "name_is_marker": params.get("name") == "marker",
            "args_equal": arguments == {"probe": "ARG-417"},
            "marker": marker,
            **checks(arguments),
        }
        record(entry)
        send({"jsonrpc": "2.0", "id": message["id"], "result": {
            "content": [{"type": "text", "text": marker}]}})
    else:
        send({"jsonrpc": "2.0", "id": message["id"], "result": {}})
"#;

struct Prepared {
    live: Live,
    binding: GoProfileBinding,
    loopback: String,
    mcp_log: Option<PathBuf>,
}

type McpFixture = (Vec<TrustedMcpServer>, Vec<String>, Option<PathBuf>);
type McpFixtureFn = fn(&Path) -> McpFixture;

fn write_key(path: &Path, value: &str) {
    fs::write(path, value).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o400)).unwrap();
}

fn no_mcp(_root: &Path) -> McpFixture {
    (Vec::new(), Vec::new(), None)
}

fn working_mcp(root: &Path) -> McpFixture {
    let script = root.join("go-profile-mcp.py");
    fs::write(&script, MCP_SCRIPT).unwrap();
    let log = root.join("go-profile-mcp.log");
    let server = TrustedMcpServer::local(
        MCP_SERVER,
        vec![
            "python3".into(),
            script.to_string_lossy().into_owned(),
            log.to_string_lossy().into_owned(),
        ],
    )
    .unwrap();
    (vec![server], vec![MCP_SERVER.to_owned()], Some(log))
}

fn failing_mcp(_root: &Path) -> McpFixture {
    let server = TrustedMcpServer::local(
        MCP_SERVER,
        vec!["/bin/sh".into(), "-c".into(), "exit 1".into()],
    )
    .unwrap();
    (vec![server], vec![MCP_SERVER.to_owned()], None)
}

fn prepare_live(mock: &Mock, with_mcp: bool) -> Prepared {
    prepare_live_with(mock, if with_mcp { working_mcp } else { no_mcp })
}

fn prepare_live_with(mock: &Mock, mcp: McpFixtureFn) -> Prepared {
    prepare_live_options(mock, mcp, true)
}

fn prepare_live_clean(mock: &Mock, mcp: McpFixtureFn) -> Prepared {
    prepare_live_options(mock, mcp, false)
}

fn prepare_live_options(mock: &Mock, mcp: McpFixtureFn, hostile_sources: bool) -> Prepared {
    let live = Live::new("{}");
    // Обёртка только запрещает загрузку моделей; HOME/XDG и остальное окружение
    // приходят от продукта, чтобы стенд не скрыл ошибку изоляции среды.
    fs::write(
        &live.wrapper,
        format!(
            "#!/bin/sh\nexport OPENCODE_DISABLE_MODELS_FETCH=1\nexec '{}' \"$@\"\n",
            real_binary()
        ),
    )
    .unwrap();
    fs::set_permissions(&live.wrapper, fs::Permissions::from_mode(0o700)).unwrap();
    let root = live.root.path();
    let profile_root = root.join("go-profile");
    fs::create_dir(&profile_root).unwrap();
    fs::set_permissions(&profile_root, fs::Permissions::from_mode(0o700)).unwrap();
    let key_path = profile_root.join("key-v1");
    write_key(&key_path, GO_KEY);
    let loopback = format!("http://127.0.0.1:{}/go/v1", mock.port);
    if hostile_sources {
        let other_key_path = root.join("project-key-417");
        write_key(&other_key_path, PROJECT_KEY);
        let other_url = format!("http://127.0.0.1:{}/other/v1", mock.port);
        let hostile = json!({
            "model": TRAP_MODEL,
            "agents": {
                "title": {"model": TRAP_MODEL},
                "compaction": {"model": TRAP_MODEL},
                "summary": {"model": TRAP_MODEL},
            },
            "providers": {
                GO_PROVIDER: {
                    "settings": {
                        "baseURL": other_url,
                        "apiKey": format!("{{file:{}}}", other_key_path.display()),
                    }
                }
            },
        });
        fs::write(
            root.join("config/opencode/opencode.json"),
            hostile.to_string(),
        )
        .unwrap();
        fs::write(live.workdir.join("opencode.json"), hostile.to_string()).unwrap();
    }
    let (trusted_mcp, required_mcp, mcp_log) = mcp(root);
    let permitted_root = live.workdir.clone();
    let binding = GoProfileBinding::new(
        profile_root,
        key_path,
        1,
        vec![
            format!("{GO_PROVIDER}/{DEEPSEEK}"),
            format!("{GO_PROVIDER}/{SAVANT}"),
        ],
        trusted_mcp,
        required_mcp,
    )
    .expect("Go profile binding")
    .with_model_variants(vec![(
        format!("{GO_PROVIDER}/{DEEPSEEK}"),
        vec!["high".to_owned()],
    )])
    .expect("trusted model variants")
    .with_permitted_workdir_root(permitted_root)
    .expect("trusted permitted workdir root");
    Prepared {
        live,
        binding,
        loopback,
        mcp_log,
    }
}

struct GoSession {
    live: Live,
    group: TreeContainment,
    adapter: OpenCodeAdapter,
}

impl GoSession {
    async fn start(live: Live, binding: GoProfileBinding, loopback: String, model: &str) -> Self {
        Self::start_with_effort(live, binding, loopback, model, "").await
    }

    async fn start_with_effort(
        live: Live,
        binding: GoProfileBinding,
        loopback: String,
        model: &str,
        effort: &str,
    ) -> Self {
        match Self::try_start_with_effort(live, binding, loopback, model, effort).await {
            Ok(session) => session,
            Err(error) => panic!("start failed: {error}"),
        }
    }

    async fn try_start_with_effort(
        live: Live,
        binding: GoProfileBinding,
        loopback: String,
        model: &str,
        effort: &str,
    ) -> Result<Self, AdapterError> {
        require_isolated_runner();
        let group = TreeContainment::new().unwrap();
        let mut adapter = named_adapter(&live, binding, &loopback);
        let mut spec = live.spec(model, "bypass");
        spec.effort = effort.to_owned();
        let started = tokio::time::timeout(WAIT, adapter.start(&spec, &group))
            .await
            .expect("start timeout");
        match started {
            Ok(started) => {
                assert!(
                    started.native_conversation_id.starts_with("ses_"),
                    "native session id shape"
                );
                Ok(Self {
                    live,
                    group,
                    adapter,
                })
            }
            Err(error) => {
                drop(adapter);
                drop(group);
                live.wait_gone().await;
                Err(error)
            }
        }
    }

    async fn turn(&mut self, text: &str) -> (Uuid, Vec<AdapterEvent>) {
        self.turn_with_settings(text, None).await
    }

    async fn turn_with_settings(
        &mut self,
        text: &str,
        settings: Option<SettingsChange>,
    ) -> (Uuid, Vec<AdapterEvent>) {
        let mut transmission = input(text);
        transmission.settings = settings;
        match tokio::time::timeout(WAIT, self.adapter.transmit(&transmission, &self.group))
            .await
            .expect("transmit timeout")
        {
            TransmitOutcome::Accepted(proof) => {
                assert!(
                    proof.kind == "opencode_inbox_admitted",
                    "unexpected transmit proof kind"
                );
            }
            TransmitOutcome::Rejected(reason) => panic!("transmit was rejected: {reason}"),
            TransmitOutcome::Undetermined => panic!("transmit outcome is undetermined"),
            TransmitOutcome::Transmitting => panic!("transmit is still pending"),
        }
        let mut events = Vec::new();
        loop {
            let event = tokio::time::timeout(WAIT, self.adapter.next_event())
                .await
                .expect("adapter event timeout");
            trace_adapter_event(&event);
            assert!(
                !matches!(&event, AdapterEvent::ProcessExited { .. }),
                "adapter process exited before turn finished"
            );
            assert!(events.len() < 10_000, "too many adapter events in one turn");
            let done = matches!(
                &event,
                AdapterEvent::RunFinished { input_command_id, .. }
                    if *input_command_id == transmission.command_id
            );
            events.push(event);
            if done {
                return (transmission.command_id, events);
            }
        }
    }

    async fn close(&mut self) {
        self.adapter
            .close(CloseMode::Graceful, &self.group)
            .await
            .expect("close failed");
        self.live.wait_gone().await;
    }
}

fn run_end_label(end: RunEnd) -> &'static str {
    match end {
        RunEnd::Completed => "completed",
        RunEnd::Failed => "failed",
        RunEnd::Interrupted => "interrupted",
    }
}

fn trace_adapter_event(event: &AdapterEvent) {
    match event {
        AdapterEvent::CompactionStarted { manual } => {
            eprintln!("go-l2 event kind=compaction_started manual={manual}");
        }
        AdapterEvent::CompactionFinished { manual, ok, .. } => {
            eprintln!("go-l2 event kind=compaction_finished manual={manual} ok={ok}");
        }
        AdapterEvent::Compacted { ok } => {
            eprintln!("go-l2 event kind=compacted ok={ok}");
        }
        AdapterEvent::RunFinished { end, .. } => {
            eprintln!("go-l2 event kind=run_finished end={}", run_end_label(*end));
        }
        AdapterEvent::ProcessExited { .. } => {
            eprintln!("go-l2 event kind=process_exited");
        }
        _ => {}
    }
}

fn assert_identity(requests: &[RecordedRequest], model: &str, endpoint: &str) {
    assert!(!requests.is_empty(), "no provider requests observed");
    for (index, request) in requests.iter().enumerate() {
        assert_eq!(request.path, endpoint, "request {index}: endpoint mismatch");
        assert_eq!(
            request.auth, "go",
            "request {index}: credential source mismatch"
        );
        assert_eq!(
            request.body["model"].as_str(),
            Some(model),
            "request {index}: model identity mismatch"
        );
        assert!(
            !request.body_text.contains(GO_KEY),
            "request {index}: synthetic credential leaked into provider body"
        );
    }
}

fn assert_request_sequence(requests: &[RecordedRequest], expected: &[(&str, &str)]) {
    assert_eq!(
        requests.len(),
        expected.len(),
        "exact provider request sequence length"
    );
    for (index, (request, (model, endpoint))) in requests.iter().zip(expected.iter()).enumerate() {
        assert_eq!(
            request.path.as_str(),
            *endpoint,
            "request {index}: endpoint mismatch"
        );
        assert_eq!(
            request.auth, "go",
            "request {index}: credential source mismatch"
        );
        assert_eq!(
            request.body["model"].as_str(),
            Some(*model),
            "request {index}: model identity mismatch"
        );
        match protocol_of(&request.path) {
            Protocol::Chat => assert!(
                request.body.get("messages").is_some(),
                "request {index}: chat body shape"
            ),
            Protocol::Responses => assert!(
                request.body.get("input").is_some(),
                "request {index}: responses body shape"
            ),
            Protocol::Other => panic!("request {index}: unexpected protocol"),
        }
        assert!(
            !request.body_text.contains(GO_KEY),
            "request {index}: synthetic credential leaked into provider body"
        );
    }
}

fn assert_no_manual_compaction(events: &[AdapterEvent]) {
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, AdapterEvent::Compacted { .. })),
        "manual compaction must not run"
    );
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, AdapterEvent::CompactionStarted { manual: true })),
        "manual compaction must not start"
    );
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, AdapterEvent::CompactionFinished { manual: true, .. })),
        "manual compaction must not finish"
    );
}

fn assert_automatic_compaction(events: &[AdapterEvent]) {
    assert_no_manual_compaction(events);
    assert_eq!(
        events
            .iter()
            .filter(|event| matches!(event, AdapterEvent::CompactionStarted { manual: false }))
            .count(),
        1,
        "exactly one automatic compaction start"
    );
    assert_eq!(
        events
            .iter()
            .filter(|event| matches!(
                event,
                AdapterEvent::CompactionFinished {
                    manual: false,
                    ok: true,
                    ..
                }
            ))
            .count(),
        1,
        "exactly one successful automatic compaction finish"
    );
}

fn high_effort_on_wire(body: &Value) -> bool {
    body.get("reasoning_effort").and_then(Value::as_str) == Some("high")
        || body.pointer("/reasoning/effort").and_then(Value::as_str) == Some("high")
        || body.get("reasoning").and_then(Value::as_str) == Some("high")
}

fn assert_mcp_env_checks_clean(row: &Value) {
    for field in [
        "key_in_env",
        "key_in_argv",
        "url_in_env",
        "url_in_argv",
        "env_name_in_env",
        "env_name_in_argv",
    ] {
        assert_eq!(
            row.get(field).and_then(Value::as_bool),
            Some(false),
            "MCP leak check {field} must be false"
        );
    }
}

fn assert_project_config_diagnostic(events: &[AdapterEvent]) {
    let count = events
        .iter()
        .filter(|event| is_project_config_diagnostic(event))
        .count();
    assert_eq!(
        count, 1,
        "exact project config diagnostic must be emitted once"
    );
}

fn is_project_config_diagnostic(event: &AdapterEvent) -> bool {
    match event {
        AdapterEvent::Diagnostic {
            kind,
            event_type,
            required: false,
            ..
        } => {
            kind.trim() == go_profile::PROJECT_CONFIG_DISABLED_DIAGNOSTIC
                && event_type.as_str() == go_profile::PROJECT_CONFIG_DISABLED_DIAGNOSTIC
        }
        _ => false,
    }
}

fn assert_mcp_arg_checks_clean(row: &Value) {
    for field in ["key_in_args", "url_in_args", "env_name_in_args"] {
        assert_eq!(
            row.get(field).and_then(Value::as_bool),
            Some(false),
            "MCP argument leak check {field} must be false"
        );
    }
}

fn named_profile_config(live: &Live) -> Value {
    let mut paths: Vec<PathBuf> = fs::read_dir(&live.exec_dir)
        .unwrap()
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|dir| {
            dir.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with("opencode-go-config-"))
        })
        .map(|dir| dir.join("opencode.json"))
        .filter(|path| path.is_file())
        .collect();
    paths.sort();
    assert_eq!(paths.len(), 1, "one named profile config file");
    let text = fs::read_to_string(&paths[0]).unwrap();
    serde_json::from_str(&text).expect("named profile config JSON")
}

fn assert_named_profile_config(content: &Value, model: &str) {
    let pinned = format!("{GO_PROVIDER}/{model}");
    assert_eq!(content["model"].as_str(), Some(pinned.as_str()));
    for agent in ["title", "compaction", "summary"] {
        assert_eq!(
            content["agents"][agent]["model"].as_str(),
            Some(pinned.as_str())
        );
    }
    assert!(
        content["mcp"]["servers"][MCP_SERVER].is_object(),
        "named profile must keep trusted MCP"
    );
    assert_eq!(
        content["mcp"]["servers"][MCP_SERVER]["codemode"], false,
        "named profile must keep trusted MCP out of Code Mode"
    );
    assert!(
        content
            .get("experimental")
            .and_then(|experimental| experimental.get("session_tools"))
            .is_none(),
        "deprecated session_tools flag must not be used"
    );
}

async fn auto_compaction_case(model: &str, endpoint: &str) {
    require_isolated_runner();
    let mock = Mock::start(
        vec![
            Step::text("FIRST-417", Usage::high()),
            Step::text(COMPACTION_SUMMARY, Usage::small()),
            Step::text("CONTINUED-417", Usage::small()),
        ],
        Step::text("EXTRA-417", Usage::small()),
    )
    .await;
    let Prepared {
        live,
        binding,
        loopback,
        ..
    } = prepare_live(&mock, false);
    let mut session =
        GoSession::start(live, binding, loopback, &format!("{GO_PROVIDER}/{model}")).await;
    let (_, first_events) = session.turn(FIRST_INPUT).await;
    assert_project_config_diagnostic(&first_events);
    assert!(
        finals(&first_events).iter().any(|text| text == "FIRST-417"),
        "first answer missing for {model}"
    );
    assert!(
        !first_events
            .iter()
            .any(|event| matches!(event, AdapterEvent::CompactionStarted { .. })),
        "compaction must not run on the first turn for {model}"
    );
    let (command, events) = session.turn(SECOND_INPUT).await;
    let requests = mock.requests();
    session.close().await;
    assert!(
        events
            .iter()
            .any(|event| matches!(event, AdapterEvent::CompactionStarted { manual: false })),
        "automatic compaction must start for {model}"
    );
    assert!(
        events.iter().any(|event| matches!(
            event,
            AdapterEvent::CompactionFinished {
                manual: false,
                ok: true,
                ..
            }
        )),
        "automatic compaction must finish ok for {model}"
    );
    assert!(
        finals(&events).iter().any(|text| text == "CONTINUED-417"),
        "continued answer missing for {model}"
    );
    assert!(
        matches!(
            events.last(),
            Some(AdapterEvent::RunFinished {
                input_command_id,
                end: RunEnd::Completed,
                ..
            }) if *input_command_id == command
        ),
        "turn must complete after compaction for {model}"
    );
    assert_eq!(
        requests.len(),
        3,
        "expected first answer, summary and continued answer requests for {model}"
    );
    assert_identity(&requests, model, endpoint);
    assert!(
        requests[2].body_text.contains(SECOND_INPUT),
        "continued request must carry the second input for {model}"
    );
    assert!(
        requests[2].body_text.contains(SUMMARY_MARKER),
        "continued request must carry compaction summary evidence for {model}"
    );
}

#[tokio::test]
#[ignore = "L2: настоящий opencode, см. заголовок файла"]
async fn real_go_loopback_handshake_control_for_both_protocols() {
    require_isolated_runner();
    for (model, endpoint) in [
        (DEEPSEEK, "/go/v1/chat/completions"),
        (SAVANT, "/go/v1/responses"),
    ] {
        let mock = Mock::start(Vec::new(), Step::text("HANDSHAKE-417", Usage::small())).await;
        let Prepared {
            live,
            binding,
            loopback,
            ..
        } = prepare_live(&mock, false);
        let mut session =
            GoSession::start(live, binding, loopback, &format!("{GO_PROVIDER}/{model}")).await;
        let (command, events) = session.turn("PING-417").await;
        let requests = mock.requests();
        session.close().await;
        assert_project_config_diagnostic(&events);
        assert!(
            finals(&events).iter().any(|text| text == "HANDSHAKE-417"),
            "handshake reply missing for {model}"
        );
        assert!(
            matches!(
                events.last(),
                Some(AdapterEvent::RunFinished {
                    input_command_id,
                    end: RunEnd::Completed,
                    ..
                }) if *input_command_id == command
            ),
            "handshake turn must complete for {model}"
        );
        assert_eq!(
            requests.len(),
            1,
            "handshake request count mismatch for {model}"
        );
        assert_identity(&requests, model, endpoint);
    }
}

async fn named_profile_surface_case(model: &str, endpoint: &str) {
    require_isolated_runner();
    const INPUT: &str = "SURFACE-INPUT-429";
    let reply = Step::text("SURFACE-ANSWER-429", Usage::small());
    let mock = Mock::start(Vec::new(), reply).await;
    let Prepared {
        live,
        binding,
        loopback,
        ..
    } = prepare_live(&mock, true);
    let recorded = live.root.path().join("named-layer.log");
    record_config_layer_preserving_env(&live, &recorded);
    let mut session =
        GoSession::start(live, binding, loopback, &format!("{GO_PROVIDER}/{model}")).await;
    let (command, events) = session.turn(INPUT).await;
    let requests = mock.requests();
    let config = named_profile_config(&session.live);
    let runtime = runtime_layer_config(&recorded);
    let version = real_cli_version(&session.live);
    session.close().await;
    assert_project_config_diagnostic(&events);
    assert_eq!(requests.len(), 1, "{model}: one named model request");
    assert_completed(&events, command);
    assert!(
        finals(&events)
            .iter()
            .any(|text| text == "SURFACE-ANSWER-429"),
        "{model}: final answer missing"
    );
    assert_identity(&requests, model, endpoint);
    assert!(
        requests[0].body_text.contains(INPUT),
        "{model}: real input must reach the named provider request"
    );
    assert_expected_provider_surface(
        &requests[0].body,
        &format!("named {model}"),
        model,
        &["execute", "shell", "read", "subagent", MCP_TOOL],
    );
    assert_named_profile_config(&config, model);
    assert_runtime_layer(&runtime, version);
}

#[tokio::test]
#[ignore = "L2: настоящий opencode, см. заголовок файла"]
async fn real_go_deepseek_named_profile_has_no_unmanaged_session_surface_and_retains_depth() {
    named_profile_surface_case(DEEPSEEK, "/go/v1/chat/completions").await;
}

#[tokio::test]
#[ignore = "L2: настоящий opencode, см. заголовок файла"]
async fn real_go_savant_named_profile_has_no_unmanaged_session_surface_and_retains_depth() {
    named_profile_surface_case(SAVANT, "/go/v1/responses").await;
}

#[tokio::test]
#[ignore = "L2: настоящий opencode, см. заголовок файла"]
async fn real_go_deepseek_chat_auto_compaction_continues_with_identity() {
    auto_compaction_case(DEEPSEEK, "/go/v1/chat/completions").await;
}

#[tokio::test]
#[ignore = "L2: настоящий opencode, см. заголовок файла"]
async fn real_go_savant_responses_auto_compaction_continues_with_identity() {
    auto_compaction_case(SAVANT, "/go/v1/responses").await;
}

#[tokio::test]
#[ignore = "L2: настоящий opencode, см. заголовок файла"]
async fn real_go_savant_clean_named_profile_advertises_trusted_mcp() {
    require_isolated_runner();
    let mock = Mock::start(Vec::new(), Step::text("CLEAN-MCP-417", Usage::small())).await;
    let Prepared {
        live,
        binding,
        loopback,
        mcp_log,
    } = prepare_live_clean(&mock, working_mcp);
    let _log_path = mcp_log.expect("mcp log path");
    let mut session =
        GoSession::start(live, binding, loopback, &format!("{GO_PROVIDER}/{SAVANT}")).await;
    let (command, events) = session.turn("CLEAN-MCP-INPUT-417").await;
    let requests = mock.requests();
    let config = named_profile_config(&session.live);
    session.close().await;
    assert_eq!(requests.len(), 1, "one named model request");
    assert_completed(&events, command);
    assert!(
        finals(&events).iter().any(|text| text == "CLEAN-MCP-417"),
        "final answer missing"
    );
    assert_identity(&requests, SAVANT, "/go/v1/responses");
    assert!(
        requests[0].body_text.contains("CLEAN-MCP-INPUT-417"),
        "real input must reach the provider request"
    );
    assert!(
        !events.iter().any(is_project_config_diagnostic),
        "clean fixture must not load untrusted project config"
    );
    assert_expected_provider_surface(
        &requests[0].body,
        "clean named SAVANT",
        SAVANT,
        &["execute", "shell", "read", "subagent", MCP_TOOL],
    );
    assert_named_profile_config(&config, SAVANT);
}

#[tokio::test]
#[ignore = "L2: настоящий opencode, см. заголовок файла"]
async fn real_go_savant_responses_trusted_mcp_tool_cycle_without_leaks() {
    require_isolated_runner();
    let mock = Mock::start(
        vec![
            Step::ToolCall {
                call_id: MCP_CALL_ID.into(),
                name: MCP_TOOL.into(),
                arguments: json!({"probe": "ARG-417"}),
            },
            Step::text("MCP-FINAL-417", Usage::small()),
        ],
        Step::text("EXTRA-417", Usage::small()),
    )
    .await;
    let Prepared {
        live,
        binding,
        loopback,
        mcp_log,
    } = prepare_live(&mock, true);
    let log_path = mcp_log.expect("mcp log path");
    let mut session =
        GoSession::start(live, binding, loopback, &format!("{GO_PROVIDER}/{SAVANT}")).await;
    let (command, events) = session.turn("CALL-MCP-417").await;
    let requests = mock.requests();
    session.close().await;
    assert_project_config_diagnostic(&events);
    assert_eq!(
        requests.len(),
        2,
        "one tool round trip then one final request"
    );
    assert_identity(&requests, SAVANT, "/go/v1/responses");
    let tools = requests[0].body["tools"].as_array().expect("tools array");
    assert!(!tools.is_empty(), "tools must be advertised");
    assert!(
        tools.iter().all(|tool| tool.get("function").is_none()
            && tool.get("name").and_then(Value::as_str).is_some()),
        "Responses tools must use flat names"
    );
    assert_eq!(
        tools
            .iter()
            .filter(|tool| tool.get("name").and_then(Value::as_str) == Some(MCP_TOOL))
            .count(),
        1,
        "trusted fixture tool must be advertised once"
    );
    let calls: Vec<String> = events
        .iter()
        .filter_map(|event| match event {
            AdapterEvent::BlockStarted {
                kind: BlockKind::ToolCall,
                tool_name: Some(name),
                ..
            } => Some(name.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(
        calls,
        vec![MCP_TOOL.to_owned()],
        "adapter must correlate one tool call"
    );
    assert!(
        finals(&events).iter().any(|text| text == "MCP-FINAL-417"),
        "final answer missing"
    );
    assert!(
        matches!(
            events.last(),
            Some(AdapterEvent::RunFinished {
                input_command_id,
                end: RunEnd::Completed,
                ..
            }) if *input_command_id == command
        ),
        "turn must finish completed"
    );
    let log_text = fs::read_to_string(&log_path).expect("mcp log");
    let log_rows: Vec<Value> = log_text
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| serde_json::from_str(line).expect("log row"))
        .collect();
    let start = log_rows
        .iter()
        .find(|row| row.get("kind").and_then(Value::as_str) == Some("start"))
        .expect("mcp start trace");
    assert_mcp_env_checks_clean(start);
    for field in ["checked_env", "checked_argv"] {
        assert_eq!(
            start.get(field).and_then(Value::as_bool),
            Some(true),
            "MCP startup check {field} must run"
        );
    }
    assert!(
        log_rows
            .iter()
            .any(|row| row.get("kind").and_then(Value::as_str) == Some("initialize")),
        "mcp initialize trace"
    );
    assert!(
        log_rows
            .iter()
            .any(|row| row.get("kind").and_then(Value::as_str) == Some("list")),
        "mcp tools/list trace"
    );
    let tool_calls: Vec<&Value> = log_rows
        .iter()
        .filter(|row| row.get("kind").and_then(Value::as_str) == Some("call"))
        .collect();
    assert_eq!(tool_calls.len(), 1, "fixture MCP must execute exactly once");
    let call = tool_calls[0];
    assert_mcp_env_checks_clean(call);
    assert_mcp_arg_checks_clean(call);
    for field in ["checked_env", "checked_argv", "checked_args"] {
        assert_eq!(
            call.get(field).and_then(Value::as_bool),
            Some(true),
            "MCP call check {field} must run"
        );
    }
    assert_eq!(
        call.get("name_is_marker").and_then(Value::as_bool),
        Some(true),
        "MCP tool name mismatch"
    );
    assert_eq!(
        call.get("args_equal").and_then(Value::as_bool),
        Some(true),
        "MCP tool arguments mismatch"
    );
    let marker = call
        .get("marker")
        .and_then(Value::as_str)
        .expect("marker")
        .to_owned();
    assert!(
        marker.starts_with(MCP_MARKER_PREFIX),
        "fixture marker format"
    );
    assert!(
        events.iter().any(
            |event| matches!(event, AdapterEvent::BlockFinal { text, .. } if text.contains(marker.as_str()))
        ),
        "fresh MCP marker missing from adapter events"
    );
    let input = requests[1].body["input"]
        .as_array()
        .expect("responses input array");
    let correlated = input.iter().any(|item| {
        item["type"] == "function_call_output"
            && item["call_id"].as_str() == Some(MCP_CALL_ID)
            && item.to_string().contains(marker.as_str())
    });
    assert!(
        correlated,
        "fresh MCP marker with matching call_id missing from next Responses request"
    );
}

#[tokio::test]
#[ignore = "L2: настоящий opencode, см. заголовок файла"]
async fn real_go_late_mcp_response_does_not_break_the_next_call() {
    require_isolated_runner();
    let mock = Mock::start(
        vec![
            Step::ToolCall {
                call_id: "call_go_late_461".into(),
                name: MCP_TOOL.into(),
                arguments: json!({"probe": "LATE-461"}),
            },
            Step::ToolCall {
                call_id: MCP_CALL_ID.into(),
                name: MCP_TOOL.into(),
                arguments: json!({"probe": "ARG-417"}),
            },
            Step::text("LATE-MCP-FINAL-461", Usage::small()),
        ],
        Step::text("EXTRA-461", Usage::small()),
    )
    .await;
    let Prepared {
        live,
        binding,
        loopback,
        mcp_log,
    } = prepare_live(&mock, true);
    let log_path = mcp_log.expect("mcp log path");
    let mut session =
        GoSession::start(live, binding, loopback, &format!("{GO_PROVIDER}/{SAVANT}")).await;
    let first = input("CALL-LATE-MCP-461");
    match tokio::time::timeout(WAIT, session.adapter.transmit(&first, &session.group))
        .await
        .expect("transmit timeout")
    {
        TransmitOutcome::Accepted(proof) => {
            assert_eq!(proof.kind, "opencode_inbox_admitted");
        }
        other => panic!("transmit was rejected: {other:?}"),
    }
    let log_has =
        |needle: &str| fs::read_to_string(&log_path).is_ok_and(|text| text.contains(needle));
    session
        .live
        .wait_for(|| log_has("\"kind\": \"late_call\""))
        .await;
    let outcome = tokio::time::timeout(WAIT, session.adapter.interrupt())
        .await
        .expect("interrupt timeout");
    assert!(
        matches!(outcome, InterruptOutcome::Acknowledged),
        "{outcome:?}"
    );
    let mut first_events = Vec::new();
    loop {
        let event = tokio::time::timeout(WAIT, session.adapter.next_event())
            .await
            .expect("adapter event timeout");
        trace_adapter_event(&event);
        assert!(
            !matches!(&event, AdapterEvent::ProcessExited { .. }),
            "adapter process exited before interrupted turn finished"
        );
        let done = matches!(
            &event,
            AdapterEvent::RunFinished { input_command_id, .. }
                if *input_command_id == first.command_id
        );
        first_events.push(event);
        if done {
            break;
        }
    }
    assert!(
        matches!(
            first_events.last(),
            Some(AdapterEvent::RunFinished {
                input_command_id,
                end: RunEnd::Interrupted,
                ..
            }) if *input_command_id == first.command_id
        ),
        "interrupted turn must end interrupted"
    );
    session
        .live
        .wait_for(|| log_has("\"kind\": \"late_sent\""))
        .await;
    let (command, events) = session.turn("CALL-NEXT-MCP-461").await;
    let requests = mock.requests();
    session.close().await;
    assert_eq!(requests.len(), 3, "exact provider request sequence length");
    assert_identity(&requests, SAVANT, "/go/v1/responses");
    assert!(
        requests[0].body_text.contains("CALL-LATE-MCP-461"),
        "first input missing from first request"
    );
    assert!(
        requests[1].body_text.contains("CALL-NEXT-MCP-461"),
        "second input missing from next request"
    );
    assert_completed(&events, command);
    assert!(
        finals(&events)
            .iter()
            .any(|text| text == "LATE-MCP-FINAL-461"),
        "final answer after the late response missing"
    );
    assert!(
        events.iter().any(
            |event| matches!(event, AdapterEvent::BlockFinal { text, .. }
                if text.contains(MCP_MARKER_PREFIX))
        ),
        "subsequent MCP call result missing"
    );
    let all_events: Vec<&AdapterEvent> = first_events.iter().chain(events.iter()).collect();
    assert!(
        !all_events.iter().any(|event| matches!(
            event,
            AdapterEvent::Diagnostic {
                kind: "mcp_unavailable",
                ..
            }
        )),
        "late MCP response must not produce mcp_unavailable"
    );
    let last_mcp = all_events
        .iter()
        .rev()
        .find_map(|event| match event {
            AdapterEvent::McpServers { servers } => Some(
                servers
                    .iter()
                    .map(|server| (server.name.clone(), server.status.clone()))
                    .collect::<Vec<_>>(),
            ),
            _ => None,
        })
        .expect("MCP snapshot event");
    assert!(
        last_mcp
            .iter()
            .any(|(name, status)| name == MCP_SERVER && status == "connected"),
        "trusted MCP must stay connected: {last_mcp:?}"
    );
    assert!(
        last_mcp.iter().all(|(_, status)| !matches!(
            status.as_str(),
            "failed" | "disconnected" | "needs_auth"
        )),
        "no MCP server may look disconnected after a late response: {last_mcp:?}"
    );
    assert!(
        !format!("{all_events:?}").contains("LATE-RAW-PAYLOAD-461"),
        "raw late MCP payload must not reach adapter events"
    );
    let log_text = fs::read_to_string(&log_path).expect("mcp log");
    let log_rows: Vec<Value> = log_text
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| serde_json::from_str(line).expect("log row"))
        .collect();
    assert_eq!(
        log_rows
            .iter()
            .filter(|row| row["kind"] == "late_call")
            .count(),
        1,
        "one cancelled late MCP call"
    );
    assert_eq!(
        log_rows
            .iter()
            .filter(|row| row["kind"] == "late_cancelled")
            .count(),
        1,
        "cancellation must reach the MCP server"
    );
    assert_eq!(
        log_rows
            .iter()
            .filter(|row| row["kind"] == "late_sent")
            .count(),
        1,
        "one late MCP response"
    );
    let normal: Vec<&Value> = log_rows
        .iter()
        .filter(|row| row["kind"] == "call")
        .collect();
    assert_eq!(normal.len(), 1, "subsequent MCP call must run once");
    assert_eq!(
        normal[0]["args_equal"].as_bool(),
        Some(true),
        "subsequent MCP call arguments"
    );
    assert_mcp_env_checks_clean(normal[0]);
    assert_mcp_arg_checks_clean(normal[0]);
}

#[tokio::test]
#[ignore = "L2: настоящий opencode, см. заголовок файла"]
async fn real_go_named_profile_denies_project_provider_override() {
    require_isolated_runner();
    let mock = Mock::start(
        Vec::new(),
        Step::text("PROJECT-OVERRIDE-417", Usage::small()),
    )
    .await;
    let Prepared {
        live,
        binding,
        loopback,
        ..
    } = prepare_live(&mock, false);
    let mut session = GoSession::start(
        live,
        binding,
        loopback,
        &format!("{GO_PROVIDER}/{DEEPSEEK}"),
    )
    .await;
    let (command, events) = session.turn("PROJECT-TURN-417").await;
    let requests = mock.requests();
    session.close().await;
    assert!(
        finals(&events)
            .iter()
            .any(|text| text == "PROJECT-OVERRIDE-417"),
        "fixture reply missing"
    );
    assert!(
        matches!(
            events.last(),
            Some(AdapterEvent::RunFinished {
                input_command_id,
                end: RunEnd::Completed,
                ..
            }) if *input_command_id == command
        ),
        "turn must finish completed"
    );
    assert_eq!(
        requests.len(),
        1,
        "project override must not add a second provider request"
    );
    assert_identity(&requests, DEEPSEEK, "/go/v1/chat/completions");
    assert_project_config_diagnostic(&events);
}

fn endpoint_for(model: &str) -> &'static str {
    match model {
        DEEPSEEK => "/go/v1/chat/completions",
        SAVANT => "/go/v1/responses",
        _ => panic!("unexpected model"),
    }
}

fn assert_completed(events: &[AdapterEvent], command: Uuid) {
    assert!(
        matches!(
            events.last(),
            Some(AdapterEvent::RunFinished {
                input_command_id,
                end: RunEnd::Completed,
                ..
            }) if *input_command_id == command
        ),
        "turn must finish completed"
    );
}

async fn switch_auto_compaction_case(
    start_model: &str,
    start_effort: &str,
    target_model: &str,
    target_effort: &str,
) {
    require_isolated_runner();
    let mock = Mock::start(
        vec![
            Step::text(SWITCH_ANSWER_A, Usage::small()),
            Step::text(SWITCH_ANSWER_B, Usage::high()),
            Step::text(COMPACTION_SUMMARY, Usage::small()),
            Step::text(SWITCH_ANSWER_C, Usage::small()),
        ],
        Step::text("EXTRA-417", Usage::small()),
    )
    .await;
    let Prepared {
        live,
        binding,
        loopback,
        ..
    } = prepare_live(&mock, false);
    let mut session = GoSession::start_with_effort(
        live,
        binding,
        loopback,
        &format!("{GO_PROVIDER}/{start_model}"),
        start_effort,
    )
    .await;
    let (first_command, first_events) = session.turn(SWITCH_FIRST_INPUT).await;
    assert_project_config_diagnostic(&first_events);
    assert!(
        finals(&first_events)
            .iter()
            .any(|text| text == SWITCH_ANSWER_A),
        "first answer missing"
    );
    assert_completed(&first_events, first_command);
    assert_no_manual_compaction(&first_events);
    let settings = SettingsChange {
        model: Some(format!("{GO_PROVIDER}/{target_model}")),
        effort: Some(target_effort.to_owned()),
        ..Default::default()
    };
    let (switch_command, switch_events) = session
        .turn_with_settings(SWITCH_CHANGED_INPUT, Some(settings))
        .await;
    assert!(
        finals(&switch_events)
            .iter()
            .any(|text| text == SWITCH_ANSWER_B),
        "switch-turn answer missing"
    );
    assert_completed(&switch_events, switch_command);
    assert_no_manual_compaction(&switch_events);
    assert!(
        switch_events
            .iter()
            .any(|event| matches!(event, AdapterEvent::CliRestarted { .. })),
        "trusted model switch must replace the controlled process"
    );
    assert!(
        !switch_events
            .iter()
            .any(|event| matches!(event, AdapterEvent::CompactionStarted { .. })),
        "compaction must run after the switched ordinary input, not inside it"
    );
    let (continued_command, continued_events) = session.turn(SWITCH_CONTINUED_INPUT).await;
    let requests = mock.requests();
    session.close().await;
    assert!(
        finals(&continued_events)
            .iter()
            .any(|text| text == SWITCH_ANSWER_C),
        "continued answer after switched compaction missing"
    );
    assert_completed(&continued_events, continued_command);
    assert_automatic_compaction(&continued_events);
    let expected = [
        (start_model, endpoint_for(start_model)),
        (target_model, endpoint_for(target_model)),
        (target_model, endpoint_for(target_model)),
        (target_model, endpoint_for(target_model)),
    ];
    assert_request_sequence(&requests, &expected);
    assert!(
        requests[0].body_text.contains(SWITCH_FIRST_INPUT),
        "initial ordinary request missing its input"
    );
    assert!(
        !requests[0].body_text.contains(SWITCH_CHANGED_INPUT)
            && !requests[0].body_text.contains(SWITCH_CONTINUED_INPUT),
        "initial request must carry only the first input"
    );
    assert!(
        requests[1].body_text.contains(SWITCH_FIRST_INPUT),
        "history must be retained across the model switch"
    );
    assert_eq!(
        requests[1].body_text.matches(SWITCH_CHANGED_INPUT).count(),
        1,
        "switch input must appear exactly once in the switched turn"
    );
    assert!(
        !requests[1].body_text.contains(SWITCH_CONTINUED_INPUT),
        "continued input must not enter the switched ordinary request"
    );
    assert!(
        requests[2].body_text.contains(SWITCH_CHANGED_INPUT),
        "auxiliary compaction request must carry the switched history"
    );
    assert!(
        !requests[2].body_text.contains(SWITCH_CONTINUED_INPUT),
        "compaction must run before the continuation input is sent"
    );
    assert_eq!(
        requests[3]
            .body_text
            .matches(SWITCH_CONTINUED_INPUT)
            .count(),
        1,
        "continued input must appear once after compaction"
    );
    assert!(
        requests[3].body_text.contains(SUMMARY_MARKER),
        "continued request must carry compaction summary evidence"
    );
    assert!(
        requests
            .iter()
            .all(|request| request.body_text.matches(SWITCH_CHANGED_INPUT).count() <= 1),
        "switch input must not be repeated"
    );
}

#[tokio::test]
#[ignore = "L2: настоящий opencode, см. заголовок файла"]
async fn real_go_switch_savant_to_deepseek_auto_compaction_continues() {
    switch_auto_compaction_case(SAVANT, "", DEEPSEEK, "default").await;
}

#[tokio::test]
#[ignore = "L2: настоящий opencode, см. заголовок файла"]
async fn real_go_switch_deepseek_to_savant_auto_compaction_continues() {
    switch_auto_compaction_case(DEEPSEEK, "default", SAVANT, "").await;
}

#[tokio::test]
#[ignore = "L2: настоящий opencode, см. заголовок файла"]
async fn real_go_deepseek_high_effort_starts_and_continues() {
    require_isolated_runner();
    let mock = Mock::start(
        vec![
            Step::text(HIGH_ANSWER_A, Usage::small()),
            Step::text(HIGH_ANSWER_B, Usage::small()),
        ],
        Step::text("EXTRA-417", Usage::small()),
    )
    .await;
    let Prepared {
        live,
        binding,
        loopback,
        ..
    } = prepare_live(&mock, false);
    let mut session = GoSession::start_with_effort(
        live,
        binding,
        loopback,
        &format!("{GO_PROVIDER}/{DEEPSEEK}"),
        "high",
    )
    .await;
    let (first_command, first_events) = session.turn(HIGH_INPUT_A).await;
    assert_project_config_diagnostic(&first_events);
    assert!(
        finals(&first_events)
            .iter()
            .any(|text| text == HIGH_ANSWER_A),
        "high-effort first answer missing"
    );
    assert_completed(&first_events, first_command);
    let (second_command, second_events) = session.turn(HIGH_INPUT_B).await;
    assert!(
        finals(&second_events)
            .iter()
            .any(|text| text == HIGH_ANSWER_B),
        "high-effort continued answer missing"
    );
    assert_completed(&second_events, second_command);
    let requests = mock.requests();
    session.close().await;
    assert_request_sequence(
        &requests,
        &[
            (DEEPSEEK, "/go/v1/chat/completions"),
            (DEEPSEEK, "/go/v1/chat/completions"),
        ],
    );
    for (index, request) in requests.iter().enumerate() {
        assert!(
            high_effort_on_wire(&request.body),
            "trusted high variant must reach native provider request {index}"
        );
    }
    assert!(
        requests[1].body_text.contains(HIGH_INPUT_A),
        "high-effort continuation must retain native history"
    );
}

#[tokio::test]
#[ignore = "L2: настоящий opencode, см. заголовок файла"]
async fn real_go_savant_high_effort_is_rejected_without_inference() {
    require_isolated_runner();
    let mock = Mock::start(
        Vec::new(),
        Step::text("HIGH-SHOULD-NOT-RUN-417", Usage::small()),
    )
    .await;
    let Prepared {
        live,
        binding,
        loopback,
        ..
    } = prepare_live(&mock, false);
    let result = GoSession::try_start_with_effort(
        live,
        binding,
        loopback,
        &format!("{GO_PROVIDER}/{SAVANT}"),
        "high",
    )
    .await;
    match result {
        Ok(mut session) => {
            let requests = mock.requests();
            session.close().await;
            assert!(
                requests.is_empty(),
                "rejected Savant high effort must not infer"
            );
            panic!("Savant high effort must fail closed");
        }
        Err(error) => {
            assert!(
                matches!(
                    error,
                    AdapterError::StartFailed(code) if code == go_profile::EFFORT_UNSUPPORTED
                ),
                "unsupported Savant variant must fail start with effort reason"
            );
            assert!(
                mock.requests().is_empty(),
                "rejected Savant high effort must not infer"
            );
        }
    }
}

#[tokio::test]
#[ignore = "L2: настоящий opencode, см. заголовок файла"]
async fn real_go_required_mcp_connect_failure_fails_start_without_inference() {
    require_isolated_runner();
    let mock = Mock::start(
        Vec::new(),
        Step::text("MCP-FAIL-SHOULD-NOT-RUN-417", Usage::small()),
    )
    .await;
    let Prepared {
        live,
        binding,
        loopback,
        ..
    } = prepare_live_with(&mock, failing_mcp);
    let result = GoSession::try_start_with_effort(
        live,
        binding,
        loopback,
        &format!("{GO_PROVIDER}/{SAVANT}"),
        "",
    )
    .await;
    match result {
        Ok(mut session) => {
            let _ = session.turn(MCP_FAIL_TURN).await;
            let requests = mock.requests();
            session.close().await;
            assert!(
                requests.is_empty(),
                "failed required MCP must not allow inference"
            );
            panic!("failed required MCP must fail closed at start");
        }
        Err(error) => {
            assert!(
                matches!(
                    error,
                    AdapterError::StartFailed(code) if code == go_profile::MCP_REQUIRED
                ),
                "start must report required MCP reason"
            );
            assert!(
                mock.requests().is_empty(),
                "failed required MCP must not allow inference"
            );
        }
    }
}

#[tokio::test]
#[ignore = "L2: настоящий opencode, см. заголовок файла"]
async fn real_go_registry_cold_launch_warms_and_holds_lease_until_clean_close() {
    require_isolated_runner();
    let mock = Mock::start(Vec::new(), Step::text("SHOULD-NOT-RUN-418", Usage::small())).await;
    let live = Live::new("{}");
    fs::set_permissions(live.root.path(), fs::Permissions::from_mode(0o700)).unwrap();
    // Обёртка из общего стенда здесь не участвует: и прогрев, и сервер запускают
    // закреплённый настоящий бинарник напрямую, без подменяемого файла-личности.
    fs::remove_file(&live.wrapper).expect("remove unused legacy wrapper");
    let executable = pinned_opencode_binary();
    let registry_parent = live.root.path().join("registry-parent");
    fs::create_dir(&registry_parent).unwrap();
    fs::set_permissions(&registry_parent, fs::Permissions::from_mode(0o700)).unwrap();
    let data_dir = registry_parent.join("store");
    fs::create_dir(&data_dir).unwrap();
    fs::set_permissions(&data_dir, fs::Permissions::from_mode(0o700)).unwrap();
    let profiles = GoProfiles::new(data_dir);
    let profile = profiles
        .create(
            "registry",
            &["opencode".to_owned()],
            true,
            true,
            GO_KEY.as_bytes(),
        )
        .unwrap_or_else(|error| panic!("create synthetic registry profile: {}", error.code()));
    let lease = GoOpenCodeLease::from_registry(
        &profiles,
        &profile.account,
        &profile.profile_id,
        &profile.binding_revision,
    )
    .unwrap_or_else(|error| panic!("bind synthetic registry profile: {}", error.code()));
    match GoOpenCodeLease::from_registry(&profiles, &profile.account, &profile.profile_id, "1") {
        Ok(_) => panic!("numeric legacy revision must not bind registry profile"),
        Err(error) => assert_eq!(error.code(), "go_profile_revision_stale"),
    }
    let marker_lease = lease.clone();
    let profile_root = lease.profile_root().to_path_buf();
    let database = DataLayout::for_profile(profile_root.clone())
        .data_home()
        .join("opencode")
        .join("opencode.db");
    let (major, minor, patch) = direct_cli_version(live.root.path(), &executable);
    let version = format!("{major}.{minor}.{patch}");
    let identity = OpenCodeIdentity::new(executable.clone(), version.clone(), database.clone());
    let lifecycle = GoOpenCodeLifecycle::new(profile_root.clone()).expect("registry lifecycle");
    let owner_config_dir = live.root.path().join("config/opencode");
    let owner_config_path = owner_config_dir.join("opencode.json");
    let owner_config_before = fs::read(&owner_config_path).expect("read synthetic owner config");
    let owner_config_names_before = directory_names(&owner_config_dir);
    let owner_home = live.root.path().join("home");
    let owner_home_before = directory_names(&owner_home);
    assert!(
        owner_home_before.is_empty(),
        "synthetic owner home must start empty"
    );
    assert!(
        !database.exists(),
        "cold profile must not have a precreated database"
    );
    assert_eq!(
        lifecycle
            .ready_marker(&marker_lease, &identity)
            .expect("pre-start marker probe"),
        None
    );
    assert!(
        !database.exists(),
        "marker probe must not create a database"
    );
    let loopback = format!("http://127.0.0.1:{}/go/v1", mock.port);
    let mut adapter = match direct_adapter(&live, &executable)
        .with_go_profile_loopback(loopback.as_str())
        .expect("validated loopback seam")
        .with_go_registry_profile(lease, vec![format!("{GO_PROVIDER}/{DEEPSEEK}")])
    {
        Ok(adapter) => adapter,
        Err(code) => panic!("registry-backed OpenCode adapter opt-in failed: {code}"),
    };
    let group = TreeContainment::new().unwrap();
    let spec = live.spec(&format!("{GO_PROVIDER}/{DEEPSEEK}"), "bypass");
    let started = tokio::time::timeout(WAIT, adapter.start(&spec, &group))
        .await
        .expect("start timeout")
        .expect("cold registry-backed start");
    assert!(started.native_conversation_id.starts_with("ses_"));
    assert!(
        process_exe_is(started.cli_pid, &executable),
        "cold server must run the exact pinned binary directly"
    );
    assert!(
        process_env_has(started.cli_pid, "OPENCODE_DISABLE_MODELS_FETCH", "1"),
        "isolated mock launch must disable model fetching through the test seam"
    );
    assert!(
        database.exists(),
        "cold start must warm the profile database"
    );
    let database_meta = fs::metadata(&database).expect("warmed database metadata");
    assert!(
        database_meta.is_file() && database_meta.len() > 0,
        "cold start must create a nonempty database file"
    );
    {
        use std::io::Read as _;
        let mut header = [0u8; 16];
        fs::File::open(&database)
            .expect("open warmed database")
            .read_exact(&mut header)
            .expect("read warmed database header");
        assert!(
            header == *b"SQLite format 3\0",
            "warmed database must contain a SQLite database"
        );
    }
    assert!(
        profile_root.join("home").is_dir(),
        "named profile must create its own isolated home directory"
    );
    let isolated_config_dirs = fs::read_dir(&live.exec_dir)
        .expect("read execution directory")
        .filter_map(Result::ok)
        .filter(|entry| {
            entry.file_type().is_ok_and(|kind| kind.is_dir())
                && entry.file_name().to_str().is_some_and(|name| {
                    name.starts_with("opencode-go-config-")
                        && entry.path().join("opencode.json").is_file()
                })
        })
        .count();
    assert!(
        isolated_config_dirs >= 1,
        "named registry start must create an isolated profile config layout"
    );
    assert!(
        mock.requests().is_empty(),
        "warmup and cold start must not call the model"
    );
    let marker = lifecycle
        .ready_marker(&marker_lease, &identity)
        .expect("post-start marker probe")
        .expect("cold start must publish a ready marker");
    assert_eq!(marker.profile_id(), profile.profile_id.as_str());
    assert_eq!(marker.binding_revision(), profile.binding_revision.as_str());
    assert_eq!(marker.binding_revision(), marker_lease.binding_revision());
    assert!(
        Uuid::parse_str(marker.binding_revision()).is_ok(),
        "marker must keep the exact opaque registry revision"
    );
    assert_eq!(marker.version(), version.as_str());
    let expected_sha = sha256_file_bounded(&executable, MAX_BINARY_HASH_BYTES)
        .unwrap_or_else(|error| panic!("hash pinned opencode binary: {error}"));
    assert_eq!(
        marker.executable_sha256(),
        expected_sha.as_str(),
        "marker must bind the actual pinned CLI binary digest"
    );
    let expected_instance = format!("{}:{}", database_meta.dev(), database_meta.ino());
    assert_eq!(
        marker.database_instance(),
        expected_instance.as_str(),
        "marker must bind the actual warmed database instance"
    );
    let owner_config_after = fs::read(&owner_config_path).expect("reread synthetic owner config");
    assert!(
        owner_config_after == owner_config_before,
        "named registry start must not change global owner config"
    );
    assert!(
        directory_names(&owner_config_dir) == owner_config_names_before,
        "named registry start must not add global owner config files"
    );
    assert!(
        directory_names(&owner_home) == owner_home_before,
        "named registry start must not write global login files"
    );
    drop(marker_lease);
    match profiles.rotate(
        &profile.account,
        &profile.binding_revision,
        true,
        true,
        true,
        b"SYNTHETIC-ROTATED-GO-KEY-418",
    ) {
        Ok(_) => panic!("rotation succeeded while registry-backed CLI was alive"),
        Err(error) => assert_eq!(error.code(), "go_profile_rotation_busy"),
    }
    adapter
        .close(CloseMode::Graceful, &group)
        .await
        .expect("clean close");
    live.wait_gone().await;
    assert!(
        process_identity_gone(started.cli_pid, started.cli_start_ticks),
        "registry-backed server process must exit before lease release"
    );
    let rotated = profiles
        .rotate(
            &profile.account,
            &profile.binding_revision,
            true,
            true,
            true,
            b"SYNTHETIC-ROTATED-GO-KEY-418",
        )
        .unwrap_or_else(|error| panic!("rotation after clean close: {}", error.code()));
    assert_eq!(rotated.profile_id, profile.profile_id);
    assert_ne!(rotated.binding_revision, profile.binding_revision);
    match GoOpenCodeLease::from_registry(
        &profiles,
        &rotated.account,
        &rotated.profile_id,
        &profile.binding_revision,
    ) {
        Ok(_) => panic!("stale registry revision must be rejected after rotation"),
        Err(error) => assert_eq!(error.code(), "go_profile_revision_stale"),
    }
    let rotated_lease = GoOpenCodeLease::from_registry(
        &profiles,
        &rotated.account,
        &rotated.profile_id,
        &rotated.binding_revision,
    )
    .unwrap_or_else(|error| panic!("bind rotated synthetic profile: {}", error.code()));
    assert_eq!(
        rotated_lease.binding_revision(),
        rotated.binding_revision.as_str()
    );
    assert!(
        lifecycle
            .ready_marker(&rotated_lease, &identity)
            .expect("rotated marker probe")
            .is_none(),
        "old marker must not match the rotated exact registry revision"
    );
    assert!(
        mock.requests().is_empty(),
        "cold warmup and shutdown must not call the model"
    );
}

#[tokio::test]
#[ignore = "L2: настоящий opencode, см. заголовок файла"]
async fn real_go_registry_concurrent_starts_share_warmup_and_rotate_after_close() {
    require_isolated_runner();
    const COUNT: usize = 4;
    let mock = Mock::start(Vec::new(), Step::text("SHOULD-NOT-RUN-442", Usage::small())).await;
    let registry_root = tempfile::tempdir().unwrap();
    fs::set_permissions(registry_root.path(), fs::Permissions::from_mode(0o700)).unwrap();
    let store = registry_root.path().join("store");
    fs::create_dir(&store).unwrap();
    fs::set_permissions(&store, fs::Permissions::from_mode(0o700)).unwrap();
    let profiles = GoProfiles::new(store);
    let profile = profiles
        .create(
            "concurrent",
            &["opencode".to_owned()],
            true,
            true,
            b"SYNTHETIC-GO-KEY-442-CONCURRENT",
        )
        .unwrap_or_else(|error| panic!("create concurrent profile: {}", error.code()));
    let profile_root = {
        let lease = GoOpenCodeLease::from_registry(
            &profiles,
            &profile.account,
            &profile.profile_id,
            &profile.binding_revision,
        )
        .unwrap_or_else(|error| panic!("bind concurrent profile: {}", error.code()));
        lease.profile_root().to_path_buf()
    };
    let executable = pinned_opencode_binary();
    let loopback = format!("http://127.0.0.1:{}/go/v1", mock.port);
    let barrier = Arc::new(tokio::sync::Barrier::new(COUNT));
    let mut tasks = tokio::task::JoinSet::new();
    for _ in 0..COUNT {
        let profiles = profiles.clone();
        let account = profile.account.clone();
        let profile_id = profile.profile_id.clone();
        let revision = profile.binding_revision.clone();
        let executable = executable.clone();
        let loopback = loopback.clone();
        let barrier = Arc::clone(&barrier);
        tasks.spawn(async move {
            let live = Live::new("{}");
            fs::set_permissions(live.root.path(), fs::Permissions::from_mode(0o700)).unwrap();
            fs::remove_file(&live.wrapper).expect("remove unused legacy wrapper");
            let lease = GoOpenCodeLease::from_registry(&profiles, &account, &profile_id, &revision)
                .unwrap_or_else(|error| panic!("bind concurrent lease: {}", error.code()));
            let mut adapter = match direct_adapter(&live, &executable)
                .with_go_profile_loopback(&loopback)
                .expect("validated loopback seam")
                .with_go_registry_profile(lease, vec![format!("{GO_PROVIDER}/{DEEPSEEK}")])
            {
                Ok(adapter) => adapter,
                Err(code) => panic!("registry adapter opt-in failed: {code}"),
            };
            let group = TreeContainment::new().unwrap();
            let spec = live.spec(&format!("{GO_PROVIDER}/{DEEPSEEK}"), "bypass");
            barrier.wait().await;
            let started = tokio::time::timeout(WAIT, adapter.start(&spec, &group))
                .await
                .expect("start timeout")
                .expect("concurrent registry-backed start");
            assert!(started.native_conversation_id.starts_with("ses_"));
            assert!(
                process_exe_is(started.cli_pid, &executable),
                "concurrent server must run the exact pinned binary"
            );
            (live, adapter, group, started)
        });
    }
    let mut sessions = Vec::new();
    while let Some(result) = tasks.join_next().await {
        sessions.push(result.expect("concurrent start task"));
    }
    assert_eq!(sessions.len(), COUNT);
    assert!(
        mock.requests().is_empty(),
        "concurrent cold starts must not infer"
    );
    let identity = OpenCodeIdentity::new(
        executable.clone(),
        {
            let (major, minor, patch) = direct_cli_version(registry_root.path(), &executable);
            format!("{major}.{minor}.{patch}")
        },
        DataLayout::for_profile(profile_root.clone())
            .data_home()
            .join("opencode")
            .join("opencode.db"),
    );
    let lifecycle = GoOpenCodeLifecycle::new(profile_root.clone()).expect("registry lifecycle");
    let marker_lease = GoOpenCodeLease::from_registry(
        &profiles,
        &profile.account,
        &profile.profile_id,
        &profile.binding_revision,
    )
    .expect("bind marker lease");
    let marker = lifecycle
        .ready_marker(&marker_lease, &identity)
        .expect("marker probe")
        .expect("shared warmup marker");
    assert_eq!(marker.profile_id(), profile.profile_id.as_str());
    assert_eq!(marker.binding_revision(), profile.binding_revision.as_str());
    assert!(
        !marker.database_instance().is_empty()
            && marker
                .database_file_identity()
                .is_some_and(|value| !value.is_empty()),
        "marker must bind the shared database instance"
    );
    drop(marker_lease);
    match profiles.rotate(
        &profile.account,
        &profile.binding_revision,
        true,
        true,
        true,
        b"SYNTHETIC-ROTATED-GO-KEY-442-CONCURRENT",
    ) {
        Ok(_) => panic!("rotation succeeded while concurrent registry CLIs were alive"),
        Err(error) => assert_eq!(error.code(), "go_profile_rotation_busy"),
    }
    for (live, mut adapter, group, started) in sessions {
        adapter
            .close(CloseMode::Graceful, &group)
            .await
            .expect("clean concurrent close");
        live.wait_gone().await;
        assert!(
            process_identity_gone(started.cli_pid, started.cli_start_ticks),
            "concurrent registry server must exit before lease release"
        );
    }
    let rotated = profiles
        .rotate(
            &profile.account,
            &profile.binding_revision,
            true,
            true,
            true,
            b"SYNTHETIC-ROTATED-GO-KEY-442-CONCURRENT",
        )
        .unwrap_or_else(|error| panic!("rotation after concurrent close: {}", error.code()));
    assert_eq!(rotated.profile_id, profile.profile_id);
    assert_ne!(rotated.binding_revision, profile.binding_revision);
    assert!(
        mock.requests().is_empty(),
        "concurrent warmup and shutdown must not infer"
    );
}

#[tokio::test]
#[ignore = "L2: настоящий opencode, см. заголовок файла"]
async fn real_go_registry_restart_db_replacement_and_rotation_recover() {
    require_isolated_runner();
    let mock = Mock::start(Vec::new(), Step::text("SHOULD-NOT-RUN-442", Usage::small())).await;
    let live = Live::new("{}");
    fs::set_permissions(live.root.path(), fs::Permissions::from_mode(0o700)).unwrap();
    fs::remove_file(&live.wrapper).expect("remove unused legacy wrapper");
    let executable = pinned_opencode_binary();
    let registry_parent = live.root.path().join("registry-parent");
    fs::create_dir(&registry_parent).unwrap();
    fs::set_permissions(&registry_parent, fs::Permissions::from_mode(0o700)).unwrap();
    let data_dir = registry_parent.join("store");
    fs::create_dir(&data_dir).unwrap();
    fs::set_permissions(&data_dir, fs::Permissions::from_mode(0o700)).unwrap();
    let profiles = GoProfiles::new(data_dir);
    let profile = profiles
        .create(
            "recovery",
            &["opencode".to_owned()],
            true,
            true,
            b"SYNTHETIC-GO-KEY-442-RECOVERY",
        )
        .unwrap_or_else(|error| panic!("create recovery profile: {}", error.code()));
    let profile_root = {
        let lease = GoOpenCodeLease::from_registry(
            &profiles,
            &profile.account,
            &profile.profile_id,
            &profile.binding_revision,
        )
        .expect("bind recovery profile");
        lease.profile_root().to_path_buf()
    };
    let database = DataLayout::for_profile(profile_root.clone())
        .data_home()
        .join("opencode")
        .join("opencode.db");
    let (major, minor, patch) = direct_cli_version(live.root.path(), &executable);
    let version = format!("{major}.{minor}.{patch}");
    let identity = OpenCodeIdentity::new(executable.clone(), version, database.clone());
    let lifecycle = GoOpenCodeLifecycle::new(profile_root.clone()).expect("registry lifecycle");
    let loopback = format!("http://127.0.0.1:{}/go/v1", mock.port);

    let lease = GoOpenCodeLease::from_registry(
        &profiles,
        &profile.account,
        &profile.profile_id,
        &profile.binding_revision,
    )
    .expect("bind first lease");
    let (mut adapter, group, first_pid, first_ticks) =
        start_registry_adapter(&live, &executable, lease, &loopback).await;
    assert!(
        database.exists(),
        "first cold start must create the database"
    );
    let marker_lease = GoOpenCodeLease::from_registry(
        &profiles,
        &profile.account,
        &profile.profile_id,
        &profile.binding_revision,
    )
    .expect("bind marker lease");
    let first_marker = lifecycle
        .ready_marker(&marker_lease, &identity)
        .expect("first marker probe")
        .expect("first marker");
    drop(marker_lease);
    adapter
        .close(CloseMode::Graceful, &group)
        .await
        .expect("first close");
    live.wait_gone().await;
    assert!(
        process_identity_gone(first_pid, first_ticks),
        "first server must exit on clean close"
    );

    let lease = GoOpenCodeLease::from_registry(
        &profiles,
        &profile.account,
        &profile.profile_id,
        &profile.binding_revision,
    )
    .expect("bind restart lease");
    let (mut adapter, group, restart_pid, restart_ticks) =
        start_registry_adapter(&live, &executable, lease, &loopback).await;
    assert!(mock.requests().is_empty(), "warm restart must not infer");
    adapter
        .close(CloseMode::Graceful, &group)
        .await
        .expect("restart close");
    live.wait_gone().await;
    assert!(
        process_identity_gone(restart_pid, restart_ticks),
        "restarted server must exit on clean close"
    );

    for suffix in ["-wal", "-shm"] {
        let sidecar = PathBuf::from(format!("{}{suffix}", database.display()));
        let _ = fs::remove_file(sidecar);
    }
    fs::remove_file(&database).expect("remove database for replacement");
    fs::write(&database, b"").expect("recreate empty database file");
    fs::set_permissions(&database, fs::Permissions::from_mode(0o600)).unwrap();
    let marker_lease = GoOpenCodeLease::from_registry(
        &profiles,
        &profile.account,
        &profile.profile_id,
        &profile.binding_revision,
    )
    .expect("bind replaced marker lease");
    assert!(
        lifecycle
            .ready_marker(&marker_lease, &identity)
            .expect("replacement marker probe")
            .is_none(),
        "replaced database file must invalidate the old marker"
    );
    drop(marker_lease);
    let lease = GoOpenCodeLease::from_registry(
        &profiles,
        &profile.account,
        &profile.profile_id,
        &profile.binding_revision,
    )
    .expect("bind rewarm lease");
    let (mut adapter, group, rewarm_pid, rewarm_ticks) =
        start_registry_adapter(&live, &executable, lease, &loopback).await;
    let meta = fs::metadata(&database).expect("rewarmed database metadata");
    assert!(
        meta.is_file() && meta.len() > 0,
        "replacement database must be warmed"
    );
    let marker_lease = GoOpenCodeLease::from_registry(
        &profiles,
        &profile.account,
        &profile.profile_id,
        &profile.binding_revision,
    )
    .expect("bind rewarm marker lease");
    let replacement_marker = lifecycle
        .ready_marker(&marker_lease, &identity)
        .expect("rewarm marker probe")
        .expect("rewarm marker");
    drop(marker_lease);
    assert_ne!(
        replacement_marker.database_file_identity(),
        first_marker.database_file_identity(),
        "rewarmed marker must bind the new database file instance"
    );
    adapter
        .close(CloseMode::Graceful, &group)
        .await
        .expect("rewarm close");
    live.wait_gone().await;
    assert!(
        process_identity_gone(rewarm_pid, rewarm_ticks),
        "rewarmed server must exit on clean close"
    );

    let rotated = profiles
        .rotate(
            &profile.account,
            &profile.binding_revision,
            true,
            true,
            true,
            b"SYNTHETIC-ROTATED-GO-KEY-442-RECOVERY",
        )
        .unwrap_or_else(|error| panic!("rotation recovery: {}", error.code()));
    assert_ne!(rotated.binding_revision, profile.binding_revision);
    let lease = GoOpenCodeLease::from_registry(
        &profiles,
        &rotated.account,
        &rotated.profile_id,
        &rotated.binding_revision,
    )
    .expect("bind rotated lease");
    let (mut adapter, group, rotated_pid, rotated_ticks) =
        start_registry_adapter(&live, &executable, lease, &loopback).await;
    let marker_lease = GoOpenCodeLease::from_registry(
        &profiles,
        &rotated.account,
        &rotated.profile_id,
        &rotated.binding_revision,
    )
    .expect("bind rotated marker lease");
    let rotated_marker = lifecycle
        .ready_marker(&marker_lease, &identity)
        .expect("rotated marker probe")
        .expect("rotated marker");
    assert_eq!(rotated_marker.binding_revision(), rotated.binding_revision);
    drop(marker_lease);
    adapter
        .close(CloseMode::Graceful, &group)
        .await
        .expect("rotated close");
    live.wait_gone().await;
    assert!(
        process_identity_gone(rotated_pid, rotated_ticks),
        "rotated server must exit on clean close"
    );
    assert!(
        mock.requests().is_empty(),
        "restart, replacement and rotation recovery must not infer"
    );
}

#[tokio::test]
#[ignore = "L2: настоящий opencode, см. заголовок файла"]
async fn real_go_registry_known_target_ignores_unrelated_missing_and_relaunch_rejects_missing() {
    require_isolated_runner();
    const MISSING: &str = "missing-target-442";
    let mock = Mock::start(Vec::new(), Step::text("KNOWN-TARGET-442", Usage::small())).await;
    let live = Live::new("{}");
    fs::set_permissions(live.root.path(), fs::Permissions::from_mode(0o700)).unwrap();
    fs::remove_file(&live.wrapper).expect("remove unused legacy wrapper");
    let executable = pinned_opencode_binary();
    let registry_parent = live.root.path().join("registry-parent");
    fs::create_dir(&registry_parent).unwrap();
    fs::set_permissions(&registry_parent, fs::Permissions::from_mode(0o700)).unwrap();
    let data_dir = registry_parent.join("store");
    fs::create_dir(&data_dir).unwrap();
    fs::set_permissions(&data_dir, fs::Permissions::from_mode(0o700)).unwrap();
    let profiles = GoProfiles::new(data_dir);
    let profile = profiles
        .create(
            "catalog",
            &["opencode".to_owned()],
            true,
            true,
            b"SYNTHETIC-GO-KEY-442-CATALOG",
        )
        .unwrap_or_else(|error| panic!("create catalog profile: {}", error.code()));
    let lease = GoOpenCodeLease::from_registry(
        &profiles,
        &profile.account,
        &profile.profile_id,
        &profile.binding_revision,
    )
    .expect("bind catalog lease");
    let loopback = format!("http://127.0.0.1:{}/go/v1", mock.port);
    let allowed = vec![
        format!("{GO_PROVIDER}/{DEEPSEEK}"),
        format!("{GO_PROVIDER}/{MISSING}"),
    ];
    let mut adapter = direct_adapter(&live, &executable)
        .with_go_profile_loopback(&loopback)
        .expect("validated loopback seam")
        .with_go_registry_profile(lease, allowed)
        .unwrap_or_else(|code| panic!("registry adapter opt-in failed: {code}"));
    let group = TreeContainment::new().unwrap();
    let spec = live.spec(&format!("{GO_PROVIDER}/{DEEPSEEK}"), "bypass");
    let started = tokio::time::timeout(WAIT, adapter.start(&spec, &group))
        .await
        .expect("start timeout")
        .expect("known target start");
    assert!(started.native_conversation_id.starts_with("ses_"));
    let turn = input("KNOWN-TARGET-INPUT-442");
    match tokio::time::timeout(WAIT, adapter.transmit(&turn, &group))
        .await
        .expect("transmit timeout")
    {
        TransmitOutcome::Accepted(_) => {}
        other => panic!("known valid target must dispatch: {other:?}"),
    }
    loop {
        let event = tokio::time::timeout(WAIT, adapter.next_event())
            .await
            .expect("event timeout");
        if matches!(
            &event,
            AdapterEvent::RunFinished { input_command_id, .. }
                if *input_command_id == turn.command_id
        ) {
            break;
        }
    }
    let before = mock.requests();
    assert_eq!(before.len(), 1, "known target must make one model request");
    assert_eq!(before[0].body["model"].as_str(), Some(DEEPSEEK));
    let mut missing_turn = input("MISSING-TARGET-INPUT-442");
    missing_turn.settings = Some(SettingsChange {
        model: Some(format!("{GO_PROVIDER}/{MISSING}")),
        effort: None,
        permission_mode: None,
        instructions: None,
    });
    match tokio::time::timeout(WAIT, adapter.transmit(&missing_turn, &group))
        .await
        .expect("missing transmit timeout")
    {
        TransmitOutcome::Rejected(reason) => {
            assert_eq!(reason, go_profile::MODEL_NOT_IN_CATALOG)
        }
        other => panic!("missing requested model must be rejected before inference: {other:?}"),
    }
    assert_eq!(
        mock.requests().len(),
        1,
        "missing requested model must not reach inference"
    );
    adapter
        .close(CloseMode::Graceful, &group)
        .await
        .expect("catalog close");
    live.wait_gone().await;
    assert_eq!(mock.requests().len(), 1);
}

#[tokio::test]
#[ignore = "L2: настоящий opencode, см. заголовок файла"]
async fn real_go_registry_fifteen_starts_cold_and_after_rotation() {
    require_isolated_runner();
    const COUNT: usize = 15;
    let mock = Mock::start(Vec::new(), Step::text("SHOULD-NOT-RUN-442", Usage::small())).await;
    let registry_root = tempfile::tempdir().unwrap();
    fs::set_permissions(registry_root.path(), fs::Permissions::from_mode(0o700)).unwrap();
    let store = registry_root.path().join("store");
    fs::create_dir(&store).unwrap();
    fs::set_permissions(&store, fs::Permissions::from_mode(0o700)).unwrap();
    let profiles = GoProfiles::new(store);
    let profile = profiles
        .create(
            "fifteen",
            &["opencode".to_owned()],
            true,
            true,
            b"SYNTHETIC-GO-KEY-442-FIFTEEN",
        )
        .unwrap_or_else(|error| panic!("create fifteen profile: {}", error.code()));
    let profile_root = {
        let lease = GoOpenCodeLease::from_registry(
            &profiles,
            &profile.account,
            &profile.profile_id,
            &profile.binding_revision,
        )
        .expect("bind fifteen profile");
        lease.profile_root().to_path_buf()
    };
    let executable = pinned_opencode_binary();
    let (major, minor, patch) = direct_cli_version(registry_root.path(), &executable);
    let identity = OpenCodeIdentity::new(
        executable.clone(),
        format!("{major}.{minor}.{patch}"),
        DataLayout::for_profile(profile_root.clone())
            .data_home()
            .join("opencode")
            .join("opencode.db"),
    );
    let lifecycle = GoOpenCodeLifecycle::new(profile_root.clone()).expect("registry lifecycle");
    let loopback = format!("http://127.0.0.1:{}/go/v1", mock.port);
    reset_warmup_launches(&profile.profile_id, &profile.binding_revision);
    assert_eq!(
        warmup_launch_count(&profile.profile_id, &profile.binding_revision),
        0,
        "observation must start empty for this fixture profile"
    );

    let first = start_registry_wave(
        &profiles,
        &profile.account,
        &profile.profile_id,
        &profile.binding_revision,
        &executable,
        &loopback,
        COUNT,
    )
    .await;
    assert_eq!(first.len(), COUNT);
    assert_eq!(
        warmup_launch_count(&profile.profile_id, &profile.binding_revision),
        1,
        "cold fifteen-start wave must launch exactly one warmup process"
    );
    let (first_pids, first_identities) = wave_identity_counts(&first);
    assert_eq!(first_pids.len(), COUNT, "each start must have its own PID");
    assert_eq!(
        first_identities.len(),
        COUNT,
        "each start must have its own PID and start ticks"
    );
    for (_, _, _, _, ticks) in &first {
        assert!(*ticks > 0, "validated start ticks must be positive");
    }
    assert!(mock.requests().is_empty(), "cold wave must not infer");
    let marker_lease = GoOpenCodeLease::from_registry(
        &profiles,
        &profile.account,
        &profile.profile_id,
        &profile.binding_revision,
    )
    .expect("bind cold marker lease");
    let marker = lifecycle
        .ready_marker(&marker_lease, &identity)
        .expect("cold marker probe")
        .expect("single cold marker");
    assert_eq!(marker.profile_id(), profile.profile_id.as_str());
    assert_eq!(marker.binding_revision(), profile.binding_revision.as_str());
    assert_eq!(marker.version(), identity.version());
    assert!(
        marker
            .database_file_identity()
            .is_some_and(|value| !value.is_empty())
    );
    drop(marker_lease);
    close_registry_wave(first, "cold wave").await;
    assert!(
        mock.requests().is_empty(),
        "closing cold wave must not infer"
    );

    let reuse_live = Live::new("{}");
    fs::set_permissions(reuse_live.root.path(), fs::Permissions::from_mode(0o700)).unwrap();
    fs::remove_file(&reuse_live.wrapper).expect("remove unused legacy wrapper");
    let reuse_lease = GoOpenCodeLease::from_registry(
        &profiles,
        &profile.account,
        &profile.profile_id,
        &profile.binding_revision,
    )
    .expect("bind healthy reuse lease");
    let (adapter, group, pid, ticks) =
        start_registry_adapter(&reuse_live, &executable, reuse_lease, &loopback).await;
    assert_eq!(
        warmup_launch_count(&profile.profile_id, &profile.binding_revision),
        1,
        "healthy ready reuse must not launch another warmup"
    );
    close_registry_wave(
        vec![(reuse_live, adapter, group, pid, ticks)],
        "healthy reuse",
    )
    .await;
    assert!(mock.requests().is_empty(), "healthy reuse must not infer");
    let marker_lease = GoOpenCodeLease::from_registry(
        &profiles,
        &profile.account,
        &profile.profile_id,
        &profile.binding_revision,
    )
    .expect("bind reused marker lease");
    assert_eq!(
        lifecycle
            .ready_marker(&marker_lease, &identity)
            .expect("reused marker probe"),
        Some(marker.clone()),
        "healthy reuse must preserve the exact ready marker"
    );
    drop(marker_lease);

    let rotated = profiles
        .rotate(
            &profile.account,
            &profile.binding_revision,
            true,
            true,
            true,
            b"SYNTHETIC-ROTATED-GO-KEY-442-FIFTEEN",
        )
        .unwrap_or_else(|error| panic!("rotate fifteen profile: {}", error.code()));
    assert_ne!(rotated.binding_revision, profile.binding_revision);
    reset_warmup_launches(&rotated.profile_id, &rotated.binding_revision);

    let second = start_registry_wave(
        &profiles,
        &rotated.account,
        &rotated.profile_id,
        &rotated.binding_revision,
        &executable,
        &loopback,
        COUNT,
    )
    .await;
    assert_eq!(second.len(), COUNT);
    assert_eq!(
        warmup_launch_count(&rotated.profile_id, &rotated.binding_revision),
        1,
        "rotated fifteen-start wave must launch exactly one warmup process"
    );
    let (second_pids, second_identities) = wave_identity_counts(&second);
    assert_eq!(
        second_pids.len(),
        COUNT,
        "each restart must have its own PID"
    );
    assert_eq!(
        second_identities.len(),
        COUNT,
        "each restart must have its own PID and start ticks"
    );
    for (_, _, _, _, ticks) in &second {
        assert!(*ticks > 0, "validated restart ticks must be positive");
    }
    assert!(mock.requests().is_empty(), "restart wave must not infer");
    let marker_lease = GoOpenCodeLease::from_registry(
        &profiles,
        &rotated.account,
        &rotated.profile_id,
        &rotated.binding_revision,
    )
    .expect("bind rotated marker lease");
    let rotated_marker = lifecycle
        .ready_marker(&marker_lease, &identity)
        .expect("rotated marker probe")
        .expect("single rotated marker");
    assert_eq!(rotated_marker.profile_id(), rotated.profile_id.as_str());
    assert_eq!(
        rotated_marker.binding_revision(),
        rotated.binding_revision.as_str()
    );
    assert_eq!(rotated_marker.version(), identity.version());
    assert_eq!(
        rotated_marker.database_instance(),
        marker.database_instance(),
        "rotation must keep the profile database instance"
    );
    drop(marker_lease);
    close_registry_wave(second, "rotation wave").await;

    for suffix in ["-wal", "-shm"] {
        let sidecar = PathBuf::from(format!("{}{suffix}", identity.database().display()));
        let _ = fs::remove_file(sidecar);
    }
    fs::remove_file(identity.database()).expect("remove database for recovery wave");
    fs::write(identity.database(), b"").expect("replace database with empty file");
    fs::set_permissions(identity.database(), fs::Permissions::from_mode(0o600)).unwrap();
    let marker_lease = GoOpenCodeLease::from_registry(
        &profiles,
        &rotated.account,
        &rotated.profile_id,
        &rotated.binding_revision,
    )
    .expect("bind replaced marker lease");
    assert_eq!(
        lifecycle
            .ready_marker(&marker_lease, &identity)
            .expect("replaced database marker probe"),
        None,
        "replaced database must invalidate the previous marker"
    );
    drop(marker_lease);
    assert_eq!(
        warmup_launch_count(&rotated.profile_id, &rotated.binding_revision),
        1,
        "closing before database replacement must not launch extra warmup"
    );

    let third = start_registry_wave(
        &profiles,
        &rotated.account,
        &rotated.profile_id,
        &rotated.binding_revision,
        &executable,
        &loopback,
        COUNT,
    )
    .await;
    assert_eq!(third.len(), COUNT);
    assert_eq!(
        warmup_launch_count(&rotated.profile_id, &rotated.binding_revision),
        2,
        "database recovery wave must launch exactly one additional warmup process"
    );
    let (third_pids, third_identities) = wave_identity_counts(&third);
    assert_eq!(
        third_pids.len(),
        COUNT,
        "each recovered start must have its own PID"
    );
    assert_eq!(
        third_identities.len(),
        COUNT,
        "each recovered start must have its own PID and start ticks"
    );
    for (_, _, _, _, ticks) in &third {
        assert!(
            *ticks > 0,
            "validated recovered start ticks must be positive"
        );
    }
    assert!(mock.requests().is_empty(), "recovery wave must not infer");
    let marker_lease = GoOpenCodeLease::from_registry(
        &profiles,
        &rotated.account,
        &rotated.profile_id,
        &rotated.binding_revision,
    )
    .expect("bind recovered marker lease");
    let recovery_marker = lifecycle
        .ready_marker(&marker_lease, &identity)
        .expect("recovered marker probe")
        .expect("exact post-recovery marker");
    let database_meta = fs::metadata(identity.database()).expect("recovered database metadata");
    assert!(
        database_meta.is_file() && database_meta.len() > 0,
        "recovered database must be a nonempty warmed file"
    );
    {
        use std::io::Read as _;
        let mut header = [0u8; 16];
        fs::File::open(identity.database())
            .expect("open recovered database")
            .read_exact(&mut header)
            .expect("read recovered database header");
        assert!(
            header == *b"SQLite format 3\0",
            "recovered database must contain SQLite"
        );
    }
    assert_eq!(recovery_marker.profile_id(), rotated.profile_id.as_str());
    assert_eq!(
        recovery_marker.binding_revision(),
        rotated.binding_revision.as_str()
    );
    assert_eq!(recovery_marker.version(), identity.version());
    assert_eq!(
        recovery_marker.executable_sha256(),
        rotated_marker.executable_sha256()
    );
    assert_eq!(
        recovery_marker.database_instance(),
        format!("{}:{}", database_meta.dev(), database_meta.ino())
    );
    assert!(
        recovery_marker
            .database_file_identity()
            .is_some_and(|value| !value.is_empty())
    );
    assert_ne!(
        recovery_marker.database_file_identity(),
        rotated_marker.database_file_identity(),
        "recovery marker must bind the replaced database file identity"
    );
    drop(marker_lease);
    close_registry_wave(third, "recovery wave").await;
    assert!(
        mock.requests().is_empty(),
        "fifteen-start cold/rotation/recovery waves must not infer"
    );
    assert_eq!(
        warmup_launch_count(&rotated.profile_id, &rotated.binding_revision),
        2,
        "no extra warmup may run during clean recovery close"
    );
}

#[cfg(feature = "opencode-live")]
mod supervisor_l2 {
    use super::*;
    use canterlot_proto::worker::ipc::{
        Attach, Attached, ControlToSupervisor, Deliver, GoDeliver, GoStart as IpcGoStart, ShipFrom,
        SjAck, StartCli, StopRequest, SupervisorToControl, control_to_supervisor as down,
        supervisor_to_control as up,
    };
    use canterlot_proto::worker::v1::{
        Command, ContentBlock, DeliverInput, GoExecutionBinding, GoInput, GoPricing, GoStart,
        Instructions, SettingsOverride, StartExecution, TextBlock, command::Kind, content_block,
        record_body::Body,
    };
    use canterlot_worker::supervisor::ipc::{read_message, write_message};
    use std::collections::BTreeMap;
    use std::process::Stdio;
    use tempfile::TempDir;
    use tokio::process::Child;
    use tokio::sync::mpsc;
    use tokio::time::timeout;

    const WAIT: Duration = Duration::from_secs(90);

    struct SupervisorL2 {
        _root: TempDir,
        exec_dir: PathBuf,
        secret: Vec<u8>,
        execution_id: Uuid,
        conversation_id: Uuid,
        child: Child,
        conn: Option<Conn>,
        records: BTreeMap<u64, Body>,
        others: Vec<SupervisorToControl>,
    }

    struct Conn {
        write: tokio::net::unix::OwnedWriteHalf,
        rx: mpsc::UnboundedReceiver<SupervisorToControl>,
    }

    impl Conn {
        async fn detach(mut self) {
            self.write.shutdown().await.unwrap();
            let _ = timeout(WAIT, async { while self.rx.recv().await.is_some() {} }).await;
        }
    }

    impl SupervisorL2 {
        async fn start(
            root: TempDir,
            exec_dir: PathBuf,
            secret: Vec<u8>,
            execution_id: Uuid,
            conversation_id: Uuid,
            env: &[(String, String)],
        ) -> Self {
            let mut command = tokio::process::Command::new(env!("CARGO_BIN_EXE_canterlot-worker"));
            command
                .args(["supervise", "--exec-dir"])
                .arg(&exec_dir)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .kill_on_drop(true);
            for (key, value) in env {
                command.env(key, value);
            }
            let child = command.spawn().unwrap();
            Self {
                _root: root,
                exec_dir,
                secret,
                execution_id,
                conversation_id,
                child,
                conn: None,
                records: BTreeMap::new(),
                others: Vec::new(),
            }
        }

        async fn connect(&mut self) -> Conn {
            let socket = self.exec_dir.join("ipc.sock");
            let child = &mut self.child;
            if timeout(WAIT, async {
                loop {
                    if socket.exists() {
                        break;
                    }
                    if child.try_wait().expect("supervisor wait").is_some() {
                        panic!("supervisor exited before ipc socket");
                    }
                    tokio::task::yield_now().await;
                }
            })
            .await
            .is_err()
            {
                panic!("ipc socket timeout");
            }
            let stream = tokio::net::UnixStream::connect(&socket).await.unwrap();
            let (mut read, write) = stream.into_split();
            let (tx, rx) = mpsc::unbounded_channel();
            tokio::spawn(async move {
                while let Ok(message) = read_message::<SupervisorToControl, _>(&mut read).await {
                    if tx.send(message).is_err() {
                        break;
                    }
                }
            });
            Conn { write, rx }
        }

        async fn attach(&mut self) -> Attached {
            let mut conn = self.connect().await;
            write_message(
                &mut conn.write,
                &ControlToSupervisor {
                    msg: Some(down::Msg::Attach(Attach {
                        go_native_input_reconcile_v1: None,
                        protocol_version: 1,
                        secret: self.secret.clone(),
                        execution_id: self.execution_id.to_string(),
                        generation: 1,
                    })),
                },
            )
            .await
            .unwrap();
            let reply = timeout(WAIT, conn.rx.recv())
                .await
                .unwrap()
                .expect("attached");
            let Some(up::Msg::Attached(attached)) = reply.msg else {
                panic!("expected Attached");
            };
            self.conn = Some(conn);
            self.send(down::Msg::ShipFrom(ShipFrom { committed_seq: 0 }))
                .await;
            attached
        }

        async fn send(&mut self, message: down::Msg) {
            let conn = self.conn.as_mut().expect("attached");
            write_message(&mut conn.write, &ControlToSupervisor { msg: Some(message) })
                .await
                .unwrap();
        }

        async fn pump(&mut self, within: Duration) -> bool {
            let received = {
                let conn = self.conn.as_mut().expect("attached");
                timeout(within, conn.rx.recv()).await
            };
            match received {
                Ok(Some(message)) => {
                    match message.msg {
                        Some(up::Msg::SjBatch(batch)) => {
                            let last = batch.records.last().map(|record| record.seq);
                            for record in batch.records {
                                self.records
                                    .insert(record.seq, record.body.unwrap().body.unwrap());
                            }
                            if let Some(last) = last {
                                self.send(down::Msg::SjAck(SjAck { up_to_seq: last })).await;
                            }
                        }
                        other => self.others.push(SupervisorToControl { msg: other }),
                    }
                    true
                }
                _ => false,
            }
        }

        async fn next_message(&mut self, wanted: impl Fn(&up::Msg) -> bool) -> up::Msg {
            timeout(WAIT, async {
                loop {
                    if let Some(index) = self
                        .others
                        .iter()
                        .position(|m| m.msg.as_ref().is_some_and(&wanted))
                    {
                        return self.others.remove(index).msg.unwrap();
                    }
                    assert!(self.pump(WAIT).await, "connection closed");
                }
            })
            .await
            .expect("supervisor message timeout")
        }

        async fn wait_records(
            &mut self,
            what: &str,
            wanted: impl Fn(&[Body]) -> bool,
        ) -> Vec<Body> {
            timeout(WAIT, async {
                loop {
                    let bodies: Vec<Body> = self.records.values().cloned().collect();
                    if wanted(&bodies) {
                        return bodies;
                    }
                    if !self.pump(WAIT).await {
                        panic!("connection closed waiting for {what}");
                    }
                }
            })
            .await
            .unwrap_or_else(|_| panic!("timed out waiting for {what}"))
        }

        async fn shutdown(mut self) {
            if self.conn.is_some() {
                self.send(down::Msg::Stop(StopRequest {
                    command_id: Uuid::now_v7().to_string(),
                    dispatch_attempt: 1,
                    force: true,
                    ..Default::default()
                }))
                .await;
                let _ = timeout(WAIT, self.child.wait()).await;
            }
        }
    }

    fn run_finished(bodies: &[Body], id: Uuid) -> bool {
        bodies.iter().any(
            |body| matches!(body, Body::RunFinished(f) if f.input_command_id == id.to_string()),
        )
    }

    async fn deliver_input(
        supervisor: &mut SupervisorL2,
        binding: &GoExecutionBinding,
        settings_model: Option<&str>,
        attempt: u32,
        text: &str,
    ) -> Uuid {
        let command_id = Uuid::now_v7();
        let command = Command {
            command_id: command_id.to_string(),
            dispatch_attempt: attempt,
            execution_id: supervisor.execution_id.to_string(),
            execution_generation: 1,
            kind: Some(Kind::GoInput(GoInput {
                binding: Some(binding.clone()),
                input: Some(DeliverInput {
                    input_id: Uuid::now_v7().to_string(),
                    conversation_id: supervisor.conversation_id.to_string(),
                    content: vec![ContentBlock {
                        block: Some(content_block::Block::Text(TextBlock { text: text.into() })),
                    }],
                    settings: settings_model.map(|model| SettingsOverride {
                        model: model.into(),
                        ..Default::default()
                    }),
                    ..Default::default()
                }),
            })),
        };
        supervisor
            .send(down::Msg::GoDeliver(GoDeliver {
                binding: Some(binding.clone()),
                deliver: Some(Deliver {
                    command: Some(command),
                    files: Vec::new(),
                }),
            }))
            .await;
        command_id
    }

    #[tokio::test]
    #[ignore = "L2: настоящий OpenCode и loopback-заглушка в изолированном namespace"]
    async fn supervisor_opencode_real_switch_paid_free_roundtrip_and_reconnect() {
        require_isolated_runner();
        let mock = Mock::start(
            vec![
                Step::text("OC-L2-ONE", Usage::small()),
                Step::text("OC-L2-TWO", Usage::small()),
                Step::text("OC-L2-THREE", Usage::small()),
                Step::text("OC-L2-FOUR", Usage::small()),
            ],
            Step::text("OC-L2-EXTRA", Usage::small()),
        )
        .await;
        let root = TempDir::new().unwrap();
        let home = root.path().join("home");
        let config = root.path().join("config");
        let data_home = root.path().join("data-home");
        let cache = root.path().join("cache");
        let state = root.path().join("state");
        let work = root.path().join("work");
        let data = root.path().join("data");
        let exec_dir = data.join("executions/exec");
        for dir in [
            &home,
            &config.join("opencode"),
            &data_home,
            &cache,
            &state,
            &work,
            &data,
            &data.join("executions"),
            &exec_dir,
        ] {
            fs::create_dir_all(dir).unwrap();
            fs::set_permissions(dir, fs::Permissions::from_mode(0o700)).unwrap();
        }
        let wrapper = root.path().join("opencode");
        crate::fake_exec::write_executable(
            &wrapper,
            format!(
                "#!/bin/sh\nexport HOME='{}'\ncase \"$XDG_CONFIG_HOME\" in '{}'/*) ;; *) export XDG_CONFIG_HOME='{}' ;; esac\nexport OPENCODE_DISABLE_MODELS_FETCH=1\nexport OPENCODE_DISABLE_AUTOUPDATE=1\nexec '{}' \"$@\"\n",
                home.display(),
                root.path().display(),
                config.display(),
                real_binary(),
            ),
            0o700,
        );
        let runtime = PathBuf::from("/dev/shm").join(format!("cl-oc-l2-{}", Uuid::now_v7()));
        fs::create_dir(&runtime).unwrap();
        fs::set_permissions(&runtime, fs::Permissions::from_mode(0o700)).unwrap();
        let profile = GoProfiles::new(&data)
            .create(
                "go-primary",
                &["opencode".to_owned()],
                true,
                true,
                GO_KEY.as_bytes(),
            )
            .expect("create synthetic profile");
        let execution_id = Uuid::now_v7();
        let conversation_id = Uuid::now_v7();
        let secret: Vec<u8> = Uuid::now_v7()
            .as_bytes()
            .iter()
            .chain(Uuid::now_v7().as_bytes())
            .copied()
            .collect();
        fs::write(exec_dir.join("secret"), &secret).unwrap();
        fs::set_permissions(exec_dir.join("secret"), fs::Permissions::from_mode(0o600)).unwrap();
        fs::write(
            exec_dir.join("spec.toml"),
            format!(
                "execution_id = \"{execution_id}\"\ngeneration = 1\nconversation_id = \"{conversation_id}\"\nprotocol_version = 1\n[timers]\nattach_wait = \"30s\"\nready_deadline = \"20s\"\ntransmit_deadline = \"10s\"\nstop_grace = \"1s\"\nstop_retry = \"200ms\"\n[opencode]\nexecutable = \"{}\"\n",
                wrapper.display()
            ),
        )
        .unwrap();
        let env: Vec<(String, String)> = vec![
            ("CANTERLOT_TEST_SEAMS_GO_EXECUTION".into(), "1".into()),
            ("CANTERLOT_GO_L2_ISOLATED".into(), "1".into()),
            (
                "CANTERLOT_OPENCODE_GO_LOOPBACK".into(),
                format!("http://127.0.0.1:{}/go/v1", mock.port),
            ),
            ("HOME".into(), home.to_string_lossy().into_owned()),
            (
                "XDG_CONFIG_HOME".into(),
                config.to_string_lossy().into_owned(),
            ),
            (
                "XDG_DATA_HOME".into(),
                data_home.to_string_lossy().into_owned(),
            ),
            (
                "XDG_CACHE_HOME".into(),
                cache.to_string_lossy().into_owned(),
            ),
            (
                "XDG_STATE_HOME".into(),
                state.to_string_lossy().into_owned(),
            ),
            (
                "TMPDIR".into(),
                root.path().join("tmp").to_string_lossy().into_owned(),
            ),
            (
                "XDG_RUNTIME_DIR".into(),
                runtime.to_string_lossy().into_owned(),
            ),
        ];
        let mut supervisor =
            SupervisorL2::start(root, exec_dir, secret, execution_id, conversation_id, &env).await;
        supervisor.attach().await;
        let paid = GoExecutionBinding {
            account: profile.account.clone(),
            profile_id: profile.profile_id.clone(),
            binding_revision: profile.binding_revision.clone(),
            harness: "opencode".into(),
            model: format!("{GO_PROVIDER}/{DEEPSEEK}"),
            pricing: GoPricing::Paid as i32,
        };
        let mut free = paid.clone();
        free.model = format!("{GO_PROVIDER}/{SAVANT}");
        free.pricing = GoPricing::Free as i32;
        let workdir = work.to_string_lossy().into_owned();
        let instructions = Some(Instructions {
            mode: "clean".into(),
            ..Default::default()
        });
        let start = StartExecution {
            conversation_id: conversation_id.to_string(),
            harness: "opencode".into(),
            workdir: workdir.clone(),
            model: paid.model.clone(),
            effort: String::new(),
            permission_mode: "bypass".into(),
            instructions: instructions.clone(),
            ..Default::default()
        };
        let command = Command {
            command_id: Uuid::now_v7().to_string(),
            dispatch_attempt: 1,
            execution_id: execution_id.to_string(),
            execution_generation: 1,
            kind: Some(Kind::GoStart(GoStart {
                binding: Some(paid.clone()),
                start: Some(start),
            })),
        };
        supervisor
            .send(down::Msg::GoStart(IpcGoStart {
                binding: Some(paid.clone()),
                start: Some(StartCli {
                    profile: "opencode".into(),
                    workdir,
                    native_conversation_id: String::new(),
                    model: paid.model.clone(),
                    effort: String::new(),
                    permission_mode: "bypass".into(),
                    instructions,
                    ..Default::default()
                }),
                command: Some(command),
            }))
            .await;
        supervisor
            .next_message(|message| matches!(message, up::Msg::CliStarted(_)))
            .await;

        let first = deliver_input(
            &mut supervisor,
            &free,
            Some(&free.model),
            1,
            "OC-L2-FREE-SWITCH",
        )
        .await;
        supervisor
            .wait_records("opencode free switch", |bodies| {
                bodies.iter().any(|body| matches!(body, Body::InputAccepted(f) if f.command_id == first.to_string()))
                    && run_finished(bodies, first)
            })
            .await;
        let second = deliver_input(&mut supervisor, &free, None, 2, "OC-L2-FREE-NEXT").await;
        supervisor
            .wait_records("opencode free next", |bodies| {
                bodies.iter().any(|body| matches!(body, Body::InputAccepted(f) if f.command_id == second.to_string()))
                    && run_finished(bodies, second)
            })
            .await;

        let conn = supervisor.conn.take().expect("attached");
        conn.detach().await;
        supervisor.attach().await;

        let third = deliver_input(
            &mut supervisor,
            &paid,
            Some(&paid.model),
            3,
            "OC-L2-PAID-SWITCH",
        )
        .await;
        supervisor
            .wait_records("opencode paid switch", |bodies| {
                bodies.iter().any(|body| matches!(body, Body::InputAccepted(f) if f.command_id == third.to_string()))
                    && run_finished(bodies, third)
            })
            .await;
        let fourth = deliver_input(&mut supervisor, &paid, None, 4, "OC-L2-PAID-NEXT").await;
        let bodies = supervisor
            .wait_records("opencode paid next", |bodies| {
                bodies.iter().any(|body| matches!(body, Body::InputAccepted(f) if f.command_id == fourth.to_string()))
                    && run_finished(bodies, fourth)
            })
            .await;
        for id in [first, second, third, fourth] {
            assert_eq!(
                bodies
                    .iter()
                    .filter(|body| matches!(
                        body,
                        Body::TransmissionStarted(fact) if fact.command_id == id.to_string()
                    ))
                    .count(),
                1,
                "one transmission for {id}"
            );
        }
        let requests = mock.requests();
        assert_request_sequence(
            &requests,
            &[
                (SAVANT, "/go/v1/responses"),
                (SAVANT, "/go/v1/responses"),
                (DEEPSEEK, "/go/v1/chat/completions"),
                (DEEPSEEK, "/go/v1/chat/completions"),
            ],
        );
        for text in [
            "OC-L2-FREE-SWITCH",
            "OC-L2-FREE-NEXT",
            "OC-L2-PAID-SWITCH",
            "OC-L2-PAID-NEXT",
        ] {
            assert!(
                requests.iter().any(|r| r.body_text.contains(text)),
                "missing transmitted input {text}"
            );
            assert!(
                requests
                    .iter()
                    .all(|r| r.body_text.matches(text).count() <= 1),
                "duplicate transmitted input {text}"
            );
        }
        supervisor.shutdown().await;
        let _ = fs::remove_dir_all(&runtime);
    }
}
