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
        Adapter, AdapterError, AdapterEvent, BlockKind, CloseMode, RunEnd, SettingsChange,
        TransmitOutcome,
        opencode::{
            OpenCodeAdapter,
            go_profile::{self, GoProfileBinding, TrustedMcpServer},
        },
    },
    containment::TreeContainment,
};
use serde_json::{Value, json};
use std::{
    fs,
    os::unix::fs::PermissionsExt as _,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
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
for line in sys.stdin:
    if not line.strip():
        continue
    message = json.loads(line)
    method = message.get("method")
    if message.get("id") is None:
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
