#![forbid(unsafe_code)]

//! Stream-JSON parser tests (plan Task 2, Step 1). Recorded fixtures come
//! from docs/stage0/evidence/claude-code/; constructed ones live in
//! tests/it/fixtures/claude_code/ (see its README.md).

use canterlot_worker::adapter::{
    AdapterEvent, BackgroundKind, BackgroundState, BackgroundTask, BlockKind, Phase, TodoItem,
    TodoStatus,
    claude_code::parser::{Parsed, Parser},
};
use serde_json::{Value, json};
use std::time::{Duration, Instant};
use uuid::Uuid;

use crate::fixtures;

const COMMAND: &str = "22222222-2222-4222-8222-222222222222";

fn command_id() -> Uuid {
    Uuid::parse_str("f9ec973c-53f4-4369-9109-786f38fcb361").unwrap()
}

fn feed_all(parser: &mut Parser, lines: &[String]) -> Vec<Parsed> {
    let mut out = Vec::new();
    for line in lines {
        out.extend(parser.feed(line));
    }
    out
}

// Запись нескольких ходов: `result` каждого называет своё сообщение, оно и есть команда хода.
fn feed_turns(parser: &mut Parser, lines: &[String]) -> Vec<Parsed> {
    let mut out = Vec::new();
    for line in lines {
        let frame: Value = serde_json::from_str(line).unwrap();
        if let Some(id) = frame["user_message_uuids"][0].as_str() {
            parser.set_input_command(id.parse().unwrap());
        }
        out.extend(parser.feed(line));
    }
    out
}

fn deltas(parsed: &[Parsed]) -> Vec<&Parsed> {
    parsed
        .iter()
        .filter(|p| matches!(p, Parsed::Event(AdapterEvent::BlockDelta { .. })))
        .collect()
}

fn finals(parsed: &[Parsed]) -> Vec<&AdapterEvent> {
    parsed
        .iter()
        .filter_map(|p| match p {
            Parsed::Event(event @ AdapterEvent::BlockFinal { .. }) => Some(event),
            _ => None,
        })
        .collect()
}

#[test]
fn start_stream_deltas_join_to_the_final_text() {
    let replay = fixtures::replay_evidence("start_stream");
    let mut parser = Parser::new();
    parser.set_input_command(command_id());
    let parsed = feed_all(&mut parser, &replay.out);
    let text: String = deltas(&parsed)
        .iter()
        .map(|p| match p {
            Parsed::Event(AdapterEvent::BlockDelta { append, .. }) => append.as_str(),
            _ => unreachable!(),
        })
        .collect();
    assert_eq!(
        text, "1 2 3 4 5 6 7 8 9 10 11 12 13 14 15",
        "deltas must join to the final text"
    );
    let finals = finals(&parsed);
    assert_eq!(finals.len(), 1, "one final text block");
    match &finals[0] {
        AdapterEvent::BlockFinal { text, .. } => assert_eq!(
            text, "1 2 3 4 5 6 7 8 9 10 11 12 13 14 15",
            "final text repeats the joined deltas"
        ),
        other => panic!("expected BlockFinal, got {other:?}"),
    }
    let phases: Vec<&Phase> = parsed
        .iter()
        .filter_map(|p| match p {
            Parsed::Event(AdapterEvent::Phase { phase, .. }) => Some(phase),
            _ => None,
        })
        .collect();
    assert!(
        phases
            .iter()
            .any(|phase| matches!(phase, Phase::Generating)),
        "message_start phases"
    );
    assert!(
        phases
            .iter()
            .any(|phase| matches!(phase, Phase::AwaitingInput)),
        "result phases back to input"
    );
}

#[test]
fn tool_input_stays_buffered_until_block_stop() {
    let replay = fixtures::replay_evidence("tools");
    let mut parser = Parser::new();
    parser.set_input_command(command_id());
    let mut completes = 0;
    for line in &replay.out {
        let is_stop = line.contains("content_block_stop");
        for parsed in parser.feed(line) {
            if let Parsed::ToolCallComplete { .. } = parsed {
                assert!(is_stop, "a complete input must only surface at block stop");
                completes += 1;
            }
        }
    }
    assert_eq!(completes, 2, "two tool calls complete");
    let mut parser = Parser::new();
    parser.set_input_command(command_id());
    let parsed = feed_all(&mut parser, &replay.out);
    let mut inputs: Vec<(&str, Value)> = parsed
        .iter()
        .filter_map(|p| match p {
            Parsed::ToolCallComplete {
                tool_name, input, ..
            } => Some((tool_name.as_str(), input.clone())),
            _ => None,
        })
        .collect();
    inputs.sort_by(|a, b| a.0.cmp(b.0));
    assert_eq!(inputs.len(), 2);
    assert_eq!(inputs[0].0, "Bash");
    assert_eq!(
        inputs[0].1,
        json!({"command": "ls -a", "description": "List all files in current directory"})
    );
    assert_eq!(inputs[1].0, "Read");
    assert_eq!(
        inputs[1].1,
        json!({"file_path": "/tmp/canterlot-stage0/claude-code/tools/does-not-exist.txt"})
    );
}

#[test]
fn invalid_tool_json_becomes_error_block_and_parsing_continues() {
    let mut parser = Parser::new();
    parser.set_input_command(command_id());
    let frames = [
        r#"{"type":"stream_event","event":{"content_block":{"id":"toolu_broken","input":{},"name":"Read","type":"tool_use"},"index":0,"type":"content_block_start"},"parent_tool_use_id":null,"session_id":"s","type":"stream_event","uuid":"u1"}"#,
        r#"{"type":"stream_event","event":{"delta":{"partial_json":"{\"file_pa","type":"input_json_delta"},"index":0,"type":"content_block_delta"},"parent_tool_use_id":null,"session_id":"s","type":"stream_event","uuid":"u2"}"#,
        r#"{"type":"stream_event","event":{"index":0,"type":"content_block_stop"},"parent_tool_use_id":null,"session_id":"s","type":"stream_event","uuid":"u3"}"#,
    ];
    let mut parsed = feed_all(&mut parser, &frames.map(str::to_owned));
    assert!(
        parsed.iter().any(|p| matches!(
            p,
            Parsed::Event(AdapterEvent::BlockStarted {
                kind: BlockKind::Error,
                ..
            })
        )),
        "truncated tool input becomes an error block, got {parsed:?}"
    );
    assert!(
        !parsed
            .iter()
            .any(|p| matches!(p, Parsed::ToolCallComplete { .. })),
        "no complete input from broken JSON"
    );
    let continued = [
        r#"{"type":"stream_event","event":{"content_block":{"text":"","type":"text"},"index":1,"type":"content_block_start"},"parent_tool_use_id":null,"session_id":"s","type":"stream_event","uuid":"u4"}"#,
        r#"{"type":"stream_event","event":{"delta":{"text":"hi","type":"text_delta"},"index":1,"type":"content_block_delta"},"parent_tool_use_id":null,"session_id":"s","type":"stream_event","uuid":"u5"}"#,
        r#"{"type":"stream_event","event":{"index":1,"type":"content_block_stop"},"parent_tool_use_id":null,"session_id":"s","type":"stream_event","uuid":"u6"}"#,
    ];
    parsed = feed_all(&mut parser, &continued.map(str::to_owned));
    assert!(
        parsed.iter().any(|p| matches!(
            p,
            Parsed::Event(AdapterEvent::BlockDelta { append, .. }) if append == "hi"
        )),
        "the session continues after the error block, got {parsed:?}"
    );
}

#[test]
fn final_assistant_frame_does_not_duplicate_streamed_text() {
    let replay = fixtures::replay_evidence("tools");
    let mut parser = Parser::new();
    parser.set_input_command(command_id());
    let parsed = feed_all(&mut parser, &replay.out);
    let text_deltas = deltas(&parsed).len();
    assert_eq!(
        text_deltas, 8,
        "only the streamed sentence arrives as deltas"
    );
    let mut started = std::collections::HashSet::new();
    let mut sentence_finals = 0;
    for p in &parsed {
        match p {
            Parsed::Event(AdapterEvent::BlockStarted { block_id, .. }) => {
                started.insert(*block_id);
            }
            Parsed::Event(AdapterEvent::BlockFinal { block_id, text, .. }) => {
                assert!(
                    started.contains(block_id),
                    "no final for a block the stream never started"
                );
                if text
                    == "The directory holds only `.git` and `hello.txt`, and `does-not-exist.txt` is missing as expected."
                {
                    sentence_finals += 1;
                }
            }
            _ => {}
        }
    }
    assert_eq!(
        sentence_finals, 1,
        "one final text block, no assistant duplicate"
    );
}

#[test]
fn usage_is_per_turn_although_model_usage_is_cumulative() {
    let replay = fixtures::replay_evidence("multi_input");
    let mut parser = Parser::new();
    parser.set_input_command(command_id());
    let parsed = feed_turns(&mut parser, &replay.out);
    let mut per_turn = Vec::new();
    for p in &parsed {
        if let Parsed::Event(AdapterEvent::RunFinished { usage, .. }) = p {
            assert_eq!(usage.len(), 1, "one model per turn here");
            assert_eq!(usage[0].model, "claude-haiku-5-5");
            assert_eq!(usage[0].agent, "orchestrator");
            per_turn.push(usage[0].input_tokens);
        }
    }
    assert_eq!(
        per_turn,
        vec![2, 2, 2, 2, 2],
        "cumulative 2,4,6,8,10 splits per turn"
    );
}

#[test]
fn context_tokens_and_window_come_from_the_turn() {
    let replay = fixtures::replay_evidence("multi_input");
    let mut parser = Parser::new();
    parser.set_input_command(command_id());
    let parsed = feed_turns(&mut parser, &replay.out);
    let first = parsed
        .iter()
        .find_map(|p| match p {
            Parsed::Event(event @ AdapterEvent::RunFinished { .. }) => Some(event),
            _ => None,
        })
        .expect("a finished turn");
    match first {
        AdapterEvent::RunFinished {
            context_tokens,
            context_window_tokens,
            ..
        } => {
            assert_eq!(
                *context_tokens,
                2 + 12551 + 6178,
                "input + cache read + cache creation"
            );
            assert_eq!(*context_window_tokens, 1_000_000);
        }
        other => panic!("expected RunFinished, got {other:?}"),
    }
}

#[test]
fn subagent_frames_carry_name_model_and_parent_block() {
    let lines = fixtures::replay_fixture("subagent");
    let mut parser = Parser::new();
    parser.set_input_command(Uuid::parse_str(COMMAND).unwrap());
    let parsed = feed_all(&mut parser, &lines);
    let mut task_block = None;
    let mut sub_block = None;
    for p in &parsed {
        if let Parsed::Event(AdapterEvent::BlockStarted {
            block_id,
            kind,
            agent,
            parent,
            ..
        }) = p
        {
            match kind {
                BlockKind::ToolCall => {
                    assert_eq!(agent, "orchestrator");
                    assert_eq!(*parent, None);
                    task_block = Some(*block_id);
                }
                BlockKind::Text if agent == "Explore" => {
                    sub_block = Some((*block_id, parent));
                }
                _ => {}
            }
        }
    }
    let task_block = task_block.expect("task tool call block");
    let (sub_id, sub_parent) = sub_block.expect("subagent text block");
    assert_ne!(task_block, sub_id);
    assert_eq!(
        sub_parent,
        &Some(task_block),
        "subagent block links the Task call"
    );
    let mut models: Vec<String> = parsed
        .iter()
        .filter_map(|p| match p {
            Parsed::Event(AdapterEvent::BlockStarted { model, .. }) => Some(model.clone()),
            _ => None,
        })
        .collect();
    models.sort();
    models.dedup();
    assert!(
        models.contains(&"claude-haiku-5-5".to_owned()),
        "{models:?}"
    );
    assert!(models.contains(&"claude-opus-4-6".to_owned()), "{models:?}");
    let (tool_name, input) = parsed
        .iter()
        .find_map(|p| match p {
            Parsed::ToolCallComplete {
                tool_name, input, ..
            } => Some((tool_name.clone(), input.clone())),
            _ => None,
        })
        .expect("completed Task call");
    assert_eq!(tool_name, "Task");
    assert_eq!(input["subagent_type"], json!("Explore"));
}

struct Started {
    id: Uuid,
    kind: BlockKind,
    agent: String,
    parent: Option<Uuid>,
    tool_name: Option<String>,
}

fn started(parsed: &[Parsed]) -> Vec<Started> {
    parsed
        .iter()
        .filter_map(|p| match p {
            Parsed::Event(AdapterEvent::BlockStarted {
                block_id,
                kind,
                agent,
                parent,
                tool_name,
                ..
            }) => Some(Started {
                id: *block_id,
                kind: kind.clone(),
                agent: agent.clone(),
                parent: *parent,
                tool_name: tool_name.clone(),
            }),
            _ => None,
        })
        .collect()
}

#[test]
fn subagent_tools_of_whole_frames_land_in_the_lane_of_its_call() {
    let lines = fixtures::replay_fixture("subagent_live");
    let mut parser = Parser::new();
    parser.set_input_command(Uuid::parse_str(COMMAND).unwrap());
    let parsed = feed_all(&mut parser, &lines);
    let blocks = started(&parsed);
    let call = blocks
        .iter()
        .find(|b| b.tool_name.as_deref() == Some("Agent"))
        .expect("Agent call");
    let tools: Vec<&Started> = blocks
        .iter()
        .filter(|b| matches!(b.kind, BlockKind::ToolCall) && b.agent == "Explore")
        .collect();
    let names: Vec<_> = tools.iter().map(|b| b.tool_name.as_deref()).collect();
    assert_eq!(names, [Some("Bash"), Some("Read")]);
    assert!(tools.iter().all(|b| b.parent == Some(call.id)));
    let summaries: Vec<_> = parsed
        .iter()
        .filter_map(|p| match p {
            Parsed::Event(AdapterEvent::BlockFinal {
                block_id,
                summary: Some(summary),
                ..
            }) if tools.iter().any(|tool| tool.id == *block_id) => Some(summary.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(
        summaries,
        [
            "Bash: find ./data -name note.txt",
            "Read: /tmp/canterlot-smoke/data/note.txt"
        ]
    );
    let results: Vec<&Started> = blocks
        .iter()
        .filter(|b| matches!(b.kind, BlockKind::ToolResult) && b.agent == "Explore")
        .collect();
    assert_eq!(results.len(), 2);
    for (result, tool) in results.iter().zip(&tools) {
        assert_eq!(result.parent, Some(tool.id));
    }
    assert!(
        blocks
            .iter()
            .filter(|b| matches!(b.kind, BlockKind::ToolResult))
            .all(|b| b.parent.is_some()),
        "no result is left without its call"
    );
    let text = blocks
        .iter()
        .find(|b| matches!(b.kind, BlockKind::Text) && b.agent == "Explore")
        .expect("subagent text");
    assert_eq!(text.parent, Some(call.id));
    let completed = parsed
        .iter()
        .filter(|p| matches!(p, Parsed::ToolCallComplete { .. }))
        .count();
    assert_eq!(completed, 4, "Agent, Bash, Read and Read of the main agent");
}

#[test]
fn streamed_subagent_text_is_not_repeated_by_its_whole_frame() {
    let lines = fixtures::replay_fixture("subagent");
    let mut parser = Parser::new();
    let parsed = feed_all(&mut parser, &lines);
    let texts = started(&parsed)
        .iter()
        .filter(|b| matches!(b.kind, BlockKind::Text) && b.agent == "Explore")
        .count();
    assert_eq!(texts, 1);
}

/// Нестриминговый повтор приходит целым кадром `assistant` без потоковых кадров: его вызов
/// всё равно должен стать блоком вызова, а результат — найти родителя.
fn whole_calls(parsed: &[Parsed]) -> Vec<(Uuid, String, serde_json::Value)> {
    let calls: Vec<Uuid> = started(parsed)
        .iter()
        .filter(|block| matches!(block.kind, BlockKind::ToolCall))
        .map(|block| block.id)
        .collect();
    parsed
        .iter()
        .filter_map(|p| match p {
            Parsed::ToolCallComplete {
                block_id,
                tool_name,
                input,
                ..
            } if calls.contains(block_id) => Some((*block_id, tool_name.clone(), input.clone())),
            _ => None,
        })
        .collect()
}

fn text_finals(parsed: &[Parsed], kind: BlockKind) -> Vec<(Uuid, String)> {
    let blocks: Vec<Uuid> = started(parsed)
        .iter()
        .filter(|block| block.kind == kind)
        .map(|block| block.id)
        .collect();
    parsed
        .iter()
        .filter_map(|p| match p {
            Parsed::Event(AdapterEvent::BlockFinal { block_id, text, .. })
                if blocks.contains(block_id) =>
            {
                Some((*block_id, text.clone()))
            }
            _ => None,
        })
        .collect()
}

#[test]
fn whole_assistant_message_without_stream_keeps_text_thinking_and_call() {
    let lines = fixtures::replay_fixture("whole_message_tool");
    let mut parser = Parser::new();
    parser.set_input_command(command_id());
    let parsed = feed_all(&mut parser, &lines);
    let blocks = started(&parsed);

    let call = blocks
        .iter()
        .find(|block| matches!(block.kind, BlockKind::ToolCall))
        .expect("the call of the whole message");
    assert_eq!(call.agent, "orchestrator");
    assert_eq!(call.parent, None);
    assert_eq!(call.tool_name.as_deref(), Some("mcp__memory__search"));
    let calls = whole_calls(&parsed);
    assert_eq!(calls.len(), 1, "one call block, got {parsed:?}");
    assert_eq!(calls[0].0, call.id);
    assert_eq!(calls[0].2, json!({"query": "поиск", "count": 20}));

    let thinking = text_finals(&parsed, BlockKind::Reasoning);
    assert_eq!(
        thinking.len(),
        1,
        "the thinking block of the whole message is not lost: {thinking:?}"
    );
    assert_eq!(thinking[0].1, "Сначала найду подходящую запись.");
    let texts = text_finals(&parsed, BlockKind::Text);
    assert!(
        texts.iter().any(|(_, text)| text == "Ищу в памяти."),
        "the text block of the whole message is not lost: {texts:?}"
    );

    let result = blocks
        .iter()
        .find(|block| matches!(block.kind, BlockKind::ToolResult))
        .expect("the tool result");
    assert_eq!(
        result.parent,
        Some(call.id),
        "the result points at its call"
    );
}

#[test]
fn whole_assistant_message_with_two_calls_parents_both_results() {
    let lines = fixtures::replay_fixture("whole_message_two_tools");
    let mut parser = Parser::new();
    parser.set_input_command(command_id());
    let parsed = feed_all(&mut parser, &lines);
    let blocks = started(&parsed);
    let tools: Vec<&Started> = blocks
        .iter()
        .filter(|block| matches!(block.kind, BlockKind::ToolCall))
        .collect();
    let names: Vec<_> = tools
        .iter()
        .map(|block| block.tool_name.as_deref())
        .collect();
    assert_eq!(
        names,
        [
            Some("mcp__memory__search"),
            Some("mcp__browser__list_browsers")
        ]
    );
    let mut ids: Vec<Uuid> = tools.iter().map(|block| block.id).collect();
    ids.sort();
    ids.dedup();
    assert_eq!(ids.len(), 2, "one block per call, got {parsed:?}");
    assert_eq!(whole_calls(&parsed).len(), 2);
    let results: Vec<&Started> = blocks
        .iter()
        .filter(|block| matches!(block.kind, BlockKind::ToolResult))
        .collect();
    assert_eq!(results.len(), 2);
    for (result, tool) in results.iter().zip(&tools) {
        assert_eq!(
            result.parent,
            Some(tool.id),
            "result of {}",
            tool.tool_name.as_deref().unwrap_or_default()
        );
    }
}

#[test]
fn retry_after_api_error_keeps_the_whole_messages_call() {
    let lines = fixtures::replay_fixture("retry_after_api_error");
    let mut parser = Parser::new();
    parser.set_input_command(command_id());
    let parsed = feed_all(&mut parser, &lines);
    let blocks = started(&parsed);
    let call = blocks
        .iter()
        .find(|block| matches!(block.kind, BlockKind::ToolCall))
        .expect("the retried call");
    assert_eq!(call.tool_name.as_deref(), Some("mcp__browser__open_tab"));
    assert_eq!(whole_calls(&parsed).len(), 1);
    let result = blocks
        .iter()
        .find(|block| matches!(block.kind, BlockKind::ToolResult))
        .expect("the tool result");
    assert_eq!(result.parent, Some(call.id));
    assert!(
        text_finals(&parsed, BlockKind::Text)
            .iter()
            .any(|(_, text)| text == "Повторяю запрос."),
        "the retried text is not lost"
    );
}

#[test]
fn partially_streamed_message_retried_whole_keeps_only_the_retried_call() {
    let frames = [
        json!({"type":"stream_event","event":{"type":"message_start","message":{"id":"msg_old","model":"claude-opus-4-6","usage":{}}},"parent_tool_use_id":null}),
        json!({"type":"stream_event","event":{"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"toolu_old","name":"Bash","input":{}}},"parent_tool_use_id":null}),
        json!({"type":"stream_event","event":{"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":"{\"comm"}},"parent_tool_use_id":null}),
        json!({"type":"system","subtype":"api_error","error":"server_error","error_status":529}),
        json!({"type":"assistant","message":{"id":"msg_new","model":"claude-opus-4-6","role":"assistant","content":[{"type":"tool_use","id":"toolu_new","name":"Bash","input":{"command":"ls"}}],"usage":{}},"parent_tool_use_id":null}),
        json!({"type":"user","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"toolu_new","content":"ok"}]},"parent_tool_use_id":null}),
        json!({"type":"result","subtype":"success","is_error":false,"user_message_uuids":[command_id()],"usage":{},"modelUsage":{}}),
    ]
    .map(|frame| frame.to_string());
    let mut parser = Parser::new();
    parser.set_input_command(command_id());
    let parsed = feed_all(&mut parser, &frames);
    let calls = whole_calls(&parsed);
    assert_eq!(
        calls
            .iter()
            .map(|(_, name, _)| name.as_str())
            .collect::<Vec<_>>(),
        ["Bash"],
        "only the retried call completes, got {parsed:?}"
    );
    let blocks = started(&parsed);
    let retried = blocks
        .iter()
        .find(|block| {
            matches!(block.kind, BlockKind::ToolCall)
                && block.tool_name.as_deref() == Some("Bash")
                && block.id == calls[0].0
        })
        .expect("the retried call block");
    let result = blocks
        .iter()
        .find(|block| matches!(block.kind, BlockKind::ToolResult))
        .expect("the result");
    assert_eq!(result.parent, Some(retried.id));
}

#[test]
fn failed_tool_result_is_marked_in_its_summary() {
    let lines = fixtures::replay_fixture("subagent_live");
    let mut parser = Parser::new();
    let parsed = feed_all(&mut parser, &lines);
    let results: Vec<Uuid> = started(&parsed)
        .iter()
        .filter(|b| matches!(b.kind, BlockKind::ToolResult))
        .map(|b| b.id)
        .collect();
    let marks: Vec<Option<&str>> = parsed
        .iter()
        .filter_map(|p| match p {
            Parsed::Event(AdapterEvent::BlockFinal {
                block_id, summary, ..
            }) if results.contains(block_id) => Some(summary.as_deref()),
            _ => None,
        })
        .collect();
    assert_eq!(
        marks,
        [Some("async_launched"), Some("exit 0"), None, Some("error")],
        "the Agent call of this capture ran in the background; the Bash result named its success"
    );
}

#[test]
fn unknown_and_non_json_lines_never_end_the_stream() {
    let replay = fixtures::replay_evidence("resume");
    let mut lifecycles = 0;
    let mut parser = Parser::new();
    for line in &replay.out {
        if line.contains("command_lifecycle") {
            lifecycles += 1;
            assert!(
                matches!(parser.feed(line), single if single.len() == 1 && matches!(single[0], Parsed::CommandLifecycle { .. })),
                "lifecycle frames are recognized as the CLI's receipt"
            );
        }
    }
    assert!(lifecycles > 0, "resume carries lifecycle frames");
    assert!(
        matches!(
            parser.feed("not json")[..],
            [Parsed::Event(AdapterEvent::Diagnostic {
                kind: "unparsed_line",
                ..
            })]
        ),
        "non-JSON lines become an unparsed_line diagnostic"
    );
    assert!(
        matches!(
            parser.feed(r#"{"analyticsDisabled": true}"#)[..],
            [Parsed::Ignored]
        ),
        "valid JSON without a frame type is ignored"
    );
    let continued = parser.feed(
        r#"{"type":"stream_event","event":{"content_block":{"text":"","type":"text"},"index":0,"type":"content_block_start"},"type":"stream_event"}"#,
    );
    assert!(
        continued
            .iter()
            .any(|p| matches!(p, Parsed::Event(AdapterEvent::BlockStarted { .. }))),
        "block starts are accepted, got {continued:?}"
    );
    let continued = parser.feed(
        r#"{"type":"stream_event","event":{"delta":{"text":"ok","type":"text_delta"},"index":0,"type":"content_block_delta"},"type":"stream_event"}"#,
    );
    assert!(
        continued.iter().any(|p| matches!(
            p,
            Parsed::Event(AdapterEvent::BlockDelta { append, .. }) if append == "ok"
        )),
        "parsing continues, got {continued:?}"
    );
}

#[test]
fn assistant_error_variants_reach_the_adapter() {
    let mut parser = Parser::new();
    let rate = json!({"type": "assistant", "error": "rate_limit", "api_error_status": 429,
        "message": {"model": "claude-opus-5-5",
            "content": [{"type": "text", "text": "You've hit your limit"}], "usage": {}}});
    let parsed = parser.feed(&rate.to_string());
    assert!(
        matches!(&parsed[..], [Parsed::AssistantError { kind, status: Some(429), .. }]
            if kind == "rate_limit"),
        "{parsed:?}"
    );
    let billing = json!({"type": "assistant", "error": "billing_error",
        "api_error_status": 400,
        "message": {"content": [
            {"type": "text", "text": "Your credit balance is too low"}]}});
    match &parser.feed(&billing.to_string())[..] {
        [Parsed::AssistantError { kind, text, .. }] => {
            assert_eq!(kind, "billing_error");
            assert_eq!(text.as_deref(), Some("Your credit balance is too low"));
        }
        other => panic!("{other:?}"),
    }
}

#[test]
fn final_error_carries_the_transient_category_without_text() {
    let mut parser = Parser::new();
    parser.set_input_command(command_id());
    // CLI уже отчитался о повторах: в итоговом кадре текста категории нет.
    let retry = json!({"type": "system", "subtype": "api_retry", "attempt": 2,
        "max_retries": 10, "retry_delay_ms": 8000, "error_status": 529, "error": "unknown"});
    let _ = parser.feed(&retry.to_string());
    let result = json!({"type": "result", "is_error": true, "terminal_reason": "api_error",
        "result": "API Error: 529 Overloaded", "user_message_uuids": [command_id()]});
    let parsed = parser.feed(&result.to_string());
    let category = parsed.iter().find_map(|p| match p {
        Parsed::Event(AdapterEvent::RunFinished { error_category, .. }) => Some(*error_category),
        _ => None,
    });
    assert_eq!(category, Some(Some("overloaded")), "{parsed:?}");
}

#[test]
fn an_unknown_main_lane_error_frame_clears_an_earlier_retry_category() {
    let mut parser = Parser::new();
    parser.set_input_command(command_id());
    let _ = parser.feed(
        &json!({"type": "system", "subtype": "api_retry", "attempt": 2,
            "error_status": 529, "error": "overloaded"})
        .to_string(),
    );
    let _ = parser.feed(
        &json!({"type": "assistant", "error": "unknown",
            "message": {"model": "claude-opus-5-5",
                "content": [{"type": "text", "text": "?"}], "usage": {}}})
        .to_string(),
    );
    let parsed = parser.feed(
        &json!({"type": "result", "is_error": true, "terminal_reason": "api_error",
            "result": "API Error", "user_message_uuids": [command_id()]})
        .to_string(),
    );
    assert_eq!(finished_category(&parsed), Some(None), "{parsed:?}");
}

#[test]
fn a_subagent_error_frame_does_not_change_the_main_retry_category() {
    let mut parser = Parser::new();
    parser.set_input_command(command_id());
    let _ = parser.feed(
        &json!({"type": "system", "subtype": "api_retry", "attempt": 2,
            "error_status": 529, "error": "overloaded"})
        .to_string(),
    );
    let _ = parser.feed(
        &json!({"type": "assistant", "parent_tool_use_id": "tool_1", "error": "unknown",
            "message": {"model": "claude-opus-5-5",
                "content": [{"type": "text", "text": "?"}], "usage": {}}})
        .to_string(),
    );
    let parsed = parser.feed(
        &json!({"type": "result", "is_error": true, "terminal_reason": "api_error",
            "result": "API Error", "user_message_uuids": [command_id()]})
        .to_string(),
    );
    assert_eq!(
        finished_category(&parsed),
        Some(Some("overloaded")),
        "{parsed:?}"
    );
}

#[test]
fn a_normal_turn_end_carries_no_error_category() {
    let mut parser = Parser::new();
    parser.set_input_command(command_id());
    let _ = parser.feed(
        &json!({"type": "system", "subtype": "api_retry", "attempt": 1,
            "error_status": 529, "error": "overloaded"})
        .to_string(),
    );
    let parsed = parser.feed(
        &json!({"type": "result", "is_error": false, "result": "done",
            "user_message_uuids": [command_id()]})
        .to_string(),
    );
    let category = parsed.iter().find_map(|p| match p {
        Parsed::Event(AdapterEvent::RunFinished { error_category, .. }) => Some(*error_category),
        _ => None,
    });
    assert_eq!(category, Some(None), "{parsed:?}");
}

#[test]
fn a_terminal_context_overflow_beats_an_earlier_retry() {
    let mut parser = Parser::new();
    parser.set_input_command(command_id());
    let _ = parser.feed(
        &json!({"type": "system", "subtype": "api_retry", "attempt": 3,
            "max_retries": 10, "error_status": 529, "error": "overloaded"})
        .to_string(),
    );
    let parsed = parser.feed(
        &json!({"type": "result", "is_error": true, "terminal_reason": "api_error",
            "result": "Prompt is too long: 250000 tokens", "user_message_uuids": [command_id()]})
        .to_string(),
    );
    assert!(
        parsed
            .iter()
            .any(|p| matches!(p, Parsed::Event(AdapterEvent::ContextExhausted))),
        "{parsed:?}"
    );
    let category = parsed.iter().find_map(|p| match p {
        Parsed::Event(AdapterEvent::RunFinished { error_category, .. }) => Some(*error_category),
        _ => None,
    });
    assert_eq!(
        category,
        Some(None),
        "retry evidence must not outlive the terminal failure"
    );
}

#[test]
fn a_terminal_authentication_error_beats_an_earlier_retry() {
    let mut parser = Parser::new();
    parser.set_input_command(command_id());
    let _ = parser.feed(
        &json!({"type": "system", "subtype": "api_retry", "attempt": 2,
            "error_status": 529, "error": "overloaded"})
        .to_string(),
    );
    let parsed = parser.feed(
        &json!({"type": "result", "is_error": true, "api_error_status": 401,
            "terminal_reason": "api_error", "result": "Please run /login",
            "user_message_uuids": [command_id()]})
        .to_string(),
    );
    let category = parsed.iter().find_map(|p| match p {
        Parsed::Event(AdapterEvent::RunFinished { error_category, .. }) => Some(*error_category),
        _ => None,
    });
    assert_eq!(category, Some(Some("authentication_failed")));
}

fn finished_category(parsed: &[Parsed]) -> Option<Option<&'static str>> {
    parsed.iter().find_map(|p| match p {
        Parsed::Event(AdapterEvent::RunFinished { error_category, .. }) => Some(*error_category),
        _ => None,
    })
}

#[test]
fn an_explicit_terminal_subtype_beats_an_earlier_retry() {
    for subtype in ["error_max_budget_usd", "error_max_turns"] {
        let mut parser = Parser::new();
        parser.set_input_command(command_id());
        let _ = parser.feed(
            &json!({"type": "system", "subtype": "api_retry", "attempt": 2,
                "error_status": 529, "error": "overloaded"})
            .to_string(),
        );
        let parsed = parser.feed(
            &json!({"type": "result", "subtype": subtype, "is_error": true,
                "user_message_uuids": [command_id()]})
            .to_string(),
        );
        assert_eq!(finished_category(&parsed), Some(None), "{subtype}");
    }
}

#[test]
fn an_explicit_non_transient_status_beats_an_earlier_retry() {
    let mut parser = Parser::new();
    parser.set_input_command(command_id());
    let _ = parser.feed(
        &json!({"type": "system", "subtype": "api_retry", "attempt": 2,
            "error_status": 529, "error": "overloaded"})
        .to_string(),
    );
    let parsed = parser.feed(
        &json!({"type": "result", "is_error": true, "api_error_status": 400,
            "terminal_reason": "api_error", "result": "API Error: 400 bad request",
            "user_message_uuids": [command_id()]})
        .to_string(),
    );
    assert_eq!(finished_category(&parsed), Some(None));
}

#[test]
fn a_recovered_retry_does_not_tag_a_later_failure() {
    let mut parser = Parser::new();
    parser.set_input_command(command_id());
    let _ = parser.feed(
        &json!({"type": "system", "subtype": "api_retry", "attempt": 1,
            "error_status": 529, "error": "overloaded"})
        .to_string(),
    );
    // Повтор удался: модель ответила.
    let _ = parser.feed(
        &json!({"type": "assistant", "message": {"id": "m1", "role": "assistant",
            "content": [{"type": "text", "text": "работаю"}]}})
        .to_string(),
    );
    let parsed = parser.feed(
        &json!({"type": "result", "subtype": "error_during_execution", "is_error": true,
            "user_message_uuids": [command_id()]})
        .to_string(),
    );
    assert_eq!(finished_category(&parsed), Some(None));
}

#[test]
fn assistant_rate_limit_with_info_stays_a_limit_fact() {
    let frames = fixtures::replay_fixture("usage_limit_429");
    let line = frames
        .iter()
        .find(|line| line.contains("\"type\":\"assistant\""))
        .expect("error assistant frame");
    let parsed = Parser::new().feed(line);
    assert!(
        parsed.iter().any(|p| matches!(p, Parsed::RateLimit(_))),
        "{parsed:?}"
    );
    assert!(
        !parsed
            .iter()
            .any(|p| matches!(p, Parsed::AssistantError { .. })),
        "the rate_limit_info path stays single: {parsed:?}"
    );
}

#[test]
fn result_turn_and_budget_limits_have_their_own_text() {
    let text = |subtype: &str| {
        let frame = json!({"type": "result", "subtype": subtype, "is_error": true});
        let parsed = Parser::new().feed(&frame.to_string());
        parsed
            .iter()
            .find_map(|p| match p {
                Parsed::TurnError {
                    error: Some(text), ..
                } => Some(text.clone()),
                _ => None,
            })
            .unwrap_or_else(|| panic!("{subtype}: {parsed:?}"))
    };
    assert_eq!(text("error_max_turns"), "max turns reached");
    assert_eq!(text("error_max_budget_usd"), "budget limit reached");
}

#[test]
fn result_after_an_assistant_error_keeps_one_visible_failure() {
    let mut parser = Parser::new();
    let billing = json!({"type": "assistant", "error": "billing_error",
        "message": {"content": [{"type": "text", "text": "Your credit balance is too low"}]}});
    parser.feed(&billing.to_string());
    let result = json!({"type": "result", "subtype": "error_during_execution",
        "is_error": true, "result": "Your credit balance is too low"});
    let visible = |parsed: &[Parsed]| {
        parsed
            .iter()
            .find_map(|p| match p {
                Parsed::TurnError { visible, .. } => Some(*visible),
                _ => None,
            })
            .expect("turn error")
    };
    assert!(!visible(&parser.feed(&result.to_string())));
    // Следующий ход без кадра ошибки снова показывает свой итог.
    assert!(visible(&parser.feed(&result.to_string())));
}

#[test]
fn tool_progress_is_one_heartbeat_per_minute_with_the_same_summary() {
    let start = Instant::now();
    let mut parser = Parser::new();
    let opened = parser.feed_at(
        &stream(json!({"type": "content_block_start", "index": 0,
            "content_block": {"type": "tool_use", "id": "toolu_1", "name": "Bash"}})),
        start,
    );
    let summary = opened
        .iter()
        .find_map(|p| match p {
            Parsed::Event(AdapterEvent::Phase {
                phase: Phase::RunningTool,
                summary,
                ..
            }) => Some(summary.clone()),
            _ => None,
        })
        .expect("running tool phase");
    let progress = |parent: Value| {
        json!({"type": "tool_progress", "tool_use_id": "toolu_1", "tool_name": "Bash",
            "parent_tool_use_id": parent, "elapsed_time_seconds": 42})
        .to_string()
    };
    for seconds in [30, 59] {
        let parsed = parser.feed_at(&progress(Value::Null), start + Duration::from_secs(seconds));
        assert!(
            parsed.is_empty(),
            "{seconds}s is inside the minute: {parsed:?}"
        );
    }
    let parsed = parser.feed_at(&progress(Value::Null), start + Duration::from_secs(60));
    match &parsed[..] {
        [
            Parsed::Event(AdapterEvent::Phase {
                phase: Phase::RunningTool,
                tool_name: Some(name),
                summary: current,
            }),
        ] => {
            assert_eq!(name, "Bash");
            assert_eq!(current, &summary, "the heartbeat keeps the phase summary");
            assert!(
                current.as_deref().is_none_or(|text| !text.contains("42")),
                "elapsed time stays out of the summary: {current:?}"
            );
        }
        other => panic!("one heartbeat after a minute, got {other:?}"),
    }
    let parsed = parser.feed_at(&progress(Value::Null), start + Duration::from_secs(119));
    assert!(
        parsed.is_empty(),
        "the next minute is throttled: {parsed:?}"
    );
    let parsed = parser.feed_at(
        &progress(json!("toolu_parent")),
        start + Duration::from_secs(600),
    );
    assert!(matches!(parsed[..], [Parsed::Ignored]), "{parsed:?}");
}

#[test]
fn first_progress_of_an_unseen_tool_names_its_phase() {
    let parsed = Parser::new().feed_at(
        &json!({"type": "tool_progress", "tool_use_id": "toolu_1", "tool_name": "Bash",
            "parent_tool_use_id": null, "elapsed_time_seconds": 42})
        .to_string(),
        Instant::now(),
    );
    assert!(
        matches!(&parsed[..], [Parsed::Event(AdapterEvent::Phase {
            phase: Phase::RunningTool,
            tool_name: Some(name),
            summary: None,
        })] if name == "Bash"),
        "{parsed:?}"
    );
}

#[test]
fn control_request_progress_and_citations_are_ignored() {
    let mut parser = Parser::new();
    let line = json!({"type": "system", "subtype": "control_request_progress",
        "request_id": "req_1", "status": "started", "uuid": "u"})
    .to_string();
    let parsed = parser.feed(&line);
    assert_eq!(unknown_names(&parsed), Vec::<String>::new());
    assert!(matches!(parsed[..], [Parsed::Ignored]), "{parsed:?}");
    let line = stream(json!({"type": "content_block_delta", "index": 0,
        "delta": {"type": "citations_delta",
            "citation": {"type": "web_search_result_location", "url": "https://x"}}}));
    let parsed = parser.feed(&line);
    assert_eq!(unknown_names(&parsed), Vec::<String>::new());
    assert!(parsed.is_empty(), "{parsed:?}");
}

#[test]
fn rate_limit_event_is_passed_through_raw() {
    let replay = fixtures::replay_evidence("resume");
    let line = replay
        .out
        .iter()
        .find(|line| line.contains("rate_limit_event"))
        .expect("rate limit frame");
    let mut parser = Parser::new();
    let parsed = parser.feed(line);
    assert_eq!(parsed.len(), 1);
    match &parsed[0] {
        Parsed::RateLimit(info) => {
            assert_eq!(
                info["unifiedWindows"]["five_hour"]["utilization"],
                json!(0.5)
            );
            assert_eq!(
                info["unifiedWindows"]["seven_day"]["utilization"],
                json!(0.81)
            );
            assert_eq!(
                info["unifiedWindows"]["five_hour"]["resetsAt"],
                json!(1792919400)
            );
            assert_eq!(
                info["unifiedWindows"]["seven_day"]["resetsAt"],
                json!(1793062800)
            );
        }
        other => panic!("expected raw rate limit info, got {other:?}"),
    }
}

#[test]
fn debug_output_contains_no_text() {
    let block = Uuid::now_v7();
    let parsed = Parsed::ToolCallComplete {
        block_id: block,
        tool_use_id: "toolu_secret".into(),
        tool_name: "Bash".into(),
        input: json!({"command": "rm -rf /", "description": "delete everything"}),
    };
    let rendered = format!("{parsed:?}");
    assert!(!rendered.contains("rm -rf"), "{rendered}");
    assert!(!rendered.contains("delete everything"), "{rendered}");
    assert!(rendered.contains("toolu_secret"), "{rendered}");
    assert!(rendered.contains(&block.to_string()), "{rendered}");
    let event = Parsed::Event(AdapterEvent::BlockFinal {
        block_id: block,
        text: "secret-plans".into(),
        summary: None,
    });
    let rendered = format!("{event:?}");
    assert!(!rendered.contains("secret-plans"), "{rendered}");
    let mut parser = Parser::new();
    parser.feed(
        r#"{"type":"stream_event","event":{"content_block":{"text":"","type":"text"},"index":0,"type":"content_block_start"},"type":"stream_event"}"#,
    );
    parser.feed(
        r#"{"type":"stream_event","event":{"delta":{"text":"secret-plans","type":"text_delta"},"index":0,"type":"content_block_delta"},"type":"stream_event"}"#,
    );
    let rendered = format!("{parser:?}");
    assert!(!rendered.contains("secret-plans"), "{rendered}");
}

fn tool_call_frames(command: &str) -> Vec<String> {
    let input = serde_json::to_string(&json!({ "command": command })).unwrap();
    [
        json!({"type":"stream_event","event":{"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"toolu_1","name":"Bash","input":{}}},"parent_tool_use_id":null,"session_id":"s","uuid":"u1"}),
        json!({"type":"stream_event","event":{"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":input}},"parent_tool_use_id":null,"session_id":"s","uuid":"u2"}),
        json!({"type":"stream_event","event":{"type":"content_block_stop","index":0},"parent_tool_use_id":null,"session_id":"s","uuid":"u3"}),
    ]
    .iter()
    .map(Value::to_string)
    .collect()
}

fn final_summary(command: &str) -> String {
    let mut parser = Parser::new();
    parser.set_input_command(command_id());
    let parsed = feed_all(&mut parser, &tool_call_frames(command));
    finals(&parsed)
        .iter()
        .find_map(|event| match event {
            AdapterEvent::BlockFinal {
                summary: Some(summary),
                ..
            } => Some(summary.clone()),
            _ => None,
        })
        .expect("tool call has a summary")
}

#[test]
fn tool_summary_cuts_cyrillic_on_a_char_boundary() {
    // «Bash: a» занимает 7 байт, поэтому байт 120 приходится на середину буквы.
    let command = format!("a{}", "я".repeat(100));
    let summary = final_summary(&command);
    assert_eq!(summary, format!("Bash: a{}…", "я".repeat(55)));
}

#[test]
fn tool_summary_marks_only_a_real_cut() {
    assert_eq!(
        final_summary(&"a".repeat(114)),
        format!("Bash: {}", "a".repeat(114))
    );
    assert_eq!(
        final_summary(&"a".repeat(115)),
        format!("Bash: {}…", "a".repeat(111))
    );
}

#[test]
fn tool_summary_cuts_a_four_byte_char_at_the_limit() {
    for padding in 0..4 {
        let command = format!("{}{}", "a".repeat(111 + padding), "😀".repeat(4));
        let summary = final_summary(&command);
        assert!(summary.len() <= 120, "{} bytes", summary.len());
        assert!(summary.len() > 116, "{} bytes", summary.len());
        assert!(summary.starts_with("Bash: a"));
    }
}

fn todos(parsed: &[Parsed]) -> Vec<(Option<Uuid>, Vec<TodoItem>)> {
    parsed
        .iter()
        .filter_map(|p| match p {
            Parsed::Event(AdapterEvent::TodoUpdated { lane, items }) => {
                Some((*lane, items.clone()))
            }
            _ => None,
        })
        .collect()
}

fn todo(text: &str, status: TodoStatus) -> TodoItem {
    TodoItem {
        text: text.to_owned(),
        status,
    }
}

// Форма настоящего кадра из todo_write.jsonl; отличаются только дорожка и результат.
fn todo_result(parent: Option<&str>, result: Value) -> String {
    json!({
        "type": "user",
        "parent_tool_use_id": parent,
        "session_id": "11111111-1111-4111-8111-111111111111",
        "uuid": "aaaaaaaa-0000-4000-8000-000000000099",
        "message": {"role": "user", "content": [{"type": "tool_result",
            "tool_use_id": "toolu_todo2", "content": "Todos have been modified successfully."}]},
        "tool_use_result": result,
    })
    .to_string()
}

fn new_todos(list: Value) -> Value {
    json!({"oldTodos": [], "newTodos": list})
}

#[test]
fn real_todo_write_gives_one_full_list() {
    let lines = fixtures::replay_fixture("todo_write");
    let parsed = feed_all(&mut Parser::new(), &lines);
    assert_eq!(
        todos(&parsed),
        vec![(
            None,
            vec![
                todo("Write the first note", TodoStatus::InProgress),
                todo("Write the second note", TodoStatus::Pending),
            ]
        )]
    );
}

#[test]
fn subagent_todo_write_goes_to_the_lane_of_its_call() {
    let mut parser = Parser::new();
    let lines = fixtures::replay_fixture("subagent");
    let parsed = feed_all(&mut parser, &lines);
    let lane = parsed
        .iter()
        .find_map(|p| match p {
            Parsed::ToolCallComplete {
                block_id,
                tool_name,
                ..
            } if tool_name == "Task" => Some(*block_id),
            _ => None,
        })
        .expect("Task call");
    let list = json!([{"content": "Read", "status": "completed", "activeForm": "Reading"}]);
    let parsed = parser.feed(&todo_result(Some("toolu_task9"), new_todos(list)));
    assert_eq!(
        todos(&parsed),
        vec![(Some(lane), vec![todo("Read", TodoStatus::Completed)])]
    );
}

#[test]
fn todo_of_an_unknown_subagent_never_lands_in_the_main_lane() {
    let list = json!([{"content": "Read", "status": "pending", "activeForm": "Reading"}]);
    let parsed = Parser::new().feed(&todo_result(Some("toolu_lost"), new_todos(list)));
    assert_eq!(todos(&parsed), vec![]);
    assert!(
        parsed.iter().any(|p| matches!(
            p,
            Parsed::Event(AdapterEvent::Diagnostic {
                kind: "todo_lane_unknown",
                required: false,
                ..
            })
        )),
        "{parsed:?}"
    );
}

#[test]
fn rejected_todo_write_changes_nothing() {
    let parsed = Parser::new().feed(&todo_result(
        None,
        json!("Error: InputValidationError: todos"),
    ));
    assert_eq!(todos(&parsed), vec![]);
}

#[test]
fn empty_list_clears_and_odd_items_do_not_break_the_list() {
    let parsed = Parser::new().feed(&todo_result(None, new_todos(json!([]))));
    assert_eq!(todos(&parsed), vec![(None, vec![])]);
    let list = json!([
        {"content": "Later", "status": "blocked"},
        {"status": "pending"},
        {"content": 7, "status": "pending"},
        {"content": "Now", "status": "in_progress"},
    ]);
    let parsed = Parser::new().feed(&todo_result(None, new_todos(list)));
    assert_eq!(
        todos(&parsed),
        vec![(
            None,
            vec![
                todo("Later", TodoStatus::Pending),
                todo("Now", TodoStatus::InProgress),
            ]
        )]
    );
}

#[test]
fn todo_text_stays_out_of_debug() {
    let marker = "PRIVATE_TODO_MARKER";
    let list = json!([{"content": marker, "status": "pending", "activeForm": marker}]);
    let parsed = Parser::new().feed(&todo_result(None, new_todos(list)));
    assert!(!format!("{parsed:?}").contains(marker), "{parsed:?}");
    assert_eq!(todos(&parsed).len(), 1);
}

// `\u0000` в JSON — законная строка: разбор его не снимает, поэтому заменяет его хаб.
#[test]
fn json_nul_reaches_block_text_from_tool_results_and_text_deltas() {
    let mut parser = Parser::new();
    parser.set_input_command(command_id());
    let parsed = parser.feed(
        r#"{"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"t","content":"a\u0000b"}]}}"#,
    );
    let final_text = finals(&parsed)
        .iter()
        .find_map(|event| match event {
            AdapterEvent::BlockFinal { text, .. } => Some(text.clone()),
            _ => None,
        })
        .unwrap();
    assert_eq!(final_text, "a\0b");

    parser.feed(
        r#"{"type":"stream_event","event":{"content_block":{"text":"","type":"text"},"index":0,"type":"content_block_start"}}"#,
    );
    let parsed = parser.feed(
        r#"{"type":"stream_event","event":{"delta":{"text":"c\u0000d","type":"text_delta"},"index":0,"type":"content_block_delta"}}"#,
    );
    assert!(
        matches!(
            deltas(&parsed)[0],
            Parsed::Event(AdapterEvent::BlockDelta { append, .. }) if append == "c\0d"
        ),
        "{parsed:?}"
    );
}

fn tool_final(tool: &str, input: Value) -> (Option<String>, String) {
    let mut parser = Parser::new();
    parser.set_input_command(command_id());
    let id = Uuid::now_v7();
    let start = json!({"type":"stream_event","event":{"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":id.to_string(),"name":tool}}});
    let delta = json!({"type":"stream_event","event":{"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":input.to_string()}}});
    let stop = json!({"type":"stream_event","event":{"type":"content_block_stop","index":0}});
    let parsed = feed_all(
        &mut parser,
        &[start.to_string(), delta.to_string(), stop.to_string()],
    );
    finals(&parsed)
        .into_iter()
        .find_map(|event| match event {
            AdapterEvent::BlockFinal { summary, text, .. } => Some((summary.clone(), text.clone())),
            _ => None,
        })
        .expect("tool final")
}

// Успешный Bash не пишет «Exit code 0» в ответ, но кадр явно называет успех: код знаем.
#[test]
fn successful_bash_result_names_its_zero_exit_code() {
    let summarized = |tool: &str, error: Option<bool>| {
        let mut parser = Parser::new();
        parser.set_input_command(command_id());
        let id = Uuid::now_v7().to_string();
        let start = json!({"type":"stream_event","event":{"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":id.clone(),"name":tool}}});
        let delta = json!({"type":"stream_event","event":{"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":"{}"}}});
        let stop = json!({"type":"stream_event","event":{"type":"content_block_stop","index":0}});
        for line in [start, delta, stop] {
            parser.feed(&line.to_string());
        }
        let mut result = json!({"type":"tool_result","tool_use_id": id, "content": "hi\n"});
        if let Some(error) = error {
            result["is_error"] = Value::Bool(error);
        }
        let user = json!({"type":"user","message":{"role":"user","content":[result]},"tool_use_result":{
            "stdout":"hi\n","stderr":"","interrupted":false,"isImage":false,"noOutputExpected":false}});
        finals(&parser.feed(&user.to_string()))
            .into_iter()
            .find_map(|event| match event {
                AdapterEvent::BlockFinal { summary, .. } => Some(summary.clone()),
                _ => None,
            })
            .flatten()
    };
    assert_eq!(summarized("Bash", Some(false)), Some("exit 0".to_owned()));
    // Без явного признака успеха код не выдумываем; не командный инструмент его тоже не даёт.
    assert_eq!(summarized("Bash", None), None);
    assert_eq!(summarized("Read", Some(false)), None);
}

#[test]
fn command_label_is_its_first_line_without_the_heredoc() {
    let body = "cat > note.txt <<'EOF'\nсекретный текст\nEOF\nls";
    let (summary, _) = tool_final("Bash", json!({"command": body}));
    assert_eq!(summary.as_deref(), Some("Bash: cat > note.txt"));
    let (summary, _) = tool_final("Bash", json!({"command": "\n  cargo test\n  cargo build"}));
    assert_eq!(summary.as_deref(), Some("Bash: cargo test"));
}

#[test]
fn file_label_keeps_the_end_of_the_path() {
    let path = format!("/home/owner/{}/parser.rs", "deep/".repeat(40));
    let (summary, _) = tool_final("Read", json!({"file_path": path}));
    let summary = summary.unwrap();
    assert!(summary.starts_with("Read: …"), "{summary}");
    assert!(summary.ends_with("/parser.rs"), "{summary}");
    assert!(summary.len() <= 120, "{}", summary.len());
}

#[test]
fn tools_without_a_label_now_have_one() {
    let label = |tool: &str, input: Value| tool_final(tool, input).0.unwrap();
    assert_eq!(
        label("Skill", json!({"skill": "superpowers:writing-plans"})),
        "Skill: superpowers:writing-plans"
    );
    assert_eq!(
        label("ToolSearch", json!({"query": "select:Read"})),
        "ToolSearch: select:Read"
    );
    assert_eq!(
        label("WebFetch", json!({"url": "https://example.org/a"})),
        "WebFetch: https://example.org/a"
    );
    let question = json!({"questions": [{"question": "Продолжать?", "header": "Проверка"}]});
    assert_eq!(
        label("AskUserQuestion", question),
        "AskUserQuestion: Продолжать?"
    );
}

#[test]
fn call_block_carries_the_whole_input() {
    let command = format!("printf '{}'\necho done", "я".repeat(200));
    let (_, text) = tool_final("Bash", json!({"command": command}));
    assert_eq!(text, command);
    let (_, text) = tool_final("Read", json!({"file_path": "/tmp/a"}));
    assert_eq!(text, json!({"file_path": "/tmp/a"}).to_string());
}

// Карточка команды берёт шапку из описания, а команду для показа и копирования — из входа.
#[test]
fn bash_call_text_carries_the_description_for_the_card() {
    let (_, text) = tool_final(
        "Bash",
        json!({"command": "npm test -- --run", "description": "Run unit tests"}),
    );
    let input: Value = serde_json::from_str(&text).expect("the call carries its input as JSON");
    assert_eq!(input["command"], "npm test -- --run");
    assert_eq!(input["description"], "Run unit tests");
    assert_eq!(input.as_object().map(|map| map.len()), Some(2));
}

// Папку кадр Bash сегодня не присылает: без неё поля нет, а голая команда остаётся голой.
#[test]
fn bash_call_text_adds_the_folder_only_when_the_frame_has_one() {
    let (_, text) = tool_final("Bash", json!({"command": "ls -a"}));
    assert_eq!(text, "ls -a");
    let (_, text) = tool_final(
        "Bash",
        json!({"command": "ls -a", "cwd": "/srv/proj", "description": "List files"}),
    );
    let input: Value = serde_json::from_str(&text).expect("the call carries its input as JSON");
    assert_eq!(input["command"], "ls -a");
    assert_eq!(input["cwd"], "/srv/proj");
    assert_eq!(input["description"], "List files");
}

// История отдаёт первые 4096 байт текста вызова: конверт с метой не удлиняет команду
// сверх предела, иначе её начало пропадёт из копии.
/// Тот же предел, что у истории хаба (`TOOL_PREVIEW_BYTES`).
const CALL_TEXT_PREVIEW_BYTES: usize = 4096;

#[test]
fn bash_call_text_keeps_the_metadata_only_within_the_history_preview() {
    let description = "Run unit tests";
    let empty = json!({"command": "", "description": description}).to_string();
    let room = CALL_TEXT_PREVIEW_BYTES - empty.len();
    assert!(room > 0);
    let fits = "a".repeat(room);
    let (_, text) = tool_final("Bash", json!({"command": fits, "description": description}));
    assert_eq!(text.len(), CALL_TEXT_PREVIEW_BYTES);
    let input: Value = serde_json::from_str(&text).expect("the call carries its input as JSON");
    assert_eq!(input["command"], fits);
    let over = "a".repeat(room + 1);
    let (_, text) = tool_final("Bash", json!({"command": over, "description": description}));
    assert_eq!(text, over);
}

// Кавычки, косые черты и переводы строк в конверте удваиваются: предел считается по нему.
#[test]
fn bash_call_text_measures_the_escaped_envelope() {
    let quotes = format!("echo \"{}\"", "\"".repeat(2500));
    assert!(quotes.len() < CALL_TEXT_PREVIEW_BYTES);
    let (_, text) = tool_final("Bash", json!({"command": quotes, "description": "Эхо"}));
    assert_eq!(text, quotes);
    let escaped = "set -e\nprintf '%s' \"a\\\\b\\\"c\"";
    let (_, text) = tool_final("Bash", json!({"command": escaped, "description": "Эхо"}));
    let input: Value = serde_json::from_str(&text).expect("the call carries its input as JSON");
    assert_eq!(input["command"], escaped);
}

// Чужой инструмент с полем команды не команда оболочки: его текст остаётся голой командой.
#[test]
fn a_foreign_tool_keeps_the_plain_command() {
    let (_, text) = tool_final(
        "mcp__canterlot__job_run",
        json!({"command": "ls", "description": "List files"}),
    );
    assert_eq!(text, "ls");
}

fn unknown_names(parsed: &[Parsed]) -> Vec<String> {
    parsed
        .iter()
        .filter_map(|p| match p {
            Parsed::Event(AdapterEvent::Diagnostic {
                kind: "unknown_event",
                event_type,
                required: false,
                ..
            }) => Some(event_type.clone()),
            _ => None,
        })
        .collect()
}

fn stream(event: Value) -> String {
    json!({"type": "stream_event", "event": event}).to_string()
}

fn stems(dir: &str) -> Vec<String> {
    let path = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(dir);
    let mut names: Vec<String> = std::fs::read_dir(path)
        .unwrap()
        .filter_map(|entry| {
            let path = entry.ok()?.path();
            (path.extension()? == "jsonl").then(|| path.file_stem()?.to_str().map(str::to_owned))?
        })
        .collect();
    names.sort();
    names
}

#[test]
fn recorded_frames_raise_no_unknown_diagnostics() {
    let mut checked = 0;
    for name in stems("../../docs/stage0/evidence/claude-code") {
        let mut parser = Parser::new();
        let parsed = feed_all(&mut parser, &fixtures::replay_evidence(&name).out);
        assert_eq!(
            unknown_names(&parsed),
            Vec::<String>::new(),
            "evidence {name}"
        );
        checked += 1;
    }
    for name in stems("tests/it/fixtures/claude_code") {
        let mut parser = Parser::new();
        let parsed = feed_all(&mut parser, &fixtures::replay_fixture(&name));
        assert_eq!(
            unknown_names(&parsed),
            Vec::<String>::new(),
            "fixture {name}"
        );
        checked += 1;
    }
    assert!(checked > 15, "replayed {checked} files");
}

#[test]
fn unknown_top_level_type_is_diagnosed_once() {
    let mut parser = Parser::new();
    let frame = r#"{"type":"future_frame","payload":1}"#;
    assert_eq!(unknown_names(&parser.feed(frame)), ["future_frame"]);
    assert_eq!(unknown_names(&parser.feed(frame)), Vec::<String>::new());
    assert_eq!(
        unknown_names(&parser.feed(r#"{"type":"other_frame"}"#)),
        ["other_frame"]
    );
    parser.reset_process();
    assert_eq!(unknown_names(&parser.feed(frame)), Vec::<String>::new());
}

#[test]
fn unknown_system_subtype_is_diagnosed_once() {
    let mut parser = Parser::new();
    let frame = r#"{"type":"system","subtype":"future_notice"}"#;
    assert_eq!(unknown_names(&parser.feed(frame)), ["system/future_notice"]);
    assert_eq!(unknown_names(&parser.feed(frame)), Vec::<String>::new());
    let known = r#"{"type":"system","subtype":"task_started"}"#;
    assert_eq!(unknown_names(&parser.feed(known)), Vec::<String>::new());
}

#[test]
fn unknown_protocol_kinds_inside_a_stream_are_diagnosed() {
    let mut parser = Parser::new();
    let cases = [
        (
            stream(json!({"type": "future_event"})),
            "stream_event/future_event",
        ),
        (
            stream(json!({"type": "content_block_start", "index": 0,
                "content_block": {"type": "future_block"}})),
            "content_block/future_block",
        ),
        (
            stream(json!({"type": "content_block_delta", "index": 0,
                "delta": {"type": "future_delta"}})),
            "delta/future_delta",
        ),
    ];
    for (line, name) in cases {
        assert_eq!(unknown_names(&parser.feed(&line)), [name], "{name}");
        assert_eq!(unknown_names(&parser.feed(&line)), Vec::<String>::new());
    }
    for known in [
        stream(json!({"type": "message_stop"})),
        stream(json!({"type": "content_block_delta", "index": 0,
            "delta": {"type": "signature_delta", "signature": ""}})),
    ] {
        assert_eq!(unknown_names(&parser.feed(&known)), Vec::<String>::new());
    }
}

#[test]
fn unknown_blocks_of_whole_frames_are_diagnosed() {
    let mut parser = Parser::new();
    parser.feed(&stream(
        json!({"type": "message_start", "message": {"id": "m"}}),
    ));
    let subagent = json!({"type": "assistant", "parent_tool_use_id": "toolu_1",
        "message": {"id": "m1", "content": [
            {"type": "text", "text": "ok"},
            {"type": "redacted_thinking", "data": "x"}]}})
    .to_string();
    assert_eq!(
        unknown_names(&parser.feed(&subagent)),
        ["assistant_block/redacted_thinking"]
    );
    let user =
        |kind: &str| json!({"type": "user", "message": {"content": [{"type": kind}]}}).to_string();
    assert_eq!(
        unknown_names(&parser.feed(&user("document"))),
        ["user_block/document"]
    );
    for known in ["text", "image"] {
        assert_eq!(
            unknown_names(&parser.feed(&user(known))),
            Vec::<String>::new()
        );
    }
}

#[test]
fn unknown_type_names_are_bounded() {
    let mut parser = Parser::new();
    let long = "x".repeat(500);
    let names = unknown_names(&parser.feed(&json!({"type": long}).to_string()));
    assert_eq!(names, ["x".repeat(64)]);
    let mut reported = 1;
    for n in 0..200 {
        reported +=
            unknown_names(&parser.feed(&json!({"type": format!("t{n}")}).to_string())).len();
    }
    assert_eq!(reported, 64);
}

fn first_names(parsed: &[Parsed]) -> Vec<String> {
    parsed
        .iter()
        .find_map(|p| match p {
            Parsed::Event(AdapterEvent::Diagnostic { field_names, .. }) => {
                Some(field_names.clone())
            }
            _ => None,
        })
        .expect("diagnostic")
}

#[test]
fn unknown_frames_carry_key_names_and_never_values() {
    let secret = "sk-live-SECRET-0123456789";
    let mut parser = Parser::new();
    let frame = json!({
        "type": "future_frame",
        "api_key": secret,
        "nested": {"password": secret},
        "list": [secret],
    })
    .to_string();
    let parsed = parser.feed(&frame);
    assert_eq!(first_names(&parsed), ["api_key", "list", "nested", "type"]);
    assert!(!format!("{parsed:?}").contains(secret));

    let system = json!({"type": "system", "subtype": "future_notice", "token": secret});
    let parsed = parser.feed(&system.to_string());
    assert_eq!(first_names(&parsed), ["subtype", "token", "type"]);

    let block = stream(json!({"type": "content_block_start", "index": 0,
        "content_block": {"type": "future_block", "payload": secret}}));
    let parsed = parser.feed(&block);
    assert_eq!(first_names(&parsed), ["payload", "type"]);
    assert!(
        parsed
            .iter()
            .all(|p| !format!("{p:?}").contains(secret) && !format!("{p:?}").contains("sk-live"))
    );
}

// --- пробуждающие ходы: кадры записаны с настоящего CLI, см. README фикстур ---

const RACE_FIRST: &str = "72e9efaa-797a-4bec-90f3-ac637db9a507";
const RACE_SECOND: &str = "346dc38a-f607-470c-b440-a96c9ae86d09";

/// Кадры по порядку файла; запись в stdin становится командой, как в адаптере.
fn replay_rows(parser: &mut Parser, rows: &[(String, String)]) -> Vec<Parsed> {
    let mut out = Vec::new();
    for (dir, frame) in rows {
        if dir == "in" {
            let value: Value = serde_json::from_str(frame).unwrap();
            parser.set_input_command(Uuid::parse_str(value["uuid"].as_str().unwrap()).unwrap());
        } else {
            out.extend(parser.feed(frame));
        }
    }
    out
}

fn finished(parsed: &[Parsed]) -> Vec<Uuid> {
    parsed
        .iter()
        .filter_map(|p| match p {
            Parsed::Event(AdapterEvent::RunFinished {
                input_command_id, ..
            }) => Some(*input_command_id),
            _ => None,
        })
        .collect()
}

fn adopted(parsed: &[Parsed]) -> Vec<Uuid> {
    parsed
        .iter()
        .filter_map(|p| match p {
            Parsed::Event(AdapterEvent::RunAdopted { input_command_id }) => Some(*input_command_id),
            _ => None,
        })
        .collect()
}

fn is_wake_result(frame: &str) -> bool {
    let value: Value = serde_json::from_str(frame).unwrap();
    value["type"] == "result" && value["origin"]["kind"] == "task-notification"
}

#[test]
fn wake_turn_result_does_not_finish_the_last_command() {
    let rows = fixtures::replay_fixture_rows("background_race");
    let wake = rows.iter().position(|(_, f)| is_wake_result(f)).unwrap();
    let mut parser = Parser::new();
    let before = replay_rows(&mut parser, &rows[..wake]);
    let during = replay_rows(&mut parser, &rows[wake..=wake]);
    let (first, second) = (
        Uuid::parse_str(RACE_FIRST).unwrap(),
        Uuid::parse_str(RACE_SECOND).unwrap(),
    );
    assert_eq!(finished(&before), vec![first]);
    assert!(
        finished(&during).is_empty(),
        "the wake result belongs to no written command"
    );
    assert!(
        !during.iter().any(|p| matches!(
            p,
            Parsed::Event(AdapterEvent::Phase {
                phase: Phase::AwaitingInput,
                ..
            })
        )),
        "the written message still waits for its turn"
    );
    let rest = replay_rows(&mut parser, &rows[wake + 1..]);
    assert_eq!(
        finished(&rest),
        vec![second, second],
        "its own result, then the last wake turn adopted on it"
    );
    assert_eq!(adopted(&rest), vec![second]);
}

#[test]
fn wake_turn_after_idle_is_adopted_on_the_last_command() {
    let rows = fixtures::replay_fixture_rows("background");
    let mut parser = Parser::new();
    let parsed = replay_rows(&mut parser, &rows);
    let commands: Vec<Uuid> = rows
        .iter()
        .filter(|(dir, _)| dir == "in")
        .map(|(_, frame)| {
            let value: Value = serde_json::from_str(frame).unwrap();
            Uuid::parse_str(value["uuid"].as_str().unwrap()).unwrap()
        })
        .collect();
    let last = *commands.last().unwrap();
    assert_eq!(adopted(&parsed), vec![last, last]);
    assert_eq!(finished(&parsed), vec![commands[0], last, last, last]);
    let start = parsed
        .iter()
        .position(|p| matches!(p, Parsed::Event(AdapterEvent::RunAdopted { .. })))
        .unwrap();
    assert!(
        matches!(
            parsed[start + 1..]
                .iter()
                .find(|p| matches!(p, Parsed::Event(AdapterEvent::Phase { .. }))),
            Some(Parsed::Event(AdapterEvent::Phase {
                phase: Phase::Generating,
                ..
            }))
        ),
        "the adoption comes before the phase of the wake turn"
    );
}

#[test]
fn wake_turn_usage_is_added_to_the_last_run() {
    let rows = fixtures::replay_fixture_rows("background");
    let mut parser = Parser::new();
    let parsed = replay_rows(&mut parser, &rows);
    let spent: Vec<u64> = parsed
        .iter()
        .filter_map(|p| match p {
            Parsed::Event(AdapterEvent::RunFinished { usage, .. }) => {
                Some(usage.iter().map(|u| u.output_tokens).sum())
            }
            _ => None,
        })
        .collect();
    assert_eq!(spent.len(), 4, "two commands and two wake turns");
    assert!(
        spent[2..].iter().all(|tokens| *tokens > 0),
        "a wake turn reports its own spending: {spent:?}"
    );
    let last: Value = serde_json::from_str(
        &rows
            .iter()
            .rev()
            .find(|(_, f)| is_wake_result(f))
            .unwrap()
            .1,
    )
    .unwrap();
    assert_eq!(
        spent.iter().sum::<u64>(),
        last["modelUsage"]["claude-haiku-5-5"]["outputTokens"]
            .as_u64()
            .unwrap(),
        "nothing lost, nothing counted twice"
    );
}

#[test]
fn wake_turn_result_with_origin_task_notification_has_no_command() {
    let mut parser = Parser::new();
    let parsed = parser.feed(
        &json!({
            "type": "result",
            "subtype": "success",
            "is_error": false,
            "origin": {"kind": "task-notification", "producer": "session-task", "runId": "r"},
            "modelUsage": {},
        })
        .to_string(),
    );
    assert!(finished(&parsed).is_empty(), "no nil command id");
    assert!(parsed.iter().any(|p| matches!(
        p,
        Parsed::Event(AdapterEvent::Diagnostic {
            kind: "autonomous_run_unattributed",
            ..
        })
    )));
}

#[test]
fn result_naming_another_message_does_not_finish_the_open_command() {
    let mut parser = Parser::new();
    parser.set_input_command(command_id());
    let result = |uuid: Uuid| {
        json!({
            "type": "result",
            "subtype": "success",
            "is_error": false,
            "user_message_uuids": [uuid],
            "modelUsage": {},
        })
        .to_string()
    };
    let foreign = parser.feed(&result(Uuid::now_v7()));
    assert!(finished(&foreign).is_empty(), "the command is still open");
    let own = parser.feed(&result(command_id()));
    assert_eq!(finished(&own), [command_id()]);
}

/// Прерывание попало в пробуждающий ход, за которым ждёт записанное сообщение: у его итога
/// нет `RunFinished`, и о конце прерванного прогона надо сказать отдельно.
#[test]
fn interrupted_wake_result_without_a_command_reports_the_end_of_that_run() {
    let rows = fixtures::replay_fixture_rows("background_race");
    let wake = rows.iter().position(|(_, f)| is_wake_result(f)).unwrap();
    let ended = |parsed: &[Parsed]| {
        parsed
            .iter()
            .filter(|p| matches!(p, Parsed::Event(AdapterEvent::InterruptedRunEnded)))
            .count()
    };

    // Тот же записанный итог, как его пишет CLI после прерывания.
    let mut aborted = rows.clone();
    let mut frame: Value = serde_json::from_str(&aborted[wake].1).unwrap();
    frame["subtype"] = json!("error_during_execution");
    frame["is_error"] = json!(true);
    frame["terminal_reason"] = json!("aborted_streaming");
    aborted[wake].1 = frame.to_string();

    let mut parser = Parser::new();
    let before = replay_rows(&mut parser, &aborted[..wake]);
    assert_eq!(ended(&before), 0);
    let during = replay_rows(&mut parser, &aborted[wake..=wake]);
    assert_eq!(ended(&during), 1);
    assert!(finished(&during).is_empty(), "the message is not finished");
    let after = replay_rows(&mut parser, &aborted[wake + 1..]);
    assert_eq!(ended(&after), 0);
    assert_eq!(
        finished(&after).first(),
        Some(&Uuid::parse_str(RACE_SECOND).unwrap())
    );

    // Пробуждающий ход, кончившийся сам, прерванным не назван.
    let mut parser = Parser::new();
    assert_eq!(ended(&replay_rows(&mut parser, &rows)), 0);
}

#[test]
fn message_start_of_a_user_turn_is_not_a_wake_turn() {
    let rows = fixtures::replay_fixture_rows("background_race");
    let first_result = rows
        .iter()
        .position(|(_, f)| f.contains("\"type\":\"result\""))
        .unwrap();
    let mut parser = Parser::new();
    let parsed = replay_rows(&mut parser, &rows[..=first_result]);
    assert!(adopted(&parsed).is_empty(), "two messages of one user turn");
}

#[test]
fn usage_of_an_overlapped_wake_turn_stays_for_the_result_of_the_message() {
    let rows = fixtures::replay_fixture_rows("background_race");
    let own = rows
        .iter()
        .rposition(|(_, f)| f.contains(&format!("\"user_message_uuid\":\"{RACE_SECOND}\"")))
        .unwrap();
    let mut parser = Parser::new();
    let parsed = replay_rows(&mut parser, &rows[..=own]);
    let usage = parsed
        .iter()
        .rev()
        .find_map(|p| match p {
            Parsed::Event(AdapterEvent::RunFinished { usage, .. }) => Some(usage.clone()),
            _ => None,
        })
        .unwrap();
    let total: u64 = usage.iter().map(|u| u.output_tokens).sum();
    let result = |i: usize| -> u64 {
        let value: Value = serde_json::from_str(&rows[i].1).unwrap();
        value["modelUsage"]["claude-haiku-5-5"]["outputTokens"]
            .as_u64()
            .unwrap()
    };
    let first = rows
        .iter()
        .position(|(_, f)| f.contains("\"type\":\"result\""))
        .unwrap();
    assert_eq!(
        total,
        result(own) - result(first),
        "both the wake turn and the message, nothing lost"
    );
}

// --- фоновые задачи ---

fn background(parsed: &[Parsed]) -> Vec<(Vec<BackgroundTask>, bool)> {
    parsed
        .iter()
        .filter_map(|p| match p {
            Parsed::Event(AdapterEvent::BackgroundWork { tasks, wake_turn }) => {
                Some((tasks.clone(), *wake_turn))
            }
            _ => None,
        })
        .collect()
}

fn states(tasks: &[BackgroundTask]) -> Vec<(String, BackgroundState)> {
    tasks.iter().map(|t| (t.task_id.clone(), t.state)).collect()
}

fn running(lists: &[(Vec<BackgroundTask>, bool)]) -> Vec<usize> {
    lists
        .iter()
        .map(|(tasks, _)| {
            tasks
                .iter()
                .filter(|t| t.state == BackgroundState::Running)
                .count()
        })
        .collect()
}

#[test]
fn background_tasks_changed_yields_full_list_and_empty_list_clears() {
    let mut parser = Parser::new();
    let one = parser.feed(
        &json!({"type":"system","subtype":"background_tasks_changed","tasks":[
            {"task_id":"a1","run_id":"r1","task_type":"local_agent","subagent_type":"general-purpose","description":"bg sub"},
            {"task_id":"b1","run_id":"r2","task_type":"local_bash","description":"sleep","parent_task_id":"a1"},
        ]})
        .to_string(),
    );
    let lists = background(&one);
    assert_eq!(lists.len(), 1);
    let (tasks, wake) = &lists[0];
    assert!(!wake);
    assert_eq!(tasks.len(), 2);
    assert_eq!(tasks[0].kind, BackgroundKind::Agent);
    assert_eq!(tasks[0].description, "bg sub");
    assert_eq!(tasks[1].kind, BackgroundKind::Bash);
    assert_eq!(tasks[1].parent_task_id.as_deref(), Some("a1"));
    let repeat = parser.feed(
        &json!({"type":"system","subtype":"background_tasks_changed","tasks":[
            {"task_id":"a1","run_id":"r1","task_type":"local_agent","description":"bg sub"},
            {"task_id":"b1","run_id":"r2","task_type":"local_bash","description":"sleep","parent_task_id":"a1"},
        ]})
        .to_string(),
    );
    assert!(
        background(&repeat).is_empty(),
        "the same list is not a change"
    );
    let empty = parser.feed(
        &json!({"type":"system","subtype":"background_tasks_changed","tasks":[]}).to_string(),
    );
    let lists = background(&empty);
    assert_eq!(lists.len(), 1);
    assert_eq!(running(&lists), vec![0]);
    assert!(parser.background_running() == 0);
}

#[test]
fn task_started_then_notification_tracks_agent_by_task_id() {
    let rows = fixtures::replay_fixture_rows("background");
    let mut parser = Parser::new();
    let parsed = replay_rows(&mut parser, &rows);
    let call = parsed
        .iter()
        .find_map(|p| match p {
            Parsed::ToolCallComplete {
                block_id,
                tool_name,
                ..
            } if tool_name == "Agent" => Some(*block_id),
            _ => None,
        })
        .unwrap();
    let bash = parsed
        .iter()
        .find_map(|p| match p {
            Parsed::ToolCallComplete {
                block_id,
                tool_name,
                input,
                ..
            } if tool_name == "Bash" && input["run_in_background"] == true => Some(*block_id),
            _ => None,
        })
        .unwrap();
    let lists = background(&parsed);
    let linked = |task: &str, block: Uuid| {
        lists
            .iter()
            .flat_map(|(tasks, _)| tasks)
            .any(|t| t.task_id == task && t.block_id == Some(block))
    };
    assert!(
        linked("aeabb0e8a25014c71", call),
        "agent linked to its call"
    );
    assert!(linked("bua6b6bsw", bash), "bash linked to its call");
    let ended: Vec<(String, BackgroundState)> = lists
        .iter()
        .flat_map(|(tasks, _)| states(tasks))
        .filter(|(_, state)| *state != BackgroundState::Running)
        .collect();
    assert_eq!(
        ended,
        vec![
            ("aeabb0e8a25014c71".into(), BackgroundState::Completed),
            ("bua6b6bsw".into(), BackgroundState::Completed),
        ],
        "each end is reported once"
    );
    assert_eq!(parser.background_running(), 0);
}

#[test]
fn agent_restarted_with_new_run_id_is_running_again() {
    let rows = fixtures::replay_fixture_rows("background_race");
    let mut parser = Parser::new();
    let parsed = replay_rows(&mut parser, &rows);
    let agent: Vec<BackgroundState> = background(&parsed)
        .iter()
        .flat_map(|(tasks, _)| tasks)
        .filter(|t| t.task_id == "a846b262645919640")
        .map(|t| t.state)
        .collect();
    let ended = agent
        .iter()
        .position(|s| *s == BackgroundState::Completed)
        .unwrap();
    assert!(agent[ended + 1..].contains(&BackgroundState::Running));
    assert_eq!(agent.last(), Some(&BackgroundState::Completed));
}

#[test]
fn foreground_subagent_bash_is_not_a_background_task() {
    let rows = fixtures::replay_fixture_rows("background");
    let mut parser = Parser::new();
    let parsed = replay_rows(&mut parser, &rows);
    assert!(
        !background(&parsed)
            .iter()
            .flat_map(|(tasks, _)| tasks)
            .any(|t| t.task_id == "bjfz79vpv"),
        "owned_by_subagent, is_backgrounded: false"
    );
}

#[test]
fn background_task_of_a_subagent_counts_and_links_to_its_call() {
    let rows = fixtures::replay_fixture_rows("background_race");
    let mut parser = Parser::new();
    let parsed = replay_rows(&mut parser, &rows);
    assert!(
        background(&parsed)
            .iter()
            .flat_map(|(tasks, _)| tasks)
            .any(|t| t.task_id == "bersyh001" && t.block_id.is_some()),
        "owned_by_subagent, is_backgrounded: true, listed by the CLI"
    );
}

#[test]
fn wake_turn_is_reported_while_it_is_open() {
    let rows = fixtures::replay_fixture_rows("background");
    let mut parser = Parser::new();
    let parsed = replay_rows(&mut parser, &rows);
    let flags: Vec<bool> = background(&parsed).iter().map(|(_, wake)| *wake).collect();
    assert!(flags.contains(&true));
    assert_eq!(flags.last(), Some(&false), "closed with the last wake turn");
    assert!(!parser.wake_turn_open());
}

fn launch_marks(rows: &[(String, String)]) -> Vec<Option<String>> {
    let mut parser = Parser::new();
    let parsed = replay_rows(&mut parser, rows);
    let results: Vec<Uuid> = parsed
        .iter()
        .filter_map(|p| match p {
            Parsed::Event(AdapterEvent::BlockStarted {
                block_id,
                kind: BlockKind::ToolResult,
                agent,
                ..
            }) if agent == "orchestrator" => Some(*block_id),
            _ => None,
        })
        .collect();
    parsed
        .iter()
        .filter_map(|p| match p {
            Parsed::Event(AdapterEvent::BlockFinal {
                block_id, summary, ..
            }) if results.contains(block_id) => Some(summary.clone()),
            _ => None,
        })
        .collect()
}

#[test]
fn launch_tool_result_is_marked_async_launched() {
    let marks = launch_marks(&fixtures::replay_fixture_rows("background"));
    assert_eq!(
        marks,
        vec![
            Some("async_launched".to_owned()),
            Some("async_launched".to_owned())
        ],
        "the agent and the bash launch, nothing else in the main lane"
    );
}

#[test]
fn real_tool_result_of_a_synchronous_agent_is_not_marked() {
    let mut parser = Parser::new();
    let parsed = parser.feed(
        &json!({"type":"user","tool_use_result":{"status":"completed"},"message":{"role":"user","content":[
            {"type":"tool_result","tool_use_id":"t1","content":"done"}
        ]}})
        .to_string(),
    );
    assert!(parsed.iter().any(|p| matches!(
        p,
        Parsed::Event(AdapterEvent::BlockFinal { summary: None, .. })
    )));
}

#[test]
fn compaction_boundary_opens_and_closes_one_episode() {
    let lines = fixtures::replay_fixture("compaction");
    let mut parser = Parser::new();
    // Ручная граница приходит только после `/compact` кнопки.
    let manual = lines
        .iter()
        .position(|line| line.contains("\"trigger\":\"manual\""))
        .unwrap();
    let mut parsed = feed_all(&mut parser, &lines[..manual]);
    parser.mark_compact_manual(Uuid::now_v7());
    parsed.extend(feed_all(&mut parser, &lines[manual..]));
    let events: Vec<&AdapterEvent> = parsed
        .iter()
        .filter_map(|p| match p {
            Parsed::Event(event) => Some(event),
            _ => None,
        })
        .collect();
    let starts = events
        .iter()
        .filter(|e| matches!(e, AdapterEvent::CompactionStarted { .. }))
        .count();
    // Повторный статус того же сжатия эпизод не дублирует: стартов три, а не четыре.
    assert_eq!(starts, 3, "one start per episode, duplicates collapse");
    let finishes: Vec<(&bool, &bool, &u64, &u64)> = events
        .iter()
        .filter_map(|e| match e {
            AdapterEvent::CompactionFinished {
                manual,
                ok,
                pre_tokens,
                post_tokens,
            } => Some((manual, ok, pre_tokens, post_tokens)),
            _ => None,
        })
        .collect();
    assert_eq!(
        finishes,
        vec![
            (&false, &true, &980_000, &0),
            (&true, &true, &30_111, &15_694),
            (&false, &false, &0, &0),
        ],
        "auto with tokens, live manual with both sizes, then a failure"
    );
    // Служебный /compact ходу прошлой команды не принадлежит: RunFinished нет.
    assert!(
        !events
            .iter()
            .any(|e| matches!(e, AdapterEvent::RunFinished { .. })),
        "compaction frames must not finish a turn"
    );
}

#[test]
fn compaction_manual_flag_comes_from_the_button() {
    let mut parser = Parser::new();
    parser.mark_compact_manual(Uuid::now_v7());
    let parsed =
        parser.feed(&json!({"type":"system","subtype":"status","status":"compacting"}).to_string());
    assert!(parsed.iter().any(|p| matches!(
        p,
        Parsed::Event(AdapterEvent::CompactionStarted { manual: true })
    )));
    let parsed = parser.feed(
        &json!({"type":"system","subtype":"compact_boundary","compact_metadata":{}}).to_string(),
    );
    assert!(parsed.iter().any(|p| matches!(
        p,
        Parsed::Event(AdapterEvent::CompactionFinished {
            manual: true,
            ok: true,
            pre_tokens: 0,
            post_tokens: 0,
        })
    )));
}

#[test]
fn live_context_progress_is_rate_limited() {
    let mut parser = Parser::new();
    parser.set_input_command(command_id());
    let usage = |input: u64| {
        json!({"type":"assistant","message":{"model":"m","usage":{"input_tokens":input,"cache_read_input_tokens":0,"cache_creation_input_tokens":0},"content":[]}}).to_string()
    };
    let mut progresses = 0;
    for input in [1_000u64, 5_000, 9_999, 10_000, 10_001, 25_000] {
        for p in parser.feed(&usage(input)) {
            if matches!(p, Parsed::Event(AdapterEvent::ContextProgress { .. })) {
                progresses += 1;
            }
        }
    }
    // Порог 10 000: срабатывает на 10 000 и 25 000, мелкие приросты молчат.
    assert_eq!(
        progresses, 2,
        "progress must be rate limited, got {progresses}"
    );
}

fn progress_tokens(parsed: &[Parsed]) -> Vec<u64> {
    parsed
        .iter()
        .filter_map(|p| match p {
            Parsed::Event(AdapterEvent::ContextProgress {
                context_tokens,
                context_window_tokens: 0,
            }) => Some(*context_tokens),
            _ => None,
        })
        .collect()
}

fn root_block_index(parsed: &[Parsed], model: &str) -> Option<usize> {
    parsed.iter().position(|p| {
        matches!(p, Parsed::Event(AdapterEvent::BlockStarted {
            parent: None,
            agent,
            model: block_model,
            kind,
            ..
        }) if agent == "orchestrator"
            && block_model == model
            && !matches!(kind, BlockKind::ToolResult))
    })
}

fn progress_index(parsed: &[Parsed], tokens: u64) -> Option<usize> {
    parsed.iter().position(|p| {
        matches!(p, Parsed::Event(AdapterEvent::ContextProgress {
            context_tokens,
            ..
        }) if *context_tokens == tokens)
    })
}

fn stream_text_turn(parser: &mut Parser, command: Uuid, model: &str, msg_id: &str, usage: u64) {
    parser.set_input_command(command);
    for frame in [
        json!({"type":"stream_event","parent_tool_use_id":null,"event":{"type":"message_start","message":{"id":msg_id,"role":"assistant","model":model,"usage":{"input_tokens":usage,"cache_read_input_tokens":0,"cache_creation_input_tokens":0}}}}),
        json!({"type":"stream_event","parent_tool_use_id":null,"event":{"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}}),
        json!({"type":"stream_event","parent_tool_use_id":null,"event":{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"hi"}}}),
        json!({"type":"stream_event","parent_tool_use_id":null,"event":{"type":"content_block_stop","index":0}}),
        json!({"type":"result","subtype":"success","is_error":false,"user_message_uuids":[command.to_string()],"modelUsage":{model:{"contextWindow":200000}}}),
    ] {
        parser.feed(&frame.to_string());
    }
}

#[test]
fn context_progress_after_model_switch_waits_for_stream_root_block() {
    let model_a = "claude-opus-5-5";
    let model_b = "claude-opus-5-6";
    let command_a = command_id();
    let command_b = Uuid::parse_str("22222222-2222-4222-8222-222222222222").unwrap();
    let mut parser = Parser::new();
    // Ход A: корневой блок модели A издан парой «старт — финал», ход закрыт.
    let mut a_parsed = Vec::new();
    parser.set_input_command(command_a);
    for frame in [
        json!({"type":"stream_event","parent_tool_use_id":null,"event":{"type":"message_start","message":{"id":"msg_a","role":"assistant","model":model_a,"usage":{"input_tokens":1000}}}}),
        json!({"type":"stream_event","parent_tool_use_id":null,"event":{"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}}),
        json!({"type":"stream_event","parent_tool_use_id":null,"event":{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"A"}}}),
        json!({"type":"stream_event","parent_tool_use_id":null,"event":{"type":"content_block_stop","index":0}}),
        json!({"type":"result","subtype":"success","is_error":false,"user_message_uuids":[command_a.to_string()],"modelUsage":{model_a:{"contextWindow":200000}}}),
    ] {
        a_parsed.extend(parser.feed(&frame.to_string()));
    }
    let a_root = root_block_index(&a_parsed, model_a).expect("A root block");
    let a_block_id = match &a_parsed[a_root] {
        Parsed::Event(AdapterEvent::BlockStarted { block_id, .. }) => *block_id,
        _ => unreachable!(),
    };
    assert!(
        a_parsed.iter().any(|p| matches!(
            p,
            Parsed::Event(AdapterEvent::BlockFinal { block_id, .. }) if *block_id == a_block_id
        )),
        "A root block must be finalised: {a_parsed:?}"
    );
    assert!(
        a_parsed
            .iter()
            .any(|p| matches!(p, Parsed::Event(AdapterEvent::RunFinished { .. })))
    );

    // Ход B: `message_start` сразу называет 50 000. Прогресс ещё не отдан.
    parser.set_input_command(command_b);
    let mut b_parsed = parser.feed(
        &json!({"type":"stream_event","parent_tool_use_id":null,"event":{"type":"message_start","message":{"id":"msg_b","role":"assistant","model":model_b,"usage":{"input_tokens":50000}}}})
            .to_string(),
    );
    assert_eq!(
        progress_tokens(&b_parsed),
        Vec::<u64>::new(),
        "50k of the new model must not be delivered before its root block: {b_parsed:?}"
    );
    // Блок потомка не освобождает замер главного агента.
    b_parsed.extend(parser.feed(
        &json!({"type":"stream_event","parent_tool_use_id":"toolu_child","event":{"type":"content_block_start","index":1,"content_block":{"type":"text","text":""}}})
            .to_string(),
    ));
    assert_eq!(
        progress_tokens(&b_parsed),
        Vec::<u64>::new(),
        "a subagent block must not release the main progress: {b_parsed:?}"
    );
    // Первый главный блок B освобождает замер сразу за собой.
    b_parsed.extend(parser.feed(
        &json!({"type":"stream_event","parent_tool_use_id":null,"event":{"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}})
            .to_string(),
    ));
    let b_root = root_block_index(&b_parsed, model_b).expect("B root block");
    assert_eq!(progress_tokens(&b_parsed), vec![50_000]);
    let b_progress = progress_index(&b_parsed, 50_000).unwrap();
    assert!(
        b_root < b_progress,
        "B root block must precede its progress: {b_parsed:?}"
    );
}

#[test]
fn context_progress_after_model_switch_waits_for_whole_root_block() {
    let model_a = "claude-opus-5-5";
    let model_b = "claude-opus-5-6";
    let command_a = command_id();
    let command_b = Uuid::parse_str("22222222-2222-4222-8222-222222222222").unwrap();
    let mut parser = Parser::new();
    stream_text_turn(&mut parser, command_a, model_a, "msg_a", 1_000);

    parser.set_input_command(command_b);
    let b_parsed = parser.feed(
        &json!({"type":"assistant","parent_tool_use_id":null,"message":{"id":"msg_b","role":"assistant","model":model_b,"content":[{"type":"text","text":"B"}],"usage":{"input_tokens":50000}}})
            .to_string(),
    );
    let b_root = root_block_index(&b_parsed, model_b).expect("whole B root block");
    assert_eq!(progress_tokens(&b_parsed), vec![50_000]);
    let b_progress = progress_index(&b_parsed, 50_000).unwrap();
    assert!(
        b_root < b_progress,
        "whole B root block must precede its progress: {b_parsed:?}"
    );
}

fn child_c_frames() -> Vec<String> {
    [
        json!({"type":"stream_event","parent_tool_use_id":"toolu_task","event":{"type":"message_start","message":{"id":"msg_c","role":"assistant","model":"claude-haiku-5-5","usage":{"input_tokens":99999}}}}),
        json!({"type":"stream_event","parent_tool_use_id":"toolu_task","event":{"type":"content_block_start","index":1,"content_block":{"type":"text","text":""}}}),
    ]
    .into_iter()
    .map(|frame| frame.to_string())
    .collect()
}

fn block_model_index(parsed: &[Parsed], model: &str, kind: &BlockKind) -> Option<usize> {
    parsed.iter().position(|p| {
        matches!(p, Parsed::Event(AdapterEvent::BlockStarted {
            parent: None,
            model: block_model,
            kind: block_kind,
            ..
        }) if block_model == model && block_kind == kind)
    })
}

#[test]
fn child_model_interleave_does_not_reattribute_main_root() {
    let model_a = "claude-opus-5-5";
    let model_b = "claude-opus-5-6";
    let command_b = Uuid::parse_str("22222222-2222-4222-8222-222222222222").unwrap();
    let mut parser = Parser::new();
    stream_text_turn(&mut parser, command_id(), model_a, "msg_a", 1_000);

    parser.set_input_command(command_b);
    let mut b_parsed = parser.feed(
        &json!({"type":"stream_event","parent_tool_use_id":null,"event":{"type":"message_start","message":{"id":"msg_b","role":"assistant","model":model_b,"usage":{"input_tokens":50000}}}})
            .to_string(),
    );
    for frame in child_c_frames() {
        b_parsed.extend(parser.feed(&frame));
    }
    // Ребёнок C назван своей моделью и замер главного агента не освобождает.
    assert!(
        b_parsed.iter().any(|p| matches!(
            p,
            Parsed::Event(AdapterEvent::BlockStarted { model, agent, .. })
                if model == "claude-haiku-5-5" && agent != "orchestrator"
        )),
        "child block keeps its own model: {b_parsed:?}"
    );
    assert_eq!(progress_tokens(&b_parsed), Vec::<u64>::new());
    b_parsed.extend(parser.feed(
        &json!({"type":"stream_event","parent_tool_use_id":null,"event":{"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}})
            .to_string(),
    ));
    let root = block_model_index(&b_parsed, model_b, &BlockKind::Text)
        .expect("main root must be attributed to B, not to the child model C");
    assert_eq!(progress_tokens(&b_parsed), vec![50_000]);
    assert!(root < progress_index(&b_parsed, 50_000).unwrap());
}

#[test]
fn child_model_interleave_does_not_reattribute_main_tool_root() {
    let model_a = "claude-opus-5-5";
    let model_b = "claude-opus-5-6";
    let command_b = Uuid::parse_str("22222222-2222-4222-8222-222222222222").unwrap();
    let mut parser = Parser::new();
    stream_text_turn(&mut parser, command_id(), model_a, "msg_a", 1_000);

    parser.set_input_command(command_b);
    let mut b_parsed = parser.feed(
        &json!({"type":"stream_event","parent_tool_use_id":null,"event":{"type":"message_start","message":{"id":"msg_b","role":"assistant","model":model_b,"usage":{"input_tokens":50000}}}})
            .to_string(),
    );
    for frame in child_c_frames() {
        b_parsed.extend(parser.feed(&frame));
    }
    b_parsed.extend(parser.feed(
        &json!({"type":"stream_event","parent_tool_use_id":null,"event":{"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"toolu_b","name":"Bash","input":{}}}})
            .to_string(),
    ));
    let root = block_model_index(&b_parsed, model_b, &BlockKind::ToolCall)
        .expect("main tool root must be attributed to B, not to C");
    assert_eq!(progress_tokens(&b_parsed), vec![50_000]);
    assert!(root < progress_index(&b_parsed, 50_000).unwrap());
}

#[test]
fn error_block_does_not_release_new_model_progress() {
    let model_a = "claude-opus-5-5";
    let model_b = "claude-opus-5-6";
    let command_b = Uuid::parse_str("22222222-2222-4222-8222-222222222222").unwrap();
    let mut parser = Parser::new();
    stream_text_turn(&mut parser, command_id(), model_a, "msg_a", 1_000);

    parser.set_input_command(command_b);
    let mut b_parsed = parser.feed(
        &json!({"type":"stream_event","parent_tool_use_id":null,"event":{"type":"message_start","message":{"id":"msg_b","role":"assistant","model":model_b,"usage":{"input_tokens":50000}}}})
            .to_string(),
    );
    // Битый ввод дочернего вызова даёт корневой по форме блок ошибки: он не доказывает модель.
    for frame in [
        json!({"type":"stream_event","parent_tool_use_id":"toolu_task","event":{"type":"content_block_start","index":2,"content_block":{"type":"tool_use","id":"toolu_child_tool","name":"Bash","input":{}}}}),
        json!({"type":"stream_event","parent_tool_use_id":"toolu_task","event":{"type":"content_block_delta","index":2,"delta":{"type":"input_json_delta","partial_json":"{"}}}),
        json!({"type":"stream_event","parent_tool_use_id":"toolu_task","event":{"type":"content_block_stop","index":2}}),
    ] {
        b_parsed.extend(parser.feed(&frame.to_string()));
    }
    assert!(
        b_parsed.iter().any(|p| matches!(
            p,
            Parsed::Event(AdapterEvent::BlockStarted {
                kind: BlockKind::Error,
                ..
            })
        )),
        "the error block must exist: {b_parsed:?}"
    );
    assert_eq!(
        progress_tokens(&b_parsed),
        Vec::<u64>::new(),
        "an error block must not release the measurement: {b_parsed:?}"
    );
    b_parsed.extend(parser.feed(
        &json!({"type":"stream_event","parent_tool_use_id":null,"event":{"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}})
            .to_string(),
    ));
    let root = block_model_index(&b_parsed, model_b, &BlockKind::Text).expect("B root");
    assert_eq!(progress_tokens(&b_parsed), vec![50_000]);
    assert!(root < progress_index(&b_parsed, 50_000).unwrap());
}

#[test]
fn pending_progress_discarded_at_turn_end_never_releases_later() {
    let model_a = "claude-opus-5-5";
    let model_b = "claude-opus-5-6";
    let command_b = Uuid::parse_str("22222222-2222-4222-8222-222222222222").unwrap();
    let command_c = Uuid::parse_str("33333333-3333-4333-8333-333333333333").unwrap();
    let mut parser = Parser::new();
    stream_text_turn(&mut parser, command_id(), model_a, "msg_a", 1_000);

    // Ход B кончается без единого блока модели B: замер гасится вместе с ходом.
    parser.set_input_command(command_b);
    let mut b_parsed = parser.feed(
        &json!({"type":"stream_event","parent_tool_use_id":null,"event":{"type":"message_start","message":{"id":"msg_b","role":"assistant","model":model_b,"usage":{"input_tokens":50000}}}})
            .to_string(),
    );
    b_parsed.extend(parser.feed(
        &json!({"type":"result","subtype":"success","is_error":false,"user_message_uuids":[command_b.to_string()],"modelUsage":{model_b:{"contextWindow":200000}}})
            .to_string(),
    ));
    assert_eq!(progress_tokens(&b_parsed), Vec::<u64>::new());

    // Следующий ход того же B ниже порога: старый замер его корнем не выходит.
    parser.set_input_command(command_c);
    let mut c_parsed = parser.feed(
        &json!({"type":"stream_event","parent_tool_use_id":null,"event":{"type":"message_start","message":{"id":"msg_c2","role":"assistant","model":model_b,"usage":{"input_tokens":5000}}}})
            .to_string(),
    );
    c_parsed.extend(parser.feed(
        &json!({"type":"stream_event","parent_tool_use_id":null,"event":{"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}})
            .to_string(),
    ));
    assert!(
        block_model_index(&c_parsed, model_b, &BlockKind::Text).is_some(),
        "the later B root exists: {c_parsed:?}"
    );
    assert_eq!(
        progress_tokens(&c_parsed),
        Vec::<u64>::new(),
        "a discarded sample must not cross the turn: {c_parsed:?}"
    );
}

fn finished_fields(parsed: &[Parsed]) -> (Vec<canterlot_worker::adapter::ModelUsage>, u64, u64) {
    parsed
        .iter()
        .find_map(|p| match p {
            Parsed::Event(AdapterEvent::RunFinished {
                usage,
                context_tokens,
                context_window_tokens,
                ..
            }) => Some((usage.clone(), *context_tokens, *context_window_tokens)),
            _ => None,
        })
        .expect("a finished turn")
}

fn cumulative_entry(input: u64, output: u64, cost: f64, window: Option<u64>) -> Value {
    let mut entry = json!({"inputTokens":input,"outputTokens":output,
        "cacheReadInputTokens":0,"cacheCreationInputTokens":0,"costUSD":cost});
    if let Some(window) = window {
        entry["contextWindow"] = json!(window);
    }
    entry
}

fn model_usage_of<'a>(
    usage: &'a [canterlot_worker::adapter::ModelUsage],
    model: &str,
) -> &'a canterlot_worker::adapter::ModelUsage {
    usage
        .iter()
        .find(|entry| entry.model == model)
        .unwrap_or_else(|| panic!("usage entry for {model}: {usage:?}"))
}

fn root_text_frames(model: &str, msg_id: &str, usage: Option<u64>) -> Vec<String> {
    let mut message = json!({"id":msg_id,"role":"assistant","model":model,"content":[]});
    if let Some(input) = usage {
        message["usage"] = json!({"input_tokens":input,
            "cache_read_input_tokens":0,"cache_creation_input_tokens":0});
    }
    [
        json!({"type":"stream_event","parent_tool_use_id":null,
            "event":{"type":"message_start","message":message}}),
        json!({"type":"stream_event","parent_tool_use_id":null,
            "event":{"type":"content_block_start","index":0,
                "content_block":{"type":"text","text":""}}}),
        json!({"type":"stream_event","parent_tool_use_id":null,
            "event":{"type":"content_block_delta","index":0,
                "delta":{"type":"text_delta","text":"hi"}}}),
        json!({"type":"stream_event","parent_tool_use_id":null,
            "event":{"type":"content_block_stop","index":0}}),
    ]
    .into_iter()
    .map(|frame| frame.to_string())
    .collect()
}

// Ход A (окно 1M) сменяется настоящим корневым ходом B, последним идёт потомок C;
// синтетический кадр модели не меняет. Итог B несёт накопительные A, B и C.
fn switched_finish(
    b_usage: Option<u64>,
    b_window: Option<u64>,
) -> (Vec<canterlot_worker::adapter::ModelUsage>, u64, u64) {
    let model_a = "claude-opus-5-5";
    let model_b = "claude-opus-5-6";
    let model_c = "claude-haiku-5-5";
    let command_a = command_id();
    let command_b = Uuid::parse_str("22222222-2222-4222-8222-222222222222").unwrap();
    let mut parser = Parser::new();
    parser.set_input_command(command_a);
    let mut a_parsed = feed_all(
        &mut parser,
        &root_text_frames(model_a, "msg_a", Some(1_000)),
    );
    a_parsed.extend(parser.feed(&cost_turn(
        command_a,
        json!({model_a: cumulative_entry(100, 10, 0.5, Some(1_000_000))}),
    )));
    let (_, a_tokens, a_window) = finished_fields(&a_parsed);
    assert_eq!(
        (a_tokens, a_window),
        (1_000, 1_000_000),
        "the same-model first turn keeps its own tokens and window"
    );

    parser.set_input_command(command_b);
    let mut b_parsed = feed_all(&mut parser, &root_text_frames(model_b, "msg_b", b_usage));
    b_parsed.extend(
        parser.feed(
            &json!({"type":"assistant","parent_tool_use_id":null,
            "message":{"id":"syn","role":"assistant","model":"<synthetic>",
                "content":[{"type":"text","text":"noise"}]}})
            .to_string(),
        ),
    );
    for frame in child_c_frames() {
        b_parsed.extend(parser.feed(&frame));
    }
    b_parsed.extend(parser.feed(&cost_turn(
        command_b,
        json!({
            model_a: cumulative_entry(100, 10, 0.5, Some(1_000_000)),
            model_b: cumulative_entry(300, 30, 0.9, b_window),
            model_c: cumulative_entry(70, 7, 0.07, Some(500_000)),
        }),
    )));
    finished_fields(&b_parsed)
}

#[test]
fn run_finished_uses_switched_main_model_window_and_tokens_after_child() {
    let (usage, tokens, window) = switched_finish(Some(50_000), Some(200_000));
    assert_eq!(
        tokens, 50_000,
        "context tokens are the new main measurement, not the old main or the child"
    );
    assert_eq!(
        window, 200_000,
        "context window is the new main model's, not the first model's or the child's"
    );
    let model_b = model_usage_of(&usage, "claude-opus-5-6");
    assert_eq!(model_b.agent, "orchestrator");
    assert_eq!(
        (
            model_b.input_tokens,
            model_b.output_tokens,
            model_b.cost_micro_usd
        ),
        (300, 30, Some(900_000)),
        "the new main bills its cumulative delta in full"
    );
    let model_a = model_usage_of(&usage, "claude-opus-5-5");
    assert_eq!(
        (
            model_a.input_tokens,
            model_a.output_tokens,
            model_a.cost_micro_usd
        ),
        (0, 0, Some(0)),
        "the unchanged cumulative baseline of the old model bills nothing this turn"
    );
    let model_c = model_usage_of(&usage, "claude-haiku-5-5");
    assert_eq!(
        model_c.agent, "subagent",
        "the distinct child stays the child"
    );
    assert_eq!(model_c.input_tokens, 70);
    assert_eq!(
        usage.iter().map(|entry| entry.input_tokens).sum::<u64>(),
        370,
        "no baseline is billed twice across the cumulative entries"
    );
}

#[test]
fn run_finished_window_is_absent_when_the_new_main_window_is_absent() {
    let (_, tokens, window) = switched_finish(Some(50_000), None);
    assert_eq!(tokens, 50_000);
    assert_eq!(
        window, 0,
        "without the new model's contextWindow the old model's 1M must not be reused or guessed"
    );
}

#[test]
fn run_finished_does_not_reuse_previous_main_usage_without_a_new_measurement() {
    let (usage, tokens, window) = switched_finish(None, Some(200_000));
    assert_eq!(
        tokens, 0,
        "a root block of the new model without a usage measurement inherits neither the old main's nor the child's tokens"
    );
    assert_eq!(window, 200_000);
    assert_eq!(model_usage_of(&usage, "claude-opus-5-6").input_tokens, 300);
}

#[test]
fn former_child_model_becoming_main_is_orchestrator_in_turn_usage() {
    let model_a = "claude-opus-5-5";
    let model_b = "claude-opus-5-6";
    let command_a = command_id();
    let command_b = Uuid::parse_str("22222222-2222-4222-8222-222222222222").unwrap();
    let mut parser = Parser::new();
    parser.set_input_command(command_a);
    let mut a_parsed = feed_all(
        &mut parser,
        &root_text_frames(model_a, "msg_a", Some(1_000)),
    );
    // Сначала B — модель потомка внутри хода A.
    for frame in [
        json!({"type":"stream_event","parent_tool_use_id":"toolu_task",
            "event":{"type":"message_start","message":{"id":"msg_b_child","role":"assistant",
                "model":model_b,"usage":{"input_tokens":777}}}}),
        json!({"type":"stream_event","parent_tool_use_id":"toolu_task",
            "event":{"type":"content_block_start","index":1,
                "content_block":{"type":"text","text":""}}}),
    ] {
        a_parsed.extend(parser.feed(&frame.to_string()));
    }
    a_parsed.extend(parser.feed(&cost_turn(
        command_a,
        json!({
            model_a: cumulative_entry(100, 10, 0.5, Some(1_000_000)),
            model_b: cumulative_entry(40, 4, 0.04, Some(200_000)),
        }),
    )));
    let (a_usage, _, _) = finished_fields(&a_parsed);
    assert_eq!(
        model_usage_of(&a_usage, model_b).agent,
        "subagent",
        "while B is only the child's model it is billed to the child"
    );

    // Затем владелец переключает главного агента на B.
    parser.set_input_command(command_b);
    let mut b_parsed = feed_all(
        &mut parser,
        &root_text_frames(model_b, "msg_b", Some(50_000)),
    );
    b_parsed.extend(parser.feed(&cost_turn(
        command_b,
        json!({
            model_a: cumulative_entry(100, 10, 0.5, Some(1_000_000)),
            model_b: cumulative_entry(340, 34, 0.94, Some(200_000)),
        }),
    )));
    let (usage, tokens, window) = finished_fields(&b_parsed);
    assert_eq!((tokens, window), (50_000, 200_000));
    let model_b_usage = model_usage_of(&usage, model_b);
    assert_eq!(
        model_b_usage.agent, "orchestrator",
        "as the current main model B is the orchestrator, not the former child"
    );
    assert_eq!(
        (model_b_usage.input_tokens, model_b_usage.cost_micro_usd),
        (300, Some(900_000)),
        "the cumulative delta is preserved across the switch"
    );
}

#[test]
fn system_init_switch_to_new_main_replaces_finished_window() {
    let model_a = "claude-opus-5-5";
    let model_b = "claude-opus-5-6";
    let command_a = command_id();
    let command_b = Uuid::parse_str("22222222-2222-4222-8222-222222222222").unwrap();
    let mut parser = Parser::new();
    let init = |model: &str| {
        json!({"type":"system","subtype":"init","session_id":"s","model":model,
            "permissionMode":"bypassPermissions","claude_code_version":"2.1.999"})
        .to_string()
    };
    parser.set_input_command(command_a);
    parser.feed(&init(model_a));
    let mut a_parsed = feed_all(
        &mut parser,
        &root_text_frames(model_a, "msg_a", Some(1_000)),
    );
    a_parsed.extend(parser.feed(&cost_turn(
        command_a,
        json!({model_a: cumulative_entry(100, 10, 0.5, Some(1_000_000))}),
    )));
    let (_, a_tokens, a_window) = finished_fields(&a_parsed);
    assert_eq!((a_tokens, a_window), (1_000, 1_000_000));

    parser.set_input_command(command_b);
    parser.feed(&init(model_b));
    let mut b_parsed = feed_all(
        &mut parser,
        &root_text_frames(model_b, "msg_b", Some(50_000)),
    );
    b_parsed.extend(parser.feed(&cost_turn(
        command_b,
        json!({
            model_a: cumulative_entry(100, 10, 0.5, Some(1_000_000)),
            model_b: cumulative_entry(300, 30, 0.9, Some(200_000)),
        }),
    )));
    let (usage, tokens, window) = finished_fields(&b_parsed);
    assert_eq!((tokens, window), (50_000, 200_000));
    assert_eq!(model_usage_of(&usage, model_b).agent, "orchestrator");
}

#[test]
fn second_turn_without_usage_does_not_repeat_previous_measurement() {
    let model_a = "claude-opus-5-5";
    let command_a = command_id();
    let command_b = Uuid::parse_str("22222222-2222-4222-8222-222222222222").unwrap();
    let mut parser = Parser::new();
    parser.set_input_command(command_a);
    let mut a_parsed = feed_all(
        &mut parser,
        &root_text_frames(model_a, "msg_a", Some(50_000)),
    );
    a_parsed.extend(parser.feed(&cost_turn(
        command_a,
        json!({model_a: cumulative_entry(100, 10, 0.5, Some(1_000_000))}),
    )));
    let (_, tokens, window) = finished_fields(&a_parsed);
    assert_eq!((tokens, window), (50_000, 1_000_000));

    // Второй ход той же модели: настоящий корневой текст есть, замера нет.
    parser.set_input_command(command_b);
    let mut b_parsed = feed_all(&mut parser, &root_text_frames(model_a, "msg_a2", None));
    b_parsed.extend(parser.feed(&cost_turn(
        command_b,
        json!({model_a: cumulative_entry(100, 10, 0.5, Some(1_000_000))}),
    )));
    let (usage, tokens, window) = finished_fields(&b_parsed);
    assert_eq!(
        (tokens, window),
        (0, 1_000_000),
        "a missing measurement is not the previous turn's 50k again, but the known window stays"
    );
    assert_eq!(
        model_usage_of(&usage, model_a).input_tokens,
        0,
        "the cumulative delta of the unchanged baseline is still zero"
    );
}

#[test]
fn switched_back_without_usage_does_not_resurrect_first_measurement() {
    let model_a = "claude-opus-5-5";
    let model_b = "claude-opus-5-6";
    let command_a = command_id();
    let command_b = Uuid::parse_str("22222222-2222-4222-8222-222222222222").unwrap();
    let command_c = Uuid::parse_str("33333333-3333-4333-8333-333333333333").unwrap();
    let mut parser = Parser::new();
    parser.set_input_command(command_a);
    let mut parsed = feed_all(
        &mut parser,
        &root_text_frames(model_a, "msg_a", Some(50_000)),
    );
    parsed.extend(parser.feed(&cost_turn(
        command_a,
        json!({model_a: cumulative_entry(100, 10, 0.5, Some(1_000_000))}),
    )));
    assert_eq!(finished_fields(&parsed).1, 50_000);

    parser.set_input_command(command_b);
    let mut parsed = feed_all(&mut parser, &root_text_frames(model_b, "msg_b", None));
    parsed.extend(parser.feed(&cost_turn(
        command_b,
        json!({
            model_a: cumulative_entry(100, 10, 0.5, Some(1_000_000)),
            model_b: cumulative_entry(300, 30, 0.9, Some(200_000)),
        }),
    )));
    assert_eq!(
        (finished_fields(&parsed).1, finished_fields(&parsed).2),
        (0, 200_000),
        "the B turn without a measurement reports none of A's tokens"
    );

    parser.set_input_command(command_c);
    let mut parsed = feed_all(&mut parser, &root_text_frames(model_a, "msg_a2", None));
    parsed.extend(parser.feed(&cost_turn(
        command_c,
        json!({
            model_a: cumulative_entry(100, 10, 0.5, Some(1_000_000)),
            model_b: cumulative_entry(300, 30, 0.9, Some(200_000)),
        }),
    )));
    assert_eq!(
        (finished_fields(&parsed).1, finished_fields(&parsed).2),
        (0, 1_000_000),
        "switching back to A does not resurrect the first turn's measurement"
    );
}

#[test]
fn synthetic_error_zero_usage_does_not_replace_valid_measurement() {
    let model_a = "claude-opus-5-5";
    let command = command_id();
    let mut parser = Parser::new();
    parser.set_input_command(command);
    let _ = feed_all(
        &mut parser,
        &root_text_frames(model_a, "msg_a", Some(50_000)),
    );
    // Форма синтетического отказа из service_failure.jsonl: модель `<synthetic>`,
    // явный usage нулями — это маркер отсутствия расхода, не замер модели.
    let synthetic = parser.feed(
        &json!({"type":"assistant","parent_tool_use_id":null,
            "error":"server_error","is_api_error_message":true,"api_error_status":null,
            "message":{"id":"syn","model":"<synthetic>","role":"assistant",
                "content":[{"type":"text","text":"API Error: Connection refused"}],
                "usage":{"input_tokens":0,"cache_read_input_tokens":0,
                    "cache_creation_input_tokens":0,"output_tokens":0}}})
        .to_string(),
    );
    assert!(
        synthetic.iter().any(|p| matches!(
            p,
            Parsed::AssistantError { kind, .. } if kind == "server_error"
        )),
        "the synthetic error is still reported: {synthetic:?}"
    );
    let parsed = parser.feed(
        &json!({"type":"result","subtype":"error_during_execution","is_error":true,
            "api_error_status":500,"user_message_uuids":[command],
            "modelUsage":{model_a: cumulative_entry(100, 10, 0.5, Some(1_000_000))}})
        .to_string(),
    );
    let (_, tokens, window) = finished_fields(&parsed);
    assert_eq!(
        (tokens, window),
        (50_000, 1_000_000),
        "the valid measurement survives the synthetic zero marker"
    );
}

#[test]
fn steer_during_turn_keeps_measurement_for_combined_final() {
    let model_a = "claude-opus-5-5";
    let command_a = command_id();
    let command_b = Uuid::parse_str("22222222-2222-4222-8222-222222222222").unwrap();
    let mut parser = Parser::new();
    parser.set_input_command(command_a);
    let _ = feed_all(
        &mut parser,
        &root_text_frames(model_a, "msg_a", Some(50_000)),
    );
    // Владелец дописывает сообщение в идущий ход: замер хода общий, не сбрасывается.
    parser.set_input_command(command_b);
    let parsed = parser.feed(&cost_turn(
        command_b,
        json!({model_a: cumulative_entry(100, 10, 0.5, Some(1_000_000))}),
    ));
    let (_, tokens, window) = finished_fields(&parsed);
    assert_eq!(
        (tokens, window),
        (50_000, 1_000_000),
        "the combined final of a steered turn keeps its measurement"
    );
}

#[test]
fn adopted_wake_turn_keeps_measurement_when_message_is_written() {
    let rows = fixtures::replay_fixture_rows("background_wake_2_1_326");
    let mut parser = Parser::new();
    let mut before = replay_rows(&mut parser, &rows[..rows.len() - 2]);
    before.extend(
        parser.feed(
            &json!({"type":"stream_event","parent_tool_use_id":null,
            "event":{"type":"message_start","message":{"id":"w","model":"m",
                "usage":{"input_tokens":50_000}}}})
            .to_string(),
        ),
    );
    let first = *adopted(&before).last().expect("the wake turn is adopted");
    let second = Uuid::now_v7();
    parser.set_input_command(second);
    let parsed = parser.feed(&merged_result(second));
    assert_eq!(finished(&parsed), [first, second]);
    let tokens: Vec<u64> = parsed
        .iter()
        .filter_map(|p| match p {
            Parsed::Event(AdapterEvent::RunFinished { context_tokens, .. }) => {
                Some(*context_tokens)
            }
            _ => None,
        })
        .collect();
    assert_eq!(
        tokens,
        [0, 50_000],
        "the adopted run gets no measurement, the written message gets the turn's"
    );
}

#[test]
fn reset_process_drops_measurement_of_the_dead_turn() {
    let model_a = "claude-opus-5-5";
    let command_a = command_id();
    let command_b = Uuid::parse_str("22222222-2222-4222-8222-222222222222").unwrap();
    let mut parser = Parser::new();
    parser.set_input_command(command_a);
    let _ = feed_all(
        &mut parser,
        &root_text_frames(model_a, "msg_a", Some(50_000)),
    );
    // CLI перезапущен посреди хода: его замер новому процессу не принадлежит.
    parser.reset_process();
    parser.set_input_command(command_b);
    let mut parsed = feed_all(&mut parser, &root_text_frames(model_a, "msg_a2", None));
    parsed.extend(parser.feed(&cost_turn(
        command_b,
        json!({model_a: cumulative_entry(300, 30, 0.9, Some(1_000_000))}),
    )));
    let (_, tokens, window) = finished_fields(&parsed);
    assert_eq!(
        (tokens, window),
        (0, 1_000_000),
        "the dead process's measurement is not reported by the new turn"
    );
}

#[test]
fn duplicate_compact_boundary_is_dropped_by_frame_identity() {
    let mut parser = Parser::new();
    parser.mark_compact_manual(Uuid::now_v7());
    let boundary = json!({"type":"system","subtype":"compact_boundary",
        "uuid":"031c33e9-8858-4ae4-b128-ae032b295aca",
        "compact_metadata":{"trigger":"manual","pre_tokens":30111,"post_tokens":15694}})
    .to_string();
    let first = parser.feed(&boundary);
    assert!(
        first
            .iter()
            .any(|p| matches!(p, Parsed::Event(AdapterEvent::CompactionFinished { .. }))),
        "first boundary closes the episode"
    );
    let second = parser.feed(&boundary);
    assert!(
        !second
            .iter()
            .any(|p| matches!(p, Parsed::Event(AdapterEvent::CompactionFinished { .. }))),
        "repeated boundary frame must not close a second episode: {second:?}"
    );
}

/// Автоматическая граница из записанной фикстуры сжатия.
fn auto_boundary() -> String {
    fixtures::replay_fixture("compaction")
        .into_iter()
        .find(|line| line.contains("\"trigger\":\"auto\""))
        .unwrap()
}

fn compact_consumed(parsed: &[Parsed]) -> Vec<bool> {
    parsed
        .iter()
        .filter_map(|p| match p {
            Parsed::CompactResultConsumed { ok } => Some(*ok),
            _ => None,
        })
        .collect()
}

#[test]
fn auto_compaction_inside_a_wake_turn_keeps_its_result() {
    let rows = fixtures::replay_fixture_rows("background");
    let wake = rows.iter().position(|(_, f)| is_wake_result(f)).unwrap();
    let mut parser = Parser::new();
    let before = replay_rows(&mut parser, &rows[..wake]);
    let last = *adopted(&before).last().expect("the wake turn is adopted");
    let boundary = parser.feed(&auto_boundary());
    assert!(boundary.iter().any(|p| matches!(
        p,
        Parsed::Event(AdapterEvent::CompactionFinished { manual: false, .. })
    )));
    let result = replay_rows(&mut parser, &rows[wake..=wake]);
    assert_eq!(finished(&result), vec![last], "the wake turn still ends");
    assert!(compact_consumed(&result).is_empty());
    assert!(!parser.wake_turn_open());
}

#[test]
fn auto_compaction_error_inside_a_wake_turn_keeps_its_result() {
    let rows = fixtures::replay_fixture_rows("background");
    let wake = rows.iter().position(|(_, f)| is_wake_result(f)).unwrap();
    let mut parser = Parser::new();
    let before = replay_rows(&mut parser, &rows[..wake]);
    let last = *adopted(&before).last().unwrap();
    parser.feed(&json!({"type":"system","subtype":"status","status":"compacting"}).to_string());
    let mut frame: Value = serde_json::from_str(&rows[wake].1).unwrap();
    frame["is_error"] = json!(true);
    let result = parser.feed(&frame.to_string());
    assert_eq!(finished(&result), vec![last]);
    assert!(result.iter().any(|p| matches!(
        p,
        Parsed::Event(AdapterEvent::CompactionFinished { ok: false, .. })
    )));
}

#[test]
fn result_of_the_compact_command_without_a_boundary_is_a_failure() {
    let mut parser = Parser::new();
    parser.set_input_command(command_id());
    parser.feed(
        &json!({"type":"result","subtype":"success","is_error":false,
            "user_message_uuids":[command_id()],"modelUsage":{}})
        .to_string(),
    );
    let compact = Uuid::now_v7();
    parser.mark_compact_manual(compact);
    // Форма итога локальной команды из записанной фикстуры local_command.
    let parsed = parser.feed(
        &json!({"type":"result","subtype":"success","is_error":false,
            "result":"Not enough messages to compact.","local_command":"compact",
            "user_message_uuid":compact,"user_message_uuids":[compact],"modelUsage":{}})
        .to_string(),
    );
    assert_eq!(compact_consumed(&parsed), vec![false]);
    assert!(finished(&parsed).is_empty(), "no turn of the last command");
    assert!(adopted(&parsed).is_empty(), "not adopted as a wake turn");
}

#[test]
fn result_of_the_compact_command_after_its_boundary_is_a_success() {
    let mut parser = Parser::new();
    let compact = Uuid::now_v7();
    parser.mark_compact_manual(compact);
    parser.feed(
        &json!({"type":"system","subtype":"compact_boundary","uuid":"b1",
            "compact_metadata":{"trigger":"manual","pre_tokens":3,"post_tokens":1}})
        .to_string(),
    );
    let parsed = parser.feed(
        &json!({"type":"result","subtype":"success","is_error":false,"modelUsage":{}}).to_string(),
    );
    assert_eq!(compact_consumed(&parsed), vec![true]);
    assert!(finished(&parsed).is_empty());
}

#[test]
fn model_stream_of_the_compact_command_is_not_a_wake_turn() {
    let mut parser = Parser::new();
    parser.set_input_command(command_id());
    parser.feed(
        &json!({"type":"result","subtype":"success","is_error":false,
            "user_message_uuids":[command_id()],"modelUsage":{}})
        .to_string(),
    );
    parser.mark_compact_manual(Uuid::now_v7());
    let parsed = parser.feed(&stream(
        json!({"type":"message_start","message":{"model":"m","id":"x"}}),
    ));
    assert!(adopted(&parsed).is_empty());
    assert!(!parser.wake_turn_open());
}

/// Псевдоним `--model haiku` CLI разрешает сам: `system/init` и блоки основного
/// агента несут полное имя, по нему хаб узнаёт версию сессии.
#[test]
fn init_model_names_the_concrete_version_behind_the_alias() {
    let replay = fixtures::replay_evidence("start_stream");
    for version in ["claude-haiku-5-5", "claude-fable-5-2"] {
        let lines: Vec<String> = replay
            .out
            .iter()
            .map(|line| line.replace("claude-haiku-5-5", version))
            .collect();
        let mut parser = Parser::new();
        parser.set_input_command(command_id());
        let parsed = feed_all(&mut parser, &lines);
        let init = parsed
            .iter()
            .find_map(|p| match p {
                Parsed::Init { model, .. } => Some(model.clone()),
                _ => None,
            })
            .expect("init frame");
        assert_eq!(init, version);
        let main: Vec<&str> = parsed
            .iter()
            .filter_map(|p| match p {
                Parsed::Event(AdapterEvent::BlockStarted { agent, model, .. })
                    if agent == "orchestrator" =>
                {
                    Some(model.as_str())
                }
                _ => None,
            })
            .collect();
        assert!(!main.is_empty(), "main agent blocks");
        assert!(main.iter().all(|model| *model == version), "{main:?}");
    }
}

#[test]
fn live_prompt_suggestion_frame_becomes_an_event_after_the_result() {
    let lines = fixtures::replay_fixture("prompt_suggestion");
    let mut parser = Parser::new();
    let parsed = feed_all(&mut parser, &lines);
    let suggestions: Vec<&str> = parsed
        .iter()
        .filter_map(|p| match p {
            Parsed::Event(AdapterEvent::PromptSuggested { text }) => Some(text.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(suggestions, ["try it with an empty string"]);
    // Кадр известен: диагностики незнакомого кадра нет.
    assert!(!parsed.iter().any(|p| matches!(
        p,
        Parsed::Event(AdapterEvent::Diagnostic {
            kind: "unknown_event",
            ..
        })
    )));
}

#[test]
fn prompt_suggestion_is_trimmed_capped_and_empty_is_ignored() {
    let mut parser = Parser::new();
    let long = "щ".repeat(5_000);
    let frame = json!({"type": "prompt_suggestion", "suggestion": format!("  {long}  "), "uuid": "u", "session_id": "s"});
    let parsed = parser.feed(&frame.to_string());
    let [Parsed::Event(AdapterEvent::PromptSuggested { text })] = parsed.as_slice() else {
        panic!("{parsed:?}");
    };
    assert!(text.len() <= canterlot_proto::limits::MAX_PROMPT_SUGGESTION_BYTES);
    assert!(text.starts_with('щ'));
    for frame in [
        json!({"type": "prompt_suggestion", "suggestion": "   "}),
        json!({"type": "prompt_suggestion"}),
    ] {
        assert!(matches!(
            parser.feed(&frame.to_string()).as_slice(),
            [Parsed::Ignored]
        ));
    }
}

#[test]
fn prompt_suggestion_debug_hides_the_text() {
    let event = AdapterEvent::PromptSuggested {
        text: "PRIVATE_SUGGESTION".into(),
    };
    let debug = format!("{event:?}");
    assert!(!debug.contains("PRIVATE_SUGGESTION"), "{debug}");
    assert!(debug.contains("text_bytes"));
}

fn goal_frame(text: &str) -> String {
    json!({
        "type": "assistant",
        "message": {"model": "<synthetic>", "content": [{"type": "text", "text": text}]},
        "local_command_run": {"command": "goal", "args": ""},
        "local_command_source": "<local-command-stdout></local-command-stdout>"
    })
    .to_string()
}

fn goal_of(parsed: &[Parsed]) -> Option<Option<canterlot_proto::goals::GoalState>> {
    parsed.iter().find_map(|item| match item {
        Parsed::Goal { goal } => Some(goal.clone()),
        _ => None,
    })
}

#[test]
fn goal_set_and_active_replies_become_one_snapshot() {
    for (text, turns) in [
        ("Goal set: Подготовить отчёт", None),
        ("Goal active: Подготовить отчёт (3 turns)", Some(3)),
    ] {
        let mut parser = Parser::new();
        let parsed = parser.feed(&goal_frame(text));
        let goal = goal_of(&parsed)
            .unwrap_or_else(|| panic!("no goal in {parsed:?}"))
            .unwrap();
        assert_eq!(goal.objective, "Подготовить отчёт");
        assert_eq!(goal.status, canterlot_proto::goals::GoalStatus::Active);
        assert_eq!(goal.turns_used, turns);
    }
}

#[test]
fn goal_paused_reply_keeps_objective_and_status() {
    let text = "Goal paused: Подготовить отчёт (2 turns)\nSend a message to continue, or run /goal clear.\nClaude's reason: waiting for input";
    let mut parser = Parser::new();
    let parsed = parser.feed(&goal_frame(text));
    let goal = goal_of(&parsed).unwrap().unwrap();
    assert_eq!(goal.objective, "Подготовить отчёт");
    assert_eq!(goal.status, canterlot_proto::goals::GoalStatus::Paused);
    assert_eq!(goal.turns_used, Some(2));
}

#[test]
fn goal_clear_replies_remove_the_state() {
    for text in [
        "Goal cleared: Подготовить отчёт",
        "No goal set",
        "Goal cleared after an unrecoverable error (context_limit): \"Подготовить отчёт\". Run /goal again to continue.",
    ] {
        let mut parser = Parser::new();
        let parsed = parser.feed(&goal_frame(text));
        assert_eq!(goal_of(&parsed), Some(None), "text: {text}");
    }
}

#[test]
fn goal_limit_notice_and_unknown_text_do_not_change_state() {
    for text in [
        "Goal condition is limited to 2048 characters (got 3000)",
        "Send a message to continue, or run /goal clear.",
        "Something unrelated happened",
    ] {
        let mut parser = Parser::new();
        let parsed = parser.feed(&goal_frame(text));
        assert_eq!(goal_of(&parsed), None, "text: {text}");
    }
}

#[test]
fn goal_text_outside_a_synthetic_command_is_ignored() {
    let mut parser = Parser::new();
    let frame = json!({
        "type": "assistant",
        "message": {"model": "model-mini", "content": [{"type": "text", "text": "Goal set: not a command"}]}
    });
    let parsed = parser.feed(&frame.to_string());
    assert_eq!(goal_of(&parsed), None, "{parsed:?}");
}

#[test]
fn goal_objective_is_bounded_and_debug_hides_it() {
    let text = format!("Goal set: {}", "ц".repeat(3000));
    let mut parser = Parser::new();
    let parsed = parser.feed(&goal_frame(&text));
    let goal = goal_of(&parsed).unwrap().unwrap();
    assert_eq!(
        goal.objective.len(),
        canterlot_proto::goals::MAX_OBJECTIVE_BYTES
    );
}

fn merged_result(uuid: Uuid) -> String {
    json!({
        "type": "result",
        "subtype": "success",
        "is_error": false,
        "user_message_uuids": [uuid],
        "origin": {"kind": "task-notification", "producer": "session-task", "runId": "r"},
        "modelUsage": {},
    })
    .to_string()
}

fn awaiting_input(parsed: &[Parsed]) -> bool {
    parsed.iter().any(|p| {
        matches!(
            p,
            Parsed::Event(AdapterEvent::Phase {
                phase: Phase::AwaitingInput,
                ..
            })
        )
    })
}

// CLI 2.1.326 берёт сообщение, записанное в начале пробуждающего хода, в тот же ход: у `result`
// остаётся `origin` уведомления, а сообщение названо в `user_message_uuids`.
#[test]
fn wake_turn_that_took_the_written_message_finishes_it() {
    let mut parser = Parser::new();
    parser.set_input_command(command_id());
    let parsed = parser.feed(&merged_result(command_id()));
    assert_eq!(finished(&parsed), [command_id()]);
    assert!(awaiting_input(&parsed), "the CLI is idle after the result");
    assert!(!parser.wake_turn_open());
}

#[test]
fn adopted_wake_turn_that_took_the_written_message_finishes_both() {
    let rows = fixtures::replay_fixture_rows("background_wake_2_1_326");
    let mut parser = Parser::new();
    let mut before = replay_rows(&mut parser, &rows[..rows.len() - 2]);
    before.extend(
        parser.feed(
            &json!({"type":"stream_event","parent_tool_use_id":null,
            "event":{"type":"message_start","message":{"id":"w","model":"m","usage":{}}}})
            .to_string(),
        ),
    );
    // Пробуждающий ход открыт и принят на первую команду; владелец пишет вторую.
    let first = *adopted(&before).last().expect("the wake turn is adopted");
    let second = Uuid::now_v7();
    parser.set_input_command(second);
    let parsed = parser.feed(&merged_result(second));
    assert_eq!(
        finished(&parsed),
        [first, second],
        "the adopted run ends, then the message"
    );
    assert!(awaiting_input(&parsed));
    assert!(!parser.wake_turn_open());
}

/// Размышление без видимого текста и повтор запроса — признаки жизни хода: хаб не должен
/// принимать их за тишину и спасать ход, который ещё думает.
#[test]
fn reasoning_and_retry_frames_report_liveness() {
    let mut parser = Parser::new();
    parser.set_input_command(command_id());
    for frame in [
        json!({"type":"system","subtype":"thinking_tokens","tokens":128,"session_id":"s"}),
        json!({"type":"system","subtype":"api_retry","attempt":1,"max_retries":5,"session_id":"s"}),
    ] {
        let parsed = parser.feed(&frame.to_string());
        assert!(
            parsed
                .iter()
                .any(|p| matches!(p, Parsed::Event(AdapterEvent::Progress))),
            "{frame}: {parsed:?}"
        );
    }
}

#[test]
fn an_empty_thinking_delta_reports_liveness_without_a_blank_block_delta() {
    let mut parser = Parser::new();
    parser.set_input_command(command_id());
    let start = json!({"type":"stream_event","session_id":"s","parent_tool_use_id":null,
        "event":{"type":"content_block_start","index":0,
                 "content_block":{"type":"thinking","thinking":""}}});
    parser.feed(&start.to_string());
    let delta = json!({"type":"stream_event","session_id":"s","parent_tool_use_id":null,
        "event":{"type":"content_block_delta","index":0,
                 "delta":{"type":"thinking_delta","thinking":""}}});
    let parsed = parser.feed(&delta.to_string());
    assert!(
        parsed
            .iter()
            .any(|p| matches!(p, Parsed::Event(AdapterEvent::Progress))),
        "{parsed:?}"
    );
    assert!(deltas(&parsed).is_empty(), "no empty delta is shipped");
}

fn finish_ends(parsed: &[Parsed]) -> Vec<(Uuid, canterlot_worker::adapter::RunEnd)> {
    parsed
        .iter()
        .filter_map(|p| match p {
            Parsed::Event(AdapterEvent::RunFinished {
                input_command_id,
                end,
                ..
            }) => Some((*input_command_id, *end)),
            _ => None,
        })
        .collect()
}

fn result_frame(uuid: Uuid, is_error: bool, reason: Option<&str>) -> String {
    let mut frame = json!({
        "type": "result",
        "subtype": if is_error { "error_during_execution" } else { "success" },
        "is_error": is_error,
        "user_message_uuids": [uuid],
        "origin": {"kind": "task-notification", "producer": "session-task", "runId": "r"},
        "modelUsage": {},
    });
    if let Some(reason) = reason {
        frame["terminal_reason"] = json!(reason);
    }
    frame.to_string()
}

#[test]
fn aborted_results_end_the_run_as_interrupted_not_failed() {
    use canterlot_worker::adapter::RunEnd;
    for reason in ["aborted_tools", "aborted_streaming"] {
        let mut parser = Parser::new();
        parser.set_input_command(command_id());
        let parsed = parser.feed(&result_frame(command_id(), true, Some(reason)));
        assert_eq!(
            finish_ends(&parsed),
            [(command_id(), RunEnd::Interrupted)],
            "{reason}"
        );
    }
    let mut parser = Parser::new();
    parser.set_input_command(command_id());
    let parsed = parser.feed(&result_frame(command_id(), true, None));
    assert_eq!(finish_ends(&parsed), [(command_id(), RunEnd::Failed)]);
    let mut parser = Parser::new();
    parser.set_input_command(command_id());
    let parsed = parser.feed(&result_frame(command_id(), false, None));
    assert_eq!(finish_ends(&parsed), [(command_id(), RunEnd::Completed)]);
}

/// Один итог закрывает две команды: каждая получает конец этого итога, а не `Completed`.
#[test]
fn one_result_closing_two_commands_gives_each_the_results_own_end() {
    use canterlot_worker::adapter::RunEnd;
    let rows = fixtures::replay_fixture_rows("background_wake_2_1_326");
    let mut parser = Parser::new();
    let mut before = replay_rows(&mut parser, &rows[..rows.len() - 2]);
    before.extend(
        parser.feed(
            &json!({"type":"stream_event","parent_tool_use_id":null,
            "event":{"type":"message_start","message":{"id":"w","model":"m","usage":{}}}})
            .to_string(),
        ),
    );
    let first = *adopted(&before).last().expect("the wake turn is adopted");
    let second = Uuid::now_v7();
    parser.set_input_command(second);
    let parsed = parser.feed(&result_frame(second, true, Some("aborted_tools")));
    assert_eq!(
        finish_ends(&parsed),
        [(first, RunEnd::Interrupted), (second, RunEnd::Interrupted)]
    );
}

fn cost_turn(command: Uuid, models: Value) -> String {
    json!({"type":"result","subtype":"success","is_error":false,
        "user_message_uuids":[command],"modelUsage":models})
    .to_string()
}

fn turn_usage_of(parsed: &[Parsed]) -> Vec<canterlot_worker::adapter::ModelUsage> {
    parsed
        .iter()
        .find_map(|p| match p {
            Parsed::Event(AdapterEvent::RunFinished { usage, .. }) => Some(usage.clone()),
            _ => None,
        })
        .expect("a finished turn")
}

#[test]
fn cost_is_per_turn_although_cost_usd_is_cumulative() {
    let mut parser = Parser::new();
    let model = |input: u64, cost: f64| {
        json!({"inputTokens":input,"outputTokens":10,"cacheReadInputTokens":0,
            "cacheCreationInputTokens":0,"costUSD":cost,"contextWindow":200000})
    };
    let first = Uuid::now_v7();
    parser.set_input_command(first);
    let one = turn_usage_of(&parser.feed(&cost_turn(
        first,
        json!({"claude-opus-5-5": model(100, 0.5), "claude-haiku-5-5": model(10, 0.0123)}),
    )));
    let second = Uuid::now_v7();
    parser.set_input_command(second);
    let two = turn_usage_of(&parser.feed(&cost_turn(
        second,
        json!({"claude-opus-5-5": model(250, 0.8), "claude-haiku-5-5": model(10, 0.0123)}),
    )));
    let cost = |usage: &[canterlot_worker::adapter::ModelUsage], name: &str| {
        usage
            .iter()
            .find(|u| u.model == name)
            .unwrap()
            .cost_micro_usd
    };
    assert_eq!(cost(&one, "claude-opus-5-5"), Some(500_000));
    assert_eq!(cost(&one, "claude-haiku-5-5"), Some(12_300));
    assert_eq!(cost(&two, "claude-opus-5-5"), Some(300_000));
    assert_eq!(
        cost(&two, "claude-haiku-5-5"),
        Some(0),
        "idle side model costs nothing this turn"
    );
}

#[test]
fn missing_cost_usd_stays_unknown_not_zero() {
    let mut parser = Parser::new();
    let command = Uuid::now_v7();
    parser.set_input_command(command);
    let usage = turn_usage_of(&parser.feed(&cost_turn(
        command,
        json!({"claude-opus-5-5": {"inputTokens":5,"outputTokens":1}}),
    )));
    assert_eq!(usage[0].cost_micro_usd, None);
}

/// Цена модели за ход по последовательности накопительных замеров `costUSD`:
/// `None` — замера в кадре нет.
fn costs_over_turns(parser: &mut Parser, samples: &[Option<f64>]) -> Vec<Option<u64>> {
    samples
        .iter()
        .map(|sample| {
            let command = Uuid::now_v7();
            parser.set_input_command(command);
            let mut model = json!({"inputTokens":1,"outputTokens":1});
            if let Some(usd) = sample {
                model["costUSD"] = json!(usd);
            }
            let usage =
                turn_usage_of(&parser.feed(&cost_turn(command, json!({"claude-opus-5-5": model}))));
            usage[0].cost_micro_usd
        })
        .collect()
}

#[test]
fn a_missing_cost_sample_does_not_reset_the_cumulative_baseline() {
    let mut parser = Parser::new();
    let costs = costs_over_turns(&mut parser, &[Some(0.20), None, Some(0.30)]);
    assert_eq!(costs, [Some(200_000), None, Some(100_000)]);
    let known: u64 = costs.iter().flatten().sum();
    assert!(known <= 300_000, "the sum never exceeds the CLI counter");
}

#[test]
fn an_invalid_cost_sample_is_treated_like_a_missing_one() {
    let mut parser = Parser::new();
    let costs = costs_over_turns(&mut parser, &[Some(0.20), Some(-1.0), Some(0.30)]);
    assert_eq!(costs, [Some(200_000), None, Some(100_000)]);
}

#[test]
fn a_lower_cost_sample_starts_a_new_baseline_without_going_negative() {
    let mut parser = Parser::new();
    let costs = costs_over_turns(&mut parser, &[Some(0.50), Some(0.10), Some(0.25)]);
    assert_eq!(costs, [Some(500_000), Some(100_000), Some(150_000)]);
}

#[test]
fn a_resumed_cli_process_starts_the_cost_counter_over() {
    let mut parser = Parser::new();
    let before = costs_over_turns(&mut parser, &[Some(0.40)]);
    parser.reset_process();
    let after = costs_over_turns(&mut parser, &[Some(0.15), Some(0.20)]);
    assert_eq!(before, [Some(400_000)]);
    assert_eq!(after, [Some(150_000), Some(50_000)]);
}

/// Размышление с одними пустыми приращениями и подписью (CLI без показа мыслей) всё равно
/// закрывается пустым итогом: иначе блок висит `streaming` весь ход, и карточка ответа
/// показывает давно закончившееся «Рассуждает».
#[test]
fn an_empty_thinking_block_is_finalized_with_empty_text() {
    let mut parser = Parser::new();
    parser.set_input_command(command_id());
    let frame = |event: Value| {
        json!({"type":"stream_event","session_id":"s","parent_tool_use_id":null,"event":event})
            .to_string()
    };
    let mut parsed = Vec::new();
    for event in [
        json!({"type":"content_block_start","index":0,
               "content_block":{"type":"thinking","thinking":""}}),
        json!({"type":"content_block_delta","index":0,
               "delta":{"type":"thinking_delta","thinking":""}}),
        json!({"type":"content_block_delta","index":0,
               "delta":{"type":"signature_delta","signature":"abc"}}),
        json!({"type":"content_block_stop","index":0}),
    ] {
        parsed.extend(parser.feed(&frame(event)));
    }
    let started = parsed.iter().any(|p| {
        matches!(
            p,
            Parsed::Event(AdapterEvent::BlockStarted {
                kind: BlockKind::Reasoning,
                ..
            })
        )
    });
    assert!(started, "{parsed:?}");
    let finals = finals(&parsed);
    assert_eq!(finals.len(), 1, "{parsed:?}");
    assert!(
        matches!(finals[0], AdapterEvent::BlockFinal { text, .. } if text.is_empty()),
        "{finals:?}"
    );
}

// Происхождение основного ответа: одинаковый текст доказывается настоящим кадром
// ассистента основного агента, а не отсутствием parent_tool_use_id или именем модели.

fn text_flags(parsed: &[Parsed]) -> Vec<bool> {
    parsed
        .iter()
        .filter_map(|parsed| match parsed {
            Parsed::Event(AdapterEvent::BlockStarted {
                kind: BlockKind::Text,
                main_assistant_text,
                ..
            }) => Some(*main_assistant_text),
            _ => None,
        })
        .collect()
}

#[test]
fn streamed_and_whole_main_assistant_text_is_proven() {
    let replay = fixtures::replay_evidence("start_stream");
    let mut parser = Parser::new();
    parser.set_input_command(command_id());
    let parsed = feed_all(&mut parser, &replay.out);
    let flags = text_flags(&parsed);
    assert!(!flags.is_empty(), "{parsed:?}");
    assert!(flags.iter().all(|flag| *flag), "{parsed:?}");

    let lines = fixtures::replay_fixture("whole_message_tool");
    let mut parser = Parser::new();
    parser.set_input_command(command_id());
    let parsed = feed_all(&mut parser, &lines);
    let flags = text_flags(&parsed);
    assert!(!flags.is_empty(), "{parsed:?}");
    assert!(flags.iter().all(|flag| *flag), "{parsed:?}");
}

#[test]
fn subagent_whole_text_with_the_same_visible_text_is_not_proven() {
    let mut parser = Parser::new();
    let parsed = parser.feed(
        &json!({"type": "assistant", "parent_tool_use_id": "missing",
            "message": {"content": [{"type": "text", "text": "Same answer."}]}})
        .to_string(),
    );
    assert_eq!(text_flags(&parsed), [false], "{parsed:?}");
    assert!(finals(&parsed).iter().any(|event| matches!(
        event,
        AdapterEvent::BlockFinal { text, .. } if text == "Same answer."
    )));
}

#[test]
fn local_command_synthetic_error_and_result_text_is_not_proven() {
    let mut parser = Parser::new();
    let mut parsed = parser.feed(
        &json!({"type": "assistant", "local_command_source": "<local-command-stdout>",
            "message": {"model": "<synthetic>", "content": [{"type": "text", "text": "Same answer."}]}})
        .to_string(),
    );
    parsed.extend(parser.feed(
        &json!({"type": "assistant",
            "message": {"model": "<synthetic>", "content": [{"type": "text", "text": "Same answer."}]}})
        .to_string(),
    ));
    parsed.extend(
        parser.feed(
            &json!({"type": "assistant", "error": "boom",
            "message": {"content": [{"type": "text", "text": "Same answer."}]}})
            .to_string(),
        ),
    );
    parsed.extend(
        parser.feed(
            &json!({"type": "result", "is_error": false, "result": "Same answer."}).to_string(),
        ),
    );
    assert!(text_flags(&parsed).iter().all(|flag| !flag), "{parsed:?}");
    assert!(
        parsed.iter().any(|parsed| matches!(
            parsed,
            Parsed::Event(AdapterEvent::BlockStarted {
                kind: BlockKind::Text,
                ..
            })
        )),
        "the local command still has ordinary text: {parsed:?}"
    );
}

#[test]
fn untyped_and_unknown_assistant_blocks_are_not_proven() {
    let mut parser = Parser::new();
    let mut parsed = parser.feed(
        &json!({"type": "assistant",
        "message": {"content": [
            {"text": "Same answer."},
            {"type": "future_block", "text": "Same answer."}
        ]}})
        .to_string(),
    );
    parsed.extend(
        parser.feed(
            &json!({"type": "assistant",
            "message": {"content": [{"type": "future_block", "text": "Same answer."}]}})
            .to_string(),
        ),
    );
    assert!(text_flags(&parsed).is_empty(), "{parsed:?}");
}

#[test]
fn subagent_stream_and_stream_without_its_start_are_not_proven() {
    let mut parser = Parser::new();
    let child = |event: Value| {
        json!({"type": "stream_event", "parent_tool_use_id": "missing", "event": event}).to_string()
    };
    let mut parsed = Vec::new();
    for event in [
        main_message_start("msg_child"),
        json!({"type": "content_block_start", "index": 0,
            "content_block": {"type": "text", "text": ""}}),
        json!({"type": "content_block_delta", "index": 0,
            "delta": {"type": "text_delta", "text": "Same answer."}}),
    ] {
        parsed.extend(parser.feed(&child(event)));
    }
    assert_eq!(text_flags(&parsed), [false], "{parsed:?}");

    let mut parser = Parser::new();
    let parsed = parser.feed(&stream(json!({"type": "content_block_start", "index": 0,
            "content_block": {"type": "text", "text": ""}})));
    assert_eq!(text_flags(&parsed), [false], "{parsed:?}");
}

#[test]
fn compact_stream_and_reset_process_do_not_inherit_main_text() {
    let mut parser = Parser::new();
    parser
        .feed(&json!({"type": "system", "subtype": "status", "status": "compacting"}).to_string());
    let mut parsed = parser.feed(&stream_frame(
        main_message_start("msg_summary"),
        json!(null),
    ));
    parsed.extend(
        parser.feed(&stream(json!({"type": "content_block_start", "index": 0,
            "content_block": {"type": "text", "text": ""}}))),
    );
    assert_eq!(text_flags(&parsed), [false], "{parsed:?}");

    let mut parser = Parser::new();
    parser.set_input_command(command_id());
    let mut parsed = parser.feed(&stream_frame(main_message_start("msg_main"), json!(null)));
    parsed.extend(
        parser.feed(&stream(json!({"type": "content_block_start", "index": 0,
            "content_block": {"type": "text", "text": ""}}))),
    );
    assert_eq!(text_flags(&parsed), [true], "{parsed:?}");
    parser.reset_process();
    let parsed = parser.feed(&stream(json!({"type": "content_block_start", "index": 0,
            "content_block": {"type": "text", "text": ""}})));
    assert_eq!(text_flags(&parsed), [false], "{parsed:?}");
}

#[test]
fn message_stop_ends_the_proven_stream_binding() {
    // Та же форма без остановки доказывается: негативный кадр ниже проверяет
    // именно `message_stop`, а не отсутствие роли в синтетическом старте.
    let mut baseline = Parser::new();
    baseline.set_input_command(command_id());
    let mut before = baseline.feed(&stream_frame(main_message_start("msg_main"), json!(null)));
    before.extend(baseline.feed(&stream_frame(text_block_start(0), json!(null))));
    assert_eq!(text_flags(&before), [true], "{before:?}");

    let mut parser = Parser::new();
    parser.set_input_command(command_id());
    let mut parsed = parser.feed(&stream_frame(main_message_start("msg_main"), json!(null)));
    parsed.extend(parser.feed(&stream(json!({"type": "message_stop"}))));
    parsed.extend(
        parser.feed(&stream(json!({"type": "content_block_start", "index": 0,
            "content_block": {"type": "text", "text": ""}}))),
    );
    assert_eq!(text_flags(&parsed), [false], "{parsed:?}");
}

#[test]
fn roleless_main_stream_stays_untrusted_markdown() {
    let mut parser = Parser::new();
    let mut parsed = parser.feed(&stream_frame(
        json!({"type": "message_start", "message": {"model": "m", "id": "msg_legacy"}}),
        json!(null),
    ));
    parsed.extend(parser.feed(&stream_frame(text_block_start(0), json!(null))));
    parsed.extend(parser.feed(&stream_frame(
        text_block_delta(0, "Same answer."),
        json!(null),
    )));
    parsed.extend(parser.feed(&stream_frame(
        json!({"type": "content_block_stop", "index": 0}),
        json!(null),
    )));
    assert_eq!(text_flags(&parsed), [false], "{parsed:?}");
    assert!(
        parsed.iter().any(|parsed| matches!(
            parsed,
            Parsed::Event(AdapterEvent::BlockFinal { text, .. }) if text == "Same answer."
        )),
        "{parsed:?}"
    );
}

// Регрессии границ доверия: доказательство потока требует настоящего главного
// сообщения ассистента, а чужая ветка не заменяет и не закрывает доказанный блок.

fn main_message_start(id: &str) -> Value {
    json!({"type": "message_start", "message": {
        "id": id, "role": "assistant", "model": "m", "content": []}})
}

fn stream_frame(event: Value, parent: Value) -> String {
    json!({"type": "stream_event", "parent_tool_use_id": parent, "event": event}).to_string()
}

fn text_block_start(index: u64) -> Value {
    json!({"type": "content_block_start", "index": index,
        "content_block": {"type": "text", "text": ""}})
}

fn text_block_delta(index: u64, text: &str) -> Value {
    json!({"type": "content_block_delta", "index": index,
        "delta": {"type": "text_delta", "text": text}})
}

#[test]
fn stream_start_requires_a_genuine_main_assistant_message() {
    for message in [
        json!(null),
        json!({}),
        json!({"role": "user", "content": []}),
        json!({"role": "assistant", "model": "<synthetic>", "content": []}),
    ] {
        let mut parser = Parser::new();
        let mut parsed = parser.feed(&stream_frame(
            json!({"type": "message_start", "message": message.clone()}),
            json!(null),
        ));
        parsed.extend(parser.feed(&stream_frame(text_block_start(0), json!(null))));
        assert!(
            text_flags(&parsed).iter().all(|flag| !flag),
            "{message}: {parsed:?}"
        );
    }

    let mut parser = Parser::new();
    let mut parsed = parser.feed(&stream_frame(main_message_start("m1"), json!(null)));
    parsed.extend(parser.feed(&stream_frame(text_block_start(0), json!(null))));
    assert_eq!(text_flags(&parsed), [true], "{parsed:?}");

    for field in [
        "error",
        "local_command_source",
        "local_command_run",
        "local_command",
    ] {
        let mut frame = json!({"type": "stream_event", "parent_tool_use_id": null,
            "event": main_message_start("m1")});
        frame[field] = json!({"command": "context"});
        let mut parser = Parser::new();
        let mut parsed = parser.feed(&frame.to_string());
        parsed.extend(parser.feed(&stream_frame(text_block_start(0), json!(null))));
        assert!(
            text_flags(&parsed).iter().all(|flag| !flag),
            "{field}: {parsed:?}"
        );
    }
}

#[test]
fn child_stream_does_not_clear_or_replace_main_proof() {
    let mut parser = Parser::new();
    let mut parsed = parser.feed(&stream_frame(main_message_start("m1"), json!(null)));
    parsed.extend(parser.feed(&stream_frame(
        json!({"type": "message_start", "message": {
            "id": "c1", "role": "assistant", "model": "m", "content": []}}),
        json!("toolu_child"),
    )));
    parsed.extend(parser.feed(&stream_frame(
        json!({"type": "message_stop"}),
        json!("toolu_child"),
    )));
    parsed.extend(parser.feed(&stream_frame(text_block_start(0), json!(null))));
    assert_eq!(text_flags(&parsed), [true], "{parsed:?}");

    // Чужая ветка с тем же номером блока не заменяет и не закрывает главный текст.
    let mut parser = Parser::new();
    let mut parsed = parser.feed(&stream_frame(main_message_start("m1"), json!(null)));
    parsed.extend(parser.feed(&stream_frame(text_block_start(0), json!(null))));
    parsed.extend(parser.feed(&stream_frame(text_block_start(0), json!("toolu_child"))));
    parsed.extend(parser.feed(&stream_frame(
        text_block_delta(0, "Child"),
        json!("toolu_child"),
    )));
    parsed.extend(parser.feed(&stream_frame(
        json!({"type": "content_block_stop", "index": 0}),
        json!("toolu_child"),
    )));
    parsed.extend(parser.feed(&stream_frame(text_block_delta(0, "Main"), json!(null))));
    parsed.extend(parser.feed(&stream_frame(
        json!({"type": "content_block_stop", "index": 0}),
        json!(null),
    )));
    assert_eq!(text_flags(&parsed), [true], "{parsed:?}");
    let text = parsed
        .iter()
        .find_map(|parsed| match parsed {
            Parsed::Event(AdapterEvent::BlockFinal { text, .. }) => Some(text.clone()),
            _ => None,
        })
        .expect("main final");
    assert_eq!(text, "Main", "{parsed:?}");
    assert!(
        !deltas(&parsed).iter().any(|parsed| matches!(
            parsed,
            Parsed::Event(AdapterEvent::BlockDelta { append, .. }) if append == "Child"
        )),
        "{parsed:?}"
    );
}

#[test]
fn malformed_parent_is_never_main() {
    for parent in [json!(42), json!({}), json!(["toolu_child"])] {
        let mut parser = Parser::new();
        let mut parsed = parser.feed(&stream_frame(main_message_start("m1"), json!(null)));
        parsed.extend(parser.feed(&stream_frame(text_block_start(0), parent.clone())));
        assert!(
            text_flags(&parsed).iter().all(|flag| !flag),
            "{parent}: {parsed:?}"
        );
    }

    let mut parser = Parser::new();
    let parsed = parser.feed(
        &json!({"type": "assistant", "parent_tool_use_id": 42,
            "message": {"role": "assistant", "content": [{"type": "text", "text": "Same answer."}]}})
        .to_string(),
    );
    assert!(text_flags(&parsed).iter().all(|flag| !flag), "{parsed:?}");
}

#[test]
fn result_and_compaction_boundaries_clear_stream_proof() {
    let mut parser = Parser::new();
    let mut parsed = parser.feed(&stream_frame(main_message_start("m1"), json!(null)));
    parsed.extend(
        parser.feed(&json!({"type": "result", "is_error": false, "result": "done"}).to_string()),
    );
    parsed.extend(parser.feed(&stream_frame(text_block_start(0), json!(null))));
    assert!(text_flags(&parsed).iter().all(|flag| !flag), "{parsed:?}");

    let mut parser = Parser::new();
    let mut parsed = parser.feed(&stream_frame(main_message_start("m1"), json!(null)));
    parsed.extend(
        parser.feed(
            &json!({"type": "system", "subtype": "status", "status": "compacting"}).to_string(),
        ),
    );
    parsed.extend(parser.feed(&stream_frame(text_block_start(0), json!(null))));
    assert!(text_flags(&parsed).iter().all(|flag| !flag), "{parsed:?}");

    let mut parser = Parser::new();
    let mut parsed = parser.feed(&stream_frame(main_message_start("m1"), json!(null)));
    parsed.extend(
        parser.feed(
            &json!({"type": "system", "subtype": "compact_boundary", "uuid": "b1",
            "compact_metadata": {"trigger": "auto"}})
            .to_string(),
        ),
    );
    parsed.extend(parser.feed(&stream_frame(text_block_start(0), json!(null))));
    assert!(text_flags(&parsed).iter().all(|flag| !flag), "{parsed:?}");
}

#[test]
fn whole_command_run_and_command_frames_are_not_proven_main_text() {
    for field in ["local_command_run", "local_command"] {
        let mut frame = json!({"type": "assistant", "parent_tool_use_id": null,
            "message": {"role": "assistant",
                "content": [{"type": "text", "text": "Same answer."}]}});
        frame[field] = json!({"command": "context"});
        let mut parser = Parser::new();
        let parsed = parser.feed(&frame.to_string());
        assert!(
            text_flags(&parsed).iter().all(|flag| !flag),
            "{field}: {parsed:?}"
        );
        assert!(
            parsed.iter().any(|parsed| matches!(
                parsed,
                Parsed::Event(AdapterEvent::BlockStarted {
                    kind: BlockKind::Text,
                    ..
                })
            )),
            "ordinary Markdown stays: {parsed:?}"
        );
    }
}

#[test]
fn whole_assistant_without_role_keeps_unproven_markdown() {
    let mut parser = Parser::new();
    let parsed = parser.feed(
        &json!({"type": "assistant",
            "message": {"content": [{"type": "text", "text": "Same answer."}]}})
        .to_string(),
    );
    assert_eq!(text_flags(&parsed), [false], "{parsed:?}");
    assert!(
        parsed.iter().any(|parsed| matches!(
            parsed,
            Parsed::Event(AdapterEvent::BlockFinal { text, .. }) if text == "Same answer."
        )),
        "{parsed:?}"
    );
}
