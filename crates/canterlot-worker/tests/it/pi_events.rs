#![forbid(unsafe_code)]

//! Переводчик Pi по записанным кадрам этапа 0: блоки ленты, карточки вызовов,
//! расход, конец хода и диагностика. Только герметичные данные `docs/stage0/evidence/pi`.

use canterlot_worker::adapter::{
    AdapterEvent, BlockKind, Phase, RunEnd,
    pi::events::{RunMode, Translator, fixture_frames},
};
use serde_json::{Value, json};
use std::collections::BTreeSet;
use uuid::Uuid;

fn translate_frames(frames: Vec<Value>) -> Vec<AdapterEvent> {
    let command = Uuid::now_v7();
    let mut translator = Translator::new("/srv/pi-test/sessions/one.jsonl", Uuid::nil(), "mock/m");
    translator.begin_run(command);
    let mut events = Vec::new();
    for frame in frames {
        events.extend(translator.on_frame(&frame));
    }
    events
}

fn translated(name: &str) -> Vec<AdapterEvent> {
    translate_frames(fixture_frames(name))
}

fn blocks(events: &[AdapterEvent]) -> Vec<(Uuid, BlockKind)> {
    events
        .iter()
        .filter_map(|event| match event {
            AdapterEvent::BlockStarted { block_id, kind, .. } => Some((*block_id, kind.clone())),
            _ => None,
        })
        .collect()
}

fn finals(events: &[AdapterEvent]) -> Vec<(Uuid, String)> {
    events
        .iter()
        .filter_map(|event| match event {
            AdapterEvent::BlockFinal { block_id, text, .. } => Some((*block_id, text.clone())),
            _ => None,
        })
        .collect()
}

fn run_end(events: &[AdapterEvent]) -> (RunEnd, Vec<canterlot_worker::adapter::ModelUsage>) {
    events
        .iter()
        .find_map(|event| match event {
            AdapterEvent::RunFinished { end, usage, .. } => Some((*end, usage.clone())),
            _ => None,
        })
        .expect("run finished")
}

fn last_phase(events: &[AdapterEvent]) -> (Phase, Option<String>) {
    events
        .iter()
        .rev()
        .find_map(|event| match event {
            AdapterEvent::Phase {
                phase, tool_name, ..
            } => Some((phase.clone(), tool_name.clone())),
            _ => None,
        })
        .expect("phase event")
}

fn turn_with_reasoning() -> Vec<Value> {
    let mut frames = fixture_frames("turn");
    let at = frames
        .iter()
        .position(|frame| {
            frame.get("type").and_then(Value::as_str) == Some("message_update")
                && frame
                    .pointer("/assistantMessageEvent/type")
                    .and_then(Value::as_str)
                    == Some("text_start")
        })
        .expect("text_start");
    let reasoning = [
        json!({"type":"message_update","assistantMessageEvent":{"type":"thinking_start","contentIndex":1}}),
        json!({"type":"message_update","assistantMessageEvent":{"type":"thinking_delta","contentIndex":1,"delta":"Reasoning from stub."}}),
        json!({"type":"message_update","assistantMessageEvent":{"type":"thinking_end","contentIndex":1,"content":"Reasoning from stub."}}),
    ];
    for (offset, frame) in reasoning.into_iter().enumerate() {
        frames.insert(at + offset, frame);
    }
    for frame in frames.iter_mut() {
        if frame.get("type").and_then(Value::as_str) == Some("message_end")
            && frame.pointer("/message/role").and_then(Value::as_str) == Some("assistant")
            && let Some(content) = frame
                .pointer_mut("/message/content")
                .and_then(Value::as_array_mut)
        {
            content.push(json!({"type":"thinking","thinking":"Reasoning from stub."}));
        }
    }
    frames
}

#[test]
fn block_ids_are_stable_for_one_process_and_differ_between_processes() {
    let ids = |process: Uuid| {
        let mut translator = Translator::new("/srv/pi-test/sessions/one.jsonl", process, "mock/m");
        translator.begin_run(Uuid::now_v7());
        let events: Vec<AdapterEvent> = fixture_frames("tool_call")
            .iter()
            .flat_map(|frame| translator.on_frame(frame))
            .collect();
        blocks(&events)
            .into_iter()
            .map(|(id, _)| id)
            .collect::<Vec<_>>()
    };
    let (one, two) = (Uuid::from_u128(1), Uuid::from_u128(2));
    let first = ids(one);
    assert!(!first.is_empty());
    assert_eq!(
        first.len(),
        first.iter().collect::<BTreeSet<_>>().len(),
        "ids inside a process are unique"
    );
    assert_eq!(first, ids(one));
    let second = ids(two);
    assert_eq!(second.len(), first.len());
    assert!(second.iter().all(|id| !first.contains(id)));
}

#[test]
fn turn_fixture_yields_text_reasoning_and_run_finished_completed() {
    let events = translate_frames(turn_with_reasoning());
    let kinds: Vec<BlockKind> = blocks(&events).into_iter().map(|(_, kind)| kind).collect();
    assert!(kinds.contains(&BlockKind::Text));
    assert!(kinds.contains(&BlockKind::Reasoning));
    assert!(
        finals(&events)
            .iter()
            .any(|(_, text)| text == "Hello from stub.")
    );
    assert!(
        finals(&events)
            .iter()
            .any(|(_, text)| text == "Reasoning from stub.")
    );
    let (end, usage) = run_end(&events);
    assert_eq!(end, RunEnd::Completed);
    assert_eq!(usage.len(), 1);
    assert_eq!(usage[0].model, "mock/m");
    assert_eq!(usage[0].input_tokens, 70);
    assert_eq!(usage[0].output_tokens, 20);
    assert_eq!(usage[0].cache_read_tokens, 30);
    assert_eq!(usage[0].cost_micro_usd, Some(0));

    // Повторный проигрыш даёт те же идентификаторы блоков.
    let first: BTreeSet<Uuid> = blocks(&events).into_iter().map(|(id, _)| id).collect();
    let again: BTreeSet<Uuid> = blocks(&translate_frames(turn_with_reasoning()))
        .into_iter()
        .map(|(id, _)| id)
        .collect();
    // Тот же переводчик на том же файле: состояние сброшено началом хода.
    assert!(!first.is_empty());
    assert_eq!(first, again);
}

#[test]
fn tool_fixture_releases_card_at_execution_start_as_cli_policy() {
    let command = Uuid::now_v7();
    let mut translator = Translator::new("/srv/pi-test/sessions/one.jsonl", Uuid::nil(), "mock/m");
    translator.begin_run(command);
    let mut events = Vec::new();
    let mut card_at_start = false;
    for frame in fixture_frames("tool_call") {
        let before = events.len();
        events.extend(translator.on_frame(&frame));
        if frame.get("type").and_then(Value::as_str) == Some("tool_execution_start") {
            card_at_start = events[before..].iter().any(|event| match event {
                AdapterEvent::BlockStarted {
                    kind: BlockKind::ToolCall,
                    approved_by,
                    ..
                } => approved_by.as_deref() == Some("cli_policy"),
                _ => false,
            });
        }
    }
    assert!(card_at_start, "card is released at tool_execution_start");
    assert!(finals(&events).iter().any(|(_, text)| text == "TOOL_OK"));
    let (end, _) = run_end(&events);
    assert_eq!(end, RunEnd::Completed);
}

#[test]
fn final_message_wins_over_deltas_with_diagnostic() {
    let mut frames = fixture_frames("turn");
    for frame in frames.iter_mut() {
        if frame.get("type").and_then(Value::as_str) == Some("message_end")
            && frame.pointer("/message/role").and_then(Value::as_str) == Some("assistant")
        {
            frame["message"]["content"] = json!([{"type":"text","text":"Final wins."}]);
        }
    }
    let command = Uuid::now_v7();
    let mut translator = Translator::new("/srv/pi-test/sessions/one.jsonl", Uuid::nil(), "mock/m");
    translator.begin_run(command);
    let mut events = Vec::new();
    for frame in frames {
        events.extend(translator.on_frame(&frame));
    }
    assert!(
        finals(&events)
            .iter()
            .any(|(_, text)| text == "Final wins."),
        "final message text wins"
    );
    assert!(events.iter().any(|event| matches!(
        event,
        AdapterEvent::Diagnostic {
            kind: "final_mismatch",
            ..
        }
    )));
}

#[test]
fn abort_fixture_ends_interrupted() {
    let events = translated("abort");
    let (end, _) = run_end(&events);
    assert_eq!(end, RunEnd::Interrupted);
}

#[test]
fn auto_retry_maps_to_retry_and_extension_error_to_diagnostic() {
    let command = Uuid::now_v7();
    let mut translator = Translator::new("/srv/pi-test/sessions/one.jsonl", Uuid::nil(), "mock/m");
    translator.begin_run(command);
    let retry = translator.on_frame(&json!({
        "type": "auto_retry_start",
        "attempt": 2,
        "maxAttempts": 5,
        "delayMs": 8000,
        "errorMessage": "rate_limit",
    }));
    assert!(matches!(
        retry.as_slice(),
        [AdapterEvent::Retry { info }]
            if info.attempt == 2 && info.max_retries == 5 && info.delay_ms == 8000
                && info.category == "rate_limit"
    ));
    let error = translator.on_frame(&json!({
        "type": "extension_error",
        "extensionPath": "/srv/pi-test/agent/extensions/lab.js",
        "event": "tool_call",
        "error": "boom",
    }));
    assert!(matches!(
        error.as_slice(),
        [AdapterEvent::Diagnostic {
            kind: "extension_error",
            ..
        }]
    ));
}

#[test]
fn every_permission_mode_parses_and_gated_modes_hold_cards() {
    for mode in ["owner", "ask", "bypass", "read_only"] {
        assert!(RunMode::parse(mode).is_some(), "{mode}");
    }
    assert!(RunMode::parse("plan").is_none());
    assert!(!RunMode::Owner.is_gated() && !RunMode::Bypass.is_gated());
    assert!(RunMode::Ask.is_gated() && RunMode::ReadOnly.is_gated());
    assert!(RunMode::Ask.tightens_to(RunMode::ReadOnly));
    assert!(RunMode::Bypass.tightens_to(RunMode::Ask));
    assert!(!RunMode::Ask.tightens_to(RunMode::Bypass));
}

fn call_start(id: &str) -> Value {
    json!({
        "type": "tool_execution_start",
        "toolCallId": id,
        "toolName": "bash",
        "args": {"command": "printf hi"},
    })
}

fn call_end(id: &str, executed: bool) -> Value {
    let mut frame = json!({
        "type": "tool_execution_end",
        "toolCallId": id,
        "toolName": "bash",
        "result": {"content": []},
        "isError": !executed,
    });
    if executed {
        frame["durationMs"] = json!(1);
    }
    frame
}

fn gated_translator() -> Translator {
    let mut translator = Translator::new("/srv/pi-test/sessions/one.jsonl", Uuid::nil(), "mock/m");
    translator.set_mode(RunMode::Ask);
    translator.begin_run(Uuid::now_v7());
    translator
}

fn user_message(text: &str) -> Value {
    json!({
        "type": "message_start",
        "message": {"role": "user", "content": [{"type": "text", "text": text}]},
    })
}

fn accepted(events: &[AdapterEvent]) -> Vec<Uuid> {
    events
        .iter()
        .filter_map(|event| match event {
            AdapterEvent::InputAccepted { command_id } => Some(*command_id),
            _ => None,
        })
        .collect()
}

#[test]
fn steered_user_messages_prove_queued_steers_in_order() {
    let mut translator = Translator::new("/srv/pi-test/sessions/one.jsonl", Uuid::nil(), "mock/m");
    translator.begin_run(Uuid::now_v7());
    let first = Uuid::now_v7();
    let second = Uuid::now_v7();
    translator.steer_queued(first, "First");
    translator.steer_queued(second, "Second");

    // Собственное сообщение хода доказательством не считается и очередь не трогает.
    assert!(accepted(&translator.on_frame(&user_message("Prompt"))).is_empty());
    assert_eq!(
        accepted(&translator.on_frame(&user_message("First"))),
        vec![first]
    );
    assert_eq!(
        accepted(&translator.on_frame(&user_message("Second"))),
        vec![second]
    );
}

#[test]
fn steered_text_mismatch_reports_a_diagnostic_and_proves_nothing() {
    let mut translator = Translator::new("/srv/pi-test/sessions/one.jsonl", Uuid::nil(), "mock/m");
    translator.begin_run(Uuid::now_v7());
    let command = Uuid::now_v7();
    translator.steer_queued(command, "Expected");
    translator.on_frame(&user_message("Prompt"));

    let events = translator.on_frame(&user_message("Other"));
    assert!(accepted(&events).is_empty());
    assert!(events.iter().any(|event| matches!(
        event,
        AdapterEvent::Diagnostic {
            kind: "steer_proof_mismatch",
            ..
        }
    )));
    // Очередь не сдвинулась: следующее совпадение всё ещё доказывает именно её.
    assert_eq!(
        accepted(&translator.on_frame(&user_message("Expected"))),
        vec![command]
    );
}

#[test]
fn cleared_queue_drops_matching_steers_without_proof() {
    let mut translator = Translator::new("/srv/pi-test/sessions/one.jsonl", Uuid::nil(), "mock/m");
    translator.begin_run(Uuid::now_v7());
    let command = Uuid::now_v7();
    translator.steer_queued(command, "Queued");
    assert_eq!(translator.steer_cleared(&["Queued".to_owned()]), 1);
    translator.on_frame(&user_message("Prompt"));
    assert!(accepted(&translator.on_frame(&user_message("Queued"))).is_empty());
}

#[test]
fn compaction_fixture_yields_started_and_finished_manual() {
    let frames = fixture_frames("compaction");
    let start = frames
        .iter()
        .position(|frame| frame["type"] == "compaction_start")
        .expect("compaction_start");
    let end = frames
        .iter()
        .position(|frame| frame["type"] == "compaction_end")
        .expect("compaction_end");
    let events = translate_frames(frames[start..=end].to_vec());
    assert!(matches!(
        events.as_slice(),
        [
            AdapterEvent::Phase {
                phase: canterlot_worker::adapter::Phase::ContextMaintenance,
                ..
            },
            AdapterEvent::CompactionStarted { manual: true },
            AdapterEvent::Phase {
                phase: canterlot_worker::adapter::Phase::Generating,
                ..
            },
            AdapterEvent::CompactionFinished {
                manual: true,
                ok: true,
                pre_tokens: 120,
                ..
            },
        ]
    ));
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, AdapterEvent::RunFinished { .. }))
    );
}

#[test]
fn compaction_without_a_result_is_not_ok() {
    let mut translator = Translator::new("/srv/pi-test/sessions/one.jsonl", Uuid::nil(), "mock/m");
    translator.begin_run(Uuid::now_v7());
    let events = translator.on_frame(&json!({
        "type": "compaction_end",
        "reason": "threshold",
        "aborted": false,
        "willRetry": false,
        "errorMessage": "summarization failed",
    }));
    assert!(events.iter().any(|event| matches!(
        event,
        AdapterEvent::CompactionFinished {
            manual: false,
            ok: false,
            ..
        }
    )));
}

#[test]
fn assistant_image_content_becomes_media() {
    let mut translator = Translator::new("/srv/pi-test/sessions/one.jsonl", Uuid::nil(), "mock/m");
    translator.begin_run(Uuid::now_v7());
    translator.on_frame(&json!({
        "type": "message_start",
        "message": {"role": "assistant", "content": []},
    }));
    let events = translator.on_frame(&json!({
        "type": "message_end",
        "message": {
            "role": "assistant",
            "content": [{"type": "image", "data": "aW1hZ2U="}],
            "stopReason": "stop",
        },
    }));
    assert!(matches!(
        events
            .iter()
            .find(|event| matches!(event, AdapterEvent::Media { .. })),
        Some(AdapterEvent::Media {
            source: canterlot_worker::adapter::MediaSource::Base64(data),
            ..
        }) if data == "aW1hZ2U="
    ));
}

#[test]
fn a_blocked_end_does_not_consume_the_notice_of_a_later_call_with_the_same_id() {
    let mut translator = gated_translator();
    translator.on_frame(&call_start("call_1"));
    translator.on_frame(&call_end("call_1", false));
    assert_eq!(translator.take_protocol_violation(), None);

    translator.on_frame(&call_start("call_1"));
    translator.on_frame(&call_end("call_1", true));
    assert_eq!(
        translator.take_protocol_violation(),
        Some("gate_notice_missing")
    );
}

#[test]
fn a_second_active_call_with_the_same_id_is_a_violation() {
    let mut translator = gated_translator();
    translator.on_frame(&call_start("call_1"));
    translator.on_frame(&call_start("call_1"));
    assert_eq!(
        translator.take_protocol_violation(),
        Some("tool_call_id_reused")
    );
}

#[test]
fn the_recorded_429_ends_the_run_with_a_limit() {
    let events = translated("provider_limit");
    let (end, _) = run_end(&events);
    assert_eq!(end, RunEnd::Failed);
    assert!(events.iter().any(|event| matches!(
        event,
        AdapterEvent::Limit(canterlot_worker::adapter::LimitFact::Reached {
            window: canterlot_worker::adapter::LimitWindow::FiveHour,
            resets_at_ms: None,
        })
    )));
}

#[test]
fn the_recorded_overflow_ends_the_run_with_context_exhausted() {
    let events = translated("provider_context");
    let (end, _) = run_end(&events);
    assert_eq!(end, RunEnd::Failed);
    assert!(
        events
            .iter()
            .any(|event| matches!(event, AdapterEvent::ContextExhausted))
    );
}

/// Блок вызова инструмента так, как его увидят хаб и лента.
#[derive(Debug)]
struct Call {
    block: Uuid,
    parent: Option<Uuid>,
    name: String,
    args: Value,
    summary: String,
    result_text: String,
    result_summary: String,
}

/// Вызовы в порядке начала вместе с их результатами; результат — ребёнок вызова.
fn tool_calls(events: &[AdapterEvent]) -> Vec<Call> {
    let final_of = |id: Uuid| {
        events.iter().find_map(|event| match event {
            AdapterEvent::BlockFinal {
                block_id,
                text,
                summary,
            } if *block_id == id => Some((text.clone(), summary.clone().unwrap_or_default())),
            _ => None,
        })
    };
    events
        .iter()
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
        .map(|(block, parent, name)| {
            let result = events
                .iter()
                .find_map(|event| match event {
                    AdapterEvent::BlockStarted {
                        block_id,
                        kind: BlockKind::ToolResult,
                        parent: Some(parent),
                        ..
                    } if *parent == block => Some(*block_id),
                    _ => None,
                })
                .expect("result block");
            let (text, summary) = final_of(block).expect("call final");
            let (result_text, result_summary) = final_of(result).expect("result final");
            Call {
                block,
                parent,
                name,
                args: serde_json::from_str(&text).expect("call args"),
                summary,
                result_text,
                result_summary,
            }
        })
        .collect()
}

#[test]
fn codemode_nested_calls_become_tool_blocks_of_their_own_under_the_script() {
    let events = translated("codemode_nested");
    let calls = tool_calls(&events);
    let names: Vec<&str> = calls.iter().map(|call| call.name.as_str()).collect();
    assert_eq!(
        names,
        ["codemode", "mcp__canterlot__memory_update", "bash", "read"]
    );

    let script = &calls[0];
    assert_eq!(script.parent, None);
    assert!(
        script.args["code"]
            .as_str()
            .is_some_and(|code| code.contains("tools.mcp__canterlot__memory_update"))
    );
    assert_eq!(script.summary, "codemode, completed");
    assert!(script.result_text.contains("NESTED_OK"));
    for nested in &calls[1..] {
        assert_eq!(nested.parent, Some(script.block), "{}", nested.name);
    }

    let memory = &calls[1];
    assert_eq!(
        memory.args,
        json!({"id": "00000000-0000-0000-0000-000000000000", "body": "Updated by script"})
    );
    assert_eq!(memory.summary, "mcp__canterlot__memory_update, completed");
    assert_eq!(memory.result_summary, "completed");
    assert!(memory.result_text.contains("\"version\": 2"));

    // Тот же вид, что у прямого вызова bash: аргументы, вывод и код выхода.
    let shell = &calls[2];
    assert_eq!(shell.args, json!({"command": "printf NESTED_OK"}));
    assert_eq!(shell.summary, "bash, exit 0");
    assert_eq!(shell.result_summary, "exit 0");
    assert_eq!(shell.result_text, "NESTED_OK");
}

#[test]
fn a_nested_codemode_call_leaves_the_script_running_in_the_header() {
    let frames = fixture_frames("codemode_nested");
    let first_nested_end = frames
        .iter()
        .position(|frame| {
            frame.get("type").and_then(Value::as_str) == Some("tool_execution_end")
                && frame
                    .get("parentToolCallId")
                    .and_then(Value::as_str)
                    .is_some()
        })
        .expect("nested tool end");
    // Первый вложенный вызов закрылся, скрипт codemode ещё исполняется.
    let during = translate_frames(frames[..=first_nested_end].to_vec());
    assert!(
        matches!(
            last_phase(&during),
            (Phase::RunningTool, Some(name)) if name == "codemode"
        ),
        "{:?}",
        last_phase(&during)
    );

    // Скрипт закрылся: снова генерация.
    assert!(matches!(
        last_phase(&translated("codemode_nested")),
        (Phase::Generating, None)
    ));
}

#[test]
fn a_single_tool_call_returns_to_generating_when_it_ends() {
    assert!(matches!(
        last_phase(&translated("tool_call")),
        (Phase::Generating, None)
    ));
}

#[test]
fn a_failed_nested_codemode_call_is_shown_as_failed() {
    let events = translated("codemode_nested");
    let calls = tool_calls(&events);
    let read = &calls[3];
    assert_eq!(read.args, json!({"path": "missing.txt"}));
    assert_eq!(read.summary, "read, failed");
    assert_eq!(read.result_summary, "error");
    assert!(read.result_text.contains("ENOENT"));
    // Сам скрипт ошибку перехватил и завершился.
    assert_eq!(calls[0].summary, "codemode, completed");
}
