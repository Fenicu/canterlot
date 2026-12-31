//! MCP-инструменты межсессионной работы: список, вызовы, подсказки, инструкции.

#![forbid(unsafe_code)]

use canterlot_worker::adapter::{
    AgentCallResult,
    canterlot_mcp::{Broker, BrokerEvent, ToolSet, mcp, relay_hello},
};
use serde_json::{Value, json};
use std::time::Duration;
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    net::UnixStream,
};

const PROVIDERS: [(ToolSet, &str); 3] = [
    (ToolSet::ApproveAndLimits, "claude"),
    (ToolSet::LimitsOnly, "codex"),
    (ToolSet::LimitsOnly, "opencode"),
];

const SESSION_TOOLS: [(&str, &str); 33] = [
    ("sessions_list", "sessions.list"),
    ("session_inspect", "sessions.inspect"),
    ("session_send", "sessions.send"),
    ("session_spawn", "sessions.spawn"),
    ("session_subscribe", "sessions.subscribe"),
    ("session_unsubscribe", "sessions.unsubscribe"),
    ("session_wait", "sessions.wait"),
    ("session_accept", "sessions.accept"),
    ("session_interrupt", "sessions.interrupt"),
    ("session_stop", "sessions.stop"),
    ("alarm_set", "alarms.set"),
    ("alarm_cancel", "alarms.cancel"),
    ("alarm_list", "alarms.list"),
    ("nudge_set", "nudge.set"),
    ("nudge_clear", "nudge.clear"),
    ("route_preview", "routing.preview"),
    ("spawn_cancel", "spawn_queue.cancel"),
    ("plan_list", "plan.list"),
    ("plan_add", "plan.add"),
    ("plan_update", "plan.update"),
    ("plan_archive", "plan.archive"),
    ("plan_adopt", "plan.adopt"),
    ("release_create", "release.create"),
    ("release_list", "release.list"),
    ("release_get", "release.get"),
    ("release_update", "release.update"),
    ("release_stage", "release.stage"),
    ("release_evidence", "release.evidence"),
    ("release_readiness", "release.readiness"),
    ("history_search", "history.search"),
    ("secret_request", "secrets.request"),
    ("machine_diagnostics", "machines.diagnostics"),
    ("machine_config_preflight", "machines.config_preflight"),
];

fn tools_of(tool_set: ToolSet, provider: &str) -> Vec<Value> {
    let list = mcp::handle_rpc_with_provider(
        &json!({"jsonrpc":"2.0","id":1,"method":"tools/list"}),
        tool_set,
        provider,
    );
    list.as_reply().expect("tools/list")["result"]["tools"]
        .as_array()
        .expect("tools")
        .clone()
}

fn instructions_of(tool_set: ToolSet, provider: &str) -> String {
    let start = mcp::handle_rpc_with_provider(
        &json!({"jsonrpc":"2.0","id":2,"method":"initialize","params":{}}),
        tool_set,
        provider,
    );
    start.as_reply().expect("initialize")["result"]["instructions"]
        .as_str()
        .expect("instructions")
        .to_owned()
}

#[test]
fn session_tools_listed_for_all_three_providers() {
    for (tool_set, provider) in PROVIDERS {
        let tools = tools_of(tool_set, provider);
        for (mcp_name, _) in SESSION_TOOLS {
            let tool = tools
                .iter()
                .find(|tool| tool["name"] == mcp_name)
                .unwrap_or_else(|| panic!("{provider}: нет {mcp_name}"));
            assert_eq!(tool["inputSchema"]["type"], "object", "{mcp_name}");
            assert_eq!(
                tool["inputSchema"]["additionalProperties"],
                json!(false),
                "{provider}: {mcp_name}"
            );
            let description = tool["description"].as_str().expect("description");
            assert!(
                description.contains("Do not"),
                "{provider}: {mcp_name} не говорит, когда не звать: {description}"
            );
        }
        // Три инструмента чтения настроек, два общих предложения, три прежних и OpenCode.
        let settings_tools = 9;
        // memory_search, memory_get, memory_write, memory_update, memory_delete.
        let memory_tools = 5;
        // job_run, job_status, job_log, job_cancel, jobs_list.
        let job_tools = mcp::JOB_TOOLS.len();
        // runners_list и runner_propose: список раннеров и предложение облачного окна.
        let runners_tools = 2;
        let expected = if tool_set == ToolSet::ApproveAndLimits {
            2 + 3
                + SESSION_TOOLS.len()
                + 1
                + settings_tools
                + memory_tools
                + job_tools
                + runners_tools
        } else {
            1 + 3
                + SESSION_TOOLS.len()
                + 1
                + settings_tools
                + memory_tools
                + job_tools
                + runners_tools
        };
        assert_eq!(tools.len(), expected, "{provider}");
        for required in [
            ("session_send", vec!["session_id", "text"]),
            // harness необязателен с маршрутом C1: ровно одно из harness и route.
            ("session_spawn", vec!["brief"]),
            ("session_inspect", vec!["session_id"]),
            ("session_wait", vec!["session_id"]),
            ("release_create", vec!["idempotency_key", "version", "goal"]),
            ("release_get", vec!["release_id"]),
            ("release_readiness", vec!["release_id"]),
            (
                "release_update",
                vec!["idempotency_key", "release_id", "base_revision"],
            ),
            (
                "release_stage",
                vec!["idempotency_key", "release_id", "base_revision", "stage"],
            ),
            (
                "release_evidence",
                vec!["idempotency_key", "release_id", "base_revision", "kind"],
            ),
        ] {
            let tool = tools
                .iter()
                .find(|tool| tool["name"] == required.0)
                .unwrap();
            assert_eq!(
                tool["inputSchema"]["required"],
                json!(required.1),
                "{}",
                required.0
            );
        }
        let inspect = tools
            .iter()
            .find(|tool| tool["name"] == "session_inspect")
            .unwrap();
        for field in ["block_id", "offset"] {
            assert!(
                inspect["inputSchema"]["properties"].get(field).is_some(),
                "{provider}: {field}"
            );
        }
    }
}

#[test]
fn send_and_spawn_declare_attachment_ids() {
    for (tool_set, provider) in PROVIDERS {
        let tools = tools_of(tool_set, provider);
        for name in ["session_send", "session_spawn"] {
            let tool = tools.iter().find(|tool| tool["name"] == name).unwrap();
            let field = &tool["inputSchema"]["properties"]["attachment_ids"];
            assert_eq!(field["type"], "array", "{provider}: {name}");
            assert_eq!(field["items"]["type"], "string", "{provider}: {name}");
            assert_eq!(
                field["maxItems"],
                canterlot_proto::limits::MAX_ATTACHMENTS_PER_INPUT,
                "{provider}: {name}"
            );
            assert!(
                field["description"]
                    .as_str()
                    .is_some_and(|text| text.contains("share_file")),
                "{provider}: {name}"
            );
            assert!(
                tool["description"]
                    .as_str()
                    .unwrap()
                    .contains("attachment_ids"),
                "{provider}: {name}"
            );
        }
    }
}

#[test]
fn session_tool_calls_map_to_hub_names() {
    for (tool_set, provider) in PROVIDERS {
        for (mcp_name, hub_name) in SESSION_TOOLS {
            let arguments = json!({"session_id": "x", "незнакомое": 1});
            let action = mcp::handle_rpc_with_provider(
                &json!({"jsonrpc":"2.0","id":7,"method":"tools/call",
                    "params":{"name":mcp_name,"arguments":arguments}}),
                tool_set,
                provider,
            );
            match action {
                mcp::McpAction::ToolCall {
                    kind: mcp::ToolKind::Agent { tool },
                    arguments: forwarded,
                    ..
                } => {
                    assert_eq!(tool, hub_name, "{provider}: {mcp_name}");
                    assert_eq!(forwarded, arguments, "хаб проверяет аргументы сам");
                }
                other => panic!("{provider}: {mcp_name}: {other:?}"),
            }
        }
        // Не объект: хаб не зовём.
        let reply = mcp::handle_rpc_with_provider(
            &json!({"jsonrpc":"2.0","id":8,"method":"tools/call",
                "params":{"name":"session_send","arguments":"текст"}}),
            tool_set,
            provider,
        );
        assert_eq!(reply.as_error().expect("ошибка")["code"], -32602);
        assert_eq!(
            reply.as_error().expect("ошибка")["message"],
            "session_send: arguments must be a JSON object. Fix the argument and call again; tools/list shows the schema."
        );
        // Без аргументов вызов проходит пустым объектом.
        let action = mcp::handle_rpc_with_provider(
            &json!({"jsonrpc":"2.0","id":9,"method":"tools/call",
                "params":{"name":"sessions_list"}}),
            tool_set,
            provider,
        );
        assert!(
            matches!(action, mcp::McpAction::ToolCall { ref arguments, .. } if arguments == &json!({})),
            "{action:?}"
        );
    }
}

#[test]
fn read_tools_are_read_only() {
    for (tool_set, provider) in PROVIDERS {
        let tools = tools_of(tool_set, provider);
        for (mcp_name, _) in SESSION_TOOLS {
            let tool = tools.iter().find(|tool| tool["name"] == mcp_name).unwrap();
            // В наборе Claude `readOnlyHint` стоит на всех инструментах без вопроса: только
            // его слушает режим `plan`.
            let read_only = if tool_set == ToolSet::ApproveAndLimits {
                mcp::MODE_FREE_TOOLS.contains(&mcp_name)
            } else {
                matches!(
                    mcp_name,
                    "sessions_list"
                        | "session_inspect"
                        | "alarm_list"
                        | "route_preview"
                        | "plan_list"
                        | "release_list"
                        | "release_get"
                        | "release_readiness"
                        | "history_search"
                        | "runners_list"
                        | "machine_diagnostics"
                        | "machine_config_preflight"
                )
            };
            assert_eq!(
                tool["annotations"]["readOnlyHint"] == json!(true),
                read_only,
                "{provider}: {mcp_name}"
            );
        }
    }
}

/// Команды на месте — оболочка на машине: самый сильный класс таблицы режимов. Ни один из них
/// не свободен от режима, у каждого схема без лишних аргументов и ответ идёт на `job.*`.
#[test]
fn job_tools_are_shell_power_in_the_mode_table_and_strict_in_schema() {
    let hub = [
        ("job_run", "job.run"),
        ("job_status", "job.status"),
        ("job_log", "job.log"),
        ("job_cancel", "job.cancel"),
        ("jobs_list", "jobs.list"),
    ];
    assert_eq!(mcp::JOB_TOOLS.len(), hub.len());
    for (mcp_name, hub_name) in hub {
        assert!(mcp::JOB_TOOLS.contains(&mcp_name), "{mcp_name}");
        assert!(
            !mcp::MODE_FREE_TOOLS.contains(&mcp_name),
            "{mcp_name}: a shell tool must not skip the mode"
        );
        assert!(
            mcp::AGENT_TOOLS.contains(&(mcp_name, hub_name)),
            "{mcp_name} maps to {hub_name}"
        );
    }
    for (tool_set, provider) in PROVIDERS {
        let tools = tools_of(tool_set, provider);
        for (mcp_name, _) in hub {
            let tool = tools
                .iter()
                .find(|tool| tool["name"] == mcp_name)
                .unwrap_or_else(|| panic!("{provider}: no {mcp_name}"));
            assert_eq!(
                tool["inputSchema"]["additionalProperties"],
                json!(false),
                "{provider}: {mcp_name}"
            );
            assert_ne!(
                tool["annotations"]["readOnlyHint"],
                json!(true),
                "{provider}: {mcp_name} must not be marked read-only"
            );
            assert!(
                tool["description"].as_str().unwrap().contains("Do not"),
                "{mcp_name}"
            );
        }
        let run = tools.iter().find(|tool| tool["name"] == "job_run").unwrap();
        // `workdir` нужен без `source`; с `source` каталог выбирает хаб.
        assert_eq!(run["inputSchema"]["required"], json!(["shell"]));
        assert_eq!(
            run["inputSchema"]["properties"]["source"]["required"],
            json!(["repo", "rev"])
        );
        let properties = &run["inputSchema"]["properties"];
        assert!(properties.get("argv").is_none(), "shell only, no argv form");
        assert_eq!(properties["wait_seconds"]["maximum"], 60);
        assert_eq!(properties["timeout_minutes"]["maximum"], 1440);
    }
}

#[test]
fn claude_marks_every_mode_free_tool_read_only_and_nothing_else() {
    let tools = tools_of(ToolSet::ApproveAndLimits, "claude");
    for tool in &tools {
        let name = tool["name"].as_str().unwrap();
        assert_eq!(
            tool["annotations"]["readOnlyHint"] == json!(true),
            mcp::MODE_FREE_TOOLS.contains(&name),
            "{name}"
        );
    }
    for name in mcp::MODE_FREE_TOOLS {
        assert!(tools.iter().any(|tool| tool["name"] == name), "{name}");
    }
}

#[test]
fn instructions_stay_short() {
    for (tool_set, provider) in PROVIDERS {
        let text = instructions_of(tool_set, provider);
        let lines = text.lines().count();
        assert!((10..=15).contains(&lines), "{provider}: {lines}\n{text}");
    }
    assert_eq!(mcp::SERVER_INSTRUCTIONS.lines().count(), 15);
    // Доска плана и `plan_task` названы во всех трёх вариантах одной заменённой строкой.
    for (tool_set, provider) in PROVIDERS {
        let text = instructions_of(tool_set, provider);
        assert!(
            text.contains("plan_task links it to your plan"),
            "{provider}"
        );
        assert!(text.contains("plan_adopt"), "{provider}");
    }
}

#[test]
fn routing_is_the_default_way_to_pick_a_delegate() {
    for (tool_set, provider) in PROVIDERS {
        let text = instructions_of(tool_set, provider);
        assert!(text.contains("By default pass route"), "{provider}: {text}");
    }
    let tools = tools_of(ToolSet::ApproveAndLimits, "claude");
    let spawn = tools
        .iter()
        .find(|tool| tool["name"] == "session_spawn")
        .expect("session_spawn");
    let description = spawn["description"].as_str().expect("description");
    assert!(description.contains("Prefer `route`"), "{description}");
}

#[test]
fn plan_tools_have_strict_schemas() {
    let tools = tools_of(ToolSet::LimitsOnly, "codex");
    let schema = |name: &str| {
        tools
            .iter()
            .find(|tool| tool["name"] == name)
            .unwrap_or_else(|| panic!("нет {name}"))["inputSchema"]
            .clone()
    };
    assert_eq!(
        schema("plan_list")["properties"]["number"]["type"],
        json!("integer")
    );
    assert_eq!(
        schema("plan_list")["properties"]["include_archived"]["default"],
        json!(false)
    );
    assert_eq!(schema("plan_archive")["additionalProperties"], json!(false));
    assert_eq!(
        schema("plan_archive")["properties"]["numbers"]["maxItems"],
        json!(20)
    );
    assert_eq!(
        schema("plan_archive")["properties"]["all_finished"]["type"],
        json!("boolean")
    );
    assert_eq!(schema("plan_add")["required"], json!(["tasks"]));
    assert_eq!(schema("plan_add")["properties"]["tasks"]["maxItems"], 20);
    assert_eq!(
        schema("plan_add")["properties"]["tasks"]["items"]["additionalProperties"],
        json!(false)
    );
    assert_eq!(schema("plan_update")["required"], json!(["number"]));
    assert_eq!(
        schema("plan_update")["properties"]["state"]["enum"],
        json!([
            "waiting",
            "in_progress",
            "in_review",
            "done",
            "cancelled",
            "blocked"
        ])
    );
    assert_eq!(schema("plan_adopt")["required"], json!(["from_session_id"]));
    assert_eq!(
        schema("session_spawn")["properties"]["plan_task"]["type"],
        "integer"
    );
}

#[test]
fn plan_archive_is_documented_for_all_three_providers() {
    for (tool_set, provider) in PROVIDERS {
        let tools = tools_of(tool_set, provider);
        let archive = tools
            .iter()
            .find(|tool| tool["name"] == "plan_archive")
            .unwrap_or_else(|| panic!("{provider}: нет plan_archive"));
        let description = archive["description"].as_str().unwrap();
        for word in ["own plan board", "all_finished", "Do not"] {
            assert!(description.contains(word), "{provider}: {description}");
        }
        let list = tools
            .iter()
            .find(|tool| tool["name"] == "plan_list")
            .unwrap();
        let description = list["description"].as_str().unwrap();
        for word in ["include_archived", "number"] {
            assert!(description.contains(word), "{provider}: {description}");
        }
        assert!(
            instructions_of(tool_set, provider).contains("plan_archive"),
            "{provider}"
        );
    }
}

#[test]
fn claude_instructions_keep_approve_and_codex_drops_it() {
    let claude = instructions_of(ToolSet::ApproveAndLimits, "claude");
    assert!(claude.contains("Never call the approve tool"), "{claude}");
    assert_eq!(claude, mcp::SERVER_INSTRUCTIONS);
    for provider in ["codex", "opencode"] {
        let text = instructions_of(ToolSet::LimitsOnly, provider);
        assert!(!text.contains("approve tool"), "{provider}: {text}");
        assert!(!text.contains("AskUserQuestion"), "{provider}: {text}");
        assert!(!text.contains("Claude"), "{provider}: {text}");
    }
    assert_eq!(
        instructions_of(ToolSet::LimitsOnly, "codex"),
        mcp::CODEX_SERVER_INSTRUCTIONS
    );
    for text in [
        mcp::SERVER_INSTRUCTIONS,
        mcp::CODEX_SERVER_INSTRUCTIONS,
        mcp::OPENCODE_SERVER_INSTRUCTIONS,
    ] {
        for needed in [
            "sessions_list",
            "session_inspect",
            "session_send",
            "session_spawn",
            "session_wait",
            "session_accept",
            "session_interrupt",
            "session_stop",
            "pending_approval",
            "not the owner",
        ] {
            assert!(text.contains(needed), "нет {needed}: {text}");
        }
    }
}

#[test]
fn instructions_name_prefixed_tools_for_opencode() {
    let text = instructions_of(ToolSet::LimitsOnly, "opencode");
    for name in [
        "canterlot_canterlot_limits",
        "canterlot_canterlot_presets_list",
        "canterlot_canterlot_preset_save",
        "canterlot_canterlot_preset_apply",
        "canterlot_sessions_list",
        "canterlot_session_inspect",
        "canterlot_session_send",
        "canterlot_session_spawn",
        "canterlot_session_wait",
        "canterlot_session_accept",
        "canterlot_session_interrupt",
        "canterlot_session_stop",
    ] {
        assert!(text.contains(name), "нет {name}: {text}");
    }
    // Голых имён без префикса сервера нет: модель вызовет только существующие.
    for bare in [
        "canterlot_limits",
        "canterlot_presets_list",
        "canterlot_preset_save",
        "canterlot_preset_apply",
    ] {
        assert!(
            !text.replace("canterlot_canterlot_", "").contains(bare),
            "голое имя {bare}: {text}"
        );
    }
    for (mcp_name, _) in SESSION_TOOLS {
        for word in text.split(|c: char| !(c.is_alphanumeric() || c == '_')) {
            if word.ends_with(mcp_name) && word != mcp_name {
                assert_eq!(word, format!("canterlot_{mcp_name}"), "{text}");
            }
        }
    }
}

#[test]
fn instructions_name_only_tools_served_to_that_provider() {
    // Похожие на инструменты имена, которые на самом деле аргумент или исход вызова.
    const NOT_TOOLS: [&str; 16] = [
        "plan_task",
        "pending_approval",
        // Идентификаторы настроек — значения аргумента, а не инструменты.
        "provider_billing",
        "limit_display",
        "limit_thresholds",
        "owner_reserve",
        "hibernate",
        "prompt_suggestions",
        "agent_reminders",
        "claude_auto_memory",
        "dictation_terms",
        "snippet",
        "cloud_budget",
        "cloud_block",
        "go_native_pair",
        "go_permissions",
    ];
    for (tool_set, provider) in PROVIDERS {
        let text = instructions_of(tool_set, provider);
        let served: Vec<String> = tools_of(tool_set, provider)
            .iter()
            .filter_map(|tool| tool["name"].as_str().map(str::to_owned))
            .collect();
        let words = text.split(|c: char| !(c.is_ascii_alphanumeric() || c == '_'));
        for word in words.filter(|word| word.contains('_') && !word.starts_with('_')) {
            // У OpenCode клиент зовёт инструмент с префиксом сервера: `canterlot_<имя>`.
            let name = if provider == "opencode" {
                word.trim_prefix("canterlot_")
            } else {
                word
            };
            if NOT_TOOLS.contains(&name) {
                continue;
            }
            assert!(
                served.iter().any(|tool| tool == name),
                "{provider}: инструкция зовёт {word}, а tools/list его не отдаёт"
            );
        }
        for tool in mcp::MODE_FREE_TOOLS {
            assert!(
                served.iter().any(|name| name == tool),
                "{provider}: {tool} нет в tools/list"
            );
        }
        let list_open = if provider == "opencode" {
            "canterlot_settings_propose ("
        } else {
            "settings_propose ("
        };
        let list_start = text
            .find(list_open)
            .map(|at| at + list_open.len())
            .unwrap_or_else(|| panic!("{provider}: нет {list_open}"));
        let list = text[list_start..]
            .split_once(')')
            .map(|(list, _)| list)
            .unwrap_or_else(|| panic!("{provider}: список settings_propose не закрыт"));
        for setting in ["go_native_pair", "go_permissions"] {
            assert!(
                list.split(',').any(|item| item.trim() == setting),
                "{provider}: {setting} должен быть отдельным пунктом списка settings_propose: {list}"
            );
            assert_eq!(
                text.matches(setting).count(),
                1,
                "{provider}: {setting} должен встречаться один раз: {text}"
            );
        }
    }
}

#[test]
fn tool_hint_is_appended() {
    let result = AgentCallResult::Ok(json!({
        "input_id": "i-1",
        "deduplicated": false,
        "subscribed": true,
        "hint": "Queued. You are subscribed: do not poll.",
    }));
    let (text, is_error) = mcp::agent_tool_text("sessions.send", &result);
    assert!(!is_error);
    assert!(
        text.ends_with("\nQueued. You are subscribed: do not poll."),
        "{text}"
    );
    assert_eq!(
        text.matches("Queued. You are subscribed").count(),
        1,
        "подсказка не дублируется в JSON: {text}"
    );
    let json_part = text
        .split_once("\nQueued")
        .expect("подсказка отдельной строкой")
        .0;
    let parsed: Value = serde_json::from_str(json_part).expect("JSON до подсказки");
    assert_eq!(parsed["input_id"], "i-1");
    assert!(parsed.get("hint").is_none());

    let plain = AgentCallResult::Ok(json!({"sessions": []}));
    let (text, _) = mcp::agent_tool_text("sessions.list", &plain);
    assert_eq!(
        serde_json::from_str::<Value>(&text).expect("JSON"),
        json!({"sessions": []})
    );

    let failed = AgentCallResult::Err {
        code: "rate_limited".into(),
        message: "too many sends".into(),
    };
    let (text, is_error) = mcp::agent_tool_text("sessions.send", &failed);
    assert!(is_error);
    assert_eq!(text, "rate_limited: too many sends");

    // Не строка в `hint` остаётся данными.
    let odd = AgentCallResult::Ok(json!({"hint": 5}));
    let (text, _) = mcp::agent_tool_text("sessions.wait", &odd);
    assert_eq!(
        serde_json::from_str::<Value>(&text).expect("JSON"),
        json!({"hint": 5})
    );
}

#[test]
fn no_agent_tool_applies_a_setting_itself() {
    // Белый список агент читает и может предложить владельцу, но не меняет напрямую.
    for (mcp_name, hub_name) in mcp::AGENT_TOOLS {
        for name in [mcp_name, hub_name] {
            let lower = name.to_ascii_lowercase();
            assert!(
                !lower.contains("allowlist") && !lower.contains("spawn_list"),
                "{name}"
            );
            if lower.contains("whitelist") {
                assert!(
                    matches!(
                        name,
                        "canterlot_spawn_whitelist"
                            | "settings.whitelist"
                            | "settings_propose_whitelist"
                            | "settings.propose_whitelist"
                    ),
                    "{name}"
                );
            }
        }
    }
    for (tool_set, provider) in PROVIDERS {
        for tool in tools_of(tool_set, provider) {
            let name = tool["name"].as_str().unwrap();
            if name.contains("whitelist") {
                assert!(
                    name == "canterlot_spawn_whitelist" || name == "settings_propose_whitelist",
                    "{name}"
                );
            }
        }
    }
    // Все имена агентских инструментов хаба — в пространствах presets и sessions.
    for (_, hub_name) in mcp::AGENT_TOOLS {
        assert!(
            hub_name.starts_with("presets.")
                || hub_name.starts_with("sessions.")
                || hub_name.starts_with("alarms.")
                || hub_name.starts_with("nudge.")
                || hub_name.starts_with("routing.")
                || hub_name.starts_with("spawn_queue.")
                || hub_name.starts_with("plan.")
                || hub_name.starts_with("release.")
                || hub_name.starts_with("history.")
                || hub_name.starts_with("memory.")
                || hub_name.starts_with("secrets.")
                || hub_name.starts_with("settings.")
                || hub_name.starts_with("job.")
                || hub_name.starts_with("jobs.")
                || hub_name.starts_with("runners.")
                || hub_name.starts_with("machines."),
            "{hub_name}"
        );
    }
    assert_eq!(mcp::AGENT_TOOLS.len(), 57);
    assert!(!mcp::MODE_FREE_TOOLS.contains(&"release_create"));
    assert!(!mcp::MODE_FREE_TOOLS.contains(&"release_update"));
    assert!(!mcp::MODE_FREE_TOOLS.contains(&"release_stage"));
    assert!(!mcp::MODE_FREE_TOOLS.contains(&"release_evidence"));
    for name in ["release_list", "release_get", "release_readiness"] {
        assert!(mcp::MODE_FREE_TOOLS.contains(&name));
    }
}

/// Клиент сокета отдельным процессом: ждёт строку в stdin, соединяется с секретом,
/// шлёт `ping` и печатает ответ сервера (или `closed`, если тот закрыл соединение).
const SOCKET_CLIENT: &str = r#"#!/usr/bin/python3
import socket, sys
path, secret = sys.argv[1:3]
sys.stdin.readline()
s = socket.socket(socket.AF_UNIX)
s.settimeout(20)
s.connect(path)
s.sendall(("canterlot-relay %s\n" % secret).encode() + b'{"jsonrpc":"2.0","id":7,"method":"ping"}\n')
try:
    data = s.recv(65536)
except OSError:
    data = b"error"
print((data or b"closed").decode().strip(), flush=True)
"#;

/// Секрет сессии читается с диска и из `/proc` любым процессом того же пользователя,
/// поэтому один он агента соседней сессии не останавливает. Сокет обслуживает только
/// процессы дерева своего сопровождения: чужой процесс с верным секретом получает
/// закрытое соединение, а процесс из дерева работает как раньше.
#[tokio::test]
async fn a_process_outside_the_session_tree_is_not_served_even_with_the_secret() {
    use tokio::io::AsyncReadExt as _;
    let dir = tempfile::TempDir::new().expect("tempdir");
    let client = dir.path().join("client.py");
    crate::fake_exec::write_executable(&client, SOCKET_CLIENT, 0o700);
    let socket = dir.path().join("exec").join("mcp.sock");
    // Секрет знают оба клиента: у сессии он один, а сокета ещё нет, поэтому клиент
    // получает его позже, а корнем дерева становится уже запущенный процесс.
    let secret_file = dir.path().join("secret");
    let mut inside = tokio::process::Command::new("sh")
        .arg("-c")
        .arg(r#"read _; exec "$0" "$1" "$(cat "$2")""#)
        .arg(&client)
        .arg(&socket)
        .arg(&secret_file)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .expect("client");
    let broker = Broker::bind_in_tree(
        &dir.path().join("exec"),
        ToolSet::LimitsOnly,
        "codex",
        inside.id().expect("client pid"),
    )
    .await
    .expect("bind");
    std::fs::write(&secret_file, broker.relay_secret()).unwrap();

    // Этот тест — родитель корня, а не его потомок: для сокета он чужой процесс.
    let stream = UnixStream::connect(&socket).await.expect("connect");
    let (mut read, mut sink) = stream.into_split();
    sink.write_all(relay_hello(broker.relay_secret()).as_bytes())
        .await
        .expect("hello");
    let _ = sink
        .write_all(b"{\"jsonrpc\":\"2.0\",\"id\":7,\"method\":\"ping\"}\n")
        .await;
    let mut reply = Vec::new();
    let read = tokio::time::timeout(Duration::from_secs(10), read.read_to_end(&mut reply))
        .await
        .expect("the server closes a foreign connection");
    assert!(
        read.is_err() || reply.is_empty(),
        "a foreign process got an answer: {}",
        String::from_utf8_lossy(&reply)
    );

    // Процесс из дерева с тем же секретом обслуживается.
    let mut stdin = inside.stdin.take().unwrap();
    stdin
        .write_all(b"go\ngo\n")
        .await
        .expect("release the client");
    let mut answer = String::new();
    tokio::time::timeout(
        Duration::from_secs(30),
        BufReader::new(inside.stdout.take().unwrap()).read_line(&mut answer),
    )
    .await
    .expect("client answer in time")
    .expect("client stdout");
    let answer: Value = serde_json::from_str(answer.trim())
        .unwrap_or_else(|_| panic!("the session's own process must be served, got {answer:?}"));
    assert_eq!(answer["id"], 7, "{answer}");
    assert!(answer.get("result").is_some(), "{answer}");
}

/// Соединения без приветствия занимают все места допуска: следующее закрывается сразу,
/// а не ждёт приветствия, и работа на него не порождается. Занявшие места соединения
/// при этом живы и после приветствия обслуживаются.
#[tokio::test]
async fn connections_awaiting_admission_are_bounded() {
    use canterlot_worker::adapter::canterlot_mcp::broker::MAX_ADMISSIONS;
    use tokio::io::AsyncReadExt as _;
    let dir = tempfile::TempDir::new().expect("tempdir");
    let broker = Broker::bind_with(dir.path(), ToolSet::LimitsOnly, "codex")
        .await
        .expect("bind");
    let socket = dir.path().join("mcp.sock");
    let mut silent = Vec::new();
    for _ in 0..MAX_ADMISSIONS {
        silent.push(UnixStream::connect(&socket).await.expect("connect"));
    }
    // Лишнее соединение закрыто без ожидания приветствия: молчащие ещё держат места.
    let mut extra = UnixStream::connect(&socket).await.expect("connect");
    let mut nothing = Vec::new();
    let closed = tokio::time::timeout(Duration::from_secs(30), extra.read_to_end(&mut nothing))
        .await
        .expect("the extra connection is closed");
    assert!(closed.is_err() || nothing.is_empty());
    // Первое молчащее соединение всё ещё ждёт приветствия: оно не истекло, пока закрывали
    // лишнее, значит лишнее закрыли сразу.
    let first = silent.remove(0);
    let (read, mut sink) = first.into_split();
    sink.write_all(relay_hello(broker.relay_secret()).as_bytes())
        .await
        .expect("hello");
    sink.write_all(b"{\"jsonrpc\":\"2.0\",\"id\":3,\"method\":\"ping\"}\n")
        .await
        .expect("ping");
    let mut answer = String::new();
    tokio::time::timeout(
        Duration::from_secs(30),
        BufReader::new(read).read_line(&mut answer),
    )
    .await
    .expect("answer in time")
    .expect("read");
    let answer: Value = serde_json::from_str(answer.trim())
        .unwrap_or_else(|_| panic!("a waiting connection must be served, got {answer:?}"));
    assert_eq!(answer["id"], 3, "{answer}");
}

#[tokio::test]
async fn session_call_reaches_the_hub_and_returns_text_with_hint() {
    let dir = tempfile::TempDir::new().expect("tempdir");
    let mut broker = Broker::bind_with(dir.path(), ToolSet::LimitsOnly, "codex")
        .await
        .expect("bind");
    let stream = UnixStream::connect(dir.path().join("mcp.sock"))
        .await
        .expect("connect");
    let (read, mut sink) = stream.into_split();
    sink.write_all(relay_hello(broker.relay_secret()).as_bytes())
        .await
        .expect("hello");
    let mut socket = BufReader::new(read);
    let mut line = json!({"jsonrpc":"2.0","id":5,"method":"tools/call","params":{
        "name":"session_send","arguments":{"session_id":"s","text":"привет"}}})
    .to_string();
    line.push('\n');
    sink.write_all(line.as_bytes()).await.expect("write");
    sink.flush().await.expect("flush");
    let (call_id, tool, arguments) =
        match tokio::time::timeout(Duration::from_secs(10), broker.next())
            .await
            .expect("событие брокера")
        {
            BrokerEvent::AgentTool {
                call_id,
                tool,
                arguments,
                ..
            } => (call_id, tool, arguments),
            other => panic!("ожидался AgentTool, получено {other:?}"),
        };
    assert_eq!(tool, "sessions.send");
    assert_eq!(arguments["session_id"], "s");
    broker
        .answer_agent_tool(
            call_id,
            &AgentCallResult::Ok(json!({"input_id": "i", "hint": "Queued."})),
        )
        .await;
    let mut reply = String::new();
    tokio::time::timeout(Duration::from_secs(10), socket.read_line(&mut reply))
        .await
        .expect("read timeout")
        .expect("read");
    let reply: Value = serde_json::from_str(&reply).expect("json line");
    assert_eq!(reply["id"], 5);
    assert!(reply["result"].get("isError").is_none(), "{reply}");
    let text = reply["result"]["content"][0]["text"]
        .as_str()
        .expect("text");
    assert!(text.ends_with("\nQueued."), "{text}");
}

/// Настоящий Unix-брокер и обработчики хаба; вместо транспорта передаём событие
/// прямо в диспетчер с синтетическим вызывающим разговором.
#[tokio::test]
async fn release_round_trip_through_broker_and_hub() {
    let pool = canterlot_hub::testkit::db().await;
    use canterlot_hub::{
        session::Registry,
        session_tools::{self, Caller, ToolContext},
        testkit,
    };
    let seed = testkit::seed(&pool).await;
    sqlx::query("update conversations set permission_mode='ask' where id=$1")
        .bind(seed.conversation_id)
        .execute(&pool)
        .await
        .unwrap();
    let ctx = ToolContext {
        pool,
        config: Default::default(),
        memory: Default::default(),
        limits: Default::default(),
        settle: Default::default(),
        alarms_enabled: true,
        nudge_enabled: true,
        routing_enabled: true,
        routing_stale: Duration::from_secs(1800),
        routing_queue_horizon: Duration::from_secs(6 * 3600),
        spawn_queue: Default::default(),
        guards: Default::default(),
        dispatcher: None,
        cloud: None,
        registry: Registry::new(Default::default()),
        shutdown: Default::default(),
    };
    let dir = tempfile::TempDir::new().unwrap();
    let mut broker = Broker::bind_with(dir.path(), ToolSet::LimitsOnly, "codex")
        .await
        .unwrap();
    let stream = UnixStream::connect(dir.path().join("mcp.sock"))
        .await
        .unwrap();
    let (read, mut sink) = stream.into_split();
    sink.write_all(relay_hello(broker.relay_secret()).as_bytes())
        .await
        .unwrap();
    let mut socket = BufReader::new(read);
    let execution_id = uuid::Uuid::now_v7();
    let mut release = Value::Null;
    let mut updated = Value::Null;
    for (i, name) in [
        "release_create",
        "release_update",
        "release_readiness",
        "release_evidence",
        "release_get",
        "release_list",
        "release_create",
    ]
    .into_iter()
    .enumerate()
    {
        let args = match name {
            "release_list" => json!({}),
            "release_get" => json!({"release_id":release["id"]}),
            "release_update" => json!({
                "idempotency_key":"edit",
                "release_id":release["id"],
                "base_revision":1,
                "goal":"Импорт с проверкой"
            }),
            "release_readiness" => json!({"release_id":release["id"]}),
            "release_evidence" => json!({
                "idempotency_key":"evidence",
                "release_id":release["id"],
                "base_revision":2,
                "kind":"readiness",
                "member_position":0,
                "note":"Проверено вручную"
            }),
            _ => json!({
                "version":"2.4",
                "goal":"Импорт",
                "idempotency_key":"attempt",
                "tasks":[{"title":"Импорт","acceptance":"Есть пример"}]
            }),
        };
        let request = json!({"jsonrpc":"2.0","id":i,"method":"tools/call","params":{"name":name,"arguments":args}});
        sink.write_all(format!("{request}\n").as_bytes())
            .await
            .unwrap();
        let BrokerEvent::AgentTool {
            call_id,
            tool,
            arguments,
            ..
        } = tokio::time::timeout(Duration::from_secs(10), broker.next())
            .await
            .unwrap()
        else {
            panic!("expected a broker call")
        };
        let caller = Caller {
            owner_id: seed.owner_id,
            conversation_id: seed.conversation_id,
            machine_id: seed.machine_id,
            execution_id,
            call_id,
        };
        let result = session_tools::call(&ctx, &caller, tool, arguments)
            .await
            .unwrap();
        broker
            .answer_agent_tool(call_id, &AgentCallResult::Ok(result))
            .await;
        let mut reply = String::new();
        tokio::time::timeout(Duration::from_secs(10), socket.read_line(&mut reply))
            .await
            .unwrap()
            .unwrap();
        let reply: Value = serde_json::from_str(&reply).unwrap();
        assert_eq!(reply["id"], i);
        let value: Value =
            serde_json::from_str(reply["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
        match i {
            0 => {
                assert!(value["id"].is_string());
                assert_eq!(value["revision"], 1);
                release = value;
            }
            1 => {
                assert_eq!(value["revision"], 2);
                assert_eq!(value["goal"], "Импорт с проверкой");
            }
            2 => {
                assert_eq!(value["ready"], false);
                assert_eq!(value["reasons"][0]["code"], "manual_evidence_missing");
            }
            3 => {
                assert_eq!(value["evidence"]["source"], "manual");
                assert_eq!(value["evidence"]["verified"], false);
                assert_eq!(value["status"], "recorded");
                updated = value["release"].clone();
            }
            4 => assert_eq!(value, updated),
            5 => assert_eq!(value["releases"][0]["id"], release["id"]),
            _ => assert_eq!(value, release),
        }
    }
}

#[test]
fn share_file_is_listed_for_all_providers_with_a_strict_schema() {
    for (tool_set, provider) in PROVIDERS {
        let tools = tools_of(tool_set, provider);
        let tool = tools
            .iter()
            .find(|tool| tool["name"] == "share_file")
            .unwrap_or_else(|| panic!("{provider}: нет share_file"));
        let description = tool["description"].as_str().expect("description");
        assert!(description.contains("owner"), "{description}");
        assert!(description.contains("50 MiB"), "{description}");
        assert!(description.contains("symlink"), "{description}");
        let required = tool["inputSchema"]["required"].as_array().unwrap();
        assert_eq!(required, &vec![json!("path")]);
        assert_eq!(tool["inputSchema"]["additionalProperties"], json!(false));
        let instructions = instructions_of(tool_set, provider);
        let name = if provider == "opencode" {
            "canterlot_share_file"
        } else {
            "share_file"
        };
        assert!(instructions.contains(name), "{provider}: {instructions}");
    }
}

#[test]
fn share_file_arguments_are_checked_before_the_tool_runs() {
    assert!(mcp::valid_share_arguments(&json!({"path": "report.pdf"})));
    assert!(mcp::valid_share_arguments(
        &json!({"path": "a.png", "title": "Снимок", "note": "Смотри"})
    ));
    assert!(!mcp::valid_share_arguments(&json!({})));
    assert!(!mcp::valid_share_arguments(&json!({"path": 1})));
    assert!(!mcp::valid_share_arguments(
        &json!({"path": "a", "extra": true})
    ));
    assert!(!mcp::valid_share_arguments(
        &json!({"path": "a", "title": null})
    ));
}

#[test]
fn limits_report_falls_back_to_the_local_snapshot_on_an_old_hub() {
    use canterlot_worker::adapter::limits_fallback;
    let mut pending = std::collections::HashMap::new();
    let id = uuid::Uuid::now_v7();
    pending.insert(
        id,
        "Claude API budget: five-hour window 10% used.".to_owned(),
    );
    let local = limits_fallback(
        &mut pending,
        id,
        AgentCallResult::Err {
            code: "unknown_tool".into(),
            message: "old hub".into(),
        },
    );
    assert_eq!(
        local_value(&local),
        serde_json::json!({"text": "Claude API budget: five-hour window 10% used."})
    );
    let id = uuid::Uuid::now_v7();
    pending.insert(id, "local".to_owned());
    let report = limits_fallback(
        &mut pending,
        id,
        AgentCallResult::Ok(serde_json::json!({"text": "all providers"})),
    );
    assert_eq!(
        local_value(&report),
        serde_json::json!({"text": "all providers"})
    );
    assert!(pending.is_empty());
}

fn local_value(result: &AgentCallResult) -> Value {
    match result {
        AgentCallResult::Ok(value) => value.clone(),
        AgentCallResult::Err { .. } => panic!("expected ok"),
    }
}

#[test]
fn spawn_cancel_is_a_session_tool_and_spawn_takes_queue() {
    for (tool_set, provider) in PROVIDERS {
        let tools = tools_of(tool_set, provider);
        let cancel = tools
            .iter()
            .find(|tool| tool["name"] == "spawn_cancel")
            .unwrap_or_else(|| panic!("{provider}: spawn_cancel"));
        assert_eq!(
            cancel["inputSchema"]["required"],
            json!(["queue_id"]),
            "{provider}"
        );
        assert!(cancel["annotations"].get("readOnlyHint").is_none());
        let spawn = tools
            .iter()
            .find(|tool| tool["name"] == "session_spawn")
            .unwrap();
        assert_eq!(
            spawn["inputSchema"]["properties"]["queue"]["default"],
            json!(true)
        );
        let description = spawn["description"].as_str().unwrap();
        assert!(description.contains("queued, not refused"), "{provider}");
    }
}

#[test]
fn history_search_is_a_strict_read_only_tool() {
    for (tool_set, provider) in PROVIDERS {
        let tools = tools_of(tool_set, provider);
        let tool = tools
            .iter()
            .find(|tool| tool["name"] == "history_search")
            .unwrap_or_else(|| panic!("{provider}: нет history_search"));
        assert_eq!(
            tool["annotations"]["readOnlyHint"],
            json!(true),
            "{provider}"
        );
        let schema = &tool["inputSchema"];
        assert_eq!(schema["required"], json!(["query"]), "{provider}");
        assert_eq!(schema["additionalProperties"], json!(false), "{provider}");
        let mut fields: Vec<&str> = schema["properties"]
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        fields.sort_unstable();
        assert_eq!(
            fields,
            [
                "cursor",
                "harness",
                "kind",
                "limit",
                "query",
                "session_id",
                "since",
                "until"
            ]
        );
        assert_eq!(
            schema["properties"]["kind"]["enum"],
            json!(["answers", "messages"])
        );
        assert_eq!(schema["properties"]["query"]["maxLength"], 200);
        assert_eq!(schema["properties"]["limit"]["maximum"], 50);
    }
    assert!(mcp::MODE_FREE_TOOLS.contains(&"history_search"));
    let action = mcp::handle_rpc(
        &json!({"jsonrpc":"2.0","id":7,"method":"tools/call",
                "params":{"name":"history_search","arguments":{"query":"сборка","kind":"answers"}}}),
        ToolSet::ApproveAndLimits,
    );
    assert!(
        matches!(
            action,
            mcp::McpAction::ToolCall {
                kind: mcp::ToolKind::Agent {
                    tool: "history.search"
                },
                ..
            }
        ),
        "{action:?}"
    );
}

#[test]
fn history_search_answer_is_compact_text_then_json() {
    let hit = json!({
        "session_id": "0199a000-0000-7000-8000-000000000001",
        "session_title": "Сборка",
        "kind": "answer",
        "block_id": "0199a000-0000-7000-8000-000000000002",
        "snippet": "тесты **сборки** упали",
    });
    let result = AgentCallResult::Ok(json!({
        "text": "1 of 1 matches, newest first.\n- 2026-11-08T10:00:00.000Z · \"Сборка\" · answer",
        "hits": [hit],
        "next_cursor": null,
        "total": 1,
        "total_capped": false,
    }));
    let (text, is_error) = mcp::agent_tool_text("history.search", &result);
    assert!(!is_error);
    let (compact, structured) = text.split_once("\n\n").expect("текст, пустая строка, JSON");
    assert_eq!(
        compact,
        "1 of 1 matches, newest first.\n- 2026-11-08T10:00:00.000Z · \"Сборка\" · answer"
    );
    let parsed: Value = serde_json::from_str(structured).expect("JSON одной строкой");
    assert!(!structured.contains('\n'), "{structured}");
    assert!(
        parsed.get("text").is_none(),
        "текст не дублируется: {parsed}"
    );
    assert_eq!(parsed["hits"][0], hit);
    assert_eq!(parsed["total"], 1);

    let failed = AgentCallResult::Err {
        code: "invalid_arguments".into(),
        message: "Invalid arguments".into(),
    };
    let (text, is_error) = mcp::agent_tool_text("history.search", &failed);
    assert!(is_error);
    assert_eq!(text, "invalid_arguments: Invalid arguments");
}

/// Разрыв соединения или ошибка записи ответа не заставляют брокер повторить job_run:
/// у вызова нет автоматического повтора без ключа идемпотентности.
#[tokio::test]
async fn a_lost_job_run_connection_is_not_resubmitted_by_the_broker() {
    let dir = tempfile::TempDir::new().expect("tempdir");
    let mut broker = Broker::bind_with(dir.path(), ToolSet::LimitsOnly, "codex")
        .await
        .expect("bind");
    let stream = UnixStream::connect(dir.path().join("mcp.sock"))
        .await
        .expect("connect");
    let (read, mut sink) = stream.into_split();
    sink.write_all(relay_hello(broker.relay_secret()).as_bytes())
        .await
        .expect("hello");
    let mut line = json!({"jsonrpc":"2.0","id":11,"method":"tools/call","params":{
        "name":"job_run","arguments":{"workdir":"/tmp/w","shell":"echo hi","wait_seconds":0}}})
    .to_string();
    line.push('\n');
    sink.write_all(line.as_bytes()).await.expect("write");
    sink.flush().await.expect("flush");
    let call_id = match tokio::time::timeout(Duration::from_secs(10), broker.next())
        .await
        .expect("broker event")
    {
        BrokerEvent::AgentTool { call_id, tool, .. } => {
            assert_eq!(tool, "job.run");
            call_id
        }
        other => panic!("expected AgentTool, got {other:?}"),
    };
    // Соединение оборвано до ответа: брокер не повторяет вызов сам.
    drop(sink);
    drop(read);
    broker
        .answer_agent_tool(
            call_id,
            &AgentCallResult::Ok(json!({"job_id": "synthetic", "state": "queued"})),
        )
        .await;
    assert!(
        tokio::time::timeout(Duration::from_millis(300), broker.next())
            .await
            .is_err(),
        "the broker must not resubmit job_run after the reply was lost"
    );
}
