#![forbid(unsafe_code)]

//! L2: запись кадров RPC настоящего `pi` 1.7.0 через загрузчик canterlot. Каталог агента,
//! сессии и HOME временные, провайдер — заглушка OpenAI на loopback; каталог владельца не
//! читается и не пишется. Без `CANTERLOT_PI_RECORD=1` тест ничего не делает:
//!
//! ```text
//! CANTERLOT_PI_RECORD=1 cargo test -p canterlot-worker --features pi-live --test it pi_record -- --ignored --test-threads=1
//! ```
//!
//! Фикстуры пишутся в `docs/stage0/evidence/pi/` (другой каталог задаёт
//! `CANTERLOT_PI_FIXTURE_DIR`); пути стенда заменяются на `/srv/pi-test/…`.

use crate::pi_lab::{Lab, only_session, settings_json};
use serde_json::{Value, json};
use std::{ffi::OsString, fs, os::unix::fs::symlink, path::PathBuf, time::Duration};

use crate::opencode_stub::Reply;

const IMAGE_PNG: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwAFgwJ/l8S1WQAAAABJRU5ErkJggg==";

fn recording() -> bool {
    std::env::var_os("CANTERLOT_PI_RECORD").is_some_and(|value| value == "1")
}

fn text(text: &str) -> Reply {
    Reply::text(text)
}

fn tool(name: &str, arguments: Value) -> Reply {
    Reply::tool(name, arguments)
}

fn extra(args: &[&str]) -> Vec<OsString> {
    args.iter().map(OsString::from).collect()
}

fn extension(source: &str) -> String {
    source.to_owned()
}

#[tokio::test]
#[ignore = "L2: настоящий pi, см. заголовок файла"]
async fn record_turn_and_tool() {
    if !recording() {
        return;
    }
    let lab = Lab::start(vec![text("Hello from stub.")]).await;
    let mut session = lab.spawn(&[]);
    session
        .request(json!({"type":"prompt","message":"Say hi"}))
        .await;
    session.wait_settled().await.expect("settle");
    session.request(json!({"type":"get_state"})).await;
    session.write_fixture("turn", &lab.replacements());
    assert!(session.finish().await.success());

    let lab = Lab::start(vec![
        tool("bash", json!({"command":"printf TOOL_OK"})),
        text("Done."),
    ])
    .await;
    let mut session = lab.spawn(&[]);
    session
        .request(json!({"type":"prompt","message":"Run the tool"}))
        .await;
    session.wait_settled().await.expect("settle");
    session.write_fixture("tool_call", &lab.replacements());
    assert!(session.finish().await.success());
}

#[tokio::test]
#[ignore = "L2: настоящий pi, см. заголовок файла"]
async fn record_abort_and_queue() {
    if !recording() {
        return;
    }
    let paced = || Reply::Paced {
        chunks: vec![
            "alpha ".into(),
            "beta ".into(),
            "gamma ".into(),
            "delta".into(),
        ],
        pause_ms: 800,
    };
    let lab = Lab::start(vec![paced()]).await;
    let mut session = lab.spawn(&[]);
    session
        .request(json!({"type":"prompt","message":"Stream"}))
        .await;
    session
        .wait_for(
            |frame| {
                frame["type"] == "message_update"
                    && frame["assistantMessageEvent"]["type"] == "text_delta"
            },
            Duration::from_secs(30),
        )
        .await
        .expect("first delta");
    session.request(json!({"type":"abort"})).await;
    session.write_fixture("abort", &lab.replacements());
    assert!(session.finish().await.success());

    let lab = Lab::start(vec![paced()]).await;
    let mut session = lab.spawn(&[]);
    session
        .request(json!({"type":"prompt","message":"Stream"}))
        .await;
    session
        .wait_for(
            |frame| {
                frame["type"] == "message_update"
                    && frame["assistantMessageEvent"]["type"] == "text_delta"
            },
            Duration::from_secs(30),
        )
        .await
        .expect("first delta");
    let steer = session
        .request(json!({"type":"steer","message":"QUEUED_TEXT"}))
        .await;
    assert_eq!(steer["data"]["disposition"], "queued");
    session.request(json!({"type":"clear_queue"})).await;
    session.wait_settled().await.expect("settle");
    session.write_fixture("clear_queue", &lab.replacements());
    assert!(session.finish().await.success());
}

#[tokio::test]
#[ignore = "L2: настоящий pi, см. заголовок файла"]
async fn record_steer_and_handled() {
    if !recording() {
        return;
    }
    let lab = Lab::start(vec![Reply::Paced {
        chunks: vec!["one ".into(), "two ".into(), "three ".into(), "four".into()],
        pause_ms: 500,
    }])
    .await;
    let mut session = lab.spawn(&[]);
    session
        .request(json!({"type":"prompt","message":"Stream"}))
        .await;
    session
        .wait_for(
            |frame| {
                frame["type"] == "message_update"
                    && frame["assistantMessageEvent"]["type"] == "text_delta"
            },
            Duration::from_secs(30),
        )
        .await
        .expect("first delta");
    session
        .request(json!({"type":"steer","message":"STEERED_TEXT"}))
        .await;
    session
        .wait_for(
            |frame| {
                frame["type"] == "message_start"
                    && frame["message"]["role"] == "user"
                    && frame["message"]["content"][0]["text"] == "STEERED_TEXT"
            },
            Duration::from_secs(30),
        )
        .await
        .expect("steer delivered");
    session.wait_settled().await.expect("settle");
    session.write_fixture("steer", &lab.replacements());
    assert!(session.finish().await.success());

    let lab = Lab::start(vec![]).await;
    lab.write_agent_file(
        "extensions/lab.js",
        &extension(
            r#"export default function (pi) {
  pi.registerCommand("labhandled", {
    description: "Handled command for stage0",
    handler: async (_args, ctx) => { ctx.ui.notify("HANDLED_OK", "info"); },
  });
}
"#,
        ),
    );
    let mut session = lab.spawn(&[]);
    let reply = session
        .request(json!({"type":"prompt","message":"/labhandled"}))
        .await;
    assert_eq!(reply["data"]["disposition"], "handled");
    session.write_fixture("handled", &lab.replacements());
    assert!(session.finish().await.success());
}

#[tokio::test]
#[ignore = "L2: настоящий pi, см. заголовок файла"]
async fn record_pending_confirm() {
    if !recording() {
        return;
    }
    let lab = Lab::start(vec![
        tool("bash", json!({"command":"printf CONFIRM_ONE"})),
        tool("bash", json!({"command":"printf CONFIRM_TWO"})),
        text("Done."),
    ])
    .await;
    lab.write_agent_file(
        "extensions/confirm.js",
        &extension(
            r#"export default function (pi) {
  pi.on("tool_call", async (event, ctx) => {
    if (event.toolName === "bash") {
      const ok = await ctx.ui.confirm("Canterlot test", "Run the command?", { timeout: 20000 });
      if (!ok) return { block: true, reason: "Blocked by test" };
    }
  });
}
"#,
        ),
    );
    let mut session = lab.spawn(&[]);
    session
        .request(json!({"type":"prompt","message":"Run twice"}))
        .await;
    let first = session
        .wait_for(
            |frame| frame["type"] == "extension_ui_request" && frame["method"] == "confirm",
            Duration::from_secs(30),
        )
        .await
        .expect("first confirm");
    let first_id = first["id"].as_str().unwrap().to_owned();
    session.answer_cancelled(&first_id).await;
    let second = session
        .wait_for(
            |frame| frame["type"] == "extension_ui_request" && frame["method"] == "confirm",
            Duration::from_secs(30),
        )
        .await
        .expect("second confirm");
    assert_ne!(second["id"], first["id"]);
    session.request(json!({"type":"abort"})).await;
    session.write_fixture("abort_confirm", &lab.replacements());
    assert!(session.finish().await.success());
}

#[tokio::test]
#[ignore = "L2: настоящий pi, см. заголовок файла"]
async fn record_unicode_image_long_bash() {
    if !recording() {
        return;
    }
    let lab = Lab::start(vec![text("ok")]).await;
    let mut session = lab.spawn(&[]);
    session
        .request(json!({
            "type":"prompt",
            "message":"Проверка\u{2028}строки\u{2029}и эмодзи 🌍",
        }))
        .await;
    session.wait_settled().await.expect("settle");
    session.write_fixture("unicode", &lab.replacements());
    assert!(session.finish().await.success());

    let lab = Lab::start(vec![text("red")]).await;
    let mut session = lab.spawn(&[]);
    session
        .request(json!({
            "type":"prompt",
            "message":"What colour is the image?",
            "images":[{"type":"image","data":IMAGE_PNG,"mimeType":"image/png"}],
        }))
        .await;
    session.wait_settled().await.expect("settle");
    session.write_fixture("image", &lab.replacements());
    assert!(session.finish().await.success());

    let lab = Lab::start(vec![
        tool("bash", json!({"command":"seq 1 6000"})),
        text("Long done."),
    ])
    .await;
    let mut session = lab.spawn(&[]);
    session
        .request(json!({"type":"prompt","message":"Run a long command"}))
        .await;
    session.wait_settled().await.expect("settle");
    session.write_fixture("long_bash", &lab.replacements());
    assert!(session.finish().await.success());
}

fn set_control_mode(lab: &Lab, mode: &str) {
    let mut control: Value =
        serde_json::from_slice(&fs::read(&lab.assets.control).unwrap()).unwrap();
    control["mode"] = json!(mode);
    control["generation"] = json!(1);
    control["free_tools"] = json!([
        {"name": "read", "source": "builtin:read"},
        {"name": "ls", "source": "builtin:ls"},
        {"name": "grep", "source": "builtin:grep"},
        {"name": "find", "source": "builtin:find"},
    ]);
    control["protected_paths"] = json!([]);
    fs::write(&lab.assets.control, control.to_string()).unwrap();
}

async fn prompt(session: &mut crate::pi_lab::Session, text: &str) {
    session
        .request(json!({"type":"prompt","message":text}))
        .await;
}

fn confirm_id(frame: &Value) -> String {
    frame["id"].as_str().expect("confirm id").to_owned()
}

#[tokio::test]
#[ignore = "L2: настоящий pi, см. заголовок файла"]
async fn record_gate_asks_and_blocks() {
    if !recording() {
        return;
    }
    // Разрешение владельца: карточка, подтверждение, исполнение команды.
    let lab = Lab::start(vec![
        tool("bash", json!({"command":"printf GATE_ALLOW"})),
        text("Done."),
    ])
    .await;
    set_control_mode(&lab, "ask");
    let mut session = lab.spawn_forwarding_confirms(&[]);
    prompt(&mut session, "Run the gated tool").await;
    let confirm = session
        .wait_for(
            |frame| frame["type"] == "extension_ui_request" && frame["method"] == "confirm",
            Duration::from_secs(30),
        )
        .await
        .expect("gate confirm");
    let id = confirm_id(&confirm);
    session
        .write(&json!({"type":"extension_ui_response","id":id,"confirmed":true}))
        .await;
    session.wait_settled().await.expect("settle");
    session.write_fixture("gate_ask_allow", &lab.replacements());
    assert!(session.finish().await.success());

    // Отказ владельца: вызов закрыт, ход продолжается.
    let lab = Lab::start(vec![
        tool("bash", json!({"command":"printf GATE_DENY"})),
        text("Done."),
    ])
    .await;
    set_control_mode(&lab, "ask");
    let mut session = lab.spawn_forwarding_confirms(&[]);
    prompt(&mut session, "Run the gated tool").await;
    let confirm = session
        .wait_for(
            |frame| frame["type"] == "extension_ui_request" && frame["method"] == "confirm",
            Duration::from_secs(30),
        )
        .await
        .expect("gate confirm");
    let id = confirm_id(&confirm);
    session
        .write(&json!({"type":"extension_ui_response","id":id,"confirmed":false}))
        .await;
    session.wait_settled().await.expect("settle");
    session.write_fixture("gate_ask_deny", &lab.replacements());
    assert!(session.finish().await.success());

    // read_only: без вопроса, сразу отказ.
    let lab = Lab::start(vec![
        tool("bash", json!({"command":"printf GATE_READ_ONLY"})),
        text("Done."),
    ])
    .await;
    set_control_mode(&lab, "read_only");
    let mut session = lab.spawn(&[]);
    prompt(&mut session, "Run the gated tool").await;
    session.wait_settled().await.expect("settle");
    session.write_fixture("gate_read_only", &lab.replacements());
    assert!(session.finish().await.success());
}

#[tokio::test]
#[ignore = "L2: настоящий pi, см. заголовок файла"]
async fn record_gate_interrupt_with_pending_confirm() {
    if !recording() {
        return;
    }
    let lab = Lab::start(vec![
        tool("bash", json!({"command":"printf GATE_INTERRUPT"})),
        text("Done."),
    ])
    .await;
    set_control_mode(&lab, "ask");
    let mut session = lab.spawn_forwarding_confirms(&[]);
    prompt(&mut session, "Run the gated tool").await;
    session
        .wait_for(
            |frame| frame["type"] == "extension_ui_request" && frame["method"] == "confirm",
            Duration::from_secs(30),
        )
        .await
        .expect("gate confirm");
    session.request(json!({"type":"abort"})).await;
    session.write_fixture("gate_interrupt", &lab.replacements());
    assert!(session.finish().await.success());
}

/// Двойник сервера canterlot на stdio: один инструмент `memory_update` с ответом,
/// похожим на ответ хаба.
const CANTERLOT_STUB: &str = r#"import json, sys
def send(value):
    print(json.dumps(value), flush=True)
for line in sys.stdin:
    message = json.loads(line)
    if "id" not in message:
        continue
    method = message.get("method")
    if method == "initialize":
        result = {"protocolVersion": "2025-06-18", "capabilities": {"tools": {}},
                  "serverInfo": {"name": "canterlot", "version": "1"}}
    elif method == "tools/list":
        result = {"tools": [{"name": "memory_update", "description": "Update a memory record",
                  "inputSchema": {"type": "object", "properties": {
                      "id": {"type": "string"}, "body": {"type": "string"}}}}]}
    elif method == "tools/call":
        arguments = message["params"]["arguments"]
        result = {"content": [{"type": "text",
                  "text": json.dumps({"id": arguments["id"], "version": 2})}]}
    else:
        result = {}
    send({"jsonrpc": "2.0", "id": message["id"], "result": result})
"#;

#[tokio::test]
#[ignore = "L2: настоящий pi, см. заголовок файла"]
async fn record_codemode() {
    if !recording() {
        return;
    }
    // Сценарий зовёт инструмент canterlot, встроенный bash и чтение, которое срывается.
    let script = r#"const memory = await tools.mcp__canterlot__memory_update({ id: "00000000-0000-0000-0000-000000000000", body: "Updated by script" });
const shell = await tools.bash({ command: "printf NESTED_OK" });
try {
  await tools.read({ path: "missing.txt" });
} catch (error) {
  text("read failed");
}
text(memory);
text(shell.output);"#;
    let lab = Lab::start(vec![
        tool("codemode", json!({ "code": script })),
        text("Done."),
    ])
    .await;
    let server = lab.root.path().join("mcp-canterlot.py");
    fs::write(&server, CANTERLOT_STUB).unwrap();
    lab.write_agent_file(
        "mcp.json",
        // Наш сервер объявлен напрямую, как у воркера. Второй сервер с выдачей через
        // codemode включает сам инструмент `codemode`.
        &json!({"mcpServers": {
            "canterlot": {
                "command": "python3",
                "args": [server.to_string_lossy()],
                "exposure": "direct",
            },
            "scripted": {
                "command": "python3",
                "args": [server.to_string_lossy()],
                "exposure": "codemode",
            },
        }})
        .to_string(),
    );
    let mut session = lab.spawn_with_args(vec![
        OsString::from("--agent-dir"),
        lab.agent.clone().into_os_string(),
        OsString::from("--session-dir"),
        lab.sessions.clone().into_os_string(),
        OsString::from("--no-approve"),
        OsString::from("-e"),
        lab.assets.first_gate.clone().into_os_string(),
    ]);
    prompt(&mut session, "Run the script").await;
    session.wait_settled().await.expect("settle");
    session.write_fixture("codemode_nested", &lab.replacements());
    assert!(session.finish().await.success());
}

#[tokio::test]
#[ignore = "L2: настоящий pi, см. заголовок файла"]
async fn record_compaction() {
    if !recording() {
        return;
    }
    let lab = Lab::start(vec![
        text("first answer"),
        text("second answer"),
        text("summary"),
    ])
    .await;
    // Маленькое окно и reserve 0: сжатие проходит на короткой сессии.
    let settings = json!({
        "defaultProvider": "mock",
        "defaultModel": "m",
        "defaultThinkingLevel": "low",
        "compaction": {"reserveTokens": 0, "keepRecentTokens": 10},
    });
    fs::write(lab.agent.join("settings.json"), settings.to_string()).unwrap();
    let mut models: Value =
        serde_json::from_slice(&fs::read(lab.agent.join("models.json")).unwrap()).unwrap();
    models["providers"]["mock"]["models"][0]["contextWindow"] = json!(4000);
    fs::write(lab.agent.join("models.json"), models.to_string()).unwrap();

    let mut session = lab.spawn(&[]);
    session
        .request(json!({"type":"set_auto_compaction","enabled":false}))
        .await;
    for prompt in ["one", "two"] {
        session
            .request(json!({"type":"prompt","message":prompt,"images":[]}))
            .await;
        session.wait_settled().await.expect("settle");
    }
    // Длинный текст в сообщениях делает сессию пригодной для сжатия.
    for _ in 0..2 {
        session
            .request(json!({"type":"prompt","message":"word ".repeat(400)}))
            .await;
        session.wait_settled().await.expect("settle");
    }
    session.request(json!({"type":"compact"})).await;
    session.write_fixture("compaction", &lab.replacements());
    assert!(session.finish().await.success());
}

#[tokio::test]
#[ignore = "L2: настоящий pi, см. заголовок файла"]
async fn record_session_lifecycle() {
    if !recording() {
        return;
    }
    let lab = Lab::start(vec![text("created"), text("resumed"), text("forked")]).await;

    let mut session = lab.spawn(&[]);
    session
        .request(json!({"type":"prompt","message":"Create"}))
        .await;
    session.wait_settled().await.expect("settle");
    let created = session.request(json!({"type":"get_state"})).await;
    let path = created["data"]["sessionFile"].as_str().unwrap().to_owned();
    session.write_fixture("session_create", &lab.replacements());
    assert!(session.finish().await.success());
    assert_eq!(only_session(&lab.sessions), PathBuf::from(&path));

    let mut session = lab.spawn(&extra(&["--session", &path]));
    let resumed = session.request(json!({"type":"get_state"})).await;
    assert_eq!(resumed["data"]["sessionFile"], path);
    session
        .request(json!({"type":"prompt","message":"Resume"}))
        .await;
    session.wait_settled().await.expect("settle");
    session.write_fixture("session_resume", &lab.replacements());
    assert!(session.finish().await.success());

    let mut session = lab.spawn(&extra(&["--fork", &path]));
    let forked = session.request(json!({"type":"get_state"})).await;
    assert_ne!(forked["data"]["sessionFile"], path);
    session
        .request(json!({"type":"prompt","message":"Fork"}))
        .await;
    session.wait_settled().await.expect("settle");
    session.write_fixture("session_fork", &lab.replacements());
    assert!(session.finish().await.success());
}

#[tokio::test]
#[ignore = "L2: настоящий pi, см. заголовок файла"]
async fn record_provider_limit_and_context() {
    if !recording() {
        return;
    }
    // Без повторов Pi отдаёт отказ хода тем же кадром, что и лимит провайдера.
    let lab = Lab::start(vec![Reply::Limited {
        body: json!({"error": {
            "message": "Rate limit exceeded. Please retry after 60 seconds.",
            "type": "rate_limit_error",
            "code": "rate_limit_exceeded",
        }}),
        retry_after_s: 60,
    }])
    .await;
    let mut settings = settings_json();
    settings["retry"] = json!({"enabled": false});
    fs::write(lab.agent.join("settings.json"), settings.to_string()).unwrap();
    let mut session = lab.spawn(&[]);
    session
        .request(json!({"type":"prompt","message":"Say hi"}))
        .await;
    session.wait_settled().await.expect("settle");
    session.write_fixture("provider_limit", &lab.replacements());
    assert!(session.finish().await.success());

    let lab = Lab::start(vec![Reply::Status {
        status: 400,
        body: json!({"error": {
            "message": "This model's maximum context length is 128000 tokens. However, your messages resulted in 200000 tokens.",
            "type": "invalid_request_error",
            "code": "context_length_exceeded",
        }}),
    }])
    .await;
    let mut session = lab.spawn(&[]);
    session
        .request(json!({"type":"prompt","message":"Say hi"}))
        .await;
    session.wait_settled().await.expect("settle");
    session.write_fixture("provider_context", &lab.replacements());
    assert!(session.finish().await.success());
}

#[tokio::test]
#[ignore = "L2: настоящий pi, см. заголовок файла"]
async fn record_provider_limit_kimi() {
    if !recording() {
        return;
    }
    // Kimi отвечает на исчерпанную квоту телом без обёртки `error`.
    let lab = Lab::start(vec![Reply::Limited {
        body: json!({
            "message": "You've reached your 5-hour usage limit. Your quota will reset when the current 5-hour window ends. To continue now, purchase extra usage or upgrade your plan: https://www.kimi.com/settings/subscription?tab=quota",
            "type": "exceeded_current_quota_error",
        }),
        retry_after_s: 60,
    }])
    .await;
    let mut settings = settings_json();
    settings["retry"] = json!({"enabled": false});
    fs::write(lab.agent.join("settings.json"), settings.to_string()).unwrap();
    let mut session = lab.spawn(&[]);
    session
        .request(json!({"type":"prompt","message":"Say hi"}))
        .await;
    session.wait_settled().await.expect("settle");
    session.write_fixture("provider_limit_kimi", &lab.replacements());
    assert!(session.finish().await.success());
}

#[tokio::test]
#[ignore = "L2: настоящий pi, см. заголовок файла"]
async fn record_no_models() {
    if !recording() {
        return;
    }
    let lab = Lab::with_models(vec![], Some(json!({"providers":{}}))).await;
    let mut session = lab.spawn(&[]);
    let reply = session
        .request(json!({"type":"prompt","message":"hello"}))
        .await;
    assert_eq!(reply["success"], false);
    session.request(json!({"type":"get_state"})).await;
    session.write_fixture("no_models", &lab.replacements());
    assert!(session.finish().await.success());
}

#[tokio::test]
#[ignore = "L2: настоящий pi, см. заголовок файла"]
async fn record_probe() {
    if !recording() {
        return;
    }
    let lab = Lab::start(vec![]).await;
    let probe_agent = lab.root.path().join("probe-agent");
    let probe_sessions = lab.root.path().join("probe-sessions");
    fs::create_dir_all(&probe_agent).unwrap();
    fs::create_dir_all(&probe_sessions).unwrap();
    symlink(
        lab.agent.join("models.json"),
        probe_agent.join("models.json"),
    )
    .unwrap();
    fs::write(
        probe_agent.join("settings.json"),
        json!({
            "defaultProvider": "mock",
            "defaultModel": "m",
            "defaultThinkingLevel": "low",
        })
        .to_string(),
    )
    .unwrap();
    fs::create_dir_all(probe_agent.join("prompts")).unwrap();
    fs::write(
        probe_agent.join("prompts/labping.md"),
        "---\ndescription: Stage0 prompt template\nargument-hint: \"[text]\"\n---\nPing ${1:-now}.\n",
    )
    .unwrap();
    fs::create_dir_all(probe_agent.join("skills/labskill")).unwrap();
    fs::write(
        probe_agent.join("skills/labskill/SKILL.md"),
        "---\nname: labskill\ndescription: Stage0 skill for the catalog probe.\n---\n\nDo the thing.\n",
    )
    .unwrap();

    let args = vec![
        OsString::from("--agent-dir"),
        probe_agent.clone().into_os_string(),
        OsString::from("--session-dir"),
        probe_sessions.into_os_string(),
        OsString::from("--no-session"),
        OsString::from("--no-mcp"),
        OsString::from("--no-approve"),
    ];
    let mut session = lab.spawn_with_args(args);
    session.request(json!({"type":"get_state"})).await;
    let models = session
        .request(json!({"type":"get_available_models"}))
        .await;
    let entries = models["data"]["models"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    for model in entries {
        let provider = model["provider"].as_str().unwrap_or_default();
        let id = model["id"].as_str().unwrap_or_default();
        session
            .request(json!({"type":"set_model","provider":provider,"modelId":id}))
            .await;
        session
            .request(json!({"type":"get_available_thinking_levels"}))
            .await;
    }
    session.request(json!({"type":"get_commands"})).await;
    session.write_fixture("probe", &lab.replacements());
    assert!(session.finish().await.success());
}

#[tokio::test]
#[ignore = "L2: настоящий pi, см. заголовок файла"]
async fn live_probe_reads_models_levels_and_commands() {
    use canterlot_worker::adapter::pi::catalog::probe;
    use canterlot_worker::config::PiConfig;

    let lab = Lab::start(vec![]).await;
    lab.write_agent_file(
        "prompts/labping.md",
        "---\ndescription: Stage0 prompt template\n---\nPing ${1:-now}.\n",
    );
    lab.write_agent_file(
        "skills/labskill/SKILL.md",
        "---\nname: labskill\ndescription: Stage0 skill.\n---\n\nDo it.\n",
    );
    let work = lab.root.path().join("probe-work");
    let cfg = PiConfig {
        executable: lab.install.package_dir.clone(),
        agent_dir: Some(lab.agent.clone()),
        package_dir: Some(lab.install.package_dir.clone()),
        node: Some(lab.install.node.clone()),
        ..PiConfig::default()
    };
    let catalog = probe(&cfg, &lab.install, &work).await.expect("probe");
    // Версия пробы сверяется с пакетом стенда, а не с литералом: запись идёт
    // тем выпуском, который установлен в лаборатории.
    assert_eq!(catalog.version.label(), lab.install.version_label);
    let ids: Vec<&str> = catalog
        .models
        .iter()
        .map(|model| model.id.as_str())
        .collect();
    assert_eq!(ids, ["mock/m", "other/x"]);
    assert_eq!(
        catalog.models[0].efforts.first().map(String::as_str),
        Some("off")
    );
    assert_eq!(catalog.models[0].default_effort, "low");
    assert_eq!(catalog.models[1].default_effort, "off");
    assert!(catalog.models[0].images);
    assert!(!catalog.models[1].images);
    assert!(
        catalog
            .commands
            .iter()
            .any(|command| command.name == "labping")
    );
    assert!(
        catalog
            .commands
            .iter()
            .any(|command| command.name == "skill:labskill")
    );
}
