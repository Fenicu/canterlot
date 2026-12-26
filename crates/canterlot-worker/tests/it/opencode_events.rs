#![forbid(unsafe_code)]

//! Перевод событий OpenCode (L0) на записях этапа 0.

use canterlot_proto::limits::BLOCK_FINAL_INLINE_MAX_BYTES;
use canterlot_worker::adapter::{
    AdapterEvent, BackgroundKind, BackgroundState, BackgroundTask, BlockKind, MediaSource,
    ModelUsage, Phase, TodoItem, TodoStatus,
    opencode::{
        VERIFIED_OPENAPI_SHA256, catalog,
        events::{RunFailure, RunOutcome, Translated, Translator, block_id},
        replay::capture_lines,
        version,
    },
};
use serde_json::{Value, json};
use std::collections::HashMap;
use uuid::Uuid;

fn stream(name: &str) -> Vec<Value> {
    capture_lines(name, None)
        .into_iter()
        .filter(|line| line["dir"] == "sse")
        .map(|line| line["data"].clone())
        .collect()
}

fn capture_events(name: &str, scenario: Option<&str>) -> Vec<Value> {
    capture_lines(name, scenario)
        .into_iter()
        .filter(|line| line["dir"] == "sse")
        .map(|line| line["data"].clone())
        .collect()
}

fn session_of(events: &[Value]) -> String {
    events
        .iter()
        .find(|event| event["type"] == "session.created")
        .and_then(|event| event["data"]["sessionID"].as_str())
        .unwrap()
        .to_owned()
}

fn translator(events: &[Value]) -> (Translator, Uuid) {
    let windows = HashMap::from([("fake/fake-1".to_owned(), 200_000)]);
    let mut translator = Translator::new(&session_of(events), windows);
    let command = Uuid::now_v7();
    translator.begin_run(Some(command));
    (translator, command)
}

fn feed_all(translator: &mut Translator, events: &[Value]) -> Vec<Translated> {
    events
        .iter()
        .flat_map(|event| translator.feed(event))
        .collect()
}

fn adapter_events(translated: Vec<Translated>) -> Vec<AdapterEvent> {
    translated
        .into_iter()
        .filter_map(|item| match item {
            Translated::Event(event) => Some(event),
            _ => None,
        })
        .collect()
}

#[test]
fn recorded_turn_gives_independent_text_and_reasoning_blocks() {
    let events = stream("start_stream");
    let (mut translator, command) = translator(&events);
    let out = adapter_events(feed_all(&mut translator, &events));
    let mut started = Vec::new();
    let mut finals = HashMap::new();
    let mut deltas: HashMap<Uuid, String> = HashMap::new();
    for event in &out {
        match event {
            AdapterEvent::BlockStarted {
                block_id,
                kind,
                input_command_id,
                agent,
                model,
                ..
            } => {
                assert_eq!(*input_command_id, Some(command));
                assert_eq!(agent, "orchestrator");
                assert_eq!(model, "fake/fake-1");
                started.push((*block_id, format!("{kind:?}")));
            }
            AdapterEvent::BlockDelta { block_id, append } => {
                deltas.entry(*block_id).or_default().push_str(append);
            }
            AdapterEvent::BlockFinal { block_id, text, .. } => {
                finals.insert(*block_id, text.clone());
            }
            _ => {}
        }
    }
    assert_eq!(
        started
            .iter()
            .map(|(_, kind)| kind.as_str())
            .collect::<Vec<_>>(),
        ["Reasoning", "Text"]
    );
    let (reasoning, text) = (started[0].0, started[1].0);
    assert_eq!(finals[&reasoning], "think more");
    assert_eq!(finals[&text], "Hello world");
    assert_eq!(deltas[&reasoning], "think more");
    assert_eq!(deltas[&text], "Hello world");
}

// Манифесты версий: постоянная адаптера и записи этапа 0 не должны разойтись молча.
#[test]
fn verified_schema_digests_are_the_recorded_ones() {
    let versions: Vec<_> = VERIFIED_OPENAPI_SHA256
        .iter()
        .map(|(version, _)| *version)
        .collect();
    assert_eq!(versions, version::VERIFIED_VERSIONS);
    for ((major, minor, patch), digest) in VERIFIED_OPENAPI_SHA256 {
        let manifest = std::fs::read_to_string(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join(format!(
                "../../docs/stage0/evidence/opencode/openapi-{major}.{minor}.{patch}.sha256"
            )),
        )
        .unwrap();
        let runtime = manifest
            .lines()
            .find(|line| line.contains("GET /openapi.json"))
            .and_then(|line| line.split_whitespace().next())
            .unwrap();
        assert_eq!(runtime, *digest, "{major}.{minor}.{patch}");
    }
}

#[test]
fn step_start_means_generating() {
    let events = stream("start_stream");
    let (mut translator, _) = translator(&events);
    let out = adapter_events(feed_all(&mut translator, &events));
    assert!(out.iter().any(|event| matches!(
        event,
        AdapterEvent::Phase {
            phase: Phase::Generating,
            ..
        }
    )));
}

#[test]
fn block_ids_are_stable_for_live_events_and_reconciliation() {
    let events = stream("start_stream");
    let session = session_of(&events);
    let message = events
        .iter()
        .find(|event| event["type"] == "session.text.started")
        .and_then(|event| event["data"]["assistantMessageID"].as_str())
        .unwrap();
    let id = block_id(&session, message, "text", "0");
    assert_eq!(id, block_id(&session, message, "text", "0"));
    assert_ne!(id, block_id(&session, message, "reasoning", "0"));
    assert_ne!(id, block_id(&session, message, "text", "1"));
    assert_ne!(id, block_id("ses_other", message, "text", "0"));
    let (mut translator, _) = translator(&events);
    let out = adapter_events(feed_all(&mut translator, &events));
    assert!(out.iter().any(|event| matches!(
        event,
        AdapterEvent::BlockStarted { block_id, kind: BlockKind::Text, .. } if *block_id == id
    )));
}

#[test]
fn final_failure_category_reaches_the_run_end_without_the_text() {
    let failure = RunFailure::from_error(Some(&json!({
        "type": "provider.internal", "message": "boom: secret detail", "status": 500
    })));
    assert_eq!(failure.category(), Some("server_error"));
    let (mut failed, command) = translator(&stream("start_stream"));
    failed.note_error_category(&failure);
    let AdapterEvent::RunFinished { error_category, .. } =
        failed.finish_run(command, canterlot_worker::adapter::RunEnd::Failed)
    else {
        panic!("not a run end");
    };
    assert_eq!(error_category, Some("server_error"));
    let (mut completed, command) = translator(&stream("start_stream"));
    let AdapterEvent::RunFinished { error_category, .. } =
        completed.finish_run(command, canterlot_worker::adapter::RunEnd::Completed)
    else {
        panic!("not a run end");
    };
    assert_eq!(error_category, None);
}

#[test]
fn an_overload_named_rate_limit_reaches_the_run_end_as_overloaded() {
    let failure = RunFailure::from_error(Some(&json!({
        "type": "provider.rate-limit",
        "message": "server_error: The inference service is overloaded. Please try again later."
    })));
    let (mut failed, command) = translator(&stream("start_stream"));
    failed.note_error_category(&failure);
    let AdapterEvent::RunFinished { error_category, .. } =
        failed.finish_run(command, canterlot_worker::adapter::RunEnd::Failed)
    else {
        panic!("not a run end");
    };
    assert_eq!(error_category, Some("overloaded"));
}

#[test]
fn a_depleted_api_balance_reaches_the_run_end_as_billing_error() {
    for (status, body) in [
        (None, ""),
        (Some(429), ""),
        (
            Some(429),
            r#"{"error":{"code":"credit_balance_exhausted","message":"synthetic"}}"#,
        ),
    ] {
        let failure = RunFailure::from_error(Some(&json!({
            "type": "provider.quota",
            "message": "credit_balance_exhausted: You have no credits remaining. Add credits at https://platform.openai.com/settings/organization/billing/ or choose another model.",
            "status": status,
            "response": {"body": body},
        })));
        let (mut failed, command) = translator(&stream("start_stream"));
        failed.note_error_category(&failure);
        let AdapterEvent::RunFinished { error_category, .. } =
            failed.finish_run(command, canterlot_worker::adapter::RunEnd::Failed)
        else {
            panic!("not a run end");
        };
        assert_eq!(error_category, Some("billing_error"), "{status:?}");
    }
    let structured = RunFailure::from_error(Some(&json!({
        "type": "provider.quota",
        "message": "Upstream request failed",
        "status": 429,
        "response": {"body": r#"{"error":{"code":"credit_balance_exhausted"}}"#},
    })));
    assert_eq!(structured.category(), Some("billing_error"));
    let go = RunFailure::from_error(Some(&json!({
        "type": "provider.quota",
        "message": "Go usage limit reached",
        "status": 429,
    })));
    assert_eq!(go.category(), Some("rate_limit"));
    assert!(!go.credit_balance_exhausted);
}

#[test]
fn usage_keeps_the_recorded_token_split() {
    let events = stream("start_stream");
    let (mut translator, command) = translator(&events);
    let out = feed_all(&mut translator, &events);
    assert!(
        out.iter()
            .any(|item| matches!(item, Translated::RunEnded(RunOutcome::Succeeded)))
    );
    let AdapterEvent::RunFinished {
        input_command_id,
        usage,
        context_tokens,
        context_window_tokens,
        ..
    } = translator.finish_run(command, canterlot_worker::adapter::RunEnd::Completed)
    else {
        panic!("not a run end");
    };
    assert_eq!(input_command_id, command);
    assert_eq!(
        usage,
        vec![ModelUsage {
            model: "fake/fake-1".into(),
            agent: "orchestrator".into(),
            input_tokens: 70,
            output_tokens: 20,
            cache_read_tokens: 30,
            cache_write_tokens: 0,
            cost_micro_usd: Some(0),
            cost_partial: false,
        }]
    );
    assert_eq!(context_tokens, 100);
    assert_eq!(context_window_tokens, 200_000);
}

#[test]
fn usage_of_several_steps_adds_up_and_context_is_the_last_step() {
    let events = stream("tools");
    let (mut translator, command) = translator(&events);
    feed_all(&mut translator, &events);
    let AdapterEvent::RunFinished {
        usage,
        context_tokens,
        ..
    } = translator.finish_run(command, canterlot_worker::adapter::RunEnd::Completed)
    else {
        panic!("not a run end");
    };
    assert_eq!(usage.len(), 1);
    assert_eq!(usage[0].input_tokens, 350);
    assert_eq!(usage[0].output_tokens, 100);
    assert_eq!(usage[0].cache_read_tokens, 150);
    assert_eq!(context_tokens, 100);
}

#[test]
fn failed_step_tokens_count_and_usage_resets_between_runs() {
    let session = "ses_a";
    let mut translator = Translator::new(session, HashMap::new());
    let first = Uuid::now_v7();
    translator.begin_run(Some(first));
    let step = |kind: &str, tokens: Value| {
        json!({"type": kind, "data": {"sessionID": session, "assistantMessageID": "msg_1",
            "agent": "build", "model": {"id": "m", "providerID": "p"}, "tokens": tokens}})
    };
    let tokens = json!({"input": 1, "output": 2, "reasoning": 3, "cache": {"read": 4, "write": 5}});
    translator.feed(&step("session.step.started", Value::Null));
    translator.feed(&step("session.step.failed", tokens));
    let AdapterEvent::RunFinished {
        usage,
        context_tokens,
        context_window_tokens,
        ..
    } = translator.finish_run(first, canterlot_worker::adapter::RunEnd::Completed)
    else {
        panic!("not a run end");
    };
    assert_eq!(usage[0].output_tokens, 5);
    assert_eq!(usage[0].cache_write_tokens, 5);
    assert_eq!(context_tokens, 10);
    assert_eq!(context_window_tokens, 0);
    let second = Uuid::now_v7();
    translator.begin_run(Some(second));
    let AdapterEvent::RunFinished { usage, .. } =
        translator.finish_run(second, canterlot_worker::adapter::RunEnd::Completed)
    else {
        panic!("not a run end");
    };
    assert!(usage.is_empty());
}

#[test]
fn failed_step_without_tokens_is_harmless() {
    let events = stream("service_failure");
    let session = events
        .iter()
        .find(|event| event["type"] == "session.step.failed")
        .and_then(|event| event["data"]["sessionID"].as_str())
        .unwrap()
        .to_owned();
    let mut translator = Translator::new(&session, HashMap::new());
    translator.begin_run(Some(Uuid::now_v7()));
    let out = feed_all(&mut translator, &events);
    assert!(out.iter().any(|item| matches!(
        item,
        Translated::RunEnded(RunOutcome::Failed(failure)) if failure.kind == "provider.auth"
    )));
}

#[test]
fn other_sessions_are_dropped_and_children_are_remembered() {
    let events = stream("start_stream");
    let mut translator = Translator::new("ses_someone_else", HashMap::new());
    translator.begin_run(Some(Uuid::now_v7()));
    assert!(adapter_events(feed_all(&mut translator, &events)).is_empty());
    assert!(translator.owns("ses_someone_else"));
    assert!(!translator.owns("ses_child"));
    translator.feed(&json!({"type": "session.created",
        "data": {"sessionID": "ses_child", "parentID": "ses_someone_else"}}));
    assert!(translator.owns("ses_child"));
    translator.feed(&json!({"type": "session.created",
        "data": {"sessionID": "ses_grandchild", "parentID": "ses_child"}}));
    assert!(translator.owns("ses_grandchild"));
}

#[test]
fn inbox_events_name_the_input() {
    let events = stream("start_stream");
    let (mut translator, _) = translator(&events);
    let seen: Vec<_> = feed_all(&mut translator, &events)
        .into_iter()
        .filter_map(|item| match item {
            Translated::InboxSeen { id, .. } => Some(id),
            _ => None,
        })
        .collect();
    assert_eq!(
        seen,
        [
            "msg_18f9dc297001Uo9jYOKSsV0hur",
            "msg_18f9dc297001Uo9jYOKSsV0hur"
        ]
    );
}

#[test]
fn every_recorded_event_type_is_known() {
    for name in [
        "compaction",
        "crash",
        "delivery_ack",
        "delivery_console",
        "image_input",
        "instructions",
        "interrupt",
        "mcp",
        "models",
        "permissions",
        "question",
        "real_free_model",
        "reconnect",
        "resume",
        "service_failure",
        "shared_db",
        "start_stream",
        "stuck_invalid_request",
        "subagent",
        "todo",
        "tools",
    ] {
        let events = stream(name);
        let root = events
            .iter()
            .find_map(|event| event["data"]["sessionID"].as_str())
            .unwrap_or("ses_none")
            .to_owned();
        let mut translator = Translator::new(&root, HashMap::new());
        translator.begin_run(Some(Uuid::now_v7()));
        for event in &events {
            for item in translator.feed(event) {
                assert!(
                    !matches!(item, Translated::Event(AdapterEvent::Diagnostic { .. })),
                    "{name}: {event}"
                );
            }
        }
    }
}

#[test]
fn unknown_type_is_diagnosed_once() {
    let mut translator = Translator::new("ses_a", HashMap::new());
    let event = json!({"type": "session.brand.new", "data": {"sessionID": "ses_a"}});
    let first = translator.feed(&event);
    assert!(matches!(
        first.as_slice(),
        [Translated::Event(AdapterEvent::Diagnostic {
            kind: "unknown_event",
            required: false,
            ..
        })]
    ));
    assert!(translator.feed(&event).is_empty());
}

#[test]
fn experimental_job_and_mcp_events_are_known_and_silent() {
    let mut translator = Translator::new("ses_a", HashMap::new());
    for kind in ["experimental.job.updated", "experimental.mcp.event"] {
        let event = json!({"type": kind, "data": {"info": {"sessionID": "ses_a"}}});
        assert!(translator.feed(&event).is_empty(), "{kind}");
    }
}

#[test]
fn step_first_token_is_known_and_silent() {
    // 2.4.1 присылает `session.step.first-token` перед первым токеном шага.
    // Время до первого токена адаптер не использует, но событие известно.
    let mut translator = Translator::new("ses_a", HashMap::new());
    let event = json!({
        "type": "session.step.first-token",
        "data": {"sessionID": "ses_a", "messageID": "msg_1", "stepID": "stp_1"},
    });
    assert!(translator.feed(&event).is_empty());
}

#[test]
fn artifact_updated_is_known_and_silent() {
    // 2.4.1 объявляет `artifact.updated` с пустой схемой: данных в нём нет.
    // Артефакты адаптер не ведёт, событие известно и молчит.
    let mut translator = Translator::new("ses_a", HashMap::new());
    let event = json!({"type": "artifact.updated", "data": {}});
    assert!(translator.feed(&event).is_empty());
}

#[test]
fn unknown_execution_end_is_required() {
    let mut translator = Translator::new("ses_a", HashMap::new());
    let unknown = json!({"type": "session.execution.paused", "data": {"sessionID": "ses_a"}});
    assert!(matches!(
        translator.feed(&unknown).as_slice(),
        [Translated::Event(AdapterEvent::Diagnostic {
            required: true,
            ..
        })]
    ));
    let broken = json!({"type": "session.execution.succeeded", "data": {}});
    assert!(matches!(
        translator.feed(&broken).as_slice(),
        [Translated::Event(AdapterEvent::Diagnostic {
            required: true,
            ..
        })]
    ));
}

#[test]
fn delta_without_a_start_opens_the_block() {
    let mut translator = Translator::new("ses_a", HashMap::new());
    translator.begin_run(Some(Uuid::now_v7()));
    let out = adapter_events(translator.feed(&json!({"type": "session.text.delta",
        "data": {"sessionID": "ses_a", "assistantMessageID": "msg_1", "ordinal": 0, "delta": "Привет"}})));
    assert!(matches!(out[0], AdapterEvent::BlockStarted { .. }));
    assert!(matches!(&out[1], AdapterEvent::BlockDelta { append, .. } if append == "Привет"));
}

#[test]
fn debug_never_shows_text() {
    let failure = json!({"type": "session.execution.failed", "data": {"sessionID": "ses_a",
        "error": {"type": "provider.auth", "message": "секретный текст ошибки"}}});
    let mut translator = Translator::new("ses_a", HashMap::new());
    let out = translator.feed(&failure);
    let shown = format!("{out:?}");
    assert!(!shown.contains("секретный"), "{shown}");
}

#[test]
fn context_windows_come_from_the_recorded_catalog() {
    let list = capture_lines("models", None)
        .into_iter()
        .filter(|line| line["dir"] == "http_in")
        .map(|line| line["data"]["body"].clone())
        .find(|body| body["data"][0]["providerID"].is_string())
        .unwrap();
    let windows = catalog::context_windows(&list);
    assert!(!windows.is_empty());
    assert!(windows.keys().all(|model| model.contains('/')));
    assert!(windows.values().all(|window| *window > 0));
}

struct ToolView {
    name: String,
    summary: String,
    call: Uuid,
    call_text: Option<String>,
    result_text: Option<String>,
    final_summary: Option<String>,
}

fn tools_of(translated: Vec<Translated>) -> Vec<ToolView> {
    let events: Vec<AdapterEvent> = translated
        .into_iter()
        .filter_map(|item| match item {
            Translated::ToolCall { event, .. } | Translated::Event(event) => Some(event),
            _ => None,
        })
        .collect();
    let mut tools = Vec::new();
    for event in &events {
        let AdapterEvent::BlockStarted {
            block_id,
            kind: BlockKind::ToolCall,
            tool_name,
            summary,
            ..
        } = event
        else {
            continue;
        };
        let result = events.iter().find_map(|event| match event {
            AdapterEvent::BlockStarted {
                block_id: result,
                kind: BlockKind::ToolResult,
                parent,
                ..
            } if *parent == Some(*block_id) => Some(*result),
            _ => None,
        });
        let final_of = |wanted: Uuid| {
            events.iter().find_map(|event| match event {
                AdapterEvent::BlockFinal {
                    block_id,
                    text,
                    summary,
                } if *block_id == wanted => Some((text.clone(), summary.clone())),
                _ => None,
            })
        };
        tools.push(ToolView {
            name: tool_name.clone().unwrap_or_default(),
            summary: summary.clone().unwrap_or_default(),
            call: *block_id,
            call_text: final_of(*block_id).map(|(text, _)| text),
            result_text: result.and_then(final_of).map(|(text, _)| text),
            final_summary: final_of(*block_id).and_then(|(_, summary)| summary),
        });
    }
    tools
}

#[test]
fn recorded_tools_pair_with_their_results() {
    let events = stream("tools");
    let (mut translator, _) = translator(&events);
    let tools = tools_of(feed_all(&mut translator, &events));
    let names: Vec<_> = tools.iter().map(|tool| tool.name.as_str()).collect();
    assert_eq!(
        names,
        ["shell", "read", "shell", "read", "write", "edit", "shell"]
    );
    assert_eq!(tools[0].summary, "shell: echo hi; echo err >&2");
    assert_eq!(tools[0].result_text.as_deref(), Some("hi\nerr\n"));
    assert_eq!(tools[1].summary, "read: note.txt");
    assert!(tools[1].result_text.as_deref().unwrap().contains("alpha"));
    assert!(tools.iter().all(|tool| tool.result_text.is_some()));
    assert!(tools.iter().all(|tool| !tool.call.is_nil()));
}

fn tool_call_blocks(out: &[AdapterEvent]) -> Vec<(Uuid, Option<Uuid>, String)> {
    out.iter()
        .filter_map(|event| match event {
            AdapterEvent::BlockStarted {
                block_id,
                kind: BlockKind::ToolCall,
                parent,
                tool_name,
                ..
            } => Some((*block_id, *parent, tool_name.clone().unwrap_or_default())),
            _ => None,
        })
        .collect()
}

#[test]
fn execute_children_get_the_script_as_parent() {
    let events = stream("code_mode_nested");
    let (mut translator, _) = translator(&events);
    let out = flat_events(feed_all(&mut translator, &events));
    let calls = tool_call_blocks(&out);
    let call = |name: &str| {
        calls
            .iter()
            .find(|(_, _, tool)| tool == name)
            .unwrap_or_else(|| panic!("no {name} call: {calls:?}"))
    };
    let execute = call("execute");
    assert_eq!(execute.1, None);
    let search = call("search");
    let shell = call("shell");
    let read = call("read");
    assert_eq!(search.1, Some(execute.0));
    assert_eq!(shell.1, Some(execute.0));
    // Параллельный верхний вызов остаётся на своём месте, а не под скриптом.
    assert_eq!(read.1, None);

    let result_parents: Vec<Option<Uuid>> = out
        .iter()
        .filter_map(|event| match event {
            AdapterEvent::BlockStarted {
                kind: BlockKind::ToolResult,
                parent,
                ..
            } => Some(*parent),
            _ => None,
        })
        .collect();
    for (name, nested) in [("search", search.0), ("shell", shell.0), ("read", read.0)] {
        assert!(
            result_parents.contains(&Some(nested)),
            "missing {name} result: {result_parents:?}, calls {calls:?}"
        );
    }

    let final_summary = |wanted: Uuid| {
        out.iter().find_map(|event| match event {
            AdapterEvent::BlockFinal {
                block_id, summary, ..
            } if *block_id == wanted => summary.clone(),
            _ => None,
        })
    };
    assert_eq!(
        final_summary(search.0).as_deref(),
        Some("search: context7, completed")
    );
    assert_eq!(
        final_summary(shell.0).as_deref(),
        Some("shell: printf NESTED, completed")
    );
}

#[test]
fn script_keeps_the_tool_phase_while_it_runs() {
    let mut translator = Translator::new("ses_a", HashMap::new());
    translator.begin_run(Some(Uuid::now_v7()));
    let run = |translator: &mut Translator, event: Value| flat_events(translator.feed(&event));
    run(
        &mut translator,
        json!({"type": "session.step.started", "data": {
            "sessionID": "ses_a", "assistantMessageID": "msg_1",
            "model": {"id": "fake-1", "providerID": "fake"}}}),
    );
    run(
        &mut translator,
        json!({"type": "session.tool.input.started", "data": {
            "sessionID": "ses_a", "assistantMessageID": "msg_1",
            "id": "call_execute", "name": "execute"}}),
    );
    let called = run(
        &mut translator,
        json!({"type": "session.tool.called", "data": {
            "sessionID": "ses_a", "assistantMessageID": "msg_1",
            "id": "call_execute", "input": {"code": "await search({query: \"rust\"})"}}}),
    );
    assert!(called.iter().any(|event| matches!(
        event,
        AdapterEvent::Phase { phase: Phase::RunningTool, tool_name: Some(name), .. }
            if name == "execute"
    )));

    // Вложенный вызов идёт и заканчивается, а шапка всё ещё показывает скрипт.
    let progress = run(
        &mut translator,
        json!({"type": "session.tool.progress", "data": {
            "sessionID": "ses_a", "assistantMessageID": "msg_1", "id": "call_execute",
            "metadata": {"toolCalls": [{"tool": "search", "status": "running",
                "input": {"query": "rust"}}]}}}),
    );
    assert!(
        !progress
            .iter()
            .any(|event| matches!(event, AdapterEvent::Phase { .. })),
        "{progress:?}"
    );

    // Параллельный верхний вызов закрывается, пока скрипт ещё идёт.
    run(
        &mut translator,
        json!({"type": "session.tool.input.started", "data": {
            "sessionID": "ses_a", "assistantMessageID": "msg_1",
            "id": "call_read", "name": "read"}}),
    );
    run(
        &mut translator,
        json!({"type": "session.tool.called", "data": {
            "sessionID": "ses_a", "assistantMessageID": "msg_1",
            "id": "call_read", "input": {"path": "README.md"}}}),
    );
    let read_done = run(
        &mut translator,
        json!({"type": "session.tool.success", "data": {
            "sessionID": "ses_a", "assistantMessageID": "msg_1", "id": "call_read",
            "content": [{"type": "text", "text": "read ok"}]}}),
    );
    assert!(read_done.iter().any(|event| matches!(
        event,
        AdapterEvent::Phase { phase: Phase::RunningTool, tool_name: Some(name), .. }
            if name == "execute"
    )));
    assert!(!read_done.iter().any(|event| matches!(
        event,
        AdapterEvent::Phase {
            phase: Phase::Generating,
            ..
        }
    )));

    // Скрипт кончился: теперь шапка снова «генерирует».
    let done = run(
        &mut translator,
        json!({"type": "session.tool.success", "data": {
            "sessionID": "ses_a", "assistantMessageID": "msg_1", "id": "call_execute",
            "content": [{"type": "text", "text": "ok"}],
            "metadata": {"toolCalls": [{"tool": "search", "status": "completed",
                "input": {"query": "rust"}}]}}}),
    );
    assert!(done.iter().any(|event| matches!(
        event,
        AdapterEvent::Phase {
            phase: Phase::Generating,
            ..
        }
    )));
}

#[test]
fn subagent_next_to_a_script_keeps_its_lane() {
    let root = "ses_root";
    let mut translator = Translator::new(root, HashMap::new());
    translator.begin_run(Some(Uuid::now_v7()));
    let run = |translator: &mut Translator, event: Value| flat_events(translator.feed(&event));
    run(
        &mut translator,
        json!({"type": "session.tool.input.started", "data": {
            "sessionID": root, "assistantMessageID": "msg_1",
            "id": "call_execute", "name": "execute"}}),
    );
    run(
        &mut translator,
        json!({"type": "session.tool.called", "data": {
            "sessionID": root, "assistantMessageID": "msg_1",
            "id": "call_execute", "input": {"code": "return 1"}}}),
    );
    run(
        &mut translator,
        json!({"type": "session.created", "data": {
            "sessionID": "ses_child", "parentID": root, "agent": "general"}}),
    );
    run(
        &mut translator,
        json!({"type": "session.tool.input.started", "data": {
            "sessionID": root, "assistantMessageID": "msg_2",
            "id": "call_sub", "name": "subagent"}}),
    );
    run(
        &mut translator,
        json!({"type": "session.tool.called", "data": {
            "sessionID": root, "assistantMessageID": "msg_2", "id": "call_sub",
            "input": {"agent": "general", "description": "проверить"}}}),
    );
    run(
        &mut translator,
        json!({"type": "session.tool.progress", "data": {
            "sessionID": root, "assistantMessageID": "msg_2", "id": "call_sub",
            "metadata": {"sessionID": "ses_child", "status": "running"}}}),
    );
    let out = run(
        &mut translator,
        json!({"type": "session.text.started", "data": {
            "sessionID": "ses_child", "assistantMessageID": "msg_3", "ordinal": 0}}),
    );
    let lane = block_id(root, "msg_2", "tool", "call_sub");
    let blocks = started(&out);
    assert_eq!(blocks[0].parent, Some(lane));
    assert_eq!(blocks[0].agent, "general");
}

// `success` с ненулевым выходом для показа — упавшая команда.
#[test]
fn shell_exit_status_reaches_the_summary() {
    let events = stream("tools");
    let (mut translator, _) = translator(&events);
    let tools = tools_of(feed_all(&mut translator, &events));
    assert_eq!(
        tools[0].final_summary.as_deref(),
        Some("shell: echo hi; echo err >&2, exit 0")
    );
    assert_eq!(
        tools[2].final_summary.as_deref(),
        Some("shell: exit 3, exit 3")
    );
    assert_eq!(
        tools[1].final_summary.as_deref(),
        Some("read: note.txt, completed")
    );
}

// Ответ write о создании файла доходит до блока результата: по нему карточка отличит новый файл.
#[test]
fn write_creation_result_reaches_the_tool_result() {
    let mut translator = Translator::new("ses_a", HashMap::new());
    translator.begin_run(Some(Uuid::now_v7()));
    translator.feed(&json!({"type": "session.tool.input.started", "data": {
        "sessionID": "ses_a", "assistantMessageID": "msg_1", "id": "call_1", "name": "write"}}));
    let mut out = translator.feed(&json!({"type": "session.tool.called", "data": {
        "sessionID": "ses_a", "assistantMessageID": "msg_1", "id": "call_1",
        "input": {"path": "new.txt", "content": "x\n"}}}));
    out.extend(
        translator.feed(&json!({"type": "session.tool.success", "data": {
        "sessionID": "ses_a", "assistantMessageID": "msg_1", "id": "call_1",
        "content": [{"type": "text", "text": "Created file successfully: new.txt"}],
        "metadata": {"files": [{"file": "new.txt", "status": "created"}], "truncated": false}}})),
    );
    let tools = tools_of(out);
    assert_eq!(
        tools[0].result_text.as_deref(),
        Some("Created file successfully: new.txt")
    );
    assert_eq!(
        tools[0].final_summary.as_deref(),
        Some("write: new.txt, completed")
    );
}

// Карточка команды читает вход из текста вызова: описание и папку надо сохранить.
#[test]
fn shell_call_keeps_its_description_and_working_directory() {
    let mut translator = Translator::new("ses_a", HashMap::new());
    translator.begin_run(Some(Uuid::now_v7()));
    translator.feed(&json!({"type": "session.tool.input.started", "data": {
        "sessionID": "ses_a", "assistantMessageID": "msg_1", "id": "call_1", "name": "shell"}}));
    let mut out = translator.feed(&json!({
        "type": "session.tool.called",
        "location": {"directory": "/work/demo"},
        "data": {
            "sessionID": "ses_a", "assistantMessageID": "msg_1", "id": "call_1",
            "input": {"command": "echo hi", "description": "Проверить вывод"}
        }
    }));
    out.extend(
        translator.feed(&json!({"type": "session.tool.success", "data": {
            "sessionID": "ses_a", "assistantMessageID": "msg_1", "id": "call_1",
            "content": [{"type": "text", "text": "hi\n"}], "metadata": {"exit": 0}
        }})),
    );
    let tools = tools_of(out);
    let text = tools[0].call_text.as_deref().expect("call text");
    let input: Value = serde_json::from_str(text).expect("the call carries its input as JSON");
    assert_eq!(input["command"], "echo hi");
    assert_eq!(input["description"], "Проверить вывод");
    assert_eq!(input["cwd"], "/work/demo");
    assert_eq!(tools[0].summary, "shell: echo hi");
}

// Сосед завершился раньше первого вызова шага: связь идёт по паре (сообщение, id).
#[test]
fn parallel_failure_before_its_sibling_keeps_each_result_in_place() {
    let events = stream("tools");
    let (mut translator, _) = translator(&events);
    let tools = tools_of(feed_all(&mut translator, &events));
    assert_eq!(
        tools[3].final_summary.as_deref(),
        Some("read: missing.txt, failed")
    );
    assert_eq!(
        tools[3].result_text.as_deref(),
        Some("File not found: missing.txt")
    );
    assert!(
        tools[2]
            .result_text
            .as_deref()
            .unwrap()
            .contains("Exited with code 3")
    );
}

#[test]
fn rejection_and_interruption_are_named() {
    let translated = |name: &str| {
        let events = stream(name);
        let session = events
            .iter()
            .find(|event| event["type"] == "session.tool.failed")
            .and_then(|event| event["data"]["sessionID"].as_str())
            .unwrap()
            .to_owned();
        let mut translator = Translator::new(&session, HashMap::new());
        translator.begin_run(Some(Uuid::now_v7()));
        tools_of(feed_all(&mut translator, &events))
    };
    let summaries: Vec<_> = translated("permissions")
        .into_iter()
        .filter_map(|tool| tool.final_summary)
        .collect();
    assert!(
        summaries
            .iter()
            .any(|summary| summary.ends_with(", declined")),
        "{summaries:?}"
    );
    let summaries: Vec<_> = translated("interrupt")
        .into_iter()
        .filter_map(|tool| tool.final_summary)
        .collect();
    assert!(
        summaries
            .iter()
            .any(|summary| summary.ends_with(", interrupted")),
        "{summaries:?}"
    );
}

#[test]
fn interrupted_tool_with_an_execution_error_is_named_interrupted() {
    // 2.4.1 снимает переднюю команду как `tool.execution` и помечает её в metadata.
    let mut translator = Translator::new("ses_a", HashMap::new());
    translator.begin_run(Some(Uuid::now_v7()));
    let out = translator.feed(&json!({"type": "session.tool.failed", "data": {
        "sessionID": "ses_a", "assistantMessageID": "msg_1", "id": "call_1",
        "executed": false,
        "error": {"type": "tool.execution", "message": "Command interrupted by the user"},
        "metadata": {"interrupted": true, "shellID": "sh_1"}}}));
    let tools = tools_of(out);
    assert_eq!(tools.len(), 1);
    let summary = tools[0].final_summary.as_deref().unwrap_or_default();
    assert!(summary.ends_with(", interrupted"), "{summary}");
}

#[test]
fn running_tool_phase_names_the_tool() {
    let events = stream("tools");
    let (mut translator, _) = translator(&events);
    let out = adapter_events(feed_all(&mut translator, &events));
    assert!(out.iter().any(|event| matches!(
        event,
        AdapterEvent::Phase { phase: Phase::RunningTool, tool_name: Some(name), .. } if name == "shell"
    )));
}

#[test]
fn tool_events_carry_the_item_for_the_mark() {
    let events = stream("tools");
    let (mut translator, _) = translator(&events);
    let out = feed_all(&mut translator, &events);
    let calls = out
        .iter()
        .filter(|item| matches!(item, Translated::ToolCall { .. }))
        .count();
    let done = out
        .iter()
        .filter(|item| matches!(item, Translated::ToolDone(_)))
        .count();
    let running = out
        .iter()
        .filter(|item| matches!(item, Translated::ToolRunning(_)))
        .count();
    assert_eq!((calls, done, running), (7, 7, 3));
}

// Имя есть только у `input.started`; вызов без него не теряет ни блок, ни результат.
#[test]
fn result_without_a_start_still_opens_the_call() {
    let mut translator = Translator::new("ses_a", HashMap::new());
    translator.begin_run(Some(Uuid::now_v7()));
    let out = translator.feed(&json!({"type": "session.tool.failed", "data": {
        "sessionID": "ses_a", "assistantMessageID": "msg_1", "id": "call_1",
        "error": {"type": "tool.execution", "message": "Ошибка инструмента"}}}));
    let tools = tools_of(out);
    assert_eq!(tools.len(), 1);
    assert_eq!(tools[0].result_text.as_deref(), Some("Ошибка инструмента"));
}

#[test]
fn long_cyrillic_command_is_cut_on_a_character_boundary() {
    let mut translator = Translator::new("ses_a", HashMap::new());
    translator.begin_run(Some(Uuid::now_v7()));
    translator.feed(&json!({"type": "session.tool.input.started", "data": {
        "sessionID": "ses_a", "assistantMessageID": "msg_1", "id": "call_1", "name": "shell"}}));
    let command = "э".repeat(4000);
    let out = translator.feed(&json!({"type": "session.tool.called", "data": {
        "sessionID": "ses_a", "assistantMessageID": "msg_1", "id": "call_1",
        "input": {"command": command}}}));
    let tools = tools_of(out);
    assert!(tools[0].summary.len() <= 256);
    assert!(tools[0].summary.ends_with("э…"), "a cut label is marked");
}

#[test]
fn permission_and_form_requests_name_their_session_and_call() {
    let events = stream("permissions");
    let session = events
        .iter()
        .find(|event| event["type"] == "permission.asked")
        .and_then(|event| event["data"]["sessionID"].as_str())
        .unwrap()
        .to_owned();
    let mut translator = Translator::new(&session, HashMap::new());
    translator.begin_run(Some(Uuid::now_v7()));
    let request = feed_all(&mut translator, &events)
        .into_iter()
        .find_map(|item| match item {
            Translated::Request(request) => Some(request),
            _ => None,
        })
        .unwrap();
    assert!(request.id.starts_with("per_"));
    assert_eq!(request.session, session);
    assert!(request.item.is_some());

    let events = stream("question");
    let session = events
        .iter()
        .find(|event| event["type"] == "form.created")
        .and_then(|event| event["data"]["form"]["sessionID"].as_str())
        .unwrap()
        .to_owned();
    let mut translator = Translator::new(&session, HashMap::new());
    translator.begin_run(Some(Uuid::now_v7()));
    let request = feed_all(&mut translator, &events)
        .into_iter()
        .find_map(|item| match item {
            Translated::Request(request) => Some(request),
            _ => None,
        })
        .unwrap();
    assert!(request.id.starts_with("frm_"));
    assert_eq!(request.session, session);
}

#[test]
fn debug_of_tool_events_hides_arguments_and_output() {
    let events = stream("tools");
    let (mut translator, _) = translator(&events);
    let shown = format!("{:?}", feed_all(&mut translator, &events));
    assert!(!shown.contains("echo hi"), "{shown}");
    assert!(!shown.contains("alpha"), "{shown}");
}

// Запись настоящего сервера: картинка лежит в результате инструмента `read` как `data:` URI.
#[test]
fn picture_in_a_tool_result_goes_to_the_call_block() {
    let events = capture_events("recovery", Some("image_read"));
    let (mut translator, command) = translator(&events);
    translator.begin_run(Some(command));
    let translated = feed_all(&mut translator, &events);
    let call = translated
        .iter()
        .find_map(|item| match item {
            Translated::ToolCall { block, .. } => Some(*block),
            _ => None,
        })
        .unwrap();
    let translated = adapter_events(translated);
    let media: Vec<_> = translated
        .iter()
        .filter_map(|event| match event {
            AdapterEvent::Media { block_id, source } => Some((*block_id, source.clone())),
            _ => None,
        })
        .collect();
    assert_eq!(media.len(), 1);
    assert_eq!(media[0].0, call);
    assert!(
        matches!(&media[0].1, MediaSource::Base64(text) if text.starts_with("iVBORw0KGgo")),
        "{:?}",
        media[0].1
    );
    let texts: Vec<_> = translated
        .iter()
        .filter_map(|event| match event {
            AdapterEvent::BlockFinal { text, .. } => Some(text.as_str()),
            _ => None,
        })
        .collect();
    assert!(
        texts.iter().all(|text| !text.contains("base64")),
        "{texts:?}"
    );
}

fn tool_result(content: Value) -> Vec<Value> {
    let session = "ses_1";
    vec![
        json!({"type": "session.tool.input.started", "data": {
            "sessionID": session, "assistantMessageID": "msg_1", "id": "call_1", "name": "read"}}),
        json!({"type": "session.tool.called", "data": {
            "sessionID": session, "assistantMessageID": "msg_1", "id": "call_1", "input": {}}}),
        json!({"type": "session.tool.success", "data": {
            "sessionID": session, "assistantMessageID": "msg_1", "id": "call_1", "content": content}}),
    ]
}

// Только картинки: PDF в `read` приходит той же формой, а показать его негде.
#[test]
fn other_files_in_a_tool_result_are_not_pictures() {
    let events = tool_result(json!([
        {"type": "file", "uri": "data:application/pdf;base64,AAAA", "mime": "application/pdf"},
        {"type": "file", "uri": "file:///tmp/x.png", "mime": "image/png"},
    ]));
    let mut translator = Translator::new("ses_1", Default::default());
    let translated = adapter_events(feed_all(&mut translator, &events));
    assert!(
        !translated
            .iter()
            .any(|event| matches!(event, AdapterEvent::Media { .. }))
    );
}

// Текст крупнее финала доходит до хаба только дельтами, иначе блок останется пустым.
#[test]
fn long_tool_output_goes_as_a_delta_before_the_final() {
    let text = "я".repeat(BLOCK_FINAL_INLINE_MAX_BYTES);
    let events = tool_result(json!([{"type": "text", "text": text}]));
    let mut translator = Translator::new("ses_1", Default::default());
    let translated = adapter_events(feed_all(&mut translator, &events));
    let delta = translated.iter().find_map(|event| match event {
        AdapterEvent::BlockDelta { append, .. } => Some(append.clone()),
        _ => None,
    });
    assert_eq!(delta.as_deref(), Some(text.as_str()));
    let short = tool_result(json!([{"type": "text", "text": "коротко"}]));
    let mut translator = Translator::new("ses_1", Default::default());
    let translated = adapter_events(feed_all(&mut translator, &short));
    assert!(
        !translated
            .iter()
            .any(|event| matches!(event, AdapterEvent::BlockDelta { .. }))
    );
}

// Расход старых шагов уже учтён прошлым исполнением, а следующий разрыв читает тот же хвост.
#[test]
fn steps_seen_at_resume_are_not_counted_by_the_next_gap() {
    let step = |id: &str| {
        json!({
            "type": "assistant",
            "id": id,
            "model": {"id": "fake-1", "providerID": "fake"},
            "time": {"completed": 1},
            "tokens": {"input": 100, "output": 10, "reasoning": 0, "cache": {"read": 0, "write": 0}},
            "content": [],
        })
    };
    let old = step("msg_old");
    let mut translator = Translator::new("ses_1", HashMap::new());
    translator.replay(std::slice::from_ref(&old), true, false);
    let command = Uuid::now_v7();
    translator.begin_run(Some(command));
    translator.replay(&[old, step("msg_new")], false, true);
    let AdapterEvent::RunFinished { usage, .. } =
        translator.finish_run(command, canterlot_worker::adapter::RunEnd::Completed)
    else {
        panic!("finish");
    };
    assert_eq!(usage.len(), 1, "{usage:?}");
    assert_eq!(usage[0].input_tokens, 100);
    assert_eq!(usage[0].output_tokens, 10);
}

fn finals_of(out: &[AdapterEvent], block: Uuid) -> Vec<String> {
    out.iter()
        .filter_map(|event| match event {
            AdapterEvent::BlockFinal { block_id, text, .. } if *block_id == block => {
                Some(text.clone())
            }
            _ => None,
        })
        .collect()
}

// 2.4.6 накладывает на часть проекции уже полученный текст, а в базе она ещё пустая.
// Такой блок не закончен: конец придёт живым событием, иначе хвост текста потеряется.
#[test]
fn text_of_an_unfinished_step_is_not_finalized_by_the_projection() {
    let mut translator = Translator::new("ses_root", HashMap::new());
    let message = json!({
        "id": "msg_1", "type": "assistant",
        "time": {"created": 1, "firstToken": 2},
        "content": [{"type": "text", "text": "первый "}],
    });
    let out = flat_events(translator.replay(std::slice::from_ref(&message), false, true));
    assert!(
        !out.iter()
            .any(|event| matches!(event, AdapterEvent::BlockFinal { .. })),
        "{out:?}"
    );
    assert!(
        translator.has_unseen(std::slice::from_ref(&message)),
        "сверка должна по-прежнему открывать идущий шаг"
    );
}

// Часть перед вызовом инструмента закончена, хотя шаг ещё идёт: её конец мог потеряться.
#[test]
fn part_before_a_running_tool_is_finalized_in_an_unfinished_step() {
    let mut translator = Translator::new("ses_root", HashMap::new());
    let message = json!({
        "id": "msg_1", "type": "assistant",
        "time": {"created": 1, "firstToken": 2},
        "content": [
            {"type": "text", "text": "проверяю"},
            {"type": "tool", "id": "call_1", "name": "shell",
             "time": {"created": 3},
             "state": {"status": "running", "input": {"command": "ls"}, "metadata": {}}}
        ],
    });
    let out = flat_events(translator.replay(std::slice::from_ref(&message), false, true));
    let block = block_id("ses_root", "msg_1", "text", "0");
    assert_eq!(finals_of(&out, block), ["проверяю"]);
}

// Ответ провайдера сервер закрыл, а шаг ещё нет (ждёт инструменты): текст больше не вырастет.
#[test]
fn text_after_the_provider_stream_ended_is_finalized_in_an_unfinished_step() {
    let mut translator = Translator::new("ses_root", HashMap::new());
    let message = json!({
        "id": "msg_1", "type": "assistant",
        "time": {"created": 1, "firstToken": 2, "streamed": 3},
        "content": [{"type": "text", "text": "готово"}],
    });
    let out = flat_events(translator.replay(std::slice::from_ref(&message), false, true));
    let block = block_id("ses_root", "msg_1", "text", "0");
    assert_eq!(finals_of(&out, block), ["готово"]);
}

// Рассуждение несёт свой конец: шаг может идти, а часть уже закончена.
#[test]
fn finished_reasoning_is_finalized_in_an_unfinished_step() {
    let mut translator = Translator::new("ses_root", HashMap::new());
    let message = json!({
        "id": "msg_1", "type": "assistant",
        "time": {"created": 1, "firstToken": 2},
        "content": [
            {"type": "reasoning", "text": "думаю",
             "time": {"created": 3, "completed": 4}}
        ],
    });
    let out = flat_events(translator.replay(std::slice::from_ref(&message), false, true));
    let block = block_id("ses_root", "msg_1", "reasoning", "0");
    assert_eq!(finals_of(&out, block), ["думаю"]);
}

#[test]
fn completed_step_is_finalized_by_the_projection() {
    let mut translator = Translator::new("ses_root", HashMap::new());
    let message = json!({
        "id": "msg_1", "type": "assistant",
        "time": {"created": 1, "firstToken": 2, "streamed": 3, "completed": 4},
        "content": [{"type": "text", "text": "ответ"}],
    });
    let out = flat_events(translator.replay(std::slice::from_ref(&message), false, true));
    let block = block_id("ses_root", "msg_1", "text", "0");
    assert_eq!(finals_of(&out, block), ["ответ"]);
}

// 2.4.1 пишет текст части только её концом: пустая часть — идущий блок.
#[test]
fn empty_part_of_the_projection_stays_unfinished() {
    let mut translator = Translator::new("ses_root", HashMap::new());
    let message = json!({
        "id": "msg_1", "type": "assistant",
        "time": {"created": 1, "firstToken": 2},
        "content": [{"type": "text", "text": ""}],
    });
    let out = flat_events(translator.replay(std::slice::from_ref(&message), false, true));
    assert!(
        !out.iter()
            .any(|event| matches!(event, AdapterEvent::BlockFinal { .. })),
        "{out:?}"
    );
}

const SUBAGENT_CALL_MESSAGE: &str = "msg_18f9fff3a001cN2CMuCCo0DcTD";
const SUBAGENT_CALL: &str = "call_0_1793410989907";
const CHILD_STEP: &str = "msg_18f9fffa4001TOgiNGtYYfC18X";

struct Started {
    id: Uuid,
    kind: String,
    parent: Option<Uuid>,
    agent: String,
    command: Option<Uuid>,
}

fn started(out: &[AdapterEvent]) -> Vec<Started> {
    out.iter()
        .filter_map(|event| match event {
            AdapterEvent::BlockStarted {
                block_id,
                kind,
                parent,
                agent,
                input_command_id,
                ..
            } => Some(Started {
                id: *block_id,
                kind: format!("{kind:?}"),
                parent: *parent,
                agent: agent.clone(),
                command: *input_command_id,
            }),
            _ => None,
        })
        .collect()
}

// Обработчик инструментов отдаёт начало вызова отдельно: в ленту оно попадает через адаптер.
fn flat_events(translated: Vec<Translated>) -> Vec<AdapterEvent> {
    translated
        .into_iter()
        .filter_map(|item| match item {
            Translated::Event(event) | Translated::ToolCall { event, .. } => Some(event),
            _ => None,
        })
        .collect()
}

#[test]
fn child_blocks_go_into_the_lane_of_the_subagent_call() {
    let events = stream("subagent");
    let root = session_of(&events);
    let (mut translator, command) = translator(&events);
    let out = flat_events(feed_all(&mut translator, &events));
    let blocks = started(&out);
    let call = block_id(&root, SUBAGENT_CALL_MESSAGE, "tool", SUBAGENT_CALL);
    let child_reasoning = block_id(&root, CHILD_STEP, "reasoning", "0");
    let child_tool = block_id(&root, CHILD_STEP, "tool", "call_0_1793410990014");
    let child_result = block_id(&root, CHILD_STEP, "tool_result", "call_0_1793410990014");
    for id in [child_reasoning, child_tool] {
        let block = blocks.iter().find(|block| block.id == id).expect("block");
        assert_eq!(block.parent, Some(call), "{}", block.kind);
        assert_eq!(block.agent, "general");
        assert_eq!(block.command, Some(command));
    }
    let result = blocks
        .iter()
        .find(|block| block.id == child_result)
        .expect("result");
    assert_eq!(result.parent, Some(child_tool));
    assert_eq!(result.agent, "general");
    let own = blocks.iter().find(|block| block.id == call).expect("call");
    assert_eq!((own.parent, own.agent.as_str()), (None, "orchestrator"));
}

#[test]
fn background_child_gets_its_own_lane_and_agent() {
    let events = stream("subagent");
    let root = session_of(&events);
    let (mut translator, _) = translator(&events);
    let out = flat_events(feed_all(&mut translator, &events));
    let blocks = started(&out);
    let background = block_id(
        &root,
        "msg_18fa0006a001a9L2TIpCXYNl5y",
        "tool",
        "call_0_1793410990206",
    );
    let text = block_id(&root, "msg_18fa000d8001PvufCICZzuOtVQ", "text", "0");
    let block = blocks.iter().find(|block| block.id == text).expect("text");
    assert_eq!(block.parent, Some(background));
    assert_eq!(block.agent, "explore");
}

#[test]
fn child_activity_does_not_change_the_phase_of_the_main_agent() {
    let events = stream("subagent");
    let (mut translator, _) = translator(&events);
    let child_events: Vec<Value> = events
        .iter()
        .filter(|event| {
            event["data"]["sessionID"]
                .as_str()
                .is_some_and(|session| session.starts_with("ses_e7060007"))
                && event["type"] != "session.created"
        })
        .cloned()
        .collect();
    translator.feed(&events[1]);
    feed_all(
        &mut translator,
        &events
            .iter()
            .filter(|event| event["type"] == "session.created")
            .cloned()
            .collect::<Vec<_>>(),
    );
    let out = adapter_events(feed_all(&mut translator, &child_events));
    assert!(
        !out.iter()
            .any(|event| matches!(event, AdapterEvent::Phase { .. })),
        "{out:?}"
    );
}

#[test]
fn child_tokens_are_counted_under_its_agent_and_never_touch_the_context() {
    let events = stream("subagent");
    let (mut translator, command) = translator(&events);
    let until_parent_step: Vec<Value> = events
        .iter()
        .take_while(|event| event["data"]["assistantMessageID"] != "msg_18fa000b3001xwxVXXMjgMrquJ")
        .cloned()
        .collect();
    feed_all(&mut translator, &until_parent_step);
    let AdapterEvent::RunFinished {
        usage,
        context_tokens,
        ..
    } = translator.finish_run(command, canterlot_worker::adapter::RunEnd::Completed)
    else {
        panic!("run must finish");
    };
    let line = |agent: &str| {
        usage
            .iter()
            .find(|entry| entry.agent == agent)
            .unwrap_or_else(|| panic!("{agent}: {usage:?}"))
            .clone()
    };
    assert_eq!(
        line("general"),
        ModelUsage {
            model: "fake/fake-1".into(),
            agent: "general".into(),
            input_tokens: 140,
            output_tokens: 40,
            cache_read_tokens: 60,
            cache_write_tokens: 0,
            cost_micro_usd: Some(0),
            cost_partial: false,
        }
    );
    assert_eq!(line("orchestrator").input_tokens, 140, "two parent steps");
    assert_eq!(context_tokens, 100, "last step of the main agent");
}

#[test]
fn child_of_a_child_stays_in_its_parents_lane_chain() {
    let root = "ses_root";
    let mut translator = Translator::new(root, HashMap::new());
    translator.begin_run(Some(Uuid::now_v7()));
    let progress = |session: &str, message: &str, id: &str, child: &str| {
        json!({"type": "session.tool.progress", "data": {
            "sessionID": session, "assistantMessageID": message, "id": id,
            "metadata": {"sessionID": child, "status": "running"}}})
    };
    translator.feed(&json!({"type": "session.created", "data": {
        "sessionID": "ses_a", "parentID": root, "agent": "general"}}));
    translator.feed(&progress(root, "msg_1", "call_1", "ses_a"));
    translator.feed(&json!({"type": "session.created", "data": {
        "sessionID": "ses_b", "parentID": "ses_a", "agent": "explore"}}));
    translator.feed(&progress("ses_a", "msg_2", "call_2", "ses_b"));
    let out = flat_events(
        translator.feed(&json!({"type": "session.text.started", "data": {
        "sessionID": "ses_b", "assistantMessageID": "msg_3", "ordinal": 0}})),
    );
    let blocks = started(&out);
    assert_eq!(
        blocks[0].parent,
        Some(block_id(root, "msg_2", "tool", "call_2"))
    );
    assert_eq!(blocks[0].agent, "explore");
}

#[test]
fn result_of_the_call_names_a_child_whose_progress_was_lost() {
    let root = "ses_root";
    let mut translator = Translator::new(root, HashMap::new());
    translator.add_child("ses_a".to_owned());
    translator.feed(&json!({"type": "session.tool.input.started", "data": {
        "sessionID": root, "assistantMessageID": "msg_1", "id": "call_1", "name": "subagent"}}));
    translator.feed(&json!({"type": "session.tool.success", "data": {
        "sessionID": root, "assistantMessageID": "msg_1", "id": "call_1", "content": [],
        "metadata": {"sessionID": "ses_a", "status": "completed"}}}));
    let out = flat_events(
        translator.feed(&json!({"type": "session.text.started", "data": {
        "sessionID": "ses_a", "assistantMessageID": "msg_2", "ordinal": 0}})),
    );
    assert_eq!(
        started(&out)[0].parent,
        Some(block_id(root, "msg_1", "tool", "call_1"))
    );
}

#[test]
fn child_with_an_unknown_lane_still_shows_its_blocks() {
    let root = "ses_root";
    let mut translator = Translator::new(root, HashMap::new());
    translator.add_child("ses_a".to_owned());
    let out = flat_events(
        translator.feed(&json!({"type": "session.text.started", "data": {
        "sessionID": "ses_a", "assistantMessageID": "msg_2", "ordinal": 0}})),
    );
    let blocks = started(&out);
    assert_eq!(blocks[0].parent, None);
    assert_eq!(blocks[0].agent, "subagent");
}

#[test]
fn child_named_like_the_main_agent_stays_a_subagent() {
    let root = "ses_root";
    let mut translator = Translator::new(root, HashMap::new());
    translator.feed(&json!({"type": "session.created", "data": {
        "sessionID": "ses_a", "parentID": root, "agent": "orchestrator"}}));
    let out = flat_events(
        translator.feed(&json!({"type": "session.text.started", "data": {
        "sessionID": "ses_a", "assistantMessageID": "msg_2", "ordinal": 0}})),
    );
    let blocks = started(&out);
    assert_eq!(blocks[0].agent, "subagent");
}

#[test]
fn background_child_keeps_its_open_blocks_over_the_end_of_the_run() {
    let root = "ses_root";
    let mut translator = Translator::new(root, HashMap::new());
    let command = Uuid::now_v7();
    translator.begin_run(Some(command));
    translator.feed(&json!({"type": "session.created", "data": {
        "sessionID": "ses_a", "parentID": root, "agent": "general"}}));
    translator.feed(&json!({"type": "session.step.started", "data": {
        "sessionID": "ses_a", "assistantMessageID": "msg_2", "agent": "general",
        "model": {"id": "other", "providerID": "fake"}}}));
    translator.feed(&json!({"type": "session.tool.input.started", "data": {
        "sessionID": "ses_a", "assistantMessageID": "msg_2", "id": "call_1", "name": "shell"}}));
    translator.feed(&json!({"type": "session.tool.called", "data": {
        "sessionID": "ses_a", "assistantMessageID": "msg_2", "id": "call_1",
        "input": {"command": "sleep 5"}}}));
    let _ = translator.finish_run(command, canterlot_worker::adapter::RunEnd::Completed);
    let out = flat_events(
        translator.feed(&json!({"type": "session.tool.success", "data": {
        "sessionID": "ses_a", "assistantMessageID": "msg_2", "id": "call_1",
        "content": [{"type": "text", "text": "done"}], "metadata": {"exit": 0}}})),
    );
    let call = block_id(root, "msg_2", "tool", "call_1");
    assert!(
        !started(&out).iter().any(|block| block.id == call),
        "the call must not start twice: {out:?}"
    );
    let result = started(&out);
    assert_eq!(result.len(), 1);
    assert_eq!(result[0].kind, "ToolResult");
    assert_eq!(result[0].agent, "general");
}

fn execution(kind: &str, session: &str) -> Value {
    json!({"type": format!("session.execution.{kind}"), "data": {"sessionID": session}})
}

fn child(translator: &mut Translator, root: &str, session: &str, agent: &str) {
    translator.feed(&json!({"type": "session.created", "data": {
        "sessionID": session, "parentID": root, "agent": agent}}));
}

const ROOT: &str = "ses_root";

type Work = (bool, Vec<BackgroundTask>);

fn background(translated: Vec<Translated>) -> Vec<Work> {
    adapter_events(translated)
        .into_iter()
        .filter_map(|event| match event {
            AdapterEvent::BackgroundWork { tasks, wake_turn } => Some((wake_turn, tasks)),
            _ => None,
        })
        .collect()
}

fn only_work(translated: Vec<Translated>) -> Work {
    let mut lists = background(translated);
    assert_eq!(lists.len(), 1, "one background report: {lists:?}");
    lists.remove(0)
}

fn task_states(tasks: &[BackgroundTask]) -> Vec<(&str, BackgroundState)> {
    tasks
        .iter()
        .map(|task| (task.task_id.as_str(), task.state))
        .collect()
}

fn background_child_at_turn_end() -> (Translator, Uuid) {
    let mut translator = Translator::new(ROOT, HashMap::new());
    let first = Uuid::now_v7();
    translator.begin_run(Some(first));
    child(&mut translator, ROOT, "ses_a", "general");
    translator.feed(&execution("started", "ses_a"));
    translator.feed(&execution("succeeded", ROOT));
    let _ = translator.finish_run(first, canterlot_worker::adapter::RunEnd::Completed);
    let (wake, tasks) = only_work(translator.background_events());
    assert!(!wake);
    assert_eq!(task_states(&tasks), [("ses_a", BackgroundState::Running)]);
    (translator, Uuid::now_v7())
}

#[test]
fn child_working_after_the_parent_turn_reports_background_work() {
    let mut translator = Translator::new(ROOT, HashMap::new());
    let command = Uuid::now_v7();
    assert!(translator.begin_run(Some(command)).is_empty());
    child(&mut translator, ROOT, "ses_a", "general");
    assert!(
        background(translator.feed(&execution("started", "ses_a"))).is_empty(),
        "the child starts inside the parent turn"
    );
    assert_eq!(
        outcomes(&translator.feed(&execution("succeeded", ROOT))).len(),
        1
    );
    let _ = translator.finish_run(command, canterlot_worker::adapter::RunEnd::Completed);
    let (wake, tasks) = only_work(translator.background_events());
    assert!(!wake);
    assert_eq!(tasks.len(), 1);
    assert_eq!(tasks[0].task_id, "ses_a");
    assert_eq!(tasks[0].kind, BackgroundKind::Agent);
    assert_eq!(tasks[0].state, BackgroundState::Running);
    assert_eq!(tasks[0].description, "general");
}

#[test]
fn last_child_end_turns_background_work_off() {
    let mut translator = Translator::new(ROOT, HashMap::new());
    let command = Uuid::now_v7();
    translator.begin_run(Some(command));
    child(&mut translator, ROOT, "ses_a", "general");
    translator.feed(&execution("started", "ses_a"));
    translator.feed(&execution("succeeded", ROOT));
    let _ = translator.finish_run(command, canterlot_worker::adapter::RunEnd::Completed);
    assert_eq!(
        only_work(translator.background_events()).1[0].state,
        BackgroundState::Running
    );
    let (wake, tasks) = only_work(translator.feed(&execution("succeeded", "ses_a")));
    assert!(!wake);
    assert_eq!(tasks.len(), 1);
    assert_eq!(tasks[0].task_id, "ses_a");
    assert_eq!(tasks[0].state, BackgroundState::Completed);
    assert!(
        background(translator.feed(&execution("succeeded", "ses_a"))).is_empty(),
        "a repeated terminal frame reports nothing new"
    );
}

#[test]
fn failed_child_ends_background_work_as_failed() {
    let mut translator = Translator::new(ROOT, HashMap::new());
    let command = Uuid::now_v7();
    translator.begin_run(Some(command));
    child(&mut translator, ROOT, "ses_a", "general");
    translator.feed(&execution("started", "ses_a"));
    translator.feed(&execution("succeeded", ROOT));
    let _ = translator.finish_run(command, canterlot_worker::adapter::RunEnd::Completed);
    let _ = translator.background_events();
    let (_, tasks) = only_work(translator.feed(&execution("failed", "ses_a")));
    assert_eq!(tasks[0].state, BackgroundState::Failed);
}

#[test]
fn child_activity_during_a_parent_turn_reports_no_background_work() {
    let mut translator = Translator::new(ROOT, HashMap::new());
    let command = Uuid::now_v7();
    translator.begin_run(Some(command));
    child(&mut translator, ROOT, "ses_a", "general");
    assert!(background(translator.feed(&execution("started", "ses_a"))).is_empty());
    assert!(
        background(
            translator.feed(&json!({"type": "session.text.started", "data": {
            "sessionID": "ses_a", "assistantMessageID": "msg_1", "ordinal": 0}}))
        )
        .is_empty()
    );
    assert!(background(translator.feed(&execution("succeeded", "ses_a"))).is_empty());
    translator.feed(&execution("succeeded", ROOT));
    let _ = translator.finish_run(command, canterlot_worker::adapter::RunEnd::Completed);
    assert!(
        background(translator.background_events()).is_empty(),
        "no child runs after the turn"
    );
}

#[test]
fn a_new_parent_turn_keeps_background_work_in_the_full_list() {
    let mut translator = Translator::new(ROOT, HashMap::new());
    let first = Uuid::now_v7();
    translator.begin_run(Some(first));
    child(&mut translator, ROOT, "ses_a", "general");
    translator.feed(&execution("started", "ses_a"));
    translator.feed(&execution("succeeded", ROOT));
    let _ = translator.finish_run(first, canterlot_worker::adapter::RunEnd::Completed);
    assert_eq!(only_work(translator.background_events()).1.len(), 1);
    let second = Uuid::now_v7();
    let (wake, tasks) = only_work(translator.begin_run(Some(second)));
    assert!(!wake);
    assert_eq!(
        task_states(&tasks),
        [("ses_a", BackgroundState::Running)],
        "a previously reported live child stays in the full inventory during the new turn"
    );
    assert!(
        background(
            translator.feed(&json!({"type": "session.text.started", "data": {
            "sessionID": "ses_a", "assistantMessageID": "msg_1", "ordinal": 0}}))
        )
        .is_empty(),
        "no repeated signal during the turn"
    );
    translator.feed(&execution("succeeded", ROOT));
    let _ = translator.finish_run(second, canterlot_worker::adapter::RunEnd::Completed);
    let (wake, tasks) = only_work(translator.background_events());
    assert!(!wake);
    assert_eq!(task_states(&tasks), [("ses_a", BackgroundState::Running)]);
}

#[test]
fn matched_child_outcomes_during_the_next_parent_turn_reach_background_work() {
    for (kind, expected) in [
        ("succeeded", BackgroundState::Completed),
        ("failed", BackgroundState::Failed),
        ("interrupted", BackgroundState::Stopped),
    ] {
        let (mut translator, second) = background_child_at_turn_end();
        let (wake, tasks) = only_work(translator.begin_run(Some(second)));
        assert!(!wake, "{kind}");
        assert_eq!(
            task_states(&tasks),
            [("ses_a", BackgroundState::Running)],
            "{kind}"
        );
        let (wake, tasks) = only_work(translator.feed(&execution(kind, "ses_a")));
        assert!(!wake, "{kind}");
        assert_eq!(task_states(&tasks), [("ses_a", expected)], "{kind}");
        assert!(
            background(translator.feed(&execution(kind, "ses_a"))).is_empty(),
            "a repeated {kind} frame reports nothing new"
        );
        let _ = translator.finish_run(second, canterlot_worker::adapter::RunEnd::Completed);
        assert!(
            background(translator.background_events()).is_empty(),
            "the already reported {kind} outcome is not repeated at the end of the turn"
        );
    }
}

#[test]
fn conflicting_child_terminal_without_a_new_start_never_replaces_an_established_outcome() {
    let (mut translator, second) = background_child_at_turn_end();
    let (_, tasks) = only_work(translator.begin_run(Some(second)));
    assert_eq!(task_states(&tasks), [("ses_a", BackgroundState::Running)]);
    let (_, tasks) = only_work(translator.feed(&execution("failed", "ses_a")));
    assert_eq!(task_states(&tasks), [("ses_a", BackgroundState::Failed)]);
    for kind in ["succeeded", "failed", "interrupted"] {
        assert!(
            background(translator.feed(&execution(kind, "ses_a"))).is_empty(),
            "{kind} during the active turn must not replace the established outcome"
        );
    }
    assert!(background(translator.background_events()).is_empty());
    let _ = translator.finish_run(second, canterlot_worker::adapter::RunEnd::Completed);
    assert!(background(translator.background_events()).is_empty());
    for kind in ["succeeded", "failed", "interrupted"] {
        assert!(
            background(translator.feed(&execution(kind, "ses_a"))).is_empty(),
            "{kind} after the turn must not replace the established outcome"
        );
    }
    assert!(background(translator.background_events()).is_empty());
}

#[test]
fn new_run_after_an_established_outcome_inside_the_turn_stays_out_of_background() {
    let (mut translator, second) = background_child_at_turn_end();
    let _ = only_work(translator.begin_run(Some(second)));
    let (_, tasks) = only_work(translator.feed(&execution("failed", "ses_a")));
    assert_eq!(task_states(&tasks), [("ses_a", BackgroundState::Failed)]);
    assert!(
        background(translator.feed(&execution("started", "ses_a"))).is_empty(),
        "a new run inside the turn is not a background report"
    );
    for kind in ["succeeded", "failed", "interrupted"] {
        assert!(
            background(translator.feed(&execution(kind, "ses_a"))).is_empty(),
            "an in-turn run terminal {kind} is not promoted"
        );
    }
    assert!(background(translator.background_events()).is_empty());
    let _ = translator.finish_run(second, canterlot_worker::adapter::RunEnd::Completed);
    assert!(background(translator.background_events()).is_empty());
    for kind in ["succeeded", "failed"] {
        assert!(
            background(translator.feed(&execution(kind, "ses_a"))).is_empty(),
            "a terminal {kind} after the turn does not resurrect the in-turn run"
        );
    }
}

#[test]
fn new_run_after_an_established_outcome_outliving_the_turn_is_reported_normally() {
    let (mut translator, second) = background_child_at_turn_end();
    let _ = only_work(translator.begin_run(Some(second)));
    let (_, tasks) = only_work(translator.feed(&execution("failed", "ses_a")));
    assert_eq!(task_states(&tasks), [("ses_a", BackgroundState::Failed)]);
    assert!(background(translator.feed(&execution("started", "ses_a"))).is_empty());
    translator.feed(&execution("succeeded", ROOT));
    let _ = translator.finish_run(second, canterlot_worker::adapter::RunEnd::Completed);
    let (wake, tasks) = only_work(translator.background_events());
    assert!(!wake);
    assert_eq!(
        task_states(&tasks),
        [("ses_a", BackgroundState::Running)],
        "the new run outliving the turn becomes background normally"
    );
    let third = Uuid::now_v7();
    let (_, tasks) = only_work(translator.begin_run(Some(third)));
    assert_eq!(task_states(&tasks), [("ses_a", BackgroundState::Running)]);
    let (_, tasks) = only_work(translator.feed(&execution("succeeded", "ses_a")));
    assert_eq!(task_states(&tasks), [("ses_a", BackgroundState::Completed)]);
    let _ = translator.finish_run(third, canterlot_worker::adapter::RunEnd::Completed);
    assert!(background(translator.background_events()).is_empty());
}

#[test]
fn duplicate_started_while_the_tracked_child_is_running_keeps_background_eligibility() {
    let (mut translator, second) = background_child_at_turn_end();
    let (_, tasks) = only_work(translator.begin_run(Some(second)));
    assert_eq!(task_states(&tasks), [("ses_a", BackgroundState::Running)]);
    assert!(background(translator.feed(&execution("started", "ses_a"))).is_empty());
    let (_, tasks) = only_work(translator.feed(&execution("succeeded", "ses_a")));
    assert_eq!(
        task_states(&tasks),
        [("ses_a", BackgroundState::Completed)],
        "a duplicate started frame does not reset an already running background child"
    );
    let _ = translator.finish_run(second, canterlot_worker::adapter::RunEnd::Completed);
    assert!(background(translator.background_events()).is_empty());
}

#[test]
fn sibling_background_children_keep_the_full_inventory_as_they_end_during_the_next_turn() {
    let mut translator = Translator::new(ROOT, HashMap::new());
    let first = Uuid::now_v7();
    translator.begin_run(Some(first));
    child(&mut translator, ROOT, "ses_a", "general");
    child(&mut translator, ROOT, "ses_b", "explore");
    translator.feed(&execution("started", "ses_a"));
    translator.feed(&execution("started", "ses_b"));
    translator.feed(&execution("succeeded", ROOT));
    let _ = translator.finish_run(first, canterlot_worker::adapter::RunEnd::Completed);
    let (wake, tasks) = only_work(translator.background_events());
    assert!(!wake);
    assert_eq!(
        task_states(&tasks),
        [
            ("ses_a", BackgroundState::Running),
            ("ses_b", BackgroundState::Running),
        ]
    );
    let second = Uuid::now_v7();
    let (_, tasks) = only_work(translator.begin_run(Some(second)));
    assert_eq!(
        task_states(&tasks),
        [
            ("ses_a", BackgroundState::Running),
            ("ses_b", BackgroundState::Running),
        ]
    );
    let (_, tasks) = only_work(translator.feed(&execution("succeeded", "ses_a")));
    assert_eq!(
        task_states(&tasks),
        [
            ("ses_a", BackgroundState::Completed),
            ("ses_b", BackgroundState::Running),
        ],
        "the full list still carries the live sibling"
    );
    assert!(
        background(translator.feed(&execution("succeeded", "ses_a"))).is_empty(),
        "a repeated terminal for the first sibling reports nothing new"
    );
    let (_, tasks) = only_work(translator.feed(&execution("failed", "ses_b")));
    assert_eq!(task_states(&tasks), [("ses_b", BackgroundState::Failed)]);
    assert!(
        background(translator.feed(&execution("succeeded", "ses_a"))).is_empty(),
        "an already reported sibling terminal stays quiet"
    );
    let _ = translator.finish_run(second, canterlot_worker::adapter::RunEnd::Completed);
    assert!(background(translator.background_events()).is_empty());
}

#[test]
fn background_child_survives_repeated_parent_turns_until_its_terminal_frame() {
    let (mut translator, second) = background_child_at_turn_end();
    for round in 0..3 {
        let (wake, tasks) = only_work(translator.begin_run(Some(second)));
        assert!(!wake);
        assert_eq!(
            task_states(&tasks),
            [("ses_a", BackgroundState::Running)],
            "round {round}"
        );
        translator.feed(&execution("succeeded", ROOT));
        let _ = translator.finish_run(second, canterlot_worker::adapter::RunEnd::Completed);
        let (wake, tasks) = only_work(translator.background_events());
        assert!(!wake);
        assert_eq!(
            task_states(&tasks),
            [("ses_a", BackgroundState::Running)],
            "round {round} end"
        );
    }
    let last = Uuid::now_v7();
    let (_, tasks) = only_work(translator.begin_run(Some(last)));
    assert_eq!(task_states(&tasks), [("ses_a", BackgroundState::Running)]);
    let (_, tasks) = only_work(translator.feed(&execution("interrupted", "ses_a")));
    assert_eq!(task_states(&tasks), [("ses_a", BackgroundState::Stopped)]);
    let _ = translator.finish_run(last, canterlot_worker::adapter::RunEnd::Interrupted);
    assert!(background(translator.background_events()).is_empty());
}

#[test]
fn child_born_and_finished_inside_a_later_parent_turn_stays_out_of_background() {
    let mut translator = Translator::new(ROOT, HashMap::new());
    let first = Uuid::now_v7();
    translator.begin_run(Some(first));
    translator.feed(&execution("succeeded", ROOT));
    let _ = translator.finish_run(first, canterlot_worker::adapter::RunEnd::Completed);
    assert!(background(translator.background_events()).is_empty());
    let second = Uuid::now_v7();
    assert!(background(translator.begin_run(Some(second))).is_empty());
    child(&mut translator, ROOT, "ses_b", "general");
    assert!(background(translator.feed(&execution("started", "ses_b"))).is_empty());
    assert!(background(translator.feed(&execution("succeeded", "ses_b"))).is_empty());
    assert!(
        background(translator.feed(&execution("succeeded", "ses_b"))).is_empty(),
        "a repeated terminal does not resurrect an in-turn child"
    );
    translator.feed(&execution("succeeded", ROOT));
    let _ = translator.finish_run(second, canterlot_worker::adapter::RunEnd::Completed);
    assert!(background(translator.background_events()).is_empty());
    assert!(
        background(translator.feed(&execution("failed", "ses_b"))).is_empty(),
        "a conflicting terminal after the turn does not resurrect an in-turn child"
    );
}

#[test]
fn missing_and_foreign_child_execution_events_change_nothing() {
    let (mut translator, second) = background_child_at_turn_end();
    let (_, tasks) = only_work(translator.begin_run(Some(second)));
    assert_eq!(task_states(&tasks), [("ses_a", BackgroundState::Running)]);
    let missing = translator.feed(&json!({
        "type": "session.execution.succeeded", "data": {}
    }));
    assert!(background(missing).is_empty());
    for kind in ["succeeded", "failed", "interrupted"] {
        let foreign = translator.feed(&json!({
            "type": format!("session.execution.{kind}"),
            "data": {"sessionID": "ses_foreign"}
        }));
        assert!(background(foreign).is_empty(), "{kind}");
    }
    assert!(background(translator.background_events()).is_empty());
    let _ = translator.finish_run(second, canterlot_worker::adapter::RunEnd::Interrupted);
    let (_, tasks) = only_work(translator.background_events());
    assert_eq!(task_states(&tasks), [("ses_a", BackgroundState::Running)]);
    let (_, tasks) = only_work(translator.feed(&execution("succeeded", "ses_a")));
    assert_eq!(task_states(&tasks), [("ses_a", BackgroundState::Completed)]);
}

#[test]
fn parent_failure_and_interrupt_leave_a_running_child_in_background() {
    for end in [
        canterlot_worker::adapter::RunEnd::Failed,
        canterlot_worker::adapter::RunEnd::Interrupted,
    ] {
        let (mut translator, second) = background_child_at_turn_end();
        let (_, tasks) = only_work(translator.begin_run(Some(second)));
        assert_eq!(task_states(&tasks), [("ses_a", BackgroundState::Running)]);
        let _ = translator.finish_run(second, end);
        let (wake, tasks) = only_work(translator.background_events());
        assert!(!wake, "{end:?}");
        assert_eq!(
            task_states(&tasks),
            [("ses_a", BackgroundState::Running)],
            "{end:?}"
        );
    }
}

#[test]
fn reconnect_snapshot_keeps_known_child_and_does_not_promote_new_discovery() {
    let (mut translator, second) = background_child_at_turn_end();
    translator.add_child("ses_a".to_owned());
    let (_, tasks) = only_work(translator.begin_run(Some(second)));
    assert_eq!(task_states(&tasks), [("ses_a", BackgroundState::Running)]);
    translator.add_child("ses_new".to_owned());
    assert!(background(translator.feed(&execution("started", "ses_new"))).is_empty());
    let (_, tasks) = only_work(translator.feed(&execution("succeeded", "ses_a")));
    assert_eq!(task_states(&tasks), [("ses_a", BackgroundState::Completed)]);
}

type Lists = Vec<(Option<Uuid>, Vec<TodoItem>)>;

fn todo_lists(out: &[AdapterEvent]) -> Lists {
    out.iter()
        .filter_map(|event| match event {
            AdapterEvent::TodoUpdated { lane, items } => Some((*lane, items.clone())),
            _ => None,
        })
        .collect()
}

fn todo(text: &str, status: TodoStatus) -> TodoItem {
    TodoItem {
        text: text.into(),
        status,
    }
}

#[test]
fn recorded_todo_list_comes_whole_with_every_status() {
    let events = stream("todo");
    let (mut translator, _) = translator(&events);
    let out = flat_events(feed_all(&mut translator, &events));
    assert_eq!(
        todo_lists(&out),
        vec![
            (
                None,
                vec![
                    todo("first", TodoStatus::InProgress),
                    todo("second", TodoStatus::Pending)
                ]
            ),
            (
                None,
                vec![
                    todo("first", TodoStatus::Completed),
                    todo("second", TodoStatus::Cancelled)
                ]
            ),
        ]
    );
}

// Придуманный кадр: форма взята у основного агента, настоящий проверяет L2
// `real_child_todo_list_goes_to_the_lane_of_its_call`.
fn child_todo(session: &str) -> Vec<Value> {
    vec![
        json!({"type": "session.tool.input.started", "data": {
            "sessionID": session, "assistantMessageID": "msg_9", "id": "call_9",
            "name": "todowrite"}}),
        json!({"type": "session.tool.success", "data": {
            "sessionID": session, "assistantMessageID": "msg_9", "id": "call_9",
            "content": [{"type": "text", "text": "Todos updated"}],
            "metadata": {"todos": [{"content": "дочерний", "status": "in_progress"}]}}}),
    ]
}

#[test]
fn child_list_goes_to_the_lane_of_its_call() {
    let root = "ses_root";
    let mut translator = Translator::new(root, HashMap::new());
    translator.feed(&json!({"type": "session.created", "data": {
        "sessionID": "ses_a", "parentID": root, "agent": "general"}}));
    translator.feed(&json!({"type": "session.tool.progress", "data": {
        "sessionID": root, "assistantMessageID": "msg_1", "id": "call_1",
        "metadata": {"sessionID": "ses_a", "status": "running"}}}));
    let out = flat_events(feed_all(&mut translator, &child_todo("ses_a")));
    assert_eq!(
        todo_lists(&out),
        vec![(
            Some(block_id(root, "msg_1", "tool", "call_1")),
            vec![todo("дочерний", TodoStatus::InProgress)]
        )]
    );
}

#[test]
fn child_list_without_a_lane_is_diagnosed_and_never_replaces_the_main_list() {
    let root = "ses_root";
    let mut translator = Translator::new(root, HashMap::new());
    translator.add_child("ses_a".to_owned());
    let out = flat_events(feed_all(&mut translator, &child_todo("ses_a")));
    assert!(todo_lists(&out).is_empty());
    assert!(out.iter().any(|event| matches!(
        event,
        AdapterEvent::Diagnostic {
            kind: "todo_lane_unknown",
            required: false,
            ..
        }
    )));
}

#[test]
fn list_seen_live_is_not_sent_again_by_the_projection() {
    let events = stream("todo");
    let (mut translator, _) = translator(&events);
    let first = flat_events(feed_all(&mut translator, &events));
    assert_eq!(todo_lists(&first).len(), 2);
    let message = json!({
        "id": "msg_18fa0106b001eWObIIGakHcjOm", "type": "assistant",
        "content": [{"type": "tool", "id": "call_0_1793410994313", "name": "todowrite",
            "state": {"status": "completed", "input": {},
                "metadata": {"todos": [{"content": "first", "status": "pending"}]}}}]});
    let again = flat_events(translator.replay(&[message], false, true));
    assert!(todo_lists(&again).is_empty(), "{again:?}");
}

#[test]
fn list_lost_in_a_gap_comes_from_the_projection() {
    let mut translator = Translator::new("ses_root", HashMap::new());
    let message = json!({
        "id": "msg_1", "type": "assistant",
        "content": [{"type": "tool", "id": "call_1", "name": "todowrite",
            "state": {"status": "completed", "input": {},
                "metadata": {"todos": [{"content": "пункт", "status": "completed"}]}}}]});
    let out = flat_events(translator.replay(&[message], false, true));
    assert_eq!(
        todo_lists(&out),
        vec![(None, vec![todo("пункт", TodoStatus::Completed)])]
    );
}

#[test]
fn failed_todo_call_and_other_tools_change_nothing() {
    let mut translator = Translator::new("ses_root", HashMap::new());
    let events = vec![
        json!({"type": "session.tool.input.started", "data": {
            "sessionID": "ses_root", "assistantMessageID": "msg_1", "id": "call_1",
            "name": "todowrite"}}),
        json!({"type": "session.tool.failed", "data": {
            "sessionID": "ses_root", "assistantMessageID": "msg_1", "id": "call_1",
            "error": {"type": "tool.execution", "message": "нет"},
            "metadata": {"todos": [{"content": "x", "status": "pending"}]}}}),
        json!({"type": "session.tool.input.started", "data": {
            "sessionID": "ses_root", "assistantMessageID": "msg_1", "id": "call_2",
            "name": "shell"}}),
        json!({"type": "session.tool.success", "data": {
            "sessionID": "ses_root", "assistantMessageID": "msg_1", "id": "call_2", "content": [],
            "metadata": {"todos": [{"content": "x", "status": "pending"}]}}}),
    ];
    let out = flat_events(feed_all(&mut translator, &events));
    assert!(todo_lists(&out).is_empty());
}

#[test]
fn unknown_todo_status_is_pending_and_an_item_without_text_is_skipped() {
    let mut translator = Translator::new("ses_root", HashMap::new());
    let events = vec![
        json!({"type": "session.tool.input.started", "data": {
            "sessionID": "ses_root", "assistantMessageID": "msg_1", "id": "call_1",
            "name": "todowrite"}}),
        json!({"type": "session.tool.success", "data": {
            "sessionID": "ses_root", "assistantMessageID": "msg_1", "id": "call_1", "content": [],
            "metadata": {"todos": [
                {"content": "новый статус", "status": "blocked"}, {"status": "pending"}]}}}),
    ];
    let out = flat_events(feed_all(&mut translator, &events));
    assert_eq!(
        todo_lists(&out),
        vec![(None, vec![todo("новый статус", TodoStatus::Pending)])]
    );
}

fn outcomes(translated: &[Translated]) -> Vec<&RunOutcome> {
    translated
        .iter()
        .filter_map(|item| match item {
            Translated::RunEnded(outcome) => Some(outcome),
            _ => None,
        })
        .collect()
}

#[test]
fn scheduled_retry_shows_the_attempt_and_ends_no_turn() {
    let events = stream("service_failure");
    let (mut translator, _) = translator(&events);
    let retries: Vec<Value> = events
        .iter()
        .filter(|event| event["type"] == "session.retry.scheduled")
        .cloned()
        .collect();
    assert!(!retries.is_empty());
    let out = feed_all(&mut translator, &retries);
    assert!(outcomes(&out).is_empty());
    let infos: Vec<_> = adapter_events(out)
        .into_iter()
        .filter_map(|event| match event {
            AdapterEvent::Retry { info } => Some(info),
            _ => None,
        })
        .collect();
    assert_eq!(infos.len(), retries.len());
    assert_eq!(infos[0].attempt, 2);
    assert!(
        infos
            .iter()
            .all(|info| !info.category.contains("slow down"))
    );
}

#[test]
fn retry_of_a_child_is_not_a_phase_of_the_main_agent() {
    let mut translator = Translator::new("ses_root", HashMap::new());
    translator.add_child("ses_a".to_owned());
    let out = translator.feed(&json!({"type": "session.retry.scheduled", "data": {
        "sessionID": "ses_a", "assistantMessageID": "msg_1", "attempt": 2, "at": 1,
        "error": {"type": "provider.internal", "message": "boom"}}}));
    assert!(out.is_empty());
}

#[test]
fn failure_keeps_its_kind_and_the_wait_of_the_provider() {
    let events = capture_events("real_free_model", None);
    let mut translator = Translator::new(&session_of(&events), HashMap::new());
    let out = feed_all(&mut translator, &events);
    let RunOutcome::Failed(failure) = outcomes(&out)[0] else {
        panic!("failed run");
    };
    assert_eq!(failure.kind, "provider.free-limit");
    assert_eq!(failure.retry_after_ms, Some(80_814_000));
    assert!(!failure.overflow);
}

#[test]
fn quota_without_a_wait_has_no_reset() {
    let events = stream("service_failure");
    let (mut translator, _) = translator(&events);
    let out = feed_all(&mut translator, &events);
    let failures: Vec<_> = outcomes(&out)
        .into_iter()
        .filter_map(|outcome| match outcome {
            RunOutcome::Failed(failure) if failure.kind == "provider.quota" => Some(failure),
            _ => None,
        })
        .collect();
    assert_eq!(failures[0].retry_after_ms, Some(3_600_000));
    assert_eq!(failures[1].retry_after_ms, None);
}

// Придуманный кадр: `execution.failed` с переполнением. Форма та же, что у записанного
// `provider.invalid-request`, текст взят из шаблонов переполнения OpenCode 2.1.4.
fn failed_with(message: &str, body: &str) -> Value {
    json!({"type": "session.execution.failed", "data": {
        "sessionID": "ses_root",
        "error": {"type": "provider.invalid-request", "message": message, "status": 400,
                  "response": {"body": body}}}})
}

#[test]
fn overflow_text_is_recognised_in_the_message_and_in_the_body() {
    let mut translator = Translator::new("ses_root", HashMap::new());
    let overflow = |out: Vec<Translated>| match outcomes(&out)[0] {
        RunOutcome::Failed(failure) => failure.overflow,
        other => panic!("{other:?}"),
    };
    assert!(overflow(
        translator.feed(&failed_with("prompt is too long: 900000 tokens", ""))
    ));
    assert!(overflow(translator.feed(&failed_with(
        "bad",
        r#"{"code":"context_length_exceeded"}"#
    ))));
    let invalid = "The request contains invalid parameters. Check the request body for any errors or inconsistencies.";
    assert!(!overflow(translator.feed(&failed_with(invalid, ""))));
}

#[test]
fn compaction_is_context_maintenance_and_its_tokens_are_counted() {
    let events = capture_events("compaction", Some("overflow"));
    let (mut translator, command) = translator(&events);
    let tail: Vec<Value> = events
        .iter()
        .skip_while(|event| event["type"] != "session.compaction.started")
        .take_while(|event| event["type"] != "session.step.started")
        .cloned()
        .collect();
    let out = feed_all(&mut translator, &tail);
    assert!(
        out.iter()
            .any(|item| matches!(item, Translated::CompactionEnded { failed: None, .. }))
    );
    let phases: Vec<_> = adapter_events(out)
        .into_iter()
        .filter_map(|event| match event {
            AdapterEvent::Phase { phase, .. } => Some(format!("{phase:?}")),
            _ => None,
        })
        .collect();
    assert_eq!(phases, ["ContextMaintenance", "Generating"]);
    let AdapterEvent::RunFinished { usage, .. } =
        translator.finish_run(command, canterlot_worker::adapter::RunEnd::Completed)
    else {
        panic!("run must finish");
    };
    assert_eq!(usage[0].input_tokens, 70);
    assert_eq!(usage[0].agent, "orchestrator");
}

// Форма кадра: `live/compaction.jsonl`, `live/invalid_request_stuck.jsonl`.
fn compaction_failed(error_type: &str, message: &str) -> Value {
    json!({"type": "session.compaction.failed", "data": {
        "sessionID": "ses_root", "reason": "manual", "inputID": "msg_1",
        "error": {"type": error_type, "message": message}}})
}

#[test]
fn failed_compaction_names_an_overflow_only_when_the_provider_said_so() {
    let mut translator = Translator::new("ses_root", HashMap::new());
    let plain = translator.feed(&compaction_failed(
        "compaction.unavailable",
        "Nothing to compact yet",
    ));
    assert!(plain.iter().any(|item| matches!(
        item,
        Translated::CompactionEnded {
            failed: Some(RunFailure {
                overflow: false,
                ..
            }),
            manual: true,
            ..
        }
    )));
    let overflow = translator.feed(&compaction_failed(
        "provider.invalid-request",
        "prompt is too long",
    ));
    assert!(overflow.iter().any(|item| matches!(
        item,
        Translated::CompactionEnded {
            failed: Some(RunFailure { overflow: true, .. }),
            ..
        }
    )));
}

// `live/location_shutdown.jsonl`: выгрузка простаивающей локации не событие для владельца.
#[test]
fn location_shutdown_needs_no_diagnostic() {
    let mut translator = Translator::new("ses_root", HashMap::new());
    let frame = json!({"type": "location.shutdown", "location": {"directory": "/w"}, "data": {}});
    assert!(translator.feed(&frame).is_empty());
}

#[test]
fn compaction_of_a_child_is_not_reported() {
    let mut translator = Translator::new("ses_root", HashMap::new());
    translator.add_child("ses_a".to_owned());
    let mut event = compaction_failed("compaction.failed", "x");
    event["data"]["sessionID"] = "ses_a".into();
    assert!(translator.feed(&event).is_empty());
}

#[test]
fn unknown_events_carry_data_names_and_never_values() {
    let secret = "sk-live-SECRET-0123456789";
    let mut translator = Translator::new("ses_a", HashMap::new());
    let event = json!({"type": "session.brand.new", "data": {
        "sessionID": "ses_a", "apiKey": secret, "nested": {"password": secret}, "list": [secret],
    }});
    let out = translator.feed(&event);
    let [
        Translated::Event(AdapterEvent::Diagnostic {
            kind: "unknown_event",
            event_type,
            required: false,
            field_names,
        }),
    ] = out.as_slice()
    else {
        panic!("{out:?}");
    };
    assert_eq!(event_type, "session.brand.new");
    assert_eq!(field_names, &["apiKey", "list", "nested", "sessionID"]);
    assert!(!format!("{event_type} {field_names:?}").contains(secret));

    let terminal = json!({"type": "session.execution.paused", "data": {
        "sessionID": "ses_a", "reason": secret,
    }});
    let out = translator.feed(&terminal);
    let [
        Translated::Event(AdapterEvent::Diagnostic {
            required: true,
            field_names,
            ..
        }),
    ] = out.as_slice()
    else {
        panic!("{out:?}");
    };
    assert_eq!(field_names, &["reason", "sessionID"]);

    let typeless = json!({"data": {"sessionID": "ses_a"}, "token": secret});
    let out = translator.feed(&typeless);
    let [
        Translated::Event(AdapterEvent::Diagnostic {
            kind: "unparsed_event",
            field_names,
            ..
        }),
    ] = out.as_slice()
    else {
        panic!("{out:?}");
    };
    assert_eq!(field_names, &["data", "token"]);
}

#[test]
fn compaction_frames_open_and_close_a_timeline_episode() {
    let events = capture_events("compaction", Some("overflow"));
    let (mut translator, _) = translator(&events);
    let tail: Vec<Value> = events
        .iter()
        .skip_while(|event| event["type"] != "session.compaction.started")
        .take_while(|event| event["type"] != "session.step.started")
        .cloned()
        .collect();
    let out = adapter_events(feed_all(&mut translator, &tail));
    // Записанное автоматическое сжатие: эпизод авто, цифры CLI не даёт.
    assert!(
        out.iter()
            .any(|e| matches!(e, AdapterEvent::CompactionStarted { manual: false })),
        "{out:?}"
    );
    assert!(
        out.iter().any(|e| matches!(
            e,
            AdapterEvent::CompactionFinished {
                manual: false,
                ok: true,
                pre_tokens: 0,
                post_tokens: 0,
            }
        )),
        "{out:?}"
    );
}

#[test]
fn compaction_failure_closes_the_episode_as_failed() {
    let events = capture_events("compaction", Some("overflow"));
    let session = session_of(&events);
    let (mut translator, _) = translator(&events);
    let failed = json!({"type": "session.compaction.failed", "data": {
        "sessionID": session,
        "reason": "auto",
        "error": {"type": "compaction.unavailable", "message": "Nothing to compact yet"}}});
    let out = adapter_events(translator.feed(&failed));
    assert!(
        out.iter().any(|e| matches!(
            e,
            AdapterEvent::CompactionFinished {
                manual: false,
                ok: false,
                pre_tokens: 0,
                post_tokens: 0,
            }
        )),
        "{out:?}"
    );
}

/// Записи `live/turn_text_flash` и `live/turn_tools_flash` (OpenCode 2.2.6) дают блоки
/// основного агента и расход с совпадающей моделью: вход для расчёта скорости.
fn translated_fixture(
    name: &str,
    session: &str,
    model: &str,
) -> (Vec<Translated>, Vec<ModelUsage>) {
    let frames: Vec<Value> = capture_lines(name, None)
        .into_iter()
        .filter(|line| line["dir"] == "sse")
        .map(|line| line["data"].clone())
        .collect();
    let windows = HashMap::from([(model.to_owned(), 200_000)]);
    let mut translator = Translator::new(session, windows);
    let command = Uuid::now_v7();
    translator.begin_run(Some(command));
    let mut out = Vec::new();
    let mut usage = Vec::new();
    for frame in &frames {
        for item in translator.feed(frame) {
            if let Translated::RunEnded(RunOutcome::Succeeded) = &item
                && let AdapterEvent::RunFinished {
                    usage: finished, ..
                } = translator.finish_run(command, canterlot_worker::adapter::RunEnd::Completed)
            {
                usage = finished;
            }
            out.push(item);
        }
    }
    (out, usage)
}

fn started_blocks(translated: &[Translated]) -> Vec<(String, String, String)> {
    let mut blocks = Vec::new();
    for item in translated {
        match item {
            Translated::Event(AdapterEvent::BlockStarted {
                kind, agent, model, ..
            })
            | Translated::ToolCall {
                event:
                    AdapterEvent::BlockStarted {
                        kind, agent, model, ..
                    },
                ..
            } => blocks.push((format!("{kind:?}"), agent.clone(), model.clone())),
            _ => {}
        }
    }
    blocks
}

#[test]
fn current_text_turn_gives_main_agent_blocks_and_matching_usage() {
    let model = "opencode-go/deepseek-v4.1-flash";
    let (translated, usage) = translated_fixture(
        "live/turn_text_flash",
        "ses_02speedtext00000000000001",
        model,
    );
    assert_eq!(
        started_blocks(&translated),
        [(
            "Text".to_owned(),
            "orchestrator".to_owned(),
            model.to_owned()
        )]
    );
    assert_eq!(usage.len(), 1);
    assert_eq!(usage[0].model, model);
    assert_eq!(usage[0].agent, "orchestrator");
    assert!(usage[0].output_tokens > 0);
}

#[test]
fn current_tool_turn_gives_reasoning_call_result_text_and_matching_usage() {
    let model = "opencode-go/deepseek-v4.1-flash";
    let (translated, usage) = translated_fixture(
        "live/turn_tools_flash",
        "ses_02speedtools000000000001",
        model,
    );
    assert_eq!(
        started_blocks(&translated),
        [
            (
                "Reasoning".to_owned(),
                "orchestrator".to_owned(),
                model.to_owned()
            ),
            (
                "ToolCall".to_owned(),
                "orchestrator".to_owned(),
                model.to_owned()
            ),
            (
                "ToolResult".to_owned(),
                "orchestrator".to_owned(),
                model.to_owned()
            ),
            (
                "Text".to_owned(),
                "orchestrator".to_owned(),
                model.to_owned()
            ),
        ]
    );
    assert_eq!(usage.len(), 1);
    assert_eq!(usage[0].model, model);
    assert_eq!(usage[0].agent, "orchestrator");
    assert!(usage[0].output_tokens > 0);
}

fn run_steps(costs: &[Option<f64>]) -> Vec<ModelUsage> {
    let session = "ses_cost";
    let mut translator = Translator::new(session, HashMap::new());
    let command = Uuid::now_v7();
    translator.begin_run(Some(command));
    for (index, cost) in costs.iter().enumerate() {
        let message = format!("msg_{index}");
        let frame = |kind: &str, extra: Value| {
            let mut data = json!({"sessionID": session, "assistantMessageID": message,
                "agent": "build", "model": {"id": "m", "providerID": "p"}});
            if let (Some(map), Some(extra)) = (data.as_object_mut(), extra.as_object()) {
                map.extend(extra.clone());
            }
            json!({"type": kind, "data": data})
        };
        translator.feed(&frame("session.step.started", json!({})));
        let mut ended =
            json!({"tokens": {"input": 10, "output": 5, "cache": {"read": 0, "write": 0}}});
        if let Some(cost) = cost {
            ended["cost"] = json!(cost);
        }
        translator.feed(&frame("session.step.ended", ended));
    }
    let AdapterEvent::RunFinished { usage, .. } =
        translator.finish_run(command, canterlot_worker::adapter::RunEnd::Completed)
    else {
        panic!("not a run end");
    };
    usage
}

#[test]
fn step_costs_add_up_per_turn() {
    let usage = run_steps(&[Some(0.012), Some(0.0305)]);
    assert_eq!(usage[0].cost_micro_usd, Some(42_500));
}

#[test]
fn free_model_reports_zero_cost_not_unknown() {
    let usage = run_steps(&[Some(0.0), Some(0.0)]);
    assert_eq!(usage[0].cost_micro_usd, Some(0));
}

#[test]
fn steps_without_cost_leave_the_cost_unknown() {
    let usage = run_steps(&[None]);
    assert_eq!(usage[0].cost_micro_usd, None);
    assert!(!usage[0].cost_partial);
}

#[test]
fn mixed_priced_and_unpriced_steps_report_a_known_lower_bound() {
    let usage = run_steps(&[Some(0.012), None, Some(0.0305)]);
    assert_eq!(usage[0].cost_micro_usd, Some(42_500));
    assert!(
        usage[0].cost_partial,
        "the unpriced step makes the sum partial"
    );
}

#[test]
fn fully_priced_steps_are_not_partial() {
    let usage = run_steps(&[Some(0.012), Some(0.0305)]);
    assert!(!usage[0].cost_partial);
    let free = run_steps(&[Some(0.0), None]);
    assert_eq!(free[0].cost_micro_usd, Some(0));
    assert!(
        free[0].cost_partial,
        "a free step next to an unpriced one is still partial"
    );
}

// Происхождение основного ответа: одинаковый текст доказывается точной корневой
// сессией и настоящей текстовой частью, а не тем, что lane_of по умолчанию главный.

fn text_flags(events: &[AdapterEvent]) -> Vec<bool> {
    events
        .iter()
        .filter_map(|event| match event {
            AdapterEvent::BlockStarted {
                kind: BlockKind::Text,
                main_assistant_text,
                ..
            } => Some(*main_assistant_text),
            _ => None,
        })
        .collect()
}

#[test]
fn live_root_text_is_proven_main_assistant_text() {
    let events = stream("start_stream");
    let (mut translator, _) = translator(&events);
    let out = adapter_events(feed_all(&mut translator, &events));
    let flags = text_flags(&out);
    assert!(!flags.is_empty(), "{out:?}");
    assert!(flags.iter().all(|flag| *flag), "{out:?}");
}

#[test]
fn final_only_and_replayed_root_text_is_proven() {
    let mut translator = Translator::new("ses_root", HashMap::new());
    translator.begin_run(Some(Uuid::now_v7()));
    let out = flat_events(
        translator.feed(&json!({"type": "session.text.ended", "data": {
        "sessionID": "ses_root", "assistantMessageID": "msg_1", "ordinal": 0,
        "text": "Same answer."}})),
    );
    assert_eq!(text_flags(&out), [true], "{out:?}");

    let message = json!({
        "id": "msg_2", "type": "assistant",
        "time": {"created": 1, "firstToken": 2, "streamed": 3, "completed": 4},
        "content": [{"type": "text", "text": "Same answer."}],
    });
    let out = flat_events(translator.replay(std::slice::from_ref(&message), false, true));
    assert_eq!(text_flags(&out), [true], "{out:?}");
    let again = flat_events(translator.replay(std::slice::from_ref(&message), false, true));
    assert!(text_flags(&again).is_empty(), "{again:?}");
}

#[test]
fn child_text_named_main_is_not_proven() {
    let mut translator = Translator::new("ses_root", HashMap::new());
    translator.begin_run(Some(Uuid::now_v7()));
    translator.feed(&json!({"type": "session.created", "data": {
        "sessionID": "ses_child", "parentID": "ses_root", "agent": "main"}}));
    let out = flat_events(
        translator.feed(&json!({"type": "session.text.ended", "data": {
        "sessionID": "ses_child", "assistantMessageID": "msg_1", "ordinal": 0,
        "text": "Same answer."}})),
    );
    assert_eq!(text_flags(&out), [false], "{out:?}");
    assert!(out.iter().any(|event| matches!(
        event,
        AdapterEvent::BlockStarted { parent: None, agent, .. } if agent != "orchestrator"
    )));
}

#[test]
fn text_without_the_root_session_is_not_proven() {
    let mut translator = Translator::new("ses_root", HashMap::new());
    translator.begin_run(Some(Uuid::now_v7()));
    // Чужой сессии переводчик не отдаёт вовсе.
    let stranger = flat_events(
        translator.feed(&json!({"type": "session.text.ended", "data": {
        "sessionID": "ses_unknown", "assistantMessageID": "msg_1", "ordinal": 0,
        "text": "Same answer."}})),
    );
    assert!(text_flags(&stranger).is_empty(), "{stranger:?}");
    // Пропавший sessionID не доказывается умолчанием lane_of.
    let missing = flat_events(
        translator.feed(&json!({"type": "session.text.ended", "data": {
        "assistantMessageID": "msg_2", "ordinal": 0, "text": "Same answer."}})),
    );
    assert_eq!(text_flags(&missing), [false], "{missing:?}");
}

#[test]
fn reasoning_tool_synthetic_and_input_echo_are_not_proven_main_text() {
    let mut translator = Translator::new("ses_root", HashMap::new());
    translator.begin_run(Some(Uuid::now_v7()));
    let mut out = flat_events(translator.feed(
        &json!({"type": "session.reasoning.ended", "data": {
        "sessionID": "ses_root", "assistantMessageID": "msg_1", "ordinal": 0,
        "text": "Same answer."}}),
    ));
    out.extend(flat_events(translator.feed(
        &json!({"type": "session.tool.input.started", "data": {
        "sessionID": "ses_root", "assistantMessageID": "msg_2", "id": "call_1",
        "name": "read", "input": {}}}),
    )));
    out.extend(flat_events(translator.feed(
        &json!({"type": "session.tool.called", "data": {
        "sessionID": "ses_root", "assistantMessageID": "msg_2", "id": "call_1",
        "name": "read", "input": {"path": "README.md"}}}),
    )));
    out.extend(flat_events(
        translator.feed(&json!({"type": "session.synthetic", "data": {
        "sessionID": "ses_root", "text": "Same answer."}})),
    ));
    out.extend(flat_events(translator.feed(
        &json!({"type": "session.inbox.enqueued", "data": {
        "inboxID": "msg_in", "sessionID": "ses_root",
        "item": {"type": "user", "payload": {"text": "Same answer."}}}}),
    )));
    out.extend(flat_events(translator.feed(
        &json!({"type": "session.compaction.ended", "data": {
        "sessionID": "ses_root", "reason": "auto", "summary": "Same answer.",
        "tokens": {"input": 1, "output": 1, "reasoning": 0,
            "cache": {"read": 0, "write": 0}}}}),
    )));
    assert!(text_flags(&out).iter().all(|flag| !flag), "{out:?}");
    assert!(
        out.iter().any(|event| matches!(
            event,
            AdapterEvent::BlockStarted {
                kind: BlockKind::Reasoning,
                ..
            }
        )),
        "{out:?}"
    );
    assert!(
        out.iter().any(|event| matches!(
            event,
            AdapterEvent::BlockStarted {
                kind: BlockKind::ToolCall,
                ..
            }
        )),
        "{out:?}"
    );
}

#[test]
fn ended_before_started_still_proves_the_root_text_once() {
    let mut translator = Translator::new("ses_root", HashMap::new());
    translator.begin_run(Some(Uuid::now_v7()));
    let mut out = flat_events(
        translator.feed(&json!({"type": "session.text.ended", "data": {
        "sessionID": "ses_root", "assistantMessageID": "msg_1", "ordinal": 0,
        "text": "Same answer."}})),
    );
    out.extend(flat_events(
        translator.feed(&json!({"type": "session.text.started", "data": {
        "sessionID": "ses_root", "assistantMessageID": "msg_1", "ordinal": 0}})),
    ));
    assert_eq!(text_flags(&out), [true], "{out:?}");
}

// Регрессии границ доверия: происхождение текста задаёт сессия, и совпавшие
// идентификатор и номер части из чужой сессии не меняют доказанный корневой блок.

#[test]
fn child_with_same_message_and_ordinal_cannot_edit_proven_root_text() {
    let mut translator = Translator::new("ses_root", HashMap::new());
    translator.begin_run(Some(Uuid::now_v7()));
    let mut out = flat_events(
        translator.feed(&json!({"type": "session.text.started", "data": {
        "sessionID": "ses_root", "assistantMessageID": "msg_1", "ordinal": 0}})),
    );
    translator.feed(&json!({"type": "session.created", "data": {
        "sessionID": "ses_child", "parentID": "ses_root", "agent": "main"}}));
    out.extend(flat_events(translator.feed(
        &json!({"type": "session.text.delta", "data": {
        "sessionID": "ses_child", "assistantMessageID": "msg_1", "ordinal": 0,
        "delta": "Child"}}),
    )));
    out.extend(flat_events(translator.feed(
        &json!({"type": "session.text.ended", "data": {
        "sessionID": "ses_child", "assistantMessageID": "msg_1", "ordinal": 0,
        "text": "Child"}}),
    )));
    out.extend(flat_events(translator.feed(
        &json!({"type": "session.text.ended", "data": {
        "sessionID": "ses_root", "assistantMessageID": "msg_1", "ordinal": 0,
        "text": "Main answer."}}),
    )));
    let flags = text_flags(&out);
    assert_eq!(flags, [true], "{out:?}");
    let block = out
        .iter()
        .find_map(|event| match event {
            AdapterEvent::BlockStarted {
                block_id,
                kind: BlockKind::Text,
                ..
            } => Some(*block_id),
            _ => None,
        })
        .expect("root text block");
    assert!(
        !out.iter().any(|event| matches!(
            event,
            AdapterEvent::BlockDelta { block_id, append }
                if *block_id == block && append == "Child"
        )),
        "{out:?}"
    );
    assert_eq!(finals_of(&out, block), ["Main answer."], "{out:?}");
}

#[test]
fn replay_respects_an_explicit_foreign_session_identity() {
    let mut translator = Translator::new("ses_root", HashMap::new());
    let message = json!({
        "id": "msg_1", "sessionID": "ses_child", "type": "assistant",
        "time": {"created": 1, "streamed": 2, "completed": 3},
        "content": [{"type": "text", "text": "Same answer."}],
    });
    let out = flat_events(translator.replay(std::slice::from_ref(&message), false, true));
    assert_eq!(text_flags(&out), [false], "{out:?}");

    let mut translator = Translator::new("ses_root", HashMap::new());
    let message = json!({
        "id": "msg_2", "type": "assistant",
        "time": {"created": 1, "streamed": 2, "completed": 3},
        "content": [{"type": "text", "text": "Same answer.", "sessionID": "ses_child"}],
    });
    let out = flat_events(translator.replay(std::slice::from_ref(&message), false, true));
    assert_eq!(text_flags(&out), [false], "{out:?}");
}

#[test]
fn replay_conflicting_or_malformed_identity_stays_unproven() {
    let message = |outer: Value, part_session: Value| {
        let mut part = json!({"type": "text", "text": "Same answer."});
        if !part_session.is_null() {
            part["sessionID"] = part_session;
        }
        let mut message = json!({
            "id": "msg_1", "type": "assistant",
            "time": {"created": 1, "streamed": 2, "completed": 3},
            "content": [part],
        });
        if !outer.is_null() {
            message["sessionID"] = outer;
        }
        message
    };

    for (outer, part) in [
        (json!("ses_child"), json!("ses_root")),
        (json!("ses_root"), json!("ses_child")),
        (json!(42), json!(null)),
        (json!("ses_root"), json!(42)),
    ] {
        let mut translator = Translator::new("ses_root", HashMap::new());
        let out = flat_events(translator.replay(
            std::slice::from_ref(&message(outer, part)),
            false,
            true,
        ));
        assert_eq!(text_flags(&out), [false], "{out:?}");
    }
}
