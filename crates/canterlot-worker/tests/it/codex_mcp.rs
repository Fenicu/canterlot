//! MCP canterlot для Codex: наборы инструментов, флаги запуска и статус.

#![forbid(unsafe_code)]

use canterlot_proto::worker::v1::{LimitObservation, LimitWindow, LimitsSnapshot};
use canterlot_worker::adapter::codex::{
    mcp::{self, SERVER_INSTRUCTIONS, launch_overrides},
    thread::{ChangeNote, compose_developer_instructions, owner_defaults_from},
};
use canterlot_worker::adapter::{AdapterEvent, canterlot_mcp::ToolSet};
use serde_json::{Value, json};
use std::path::PathBuf;

fn assert_release_tools(tools: &[Value]) {
    const RELEASE_TOOLS: [&str; 7] = [
        "release_create",
        "release_evidence",
        "release_get",
        "release_list",
        "release_readiness",
        "release_stage",
        "release_update",
    ];
    let mut found: Vec<&str> = tools
        .iter()
        .filter_map(|tool| tool["name"].as_str())
        .filter(|name| name.starts_with("release_"))
        .collect();
    found.sort_unstable();
    assert_eq!(found, RELEASE_TOOLS, "exact release tools listed once");
    let tool = |name: &str| {
        tools
            .iter()
            .find(|tool| tool["name"] == name)
            .unwrap_or_else(|| panic!("missing {name}"))
    };
    assert_eq!(
        tool("release_readiness")
            .get("annotations")
            .and_then(|a| a.get("readOnlyHint")),
        Some(&json!(true)),
        "release_readiness is read-only"
    );
    for name in ["release_update", "release_stage", "release_evidence"] {
        assert_ne!(
            tool(name)
                .get("annotations")
                .and_then(|a| a.get("readOnlyHint")),
            Some(&json!(true)),
            "{name} must not be marked read-only"
        );
    }
}

fn assert_machine_diagnostics_tools(tools: &[Value], provider: &str) {
    for name in ["machine_diagnostics", "machine_config_preflight"] {
        let matching: Vec<&Value> = tools.iter().filter(|tool| tool["name"] == name).collect();
        assert_eq!(matching.len(), 1, "{provider}: {name}");
        assert_eq!(
            matching[0]["annotations"],
            json!({"readOnlyHint": true}),
            "{provider}: {name}"
        );
    }
    let side = canterlot_worker::adapter::canterlot_mcp::mcp::handle_rpc_with_provider(
        &json!({"jsonrpc":"2.0","id":9,"method":"tools/list"}),
        ToolSet::Side,
        provider,
    );
    let side_text = side.as_reply().expect("side tools/list")["result"]["tools"].to_string();
    assert!(
        !side_text.contains("machine_diagnostics"),
        "{provider}: {side_text}"
    );
    assert!(
        !side_text.contains("machine_config_preflight"),
        "{provider}: {side_text}"
    );
}

#[test]
fn limits_only_tool_set_lists_only_canterlot_limits() {
    let list = canterlot_worker::adapter::canterlot_mcp::mcp::handle_rpc_with_provider(
        &json!({"jsonrpc":"2.0","id":1,"method":"tools/list"}),
        ToolSet::LimitsOnly,
        "codex",
    );
    let tools = list.as_reply().expect("tools/list")["result"]["tools"]
        .as_array()
        .expect("tools");
    assert_eq!(tools.len(), 59);
    assert_release_tools(tools);
    assert_machine_diagnostics_tools(tools, "codex");
    assert_eq!(tools[0]["name"], "canterlot_limits");
    assert_eq!(tools[0]["annotations"]["readOnlyHint"], true);
    let names: Vec<&str> = tools
        .iter()
        .map(|t| t["name"].as_str().expect("name"))
        .collect();
    assert!(names.contains(&"canterlot_presets_list"));
    assert!(names.contains(&"canterlot_preset_save"));
    assert!(names.contains(&"canterlot_preset_apply"));
    assert!(names.contains(&"plan_archive"));

    let claude = canterlot_worker::adapter::claude_code::mcp::handle_rpc(&json!({
        "jsonrpc": "2.0",
        "id": 2,
        "method": "tools/list"
    }));
    let tools = claude.as_reply().expect("claude tools/list")["result"]["tools"]
        .as_array()
        .expect("tools");
    assert_eq!(tools.len(), 60);
    assert_release_tools(tools);
    assert_machine_diagnostics_tools(tools, "claude");
    let names: Vec<&str> = tools
        .iter()
        .map(|t| t["name"].as_str().expect("name"))
        .collect();
    assert!(names.contains(&"approve"));
    assert!(names.contains(&"canterlot_limits"));
}

#[test]
fn launch_overrides_point_relay_at_exec_socket() {
    let td = tempfile::TempDir::new().expect("tempdir");
    let exec_dir = td.path().join("exec dir");
    let relay = PathBuf::from("/opt/bin/canterlot-worker");
    let parts: Vec<String> = launch_overrides(&relay, &exec_dir)
        .iter()
        .map(|o| o.to_string_lossy().into_owned())
        .collect();
    assert_eq!(parts[0], "-c");
    assert_eq!(parts[2], "-c");
    assert!(parts[1].starts_with("mcp_servers.canterlot.command="));
    assert!(parts[1].contains("canterlot-worker"));
    let sock = exec_dir.join("mcp.sock").to_string_lossy().into_owned();
    assert!(parts[3].contains("mcp-relay"));
    assert!(parts[3].contains(&sock));
    assert_eq!(parts.len(), 6);
    assert_eq!(parts[4], "-c");
    assert_eq!(parts[5], "mcp_servers.canterlot.tool_timeout_sec=330");
}

#[test]
fn server_instructions_go_to_initialize_and_developer_instructions() {
    let request = json!({
        "jsonrpc": "2.0",
        "id": 0,
        "method": "initialize",
        "params": {"protocolVersion": "2025-11-25"}
    });
    let base = canterlot_worker::adapter::canterlot_mcp::mcp::handle_rpc_with_provider(
        &request,
        ToolSet::LimitsOnly,
        "codex",
    );
    assert_eq!(
        base.as_reply().unwrap()["result"]["instructions"],
        SERVER_INSTRUCTIONS
    );
    let init = mcp::handle_rpc(&request);
    let instructions = init.as_reply().expect("init")["result"]["instructions"]
        .as_str()
        .expect("instructions");
    assert!(instructions.starts_with(SERVER_INSTRUCTIONS));
    assert!(instructions.contains("todo_write"));
    let lines: Vec<&str> = instructions.lines().collect();
    assert!((10..=15).contains(&lines.len()), "{instructions}");

    let owner = owner_defaults_from(&serde_json::json!({
        "config": {"developer_instructions": "Owner line."}, "origins": {},
    }));
    let dev = compose_developer_instructions(
        &canterlot_worker::adapter::InstructionSpec {
            mode: canterlot_worker::adapter::InstructionMode::Owner,
            text: String::new(),
            preset_id: None,
            revision: 0,
            title: String::new(),
        },
        &owner,
        instructions,
        ChangeNote::None,
        false,
    );
    assert!(dev.starts_with("Owner line."));
    assert!(dev.ends_with(instructions));
}

#[test]
fn codex_instructions_do_not_describe_claude_tools() {
    assert!(!SERVER_INSTRUCTIONS.contains("Claude"));
    assert!(!SERVER_INSTRUCTIONS.contains("approve tool"));
    assert!(!SERVER_INSTRUCTIONS.contains("AskUserQuestion"));
    assert!(SERVER_INSTRUCTIONS.contains("canterlot_limits"));
    assert!(SERVER_INSTRUCTIONS.contains("canterlot_preset_apply"));
}

#[test]
fn failed_startup_status_is_an_optional_diagnostic() {
    let params = json!({"name": "canterlot", "status": "failed"});
    let event =
        mcp::startup_status_event("mcpServer/startupStatus/updated", &params).expect("diagnostic");
    match event {
        AdapterEvent::Diagnostic {
            kind,
            event_type,
            required,
            ..
        } => {
            assert_eq!(kind, "mcp_unavailable");
            assert_eq!(event_type, "mcp_unavailable");
            assert!(!required);
        }
        other => panic!("unexpected {other:?}"),
    }
    assert!(
        mcp::startup_status_event(
            "mcpServer/startupStatus/updated",
            &json!({"name": "canterlot", "status": "ready"})
        )
        .is_none()
    );
    let fixture = include_str!("fixtures/codex/mcp_status.jsonl");
    for line in fixture.lines().filter(|l| !l.trim().is_empty()) {
        let frame: Value = serde_json::from_str(line).expect("jsonl line");
        let params = frame.get("params").expect("params");
        let method = frame["method"].as_str().expect("method");
        match params["status"].as_str() {
            Some("failed") => assert!(mcp::startup_status_event(method, params).is_some()),
            Some("ready") => assert!(mcp::startup_status_event(method, params).is_none()),
            other => panic!("unexpected status {other:?}"),
        }
    }
}

fn observation(window: &str, used_permille: u32, resets_at_ms: u64) -> LimitObservation {
    LimitObservation {
        provider: "codex".into(),
        window: match window {
            "five_hour" => LimitWindow::FiveHour as i32,
            _ => LimitWindow::Weekly as i32,
        },
        used_permille,
        resets_at_ms,
        ..Default::default()
    }
}

fn fixed_now() -> chrono::DateTime<chrono::Utc> {
    chrono::DateTime::parse_from_rfc3339("2026-10-24T00:00:00Z")
        .unwrap()
        .with_timezone(&chrono::Utc)
}

#[test]
fn limits_tool_reports_codex_windows_or_no_data() {
    let text = mcp::limits_tool_text(
        &LimitsSnapshot {
            provider: "codex".into(),
            current: vec![
                observation("five_hour", 420, 1792919400000),
                observation("weekly", 810, 1793062800000),
            ],
            weekly_reserve_active: false,
            account: String::new(),
        },
        "codex",
        fixed_now(),
    );
    assert!(text.starts_with("Codex API budget:"));
    assert!(text.contains("42"));
    assert!(text.contains("81"));
    assert!(text.contains("resets in "), "{text}");
    let empty = mcp::limits_tool_text(
        &LimitsSnapshot {
            provider: "codex".into(),
            ..Default::default()
        },
        "codex",
        fixed_now(),
    );
    assert_eq!(empty, "no limit data yet in this session");
}

#[test]
fn limits_tool_omits_a_window_the_provider_does_not_have() {
    let text = mcp::limits_tool_text(
        &LimitsSnapshot {
            provider: "claude".into(),
            current: vec![observation("weekly", 540, 1793062800000)],
            weekly_reserve_active: false,
            account: String::new(),
        },
        "claude",
        fixed_now(),
    );
    assert!(text.contains("weekly window 54% used"), "{text}");
    assert!(!text.contains("five-hour"), "{text}");
}

/// Сброс окна в снимке уже прошёл: текст говорит, что данные устарели, а не
/// «resets in less than a minute»; окно с будущим сбросом описано как прежде.
#[test]
fn limits_tool_says_a_passed_reset_is_stale() {
    let now = fixed_now().timestamp_millis() as u64;
    let hour = 3_600_000;
    let text = mcp::limits_tool_text(
        &LimitsSnapshot {
            provider: "codex".into(),
            current: vec![
                LimitObservation {
                    observed_machine_ms: now - 61 * hour,
                    ..observation("five_hour", 420, now - 58 * hour)
                },
                observation("weekly", 810, now + 2 * hour),
            ],
            weekly_reserve_active: false,
            account: String::new(),
        },
        "codex",
        fixed_now(),
    );
    assert_eq!(
        text,
        "Codex API budget: five-hour window: data from 61 h ago, reset already passed; \
         weekly window 81% used, resets in 2h."
    );
    let unknown_age = mcp::limits_tool_text(
        &LimitsSnapshot {
            provider: "codex".into(),
            current: vec![observation("weekly", 810, now - hour)],
            weekly_reserve_active: false,
            account: String::new(),
        },
        "codex",
        fixed_now(),
    );
    assert_eq!(
        unknown_age,
        "Codex API budget: weekly window: stale data, reset already passed."
    );
}

#[test]
fn codex_todo_discovery_and_whole_list_validation() {
    let list = mcp::handle_rpc(&json!({"id":1,"method":"tools/list"}));
    let tools = list.as_reply().unwrap()["result"]["tools"]
        .as_array()
        .unwrap();
    let todo = tools
        .iter()
        .find(|t| t["name"] == "todo_write")
        .expect("Codex todo_write");
    assert_eq!(todo["annotations"]["readOnlyHint"], true);
    assert_eq!(todo["inputSchema"]["additionalProperties"], false);
    assert_eq!(todo["inputSchema"]["properties"]["todos"]["maxItems"], 256);
    assert!(todo["description"].as_str().unwrap().contains("plan_*"));
    assert!(tools.iter().any(|t| t["name"] == "plan_add"));
    assert!(!tools.iter().any(|t| t["name"] == "approve"));
    let call = |arguments: Value| {
        mcp::handle_rpc(&json!({
            "id":2,"method":"tools/call","params":{"name":"todo_write","arguments":arguments,
            "_meta":{"threadId":"main","callId":"step"}}
        }))
    };
    let item = json!({"content":"ш".repeat(2048),"status":"pending"});
    for args in [
        json!({"todos":[]}),
        json!({"todos":[item]}),
        json!({"todos": vec![json!({"content":"x","status":"completed"}); 256]}),
    ] {
        let action = call(args);
        assert!(
            matches!(
                action,
                canterlot_worker::adapter::canterlot_mcp::mcp::McpAction::Todo { .. }
            ),
            "{action:?}"
        );
        assert!(!format!("{action:?}").contains("шш"));
    }
    for args in [
        json!(null),
        json!([]),
        json!({}),
        json!({"todos":null}),
        json!({"todos":{}}),
        json!({"todos":[],"session_id":"x"}),
        json!({"todos":[],"execution_id":"x"}),
        json!({"todos":[],"lane":null}),
        json!({"todos":[item,{"content":"CANARY","status":"done"}]}),
        json!({"todos":[{"content":"CANARY","status":"pending","extra":false}]}),
        json!({"todos":[{"content":false,"status":"pending"}]}),
        json!({"todos":[{"content":"x","status":0}]}),
        json!({"todos":[{"content":" \u{85}\t","status":"pending"}]}),
        json!({"todos":[{"content":"x\0","status":"pending"}]}),
        json!({"todos":[{"content":"ш".repeat(2049),"status":"pending"}]}),
        json!({"todos":vec![item;64]}),
        json!({"todos":vec![json!({"content":"x","status":"completed"});257]}),
    ] {
        let action = call(args);
        assert_eq!(action.as_reply().unwrap()["error"]["code"], -32602);
        assert!(!format!("{action:?}").contains("CANARY"));
    }
}

#[test]
fn todo_is_absent_outside_the_codex_checklist_scope() {
    use canterlot_worker::adapter::canterlot_mcp::mcp::handle_rpc_with_provider;
    for (set, provider) in [
        (ToolSet::LimitsOnly, "codex"),
        (ToolSet::Side, "codex"),
        (ToolSet::ApproveAndLimits, "claude"),
        (ToolSet::LimitsOnly, "pi"),
        (ToolSet::LimitsOnly, "opencode"),
        (ToolSet::Codex, "opencode"),
    ] {
        for method in ["initialize", "tools/list"] {
            let action = handle_rpc_with_provider(&json!({"id":1,"method":method}), set, provider);
            assert!(
                !action
                    .as_reply()
                    .unwrap()
                    .to_string()
                    .contains("todo_write")
            );
        }
        let action = handle_rpc_with_provider(
            &json!({"id":2,"method":"tools/call",
            "params":{"name":"todo_write","arguments":{"todos":[]},"_meta":{"threadId":"main","callId":"step"}}}),
            set,
            provider,
        );
        assert!(action.as_reply().unwrap()["error"].is_object());
    }
}
