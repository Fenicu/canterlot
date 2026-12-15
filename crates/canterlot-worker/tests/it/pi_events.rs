#![forbid(unsafe_code)]

//! Переводчик Pi по записанным кадрам этапа 0: блоки ленты, карточки вызовов,
//! расход, конец хода и диагностика. Только герметичные данные `docs/stage0/evidence/pi`.

use canterlot_worker::adapter::{
    AdapterEvent, BlockKind, Phase, RunEnd, TodoItem, TodoStatus,
    pi::{
        events::{RunMode, Translator, fixture_frames},
        gate::{GateDecision, GateNotice, TodoNotice},
    },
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
fn compaction_end_requires_a_valid_result_and_explicit_success() {
    let mut translator = Translator::new("/srv/pi-test/sessions/one.jsonl", Uuid::nil(), "mock/m");
    translator.begin_run(Uuid::now_v7());
    for malformed in [
        json!({}),
        json!("not an object"),
        json!({"summary": "s", "tokensBefore": 10}),
        json!({"summary": "s", "firstKeptEntryId": "entry", "tokensBefore": "10"}),
    ] {
        let events = translator.on_frame(&json!({
            "type": "compaction_end",
            "reason": "manual",
            "result": malformed,
            "aborted": false,
            "willRetry": false,
        }));
        assert!(
            events.iter().any(|event| matches!(
                event,
                AdapterEvent::CompactionFinished {
                    manual: true,
                    ok: false,
                    ..
                }
            )),
            "{malformed}: {events:?}"
        );
    }
    let events = translator.on_frame(&json!({
        "type": "compaction_end",
        "reason": "manual",
        "result": {"summary": "s", "firstKeptEntryId": "entry", "tokensBefore": 10},
        "willRetry": false,
    }));
    assert!(events.iter().any(|event| matches!(
        event,
        AdapterEvent::CompactionFinished {
            manual: true,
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

/// Блоки, начатые за события, вместе с родителем: порядок как в ленте.
fn started(events: &[AdapterEvent]) -> Vec<(Uuid, BlockKind, Option<Uuid>)> {
    events
        .iter()
        .filter_map(|event| match event {
            AdapterEvent::BlockStarted {
                block_id,
                kind,
                parent,
                ..
            } => Some((*block_id, kind.clone(), *parent)),
            _ => None,
        })
        .collect()
}

/// Один и тот же записанный ход дважды: id вызовов повторяются и между ходами,
/// и между сообщениями ассистента одного хода.
fn replayed_twice(name: &str, new_run: bool) -> Vec<AdapterEvent> {
    let mut translator = Translator::new("/srv/pi-test/sessions/one.jsonl", Uuid::nil(), "mock/m");
    translator.begin_run(Uuid::now_v7());
    let mut events = Vec::new();
    for pass in 0..2 {
        if pass == 1 && new_run {
            translator.begin_run(Uuid::now_v7());
        }
        for frame in fixture_frames(name) {
            if !new_run && frame.get("type").and_then(Value::as_str) == Some("agent_settled") {
                continue;
            }
            events.extend(translator.on_frame(&frame));
        }
    }
    events
}

#[test]
fn a_repeated_call_id_never_repeats_tool_block_ids() {
    // `codemode_nested`: вложенные вызовы идут без `toolcall_start`, их id Pi
    // строит из id родителя и повторяет вместе с ним.
    for name in ["tool_call", "codemode_nested"] {
        for new_run in [true, false] {
            let events = replayed_twice(name, new_run);
            let blocks = started(&events);
            let unique: BTreeSet<Uuid> = blocks.iter().map(|(id, ..)| *id).collect();
            assert_eq!(unique.len(), blocks.len(), "{name}, new_run={new_run}");
            // Результат висит под своим вызовом, и каждый начатый блок закрыт раз.
            let calls: BTreeSet<Uuid> = blocks
                .iter()
                .filter(|(_, kind, _)| *kind == BlockKind::ToolCall)
                .map(|(id, ..)| *id)
                .collect();
            let parents: BTreeSet<Uuid> = blocks
                .iter()
                .filter(|(_, kind, _)| *kind == BlockKind::ToolResult)
                .filter_map(|(_, _, parent)| *parent)
                .collect();
            assert_eq!(calls, parents, "{name}, new_run={new_run}");
            let finals = finals(&events);
            for (id, ..) in &blocks {
                assert_eq!(
                    finals.iter().filter(|(done, _)| done == id).count(),
                    1,
                    "{name}, new_run={new_run}, block {id}"
                );
            }
        }
    }
}

/// Сообщение с вызовом оборвалось ошибкой, вызов не исполнялся, а повтор
/// провайдера прислал тот же id: уведомление и запуск относятся к новому вызову.
#[test]
fn a_call_id_repeated_after_an_unexecuted_call_releases_the_new_card() {
    let mut translator = gated_translator();
    let message = |stop: &str| {
        [
            json!({"type":"message_start","message":{"role":"assistant"}}),
            json!({"type":"message_update","assistantMessageEvent":{"type":"toolcall_start","contentIndex":0,"id":"call_1","toolName":"bash"}}),
            json!({"type":"message_end","message":{"role":"assistant","content":[{"type":"toolCall","id":"call_1","name":"bash","arguments":{}}],"stopReason":stop}}),
        ]
    };
    let mut events = Vec::new();
    for frame in message("error").into_iter().chain(message("toolUse")) {
        events.extend(translator.on_frame(&frame));
    }
    events.extend(translator.on_frame(&call_start("call_1")));
    events.extend(translator.on_gate_notice(&GateNotice {
        tool_call_id: "call_1".into(),
        parent_tool_call_id: None,
        tool_name: "bash".into(),
        input: json!({}),
        decision: GateDecision::Free,
        generation: 1,
        runtime: String::new(),
        mode: RunMode::Ask,
        dialog_id: None,
    }));
    let calls: Vec<Uuid> = started(&events)
        .into_iter()
        .filter(|(_, kind, _)| *kind == BlockKind::ToolCall)
        .map(|(id, ..)| id)
        .collect();
    assert_eq!(calls.len(), 2, "обе карточки видны: {events:?}");
    let marks: Vec<Option<String>> = events
        .iter()
        .filter_map(|event| match event {
            AdapterEvent::BlockStarted {
                kind: BlockKind::ToolCall,
                approved_by,
                ..
            } => Some(approved_by.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(
        marks,
        [None, Some("cli_policy".to_owned())],
        "пометка гейта принадлежит исполняемому вызову"
    );
}

fn finished_category(events: &[AdapterEvent]) -> Option<&'static str> {
    events
        .iter()
        .find_map(|event| match event {
            AdapterEvent::RunFinished { error_category, .. } => Some(*error_category),
            _ => None,
        })
        .expect("run finished")
}

fn terminal_error(message: &str) -> Vec<Value> {
    vec![
        json!({"type": "message_end", "message": {
            "role": "assistant", "stopReason": "error", "errorMessage": message, "content": []
        }}),
        json!({"type": "agent_settled", "aborted": false}),
    ]
}

#[test]
fn a_terminal_context_failure_beats_an_earlier_retry() {
    let command = Uuid::now_v7();
    let mut translator = Translator::new("/srv/pi-test/sessions/one.jsonl", Uuid::nil(), "mock/m");
    translator.begin_run(command);
    let _ = translator.on_frame(&json!({
        "type": "auto_retry_start", "attempt": 2, "maxAttempts": 5,
        "delayMs": 8000, "errorMessage": "server_error",
    }));
    let mut events = Vec::new();
    for frame in terminal_error("prompt is too long: 250000 tokens") {
        events.extend(translator.on_frame(&frame));
    }
    assert_eq!(finished_category(&events), Some("max_output_tokens"));
}

#[test]
fn a_terminal_quota_failure_beats_an_earlier_retry() {
    let command = Uuid::now_v7();
    let mut translator = Translator::new("/srv/pi-test/sessions/one.jsonl", Uuid::nil(), "mock/m");
    translator.begin_run(command);
    let _ = translator.on_frame(&json!({
        "type": "auto_retry_start", "attempt": 2, "maxAttempts": 5,
        "delayMs": 8000, "errorMessage": "overloaded",
    }));
    let mut events = Vec::new();
    for frame in terminal_error("you exceeded your current quota") {
        events.extend(translator.on_frame(&frame));
    }
    assert_eq!(finished_category(&events), Some("rate_limit"));
}

#[test]
fn a_terminal_server_error_without_a_retry_is_still_classified() {
    let command = Uuid::now_v7();
    let mut translator = Translator::new("/srv/pi-test/sessions/one.jsonl", Uuid::nil(), "mock/m");
    translator.begin_run(command);
    let mut events = Vec::new();
    for frame in terminal_error("500 internal server error") {
        events.extend(translator.on_frame(&frame));
    }
    assert_eq!(finished_category(&events), Some("server_error"));
}

#[test]
fn an_unrecognized_terminal_message_drops_an_earlier_retry_category() {
    let command = Uuid::now_v7();
    let mut translator = Translator::new("/srv/pi-test/sessions/one.jsonl", Uuid::nil(), "mock/m");
    translator.begin_run(command);
    let _ = translator.on_frame(&json!({
        "type": "auto_retry_start", "attempt": 2, "maxAttempts": 5,
        "delayMs": 8000, "errorMessage": "overloaded",
    }));
    let mut events = Vec::new();
    for frame in terminal_error("tool schema rejected by provider") {
        events.extend(translator.on_frame(&frame));
    }
    assert_eq!(finished_category(&events), None);
}

#[test]
fn status_codes_are_numbers_not_substrings() {
    for (message, expected) in [
        ("400 invalid parameter 1500", None),
        ("invalid parameter 1500", None),
        ("request id 5003 failed validation", None),
        ("req_ab529cd", None),
        ("after 500 ms", None),
        ("512 tokens", None),
        ("503 Service Unavailable", Some("server_error")),
        (
            "Error: 529 {\"type\":\"overloaded_error\"}",
            Some("overloaded"),
        ),
        ("upstream returned status 502", Some("server_error")),
    ] {
        let command = Uuid::now_v7();
        let mut translator =
            Translator::new("/srv/pi-test/sessions/one.jsonl", Uuid::nil(), "mock/m");
        translator.begin_run(command);
        let mut events = Vec::new();
        for frame in terminal_error(message) {
            events.extend(translator.on_frame(&frame));
        }
        assert_eq!(finished_category(&events), expected, "{message}");
    }
}

/// Уведомление `todo_write` в том виде, в каком его принимает переводчик.
fn todo_update(text: &str, status: TodoStatus) -> TodoItem {
    TodoItem {
        text: text.into(),
        status,
    }
}

fn empty_todo_notice(tool_call_id: &str) -> TodoNotice {
    TodoNotice {
        tool_call_id: tool_call_id.into(),
        items: Vec::new(),
        runtime: String::new(),
    }
}

fn todo_notice(tool_call_id: &str, items: Vec<TodoItem>) -> TodoNotice {
    TodoNotice {
        tool_call_id: tool_call_id.into(),
        items,
        runtime: String::new(),
    }
}

fn todo_start(tool_call_id: &str, parent: Option<&str>) -> Value {
    let mut frame = json!({
        "type": "tool_execution_start",
        "toolCallId": tool_call_id,
        "toolName": "todo_write",
        "args": {"todos": []},
    });
    if let Some(parent) = parent {
        frame["parentToolCallId"] = json!(parent);
    }
    frame
}

fn todo_end(tool_call_id: &str, failed: bool, with_duration: bool) -> Value {
    let mut frame = json!({
        "type": "tool_execution_end",
        "toolCallId": tool_call_id,
        "toolName": "todo_write",
        "result": {"content": [{"type": "text", "text": "Task list updated"}], "details": {}},
        "isError": failed,
    });
    if with_duration {
        frame["durationMs"] = json!(3);
    }
    frame
}

fn todo_lists(events: &[AdapterEvent]) -> Vec<(Option<Uuid>, Vec<TodoItem>)> {
    events
        .iter()
        .filter_map(|event| match event {
            AdapterEvent::TodoUpdated { lane, items } => Some((*lane, items.clone())),
            _ => None,
        })
        .collect()
}

#[test]
fn a_completed_todo_write_gives_one_full_list() {
    let mut translator = Translator::new("/srv/pi-test/sessions/one.jsonl", Uuid::nil(), "mock/m");
    translator.begin_run(Uuid::now_v7());
    let items = vec![
        todo_update("Прочитать вход", TodoStatus::Completed),
        todo_update("Написать тест", TodoStatus::InProgress),
        todo_update("Отменить лишнее", TodoStatus::Cancelled),
        todo_update("Отправить отчёт", TodoStatus::Pending),
    ];
    let mut events = translator.on_frame(&todo_start("call_todo", None));
    translator.on_todo_notice(&todo_notice("call_todo", items.clone()));
    events.extend(translator.on_frame(&todo_end("call_todo", false, true)));
    let lists = todo_lists(&events);
    assert_eq!(lists.len(), 1, "{events:?}");
    assert_eq!(lists[0].0, None, "Pi keeps the main lane");
    assert_eq!(lists[0].1, items);
}

#[test]
fn an_empty_todo_list_clears_the_panel() {
    let mut translator = Translator::new("/srv/pi-test/sessions/one.jsonl", Uuid::nil(), "mock/m");
    translator.begin_run(Uuid::now_v7());
    let mut events = translator.on_frame(&todo_start("call_todo", None));
    translator.on_todo_notice(&empty_todo_notice("call_todo"));
    events.extend(translator.on_frame(&todo_end("call_todo", false, true)));
    let lists = todo_lists(&events);
    assert_eq!(lists.len(), 1, "{events:?}");
    assert!(lists[0].1.is_empty());
}

#[test]
fn a_failed_todo_call_changes_nothing() {
    let mut translator = Translator::new("/srv/pi-test/sessions/one.jsonl", Uuid::nil(), "mock/m");
    translator.begin_run(Uuid::now_v7());
    let mut events = translator.on_frame(&todo_start("call_todo", None));
    translator.on_todo_notice(&todo_notice(
        "call_todo",
        vec![todo_update("Пункт", TodoStatus::Completed)],
    ));
    events.extend(translator.on_frame(&todo_end("call_todo", true, true)));
    assert!(todo_lists(&events).is_empty(), "{events:?}");
}

#[test]
fn an_incomplete_todo_end_changes_nothing() {
    let mut translator = Translator::new("/srv/pi-test/sessions/one.jsonl", Uuid::nil(), "mock/m");
    translator.begin_run(Uuid::now_v7());
    let mut events = translator.on_frame(&todo_start("call_todo", None));
    translator.on_todo_notice(&todo_notice(
        "call_todo",
        vec![todo_update("Пункт", TodoStatus::Completed)],
    ));
    events.extend(translator.on_frame(&todo_end("call_todo", false, false)));
    assert!(todo_lists(&events).is_empty(), "{events:?}");
}

#[test]
fn a_todo_notice_without_an_end_changes_nothing() {
    let mut translator = Translator::new("/srv/pi-test/sessions/one.jsonl", Uuid::nil(), "mock/m");
    translator.begin_run(Uuid::now_v7());
    let events = translator.on_frame(&todo_start("call_todo", None));
    translator.on_todo_notice(&todo_notice(
        "call_todo",
        vec![todo_update("Пункт", TodoStatus::Completed)],
    ));
    assert!(todo_lists(&events).is_empty(), "{events:?}");
}

#[test]
fn a_repeated_notice_and_end_still_give_one_update() {
    let mut translator = Translator::new("/srv/pi-test/sessions/one.jsonl", Uuid::nil(), "mock/m");
    translator.begin_run(Uuid::now_v7());
    let items = vec![todo_update("Пункт", TodoStatus::Completed)];
    let mut events = translator.on_frame(&todo_start("call_todo", None));
    translator.on_todo_notice(&todo_notice("call_todo", items.clone()));
    translator.on_todo_notice(&todo_notice("call_todo", items.clone()));
    events.extend(translator.on_frame(&todo_end("call_todo", false, true)));
    events.extend(translator.on_frame(&todo_end("call_todo", false, true)));
    assert_eq!(todo_lists(&events).len(), 1, "{events:?}");
}

#[test]
fn a_stale_todo_notice_does_not_survive_the_next_turn() {
    let mut translator = Translator::new("/srv/pi-test/sessions/one.jsonl", Uuid::nil(), "mock/m");
    translator.begin_run(Uuid::now_v7());
    let _ = translator.on_frame(&todo_start("call_todo", None));
    translator.on_todo_notice(&todo_notice(
        "call_todo",
        vec![todo_update("Старый список", TodoStatus::Completed)],
    ));
    translator.begin_run(Uuid::now_v7());
    let mut events = translator.on_frame(&todo_start("call_todo", None));
    events.extend(translator.on_frame(&todo_end("call_todo", false, true)));
    assert!(todo_lists(&events).is_empty(), "{events:?}");
}

#[test]
fn a_nested_codemode_todo_write_stays_in_the_main_lane() {
    let mut translator = Translator::new("/srv/pi-test/sessions/one.jsonl", Uuid::nil(), "mock/m");
    translator.begin_run(Uuid::now_v7());
    let items = vec![todo_update("Из скрипта", TodoStatus::InProgress)];
    let mut events = translator.on_frame(&todo_start("call_script/1", Some("call_script")));
    translator.on_todo_notice(&todo_notice("call_script/1", items.clone()));
    events.extend(translator.on_frame(&todo_end("call_script/1", false, true)));
    let lists = todo_lists(&events);
    assert_eq!(lists.len(), 1, "{events:?}");
    assert_eq!(lists[0].0, None, "a nested call is not a subagent lane");
    assert_eq!(lists[0].1, items);
}

#[test]
fn a_todo_notice_for_another_call_changes_nothing() {
    let mut translator = Translator::new("/srv/pi-test/sessions/one.jsonl", Uuid::nil(), "mock/m");
    translator.begin_run(Uuid::now_v7());
    translator.on_todo_notice(&todo_notice(
        "call_other",
        vec![todo_update("Чужой вызов", TodoStatus::Completed)],
    ));
    let mut events = translator.on_frame(&todo_start("call_todo", None));
    events.extend(translator.on_frame(&todo_end("call_todo", false, true)));
    assert!(todo_lists(&events).is_empty(), "{events:?}");
}

#[test]
fn an_interrupt_drops_a_pending_todo_snapshot() {
    let mut translator = Translator::new("/srv/pi-test/sessions/one.jsonl", Uuid::nil(), "mock/m");
    translator.begin_run(Uuid::now_v7());
    let mut events = translator.on_frame(&todo_start("call_todo", None));
    translator.on_todo_notice(&todo_notice(
        "call_todo",
        vec![todo_update("Не успел", TodoStatus::Completed)],
    ));
    translator.stop_todos();
    events.extend(translator.on_frame(&todo_end("call_todo", false, true)));
    assert!(todo_lists(&events).is_empty(), "{events:?}");
}

#[test]
fn a_todo_notice_after_the_interrupt_is_ignored() {
    let mut translator = Translator::new("/srv/pi-test/sessions/one.jsonl", Uuid::nil(), "mock/m");
    translator.begin_run(Uuid::now_v7());
    translator.stop_todos();
    let mut events = translator.on_frame(&todo_start("call_todo", None));
    translator.on_todo_notice(&todo_notice(
        "call_todo",
        vec![todo_update("После прерывания", TodoStatus::Completed)],
    ));
    events.extend(translator.on_frame(&todo_end("call_todo", false, true)));
    assert!(todo_lists(&events).is_empty(), "{events:?}");
}

#[test]
fn a_completed_todo_update_stands_after_an_interrupt() {
    let mut translator = Translator::new("/srv/pi-test/sessions/one.jsonl", Uuid::nil(), "mock/m");
    translator.begin_run(Uuid::now_v7());
    let mut events = translator.on_frame(&todo_start("call_one", None));
    translator.on_todo_notice(&todo_notice(
        "call_one",
        vec![todo_update("Готово до прерывания", TodoStatus::Completed)],
    ));
    events.extend(translator.on_frame(&todo_end("call_one", false, true)));
    translator.stop_todos();
    events.extend(translator.on_frame(&todo_start("call_two", None)));
    translator.on_todo_notice(&todo_notice(
        "call_two",
        vec![todo_update("После прерывания", TodoStatus::Pending)],
    ));
    events.extend(translator.on_frame(&todo_end("call_two", false, true)));
    let lists = todo_lists(&events);
    assert_eq!(lists.len(), 1, "{events:?}");
    assert_eq!(lists[0].1[0].text, "Готово до прерывания");
}

#[test]
fn a_new_turn_takes_todo_notices_again() {
    let mut translator = Translator::new("/srv/pi-test/sessions/one.jsonl", Uuid::nil(), "mock/m");
    translator.begin_run(Uuid::now_v7());
    translator.stop_todos();
    translator.begin_run(Uuid::now_v7());
    let mut events = translator.on_frame(&todo_start("call_todo", None));
    translator.on_todo_notice(&todo_notice(
        "call_todo",
        vec![todo_update("Новый ход", TodoStatus::InProgress)],
    ));
    events.extend(translator.on_frame(&todo_end("call_todo", false, true)));
    assert_eq!(todo_lists(&events).len(), 1, "{events:?}");
}

/// Кадры одного хода по одному: видно, на каком кадре закрылся блок.
fn translate_by_frame(frames: Vec<Value>) -> Vec<Vec<AdapterEvent>> {
    let mut translator = Translator::new("/srv/pi-test/sessions/one.jsonl", Uuid::nil(), "mock/m");
    translator.begin_run(Uuid::now_v7());
    frames
        .iter()
        .map(|frame| translator.on_frame(frame))
        .collect()
}

fn reasoning_id(steps: &[Vec<AdapterEvent>], step: usize) -> Uuid {
    steps[step]
        .iter()
        .find_map(|event| match event {
            AdapterEvent::BlockStarted {
                block_id,
                kind: BlockKind::Reasoning,
                ..
            } => Some(*block_id),
            _ => None,
        })
        .expect("reasoning block started")
}

fn final_texts(steps: &[Vec<AdapterEvent>], id: Uuid) -> Vec<String> {
    steps
        .iter()
        .flatten()
        .filter_map(|event| match event {
            AdapterEvent::BlockFinal { block_id, text, .. } if *block_id == id => {
                Some(text.clone())
            }
            _ => None,
        })
        .collect()
}

fn reasoning_frame(kind: &str, index: u32) -> Value {
    json!({"type":"message_update","assistantMessageEvent":{"type":kind,"contentIndex":index}})
}

#[test]
fn reasoning_end_closes_the_block_before_the_answer_streams() {
    let frames = vec![
        json!({"type":"message_start","message":{"role":"assistant","content":[]}}),
        reasoning_frame("thinking_start", 0),
        json!({"type":"message_update","assistantMessageEvent":{"type":"thinking_delta","contentIndex":0,"delta":"Plan."}}),
        json!({"type":"message_update","assistantMessageEvent":{"type":"thinking_end","contentIndex":0,"content":"Plan."}}),
        reasoning_frame("text_start", 1),
        json!({"type":"message_update","assistantMessageEvent":{"type":"text_delta","contentIndex":1,"delta":"Answer."}}),
        json!({"type":"message_update","assistantMessageEvent":{"type":"text_end","contentIndex":1,"content":"Answer."}}),
        json!({"type":"message_end","message":{"role":"assistant","content":[{"type":"thinking","thinking":"Plan."},{"type":"text","text":"Answer."}],"stopReason":"stop"}}),
    ];
    let steps = translate_by_frame(frames);
    let id = reasoning_id(&steps, 1);
    assert_eq!(
        final_texts(&steps[..4], id),
        ["Plan."],
        "итог размышления выходит на thinking_end: {:?}",
        steps[3]
    );
    assert!(
        steps[4..].iter().flatten().all(|event| !matches!(
            event,
            AdapterEvent::BlockFinal { block_id, .. } if *block_id == id
        )),
        "ответ и конец сообщения не повторяют итог: {steps:?}"
    );
    assert_eq!(final_texts(&steps, id), ["Plan."]);
}

#[test]
fn a_reasoning_summary_delivered_only_at_the_end_is_shown_at_the_end() {
    let frames = vec![
        json!({"type":"message_start","message":{"role":"assistant","content":[]}}),
        reasoning_frame("thinking_start", 0),
        json!({"type":"message_update","assistantMessageEvent":{"type":"thinking_end","contentIndex":0,"content":"Summary only."}}),
        json!({"type":"message_end","message":{"role":"assistant","content":[{"type":"thinking","thinking":"Summary only."}],"stopReason":"stop"}}),
    ];
    let steps = translate_by_frame(frames);
    let id = reasoning_id(&steps, 1);
    assert_eq!(
        final_texts(&steps[..3], id),
        ["Summary only."],
        "{:?}",
        steps[2]
    );
    assert_eq!(final_texts(&steps, id), ["Summary only."]);
}

#[test]
fn a_trailing_summary_separator_in_deltas_keeps_the_canonical_end_text() {
    let frames = vec![
        json!({"type":"message_start","message":{"role":"assistant","content":[]}}),
        reasoning_frame("thinking_start", 0),
        json!({"type":"message_update","assistantMessageEvent":{"type":"thinking_delta","contentIndex":0,"delta":"First part.\n\n"}}),
        json!({"type":"message_update","assistantMessageEvent":{"type":"thinking_delta","contentIndex":0,"delta":"Second part.\n\n"}}),
        json!({"type":"message_update","assistantMessageEvent":{"type":"thinking_end","contentIndex":0,"content":"First part.\n\nSecond part."}}),
        json!({"type":"message_end","message":{"role":"assistant","content":[{"type":"thinking","thinking":"First part.\n\nSecond part."}],"stopReason":"stop"}}),
    ];
    let steps = translate_by_frame(frames);
    let id = reasoning_id(&steps, 1);
    assert_eq!(
        final_texts(&steps[..5], id),
        ["First part.\n\nSecond part."],
        "канонический текст кадра конца важнее дельт: {:?}",
        steps[4]
    );
    assert_eq!(final_texts(&steps, id).len(), 1);
    assert!(
        steps.iter().flatten().all(|event| !matches!(
            event,
            AdapterEvent::Diagnostic {
                kind: "final_mismatch",
                ..
            }
        )),
        "разделитель частей сводки не считается расхождением: {steps:?}"
    );
}

#[test]
fn a_missing_malformed_empty_or_partial_reasoning_end_falls_back_to_the_message() {
    let cases = [
        (
            "missing content",
            json!({"type":"thinking_end","contentIndex":0}),
        ),
        (
            "non-string content",
            json!({"type":"thinking_end","contentIndex":0,"content":42}),
        ),
        (
            "empty content",
            json!({"type":"thinking_end","contentIndex":0,"content":""}),
        ),
        (
            "partial content",
            json!({"type":"thinking_end","contentIndex":0,"content":"Streamed"}),
        ),
    ];
    for (name, end) in cases {
        let frames = vec![
            json!({"type":"message_start","message":{"role":"assistant","content":[]}}),
            reasoning_frame("thinking_start", 0),
            json!({"type":"message_update","assistantMessageEvent":{"type":"thinking_delta","contentIndex":0,"delta":"Streamed text."}}),
            json!({"type":"message_update","assistantMessageEvent":end}),
            json!({"type":"message_end","message":{"role":"assistant","content":[{"type":"thinking","thinking":"Streamed text."}],"stopReason":"stop"}}),
        ];
        let steps = translate_by_frame(frames);
        let id = reasoning_id(&steps, 1);
        assert!(
            final_texts(&steps[..4], id).is_empty(),
            "{name}: неполный кадр конца не закрывает блок: {:?}",
            steps[3]
        );
        assert_eq!(
            final_texts(&steps, id),
            ["Streamed text."],
            "{name}: итог берётся из конца сообщения"
        );
    }
}

#[test]
fn a_repeated_reasoning_end_and_a_late_delta_do_not_duplicate_the_final_text() {
    let frames = vec![
        json!({"type":"message_start","message":{"role":"assistant","content":[]}}),
        reasoning_frame("thinking_start", 0),
        json!({"type":"message_update","assistantMessageEvent":{"type":"thinking_delta","contentIndex":0,"delta":"A"}}),
        json!({"type":"message_update","assistantMessageEvent":{"type":"thinking_end","contentIndex":0,"content":"A"}}),
        json!({"type":"message_update","assistantMessageEvent":{"type":"thinking_end","contentIndex":0,"content":"A"}}),
        json!({"type":"message_update","assistantMessageEvent":{"type":"thinking_delta","contentIndex":0,"delta":"B"}}),
        json!({"type":"message_end","message":{"role":"assistant","content":[{"type":"thinking","thinking":"A"}],"stopReason":"stop"}}),
    ];
    let steps = translate_by_frame(frames);
    let id = reasoning_id(&steps, 1);
    assert_eq!(final_texts(&steps[..4], id), ["A"]);
    assert!(
        steps[4].is_empty(),
        "повтор конца ничего не пишет: {:?}",
        steps[4]
    );
    assert!(
        steps[5..].iter().flatten().all(|event| !matches!(
            event,
            AdapterEvent::BlockDelta { block_id, .. } | AdapterEvent::BlockFinal { block_id, .. }
                if *block_id == id
        )),
        "запоздавшая дельта не дописывает закрытый блок: {:?}",
        &steps[5..]
    );
    assert_eq!(final_texts(&steps, id), ["A"]);
}

#[test]
fn multiple_reasoning_parts_close_on_their_own_end_without_crossing_blocks() {
    let frames = vec![
        json!({"type":"message_start","message":{"role":"assistant","content":[]}}),
        reasoning_frame("thinking_start", 0),
        json!({"type":"message_update","assistantMessageEvent":{"type":"thinking_delta","contentIndex":0,"delta":"First."}}),
        json!({"type":"message_update","assistantMessageEvent":{"type":"thinking_end","contentIndex":0,"content":"First."}}),
        reasoning_frame("text_start", 1),
        json!({"type":"message_update","assistantMessageEvent":{"type":"text_delta","contentIndex":1,"delta":"Between."}}),
        reasoning_frame("thinking_start", 2),
        json!({"type":"message_update","assistantMessageEvent":{"type":"thinking_delta","contentIndex":2,"delta":"Second."}}),
        json!({"type":"message_update","assistantMessageEvent":{"type":"thinking_end","contentIndex":2,"content":"Second."}}),
        json!({"type":"message_end","message":{"role":"assistant","content":[{"type":"thinking","thinking":"First."},{"type":"text","text":"Between."},{"type":"thinking","thinking":"Second."}],"stopReason":"stop"}}),
    ];
    let steps = translate_by_frame(frames);
    let first = reasoning_id(&steps, 1);
    let second = reasoning_id(&steps, 6);
    assert_ne!(first, second);
    assert_eq!(final_texts(&steps[..4], first), ["First."]);
    assert_eq!(final_texts(&steps[..9], second), ["Second."]);
    assert_eq!(final_texts(&steps, first), ["First."]);
    assert_eq!(final_texts(&steps, second), ["Second."]);
}

#[test]
fn an_interrupted_reasoning_without_an_end_stays_open() {
    let frames = vec![
        json!({"type":"message_start","message":{"role":"assistant","content":[]}}),
        reasoning_frame("thinking_start", 0),
        json!({"type":"message_update","assistantMessageEvent":{"type":"thinking_delta","contentIndex":0,"delta":"Partial."}}),
        json!({"type":"agent_settled","aborted":true}),
    ];
    let steps = translate_by_frame(frames);
    let id = reasoning_id(&steps, 1);
    assert!(
        final_texts(&steps, id).is_empty(),
        "незаконченное размышление остаётся неполным: {steps:?}"
    );
}

#[test]
fn a_reasoning_end_after_the_message_is_ignored() {
    let frames = vec![
        json!({"type":"message_start","message":{"role":"assistant","content":[]}}),
        reasoning_frame("thinking_start", 0),
        json!({"type":"message_update","assistantMessageEvent":{"type":"thinking_end","contentIndex":0,"content":"Done."}}),
        json!({"type":"message_end","message":{"role":"assistant","content":[{"type":"thinking","thinking":"Done."}],"stopReason":"stop"}}),
        json!({"type":"message_update","assistantMessageEvent":{"type":"thinking_end","contentIndex":0,"content":"Late."}}),
    ];
    let steps = translate_by_frame(frames);
    let id = reasoning_id(&steps, 1);
    assert!(
        steps[4].is_empty(),
        "запоздавший конец молчит: {:?}",
        steps[4]
    );
    assert_eq!(final_texts(&steps, id), ["Done."]);
}

#[test]
fn a_final_only_reasoning_end_opens_and_closes_the_block_at_once() {
    let frames = vec![
        json!({"type":"message_start","message":{"role":"assistant","content":[]}}),
        json!({"type":"message_update","assistantMessageEvent":{"type":"thinking_end","contentIndex":0,"content":"Final only."}}),
        json!({"type":"message_end","message":{"role":"assistant","content":[{"type":"thinking","thinking":"Final only."}],"stopReason":"stop"}}),
    ];
    let steps = translate_by_frame(frames);
    let id = reasoning_id(&steps, 1);
    assert_eq!(final_texts(&steps[..2], id), ["Final only."]);
    assert_eq!(final_texts(&steps, id), ["Final only."]);
}

#[test]
fn a_reasoning_end_before_a_call_leaves_the_call_lifecycle_intact() {
    let frames = vec![
        json!({"type":"message_start","message":{"role":"assistant","content":[]}}),
        reasoning_frame("thinking_start", 0),
        json!({"type":"message_update","assistantMessageEvent":{"type":"thinking_delta","contentIndex":0,"delta":"Need a tool."}}),
        json!({"type":"message_update","assistantMessageEvent":{"type":"thinking_end","contentIndex":0,"content":"Need a tool."}}),
        json!({"type":"message_update","assistantMessageEvent":{"type":"toolcall_start","contentIndex":1,"id":"call_1","toolName":"bash"}}),
        json!({"type":"message_update","assistantMessageEvent":{"type":"toolcall_delta","contentIndex":1,"delta":"{\"command\":\"printf hi\"}"}}),
        json!({"type":"message_update","assistantMessageEvent":{"type":"toolcall_end","contentIndex":1,"toolCall":{"id":"call_1","name":"bash","arguments":{"command":"printf hi"}}}}),
        json!({"type":"tool_execution_start","toolCallId":"call_1","toolName":"bash","args":{"command":"printf hi"}}),
        json!({"type":"tool_execution_end","toolCallId":"call_1","toolName":"bash","result":{"content":[{"type":"text","text":"hi"}]},"isError":false,"durationMs":1}),
        json!({"type":"message_end","message":{"role":"assistant","content":[{"type":"thinking","thinking":"Need a tool."},{"type":"toolCall","id":"call_1","name":"bash","arguments":{"command":"printf hi"}}],"stopReason":"toolUse"}}),
    ];
    let steps = translate_by_frame(frames);
    let reasoning = reasoning_id(&steps, 1);
    assert_eq!(final_texts(&steps[..4], reasoning), ["Need a tool."]);
    let call = steps
        .iter()
        .flatten()
        .find_map(|event| match event {
            AdapterEvent::BlockStarted {
                block_id,
                kind: BlockKind::ToolCall,
                ..
            } => Some(*block_id),
            _ => None,
        })
        .expect("tool call block");
    assert!(
        steps[4..].iter().flatten().all(|event| !matches!(
            event,
            AdapterEvent::BlockFinal { block_id, .. } if *block_id == reasoning
        )),
        "вызов не закрывает размышление повторно: {steps:?}"
    );
    let calls = tool_calls(&steps.iter().flatten().cloned().collect::<Vec<_>>());
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].block, call);
    assert_eq!(calls[0].name, "bash");
    assert_eq!(calls[0].summary, "bash, completed");
    assert_eq!(calls[0].result_text, "hi");
}

#[test]
fn an_empty_or_whitespace_reasoning_end_defers_to_the_message_summary() {
    for content in [json!(""), json!(" \n\t")] {
        let frames = vec![
            json!({"type":"message_start","message":{"role":"assistant","content":[]}}),
            reasoning_frame("thinking_start", 0),
            json!({"type":"message_update","assistantMessageEvent":{"type":"thinking_end","contentIndex":0,"content":content}}),
            json!({"type":"message_end","message":{"role":"assistant","content":[{"type":"thinking","thinking":"Real summary."}],"stopReason":"stop"}}),
        ];
        let steps = translate_by_frame(frames);
        let id = reasoning_id(&steps, 1);
        assert!(
            final_texts(&steps[..3], id).is_empty(),
            "пустой конец не закрывает блок: {:?}",
            steps[2]
        );
        assert_eq!(
            final_texts(&steps, id),
            ["Real summary."],
            "итог сообщения не теряется"
        );
    }
}

#[test]
fn a_reasoning_end_does_not_close_a_text_block_at_the_same_index() {
    let frames = vec![
        json!({"type":"message_start","message":{"role":"assistant","content":[]}}),
        reasoning_frame("text_start", 0),
        json!({"type":"message_update","assistantMessageEvent":{"type":"text_delta","contentIndex":0,"delta":"Answer."}}),
        json!({"type":"message_update","assistantMessageEvent":{"type":"thinking_end","contentIndex":0,"content":"Bogus."}}),
        json!({"type":"message_end","message":{"role":"assistant","content":[{"type":"text","text":"Answer."}],"stopReason":"stop"}}),
    ];
    let steps = translate_by_frame(frames);
    let id = steps[1]
        .iter()
        .find_map(|event| match event {
            AdapterEvent::BlockStarted {
                block_id,
                kind: BlockKind::Text,
                ..
            } => Some(*block_id),
            _ => None,
        })
        .expect("text block");
    assert!(
        steps[..4].iter().flatten().all(|event| !matches!(
            event,
            AdapterEvent::BlockFinal { block_id, .. } if *block_id == id
        )),
        "чужой конец не закрывает текст: {:?}",
        steps[3]
    );
    assert_eq!(final_texts(&steps, id), ["Answer."]);
    assert!(
        steps.iter().flatten().all(|event| !matches!(
            event,
            AdapterEvent::BlockStarted {
                kind: BlockKind::Reasoning,
                ..
            }
        )),
        "блок размышления не появляется"
    );
}

#[test]
fn a_reasoning_end_does_not_close_a_tool_call_at_the_same_index() {
    let frames = vec![
        json!({"type":"message_start","message":{"role":"assistant","content":[]}}),
        json!({"type":"message_update","assistantMessageEvent":{"type":"toolcall_start","contentIndex":0,"id":"call_1","toolName":"bash"}}),
        json!({"type":"message_update","assistantMessageEvent":{"type":"toolcall_delta","contentIndex":0,"delta":"{\"command\":\"printf hi\"}"}}),
        json!({"type":"message_update","assistantMessageEvent":{"type":"toolcall_end","contentIndex":0,"toolCall":{"id":"call_1","name":"bash","arguments":{"command":"printf hi"}}}}),
        json!({"type":"message_update","assistantMessageEvent":{"type":"thinking_end","contentIndex":0,"content":"Bogus."}}),
        call_start("call_1"),
        json!({"type":"tool_execution_end","toolCallId":"call_1","toolName":"bash","result":{"content":[{"type":"text","text":"hi"}]},"isError":false,"durationMs":1}),
        json!({"type":"message_end","message":{"role":"assistant","content":[{"type":"toolCall","id":"call_1","name":"bash","arguments":{"command":"printf hi"}}],"stopReason":"toolUse"}}),
    ];
    let steps = translate_by_frame(frames);
    let events: Vec<AdapterEvent> = steps.iter().flatten().cloned().collect();
    assert!(
        events.iter().all(|event| !matches!(
            event,
            AdapterEvent::BlockStarted {
                kind: BlockKind::Reasoning,
                ..
            }
        )),
        "чужой конец не начинает размышление"
    );
    let calls = tool_calls(&events);
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].args, json!({"command": "printf hi"}));
    assert_eq!(calls[0].summary, "bash, completed");
    assert_eq!(calls[0].result_text, "hi");
}

#[test]
fn a_reasoning_end_without_an_index_defers_to_the_message() {
    let frames = vec![
        json!({"type":"message_start","message":{"role":"assistant","content":[]}}),
        reasoning_frame("thinking_start", 0),
        json!({"type":"message_update","assistantMessageEvent":{"type":"thinking_delta","contentIndex":0,"delta":"Real."}}),
        json!({"type":"message_update","assistantMessageEvent":{"type":"thinking_end","content":"Wrong."}}),
        json!({"type":"message_end","message":{"role":"assistant","content":[{"type":"thinking","thinking":"Real."}],"stopReason":"stop"}}),
    ];
    let steps = translate_by_frame(frames);
    let id = reasoning_id(&steps, 1);
    assert!(
        final_texts(&steps[..4], id).is_empty(),
        "конец без номера не закрывает блок: {:?}",
        steps[3]
    );
    assert_eq!(final_texts(&steps, id), ["Real."]);
}

#[test]
fn trailing_whitespace_mismatch_is_reported_for_ordinary_text() {
    let frames = vec![
        json!({"type":"message_start","message":{"role":"assistant","content":[]}}),
        reasoning_frame("text_start", 0),
        json!({"type":"message_update","assistantMessageEvent":{"type":"text_delta","contentIndex":0,"delta":"Answer.\n\n"}}),
        json!({"type":"message_end","message":{"role":"assistant","content":[{"type":"text","text":"Answer."}],"stopReason":"stop"}}),
    ];
    let steps = translate_by_frame(frames);
    let id = steps[1]
        .iter()
        .find_map(|event| match event {
            AdapterEvent::BlockStarted {
                block_id,
                kind: BlockKind::Text,
                ..
            } => Some(*block_id),
            _ => None,
        })
        .expect("text block");
    assert_eq!(final_texts(&steps, id), ["Answer."]);
    assert!(
        steps.iter().flatten().any(|event| matches!(
            event,
            AdapterEvent::Diagnostic {
                kind: "final_mismatch",
                ..
            }
        )),
        "для обычного текста хвостовые пробелы — расхождение: {steps:?}"
    );
}

// Происхождение основного ответа: одинаковый видимый текст доказывается только
// привязкой к текущему сообщению ассистента, а не самим текстом или его наличием.

fn started_blocks(events: &[AdapterEvent]) -> Vec<(BlockKind, bool)> {
    events
        .iter()
        .filter_map(|event| match event {
            AdapterEvent::BlockStarted {
                kind,
                main_assistant_text,
                ..
            } => Some((kind.clone(), *main_assistant_text)),
            _ => None,
        })
        .collect()
}

fn text_flags(events: &[AdapterEvent]) -> Vec<bool> {
    started_blocks(events)
        .into_iter()
        .filter(|(kind, _)| *kind == BlockKind::Text)
        .map(|(_, flag)| flag)
        .collect()
}

#[test]
fn streamed_main_assistant_text_is_proven() {
    let mut translator = Translator::new("/srv/pi-test/sessions/one.jsonl", Uuid::nil(), "mock/m");
    translator.begin_run(Uuid::now_v7());
    let mut events = Vec::new();
    for frame in [
        json!({"type":"message_start","message":{"role":"assistant","content":[]}}),
        json!({"type":"message_update","assistantMessageEvent":{"type":"text_start","contentIndex":0}}),
        json!({"type":"message_update","assistantMessageEvent":{"type":"text_delta","contentIndex":0,"delta":"Same answer."}}),
        json!({"type":"message_end","message":{"role":"assistant","content":[{"type":"text","text":"Same answer."}],"stopReason":"stop"}}),
    ] {
        events.extend(translator.on_frame(&frame));
    }
    assert_eq!(text_flags(&events), [true], "{events:?}");
    assert!(
        finals(&events)
            .iter()
            .any(|(_, text)| text == "Same answer.")
    );
}

#[test]
fn final_only_main_assistant_text_is_proven() {
    let mut translator = Translator::new("/srv/pi-test/sessions/one.jsonl", Uuid::nil(), "mock/m");
    translator.begin_run(Uuid::now_v7());
    let mut events = Vec::new();
    for frame in [
        json!({"type":"message_start","message":{"role":"assistant","content":[]}}),
        json!({"type":"message_end","message":{"role":"assistant","content":[{"type":"text","text":"Same answer."}],"stopReason":"stop"}}),
    ] {
        events.extend(translator.on_frame(&frame));
    }
    assert_eq!(text_flags(&events), [true], "{events:?}");
    assert!(
        finals(&events)
            .iter()
            .any(|(_, text)| text == "Same answer.")
    );
}

#[test]
fn reasoning_with_the_same_visible_text_is_not_proven_main_text() {
    let mut translator = Translator::new("/srv/pi-test/sessions/one.jsonl", Uuid::nil(), "mock/m");
    translator.begin_run(Uuid::now_v7());
    let mut events = Vec::new();
    for frame in [
        json!({"type":"message_start","message":{"role":"assistant","content":[]}}),
        json!({"type":"message_update","assistantMessageEvent":{"type":"thinking_start","contentIndex":0}}),
        json!({"type":"message_update","assistantMessageEvent":{"type":"thinking_delta","contentIndex":0,"delta":"Same answer."}}),
        json!({"type":"message_end","message":{"role":"assistant","content":[{"type":"thinking","thinking":"Same answer."}],"stopReason":"stop"}}),
    ] {
        events.extend(translator.on_frame(&frame));
    }
    let blocks = started_blocks(&events);
    assert!(
        blocks
            .iter()
            .any(|(kind, flag)| *kind == BlockKind::Reasoning && !flag),
        "{events:?}"
    );
    assert!(text_flags(&events).is_empty(), "{events:?}");
    assert!(
        finals(&events)
            .iter()
            .any(|(_, text)| text == "Same answer.")
    );
}

#[test]
fn image_text_block_is_not_proven_main_text() {
    let mut translator = Translator::new("/srv/pi-test/sessions/one.jsonl", Uuid::nil(), "mock/m");
    translator.begin_run(Uuid::now_v7());
    let mut events = Vec::new();
    for frame in [
        json!({"type":"message_start","message":{"role":"assistant","content":[]}}),
        json!({"type":"message_end","message":{"role":"assistant","content":[{"type":"image","data":"Same answer."}],"stopReason":"stop"}}),
    ] {
        events.extend(translator.on_frame(&frame));
    }
    assert_eq!(text_flags(&events), [false], "{events:?}");
}

#[test]
fn message_end_without_its_start_does_not_prove_main_text() {
    let mut translator = Translator::new("/srv/pi-test/sessions/one.jsonl", Uuid::nil(), "mock/m");
    translator.begin_run(Uuid::now_v7());
    let mut events = translator.on_frame(&json!({
        "type":"message_end",
        "message":{"role":"assistant","content":[{"type":"text","text":"Same answer."}],"stopReason":"stop"},
    }));
    assert_eq!(text_flags(&events), [false], "{events:?}");
    assert!(
        finals(&events)
            .iter()
            .any(|(_, text)| text == "Same answer.")
    );

    // Ход прошёл: привязка не переживает начало нового хода.
    translator.begin_run(Uuid::now_v7());
    for frame in [
        json!({"type":"message_start","message":{"role":"assistant","content":[]}}),
        json!({"type":"message_update","assistantMessageEvent":{"type":"text_start","contentIndex":0}}),
        json!({"type":"message_end","message":{"role":"assistant","content":[{"type":"text","text":"Same answer."}],"stopReason":"stop"}}),
    ] {
        events.extend(translator.on_frame(&frame));
    }
    assert_eq!(text_flags(&events), [false, true], "{events:?}");
}

#[test]
fn system_tool_and_handled_frames_never_prove_main_text() {
    let mut translator = Translator::new("/srv/pi-test/sessions/one.jsonl", Uuid::nil(), "mock/m");
    let command = Uuid::now_v7();
    translator.begin_run(command);
    let mut events = Vec::new();
    for frame in [
        json!({"type":"message_start","message":{"role":"system","content":[]}}),
        json!({"type":"message_end","message":{"role":"system","content":[{"type":"text","text":"Same answer."}],"stopReason":"stop"}}),
        json!({"type":"message_start","message":{"role":"assistant","content":[]}}),
        json!({"type":"message_end","message":{"role":"assistant","content":[{"type":"toolCall","id":"call_1","name":"bash","arguments":{}}],"stopReason":"toolUse"}}),
        json!({"type":"tool_execution_start","toolCallId":"call_1","toolName":"bash","args":{}}),
    ] {
        events.extend(translator.on_frame(&frame));
    }
    assert!(text_flags(&events).is_empty(), "{events:?}");
    assert!(
        started_blocks(&events)
            .iter()
            .any(|(kind, flag)| *kind == BlockKind::ToolCall && !flag),
        "{events:?}"
    );
    let handled = translator.handled(command);
    assert!(text_flags(&handled).is_empty(), "{handled:?}");
    assert!(
        !started_blocks(&handled).iter().any(|(_, flag)| *flag),
        "{handled:?}"
    );
}

// Регрессии границ доверия: посторонний старт не оставляет привязки, а
// недоказанный индекс и чужая часть не получают признак основного ответа.

#[test]
fn non_assistant_start_or_end_clears_the_assistant_binding() {
    let mut translator = Translator::new("/srv/pi-test/sessions/one.jsonl", Uuid::nil(), "mock/m");
    translator.begin_run(Uuid::now_v7());
    let mut events = translator.on_frame(&json!({
        "type": "message_start",
        "message": {"role": "assistant", "content": []},
    }));
    events.extend(translator.on_frame(&json!({
        "type": "message_start",
        "message": {"role": "user", "content": [{"type": "text", "text": "Prompt"}]},
    })));
    events.extend(translator.on_frame(&json!({
        "type": "message_update",
        "assistantMessageEvent": {"type": "text_delta", "contentIndex": 1, "delta": "Same answer."},
    })));
    assert!(text_flags(&events).is_empty(), "{events:?}");

    // Противоречивый конец другого сообщения тоже не оставляет старой привязки.
    let mut translator = Translator::new("/srv/pi-test/sessions/one.jsonl", Uuid::nil(), "mock/m");
    translator.begin_run(Uuid::now_v7());
    let mut events = translator.on_frame(&json!({
        "type": "message_start",
        "message": {"role": "assistant", "content": []},
    }));
    events.extend(translator.on_frame(&json!({
        "type": "message_end",
        "message": {"role": "toolResult", "content": [{"type": "text", "text": "Same answer."}]},
    })));
    events.extend(translator.on_frame(&json!({
        "type": "message_update",
        "assistantMessageEvent": {"type": "text_delta", "contentIndex": 1, "delta": "Same answer."},
    })));
    assert!(text_flags(&events).is_empty(), "{events:?}");
}

#[test]
fn missing_or_malformed_content_index_is_not_proven() {
    for event in [
        json!({"type": "text_start"}),
        json!({"type": "text_start", "contentIndex": "0"}),
        json!({"type": "text_start", "contentIndex": null}),
        json!({"type": "text_delta", "delta": "Same answer."}),
    ] {
        let mut translator =
            Translator::new("/srv/pi-test/sessions/one.jsonl", Uuid::nil(), "mock/m");
        translator.begin_run(Uuid::now_v7());
        let mut events = translator.on_frame(&json!({
            "type": "message_start",
            "message": {"role": "assistant", "content": []},
        }));
        events.extend(translator.on_frame(&json!({
            "type": "message_update",
            "assistantMessageEvent": event,
        })));
        assert_eq!(text_flags(&events), [false], "{events:?}");
    }
}

#[test]
fn mismatched_part_type_does_not_edit_a_proven_text_block() {
    let mut translator = Translator::new("/srv/pi-test/sessions/one.jsonl", Uuid::nil(), "mock/m");
    translator.begin_run(Uuid::now_v7());
    let mut events = translator.on_frame(&json!({
        "type": "message_start",
        "message": {"role": "assistant", "content": []},
    }));
    for frame in [
        json!({"type":"message_update","assistantMessageEvent":{"type":"text_start","contentIndex":0}}),
        json!({"type":"message_update","assistantMessageEvent":{"type":"text_delta","contentIndex":0,"delta":"Answer."}}),
        json!({"type":"message_update","assistantMessageEvent":{"type":"thinking_delta","contentIndex":0,"delta":"Reasoning."}}),
        json!({"type":"message_end","message":{"role":"assistant","content":[{"type":"text","text":"Answer."}],"stopReason":"stop"}}),
    ] {
        events.extend(translator.on_frame(&frame));
    }
    assert_eq!(text_flags(&events), [true], "{events:?}");
    assert!(
        !events.iter().any(|event| matches!(
            event,
            AdapterEvent::BlockDelta { append, .. } if append == "Reasoning."
        )),
        "{events:?}"
    );

    // Обратное направление: текст не дописывается в блок размышления по тому же номеру.
    let mut translator = Translator::new("/srv/pi-test/sessions/one.jsonl", Uuid::nil(), "mock/m");
    translator.begin_run(Uuid::now_v7());
    let mut events = translator.on_frame(&json!({
        "type": "message_start",
        "message": {"role": "assistant", "content": []},
    }));
    for frame in [
        json!({"type":"message_update","assistantMessageEvent":{"type":"thinking_start","contentIndex":0}}),
        json!({"type":"message_update","assistantMessageEvent":{"type":"thinking_delta","contentIndex":0,"delta":"Plan."}}),
        json!({"type":"message_update","assistantMessageEvent":{"type":"text_delta","contentIndex":0,"delta":"Answer."}}),
        json!({"type":"message_end","message":{"role":"assistant","content":[{"type":"thinking","thinking":"Plan."}],"stopReason":"stop"}}),
    ] {
        events.extend(translator.on_frame(&frame));
    }
    assert!(
        !events.iter().any(|event| matches!(
            event,
            AdapterEvent::BlockDelta { append, .. } if append == "Answer."
        )),
        "{events:?}"
    );
}

#[test]
fn indexless_delta_does_not_edit_a_trusted_zero_block() {
    let mut translator = Translator::new("/srv/pi-test/sessions/one.jsonl", Uuid::nil(), "mock/m");
    translator.begin_run(Uuid::now_v7());
    let mut events = translator.on_frame(&json!({
        "type": "message_start",
        "message": {"role": "assistant", "content": []},
    }));
    for frame in [
        json!({"type":"message_update","assistantMessageEvent":{"type":"text_start","contentIndex":0}}),
        json!({"type":"message_update","assistantMessageEvent":{"type":"text_delta","contentIndex":0,"delta":"Main."}}),
        json!({"type":"message_update","assistantMessageEvent":{"type":"text_delta","delta":"Child."}}),
        json!({"type":"message_end","message":{"role":"assistant","content":[{"type":"text","text":"Main."}],"stopReason":"stop"}}),
    ] {
        events.extend(translator.on_frame(&frame));
    }
    assert_eq!(text_flags(&events), [true], "{events:?}");
    assert!(
        !events.iter().any(|event| matches!(
            event,
            AdapterEvent::BlockDelta { append, .. } if append == "Child."
        )),
        "{events:?}"
    );
    assert!(finals(&events).iter().any(|(_, text)| text == "Main."));
}

#[test]
fn unbound_end_after_a_foreign_start_does_not_finish_the_trusted_block() {
    let mut translator = Translator::new("/srv/pi-test/sessions/one.jsonl", Uuid::nil(), "mock/m");
    translator.begin_run(Uuid::now_v7());
    let mut events = translator.on_frame(&json!({
        "type": "message_start",
        "message": {"role": "assistant", "content": []},
    }));
    for frame in [
        json!({"type":"message_update","assistantMessageEvent":{"type":"text_start","contentIndex":0}}),
        json!({"type":"message_update","assistantMessageEvent":{"type":"text_delta","contentIndex":0,"delta":"Main."}}),
        json!({"type":"message_start","message":{"role":"user","content":[{"type":"text","text":"Prompt"}]}}),
    ] {
        events.extend(translator.on_frame(&frame));
    }
    let trusted = blocks(&events)
        .into_iter()
        .map(|(id, _)| id)
        .collect::<Vec<_>>();
    assert_eq!(trusted.len(), 1, "{events:?}");

    // Непривязанный конец: обычный Markdown с новым номером, не финал доверенного блока.
    events.extend(translator.on_frame(&json!({
        "type": "message_end",
        "message": {
            "role": "assistant",
            "provider": "mock",
            "model": "m",
            "usage": {"input": 11, "output": 7, "cacheRead": 0, "cacheWrite": 0, "cost": {"total": 0}},
            "content": [{"type": "text", "text": "Child."}],
            "stopReason": "stop",
        },
    })));
    assert_eq!(text_flags(&events), [true, false], "{events:?}");
    let ids = blocks(&events)
        .into_iter()
        .map(|(id, _)| id)
        .collect::<Vec<_>>();
    assert_eq!(ids.len(), 2, "{events:?}");
    assert_ne!(ids[1], ids[0], "{events:?}");
    assert!(
        finals(&events).iter().all(|(id, _)| *id != ids[0]),
        "{events:?}"
    );
    assert_eq!(
        finals(&events)
            .iter()
            .filter(|(id, _)| *id == ids[1])
            .map(|(_, text)| text.as_str())
            .collect::<Vec<_>>(),
        ["Child."],
        "{events:?}"
    );

    // Следующее сообщение ассистента не наследует номер непривязанного конца.
    for frame in [
        json!({"type":"message_start","message":{"role":"assistant","content":[]}}),
        json!({"type":"message_update","assistantMessageEvent":{"type":"text_start","contentIndex":0}}),
        json!({"type":"message_update","assistantMessageEvent":{"type":"text_delta","contentIndex":0,"delta":"Next."}}),
        json!({"type":"message_end","message":{"role":"assistant","content":[{"type":"text","text":"Next."}],"stopReason":"stop"}}),
    ] {
        events.extend(translator.on_frame(&frame));
    }
    assert_eq!(text_flags(&events), [true, false, true], "{events:?}");
    let ids = blocks(&events)
        .into_iter()
        .map(|(id, _)| id)
        .collect::<Vec<_>>();
    assert_eq!(ids.len(), 3, "{events:?}");
    assert_eq!(ids.iter().collect::<BTreeSet<_>>().len(), 3, "{events:?}");
    assert!(
        finals(&events).iter().all(|(id, _)| *id != ids[0]),
        "{events:?}"
    );
    assert!(
        finals(&events)
            .iter()
            .any(|(id, text)| *id == ids[2] && text == "Next."),
        "{events:?}"
    );

    // Расход непривязанного конца не теряется.
    events.extend(translator.on_frame(&json!({"type": "agent_settled"})));
    let (_, usage) = run_end(&events);
    assert_eq!(usage.len(), 1, "{usage:?}");
    assert_eq!(usage[0].input_tokens, 11, "{usage:?}");
    assert_eq!(usage[0].output_tokens, 7, "{usage:?}");
}
