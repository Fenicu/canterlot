//! Запросы сервера Codex (задача 4 плана 2b, шаг 1). Записанные кадры —
//! docs/stage0/evidence/codex/, сконструированные — tests/it/fixtures/codex/.

use canterlot_proto::requests::{AnswerValue, DecisionPayload, PermissionBehavior};
use canterlot_worker::adapter::{
    AdapterEvent, Phase,
    codex::{
        requests::{Intake, Requests, Resolved, RouteCtx, check_decision, cli_policy_mark},
        rpc::RpcId,
    },
};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::path::PathBuf;
use uuid::Uuid;

fn evidence_data(name: &str, line: usize) -> Value {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../docs/stage0/evidence/codex")
        .join(format!("{name}.jsonl"));
    let text = std::fs::read_to_string(&path).unwrap();
    let wrapper: Value = serde_json::from_str(text.lines().nth(line - 1).unwrap()).unwrap();
    wrapper["data"].clone()
}

fn fixture_data(name: &str, line: usize) -> Value {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/it/fixtures/codex")
        .join(format!("{name}.jsonl"));
    let text = std::fs::read_to_string(&path).unwrap();
    let wrapper: Value = serde_json::from_str(text.lines().nth(line - 1).unwrap()).unwrap();
    wrapper["data"].clone()
}

fn rpc_id(data: &Value) -> RpcId {
    match &data["id"] {
        Value::Number(n) => RpcId::Int(n.as_i64().unwrap()),
        Value::String(s) => RpcId::Str(s.clone()),
        other => panic!("unexpected id {other}"),
    }
}

fn open(
    requests: &mut Requests,
    data: &Value,
    agent: &str,
    item: Option<&Value>,
) -> (String, String, Value) {
    match requests.on_server_request(
        rpc_id(data),
        data["method"].as_str().unwrap(),
        &data["params"],
        &RouteCtx { agent, item },
    ) {
        Intake::Open(AdapterEvent::RequestOpened {
            request_id,
            kind,
            payload,
        }) => (request_id, kind, payload),
        other => panic!("expected Open, got {other:?}"),
    }
}

fn allow() -> DecisionPayload {
    DecisionPayload::Permission {
        behavior: PermissionBehavior::Allow,
        message: None,
    }
}

fn deny() -> DecisionPayload {
    DecisionPayload::Permission {
        behavior: PermissionBehavior::Deny,
        message: Some("no".into()),
    }
}

fn single_answer(id: &str, value: &str) -> DecisionPayload {
    let mut answers = BTreeMap::new();
    answers.insert(id.to_owned(), AnswerValue::Single(value.to_owned()));
    DecisionPayload::Question { answers }
}

#[test]
fn command_approval_opens_permission_with_exact_arguments() {
    let data = evidence_data("permissions", 27);
    let params = &data["params"];
    let mut requests = Requests::new();
    let (request_id, kind, payload) = open(&mut requests, &data, "orchestrator", None);
    assert_eq!(kind, "permission");
    assert_eq!(request_id, "exec-f1ae0124-bac5-459a-b24b-449b4eefc113/0");
    assert_eq!(payload["tool_name"], "shell");
    assert_eq!(payload["command"], params["command"]);
    assert_eq!(payload["cwd"], params["cwd"]);
    assert_eq!(payload["reason"], params["reason"]);
    assert_eq!(payload["command_actions"], params["commandActions"]);
    assert_eq!(payload["available_decisions"], params["availableDecisions"]);
    assert_eq!(payload["tool_use_id"], params["itemId"]);
    assert_eq!(payload["agent"], "orchestrator");
    // Отказ без предложенного decline прервёт и ход: карточка предупреждает.
    assert_eq!(payload["deny_also_interrupts"], true);
    let input = &payload["input"];
    assert_eq!(input["command"], params["command"]);
    assert!(input.get("threadId").is_none());
    assert!(input.get("turnId").is_none());
    assert!(input.get("itemId").is_none());
}

#[test]
fn allow_answers_accept_and_resolved_is_the_proof() {
    let data = evidence_data("permissions", 27);
    let mut requests = Requests::new();
    let (request_id, _, _) = open(&mut requests, &data, "orchestrator", None);
    let line = requests.answer(&request_id, &allow()).unwrap();
    assert_eq!(line, evidence_data("permissions", 28));
    let text = serde_json::to_string(&line).unwrap();
    assert!(!text.contains("touch"), "proof carries no command text");
    assert_eq!(
        requests.on_resolved(&RpcId::Int(0)),
        Some(Resolved::Ours {
            request_id: request_id.clone()
        })
    );
    // Повторный ответ не применяется.
    assert_eq!(
        requests.answer(&request_id, &allow()),
        Err("request_not_pending")
    );
}

#[test]
fn deny_uses_decline_when_offered_else_cancel() {
    // В списке нет decline: отказ отменяет и ход.
    let data = evidence_data("permissions", 27);
    let mut requests = Requests::new();
    let (request_id, _, _) = open(&mut requests, &data, "orchestrator", None);
    let line = requests.answer(&request_id, &deny()).unwrap();
    assert_eq!(line["result"], json!({"decision": "cancel"}));
    // У правок списка нет: отказ — decline, ход продолжается.
    let change = evidence_data("permissions", 36);
    let started = evidence_data("permissions", 34);
    let mut requests = Requests::new();
    let (request_id, _, _) = open(
        &mut requests,
        &change,
        "orchestrator",
        Some(&started["params"]["item"]),
    );
    let line = requests.answer(&request_id, &deny()).unwrap();
    assert_eq!(line["result"], json!({"decision": "decline"}));
    // Предложенный decline используется.
    let mut params = change["params"].clone();
    params["availableDecisions"] = json!(["accept", "decline", "cancel"]);
    let data =
        json!({"id": 2, "method": "item/commandExecution/requestApproval", "params": params});
    let mut requests = Requests::new();
    let (request_id, _, payload) = open(&mut requests, &data, "orchestrator", None);
    assert_eq!(payload["deny_also_interrupts"], false);
    let line = requests.answer(&request_id, &deny()).unwrap();
    assert_eq!(line["result"], json!({"decision": "decline"}));
}

#[test]
fn file_change_payload_takes_changes_from_started_item() {
    let change = evidence_data("permissions", 36);
    let started = evidence_data("permissions", 34);
    let mut requests = Requests::new();
    let (request_id, kind, payload) = open(
        &mut requests,
        &change,
        "orchestrator",
        Some(&started["params"]["item"]),
    );
    assert_eq!(kind, "permission");
    assert_eq!(request_id, "exec-579f86a8-ac3e-4139-93c9-6a355bb3638e/1");
    assert_eq!(payload["tool_name"], "apply_patch");
    assert_eq!(payload["changes"], started["params"]["item"]["changes"]);
    assert_eq!(payload["changes"][0]["diff"], "hi\n");
    assert_eq!(payload["reason"], Value::Null);
    assert_eq!(payload["grant_root"], Value::Null);
    assert_eq!(payload["deny_also_interrupts"], false);
}

#[test]
fn question_payload_is_normalised_and_passes_valid_decision() {
    let data = evidence_data("question_default_mode", 28);
    let mut requests = Requests::new();
    let (_, kind, payload) = open(&mut requests, &data, "orchestrator", None);
    assert_eq!(kind, "question");
    let question = &payload["questions"][0];
    assert_eq!(question["id"], "color_preference");
    assert_eq!(question["text"], "Which color do you prefer?");
    assert_eq!(question["header"], "Color");
    assert_eq!(
        question["options"],
        json!([
            {"label": "Red", "description": "Choose red."},
            {"label": "Blue", "description": "Choose blue."},
        ])
    );
    assert_eq!(question["multi_select"], false);
    assert_eq!(question["allow_custom"], true);
    assert_eq!(question["is_secret"], false);
    assert_eq!(
        payload["tool_use_id"],
        "call_108782f23f0041fea7465f4b4994a39a"
    );
    assert!(check_decision(
        "question",
        &payload,
        &single_answer("color_preference", "Blue")
    ));
    assert!(!check_decision(
        "question",
        &payload,
        &single_answer("no-such-question", "Blue")
    ));
    let data = evidence_data("question", 99);
    let mut requests = Requests::new();
    let (_, _, payload) = open(&mut requests, &data, "helper", None);
    assert_eq!(payload["questions"][0]["id"], "color");
    assert_eq!(payload["agent"], "helper");
    assert!(check_decision(
        "question",
        &payload,
        &single_answer("color", "Red")
    ));
}

#[test]
fn secret_question_marks_is_secret_and_keeps_answer_out_of_diagnostics() {
    let mut data = evidence_data("question_default_mode", 28);
    data["params"]["questions"][0]["isSecret"] = json!(true);
    let mut requests = Requests::new();
    let (request_id, kind, payload) = open(&mut requests, &data, "orchestrator", None);
    assert_eq!(kind, "question");
    assert_eq!(payload["questions"][0]["is_secret"], true);
    let line = requests
        .answer(&request_id, &single_answer("color_preference", "СЕКРЕТ-42"))
        .unwrap();
    // Ответ уходит серверу, но никуда больше.
    assert!(line.to_string().contains("СЕКРЕТ-42"));
    assert!(check_decision(
        "question",
        &payload,
        &single_answer("color_preference", "СЕКРЕТ-42")
    ));
    for event in requests.drain_diagnostics() {
        assert!(
            !format!("{event:?}").contains("СЕКРЕТ-42"),
            "secret answer leaked into diagnostics: {event:?}"
        );
    }
}

#[test]
fn answer_bytes_match_recorded_response() {
    let data = evidence_data("question_default_mode", 28);
    let mut requests = Requests::new();
    let (request_id, _, _) = open(&mut requests, &data, "orchestrator", None);
    let line = requests
        .answer(&request_id, &single_answer("color_preference", "Blue"))
        .unwrap();
    assert_eq!(line, evidence_data("question_default_mode", 29));
}

#[test]
fn free_text_answer_when_other_is_allowed() {
    let data = fixture_data("question_free_text", 1);
    let mut requests = Requests::new();
    let (request_id, _, payload) = open(&mut requests, &data, "orchestrator", None);
    assert_eq!(payload["questions"][0]["allow_custom"], true);
    assert_eq!(payload["questions"][0]["options"], Value::Null);
    let decision = single_answer("free", "anything at all");
    assert!(check_decision("question", &payload, &decision));
    let line = requests.answer(&request_id, &decision).unwrap();
    assert_eq!(
        line["result"],
        json!({"answers": {"free": {"answers": ["anything at all"]}}})
    );
    // Повторные и пустые id уходят в q<index>, ответы возвращаются по карте.
    let data = json!({
        "id": 11,
        "method": "item/tool/requestUserInput",
        "params": {
            "itemId": "call-dup",
            "threadId": "thread-main",
            "turnId": "turn-main",
            "questions": [
                {"id": "", "question": "A?", "options": null},
                {"id": "", "question": "B?", "options": null},
            ],
        },
    });
    let mut requests = Requests::new();
    let (request_id, _, payload) = open(&mut requests, &data, "orchestrator", None);
    assert_eq!(payload["questions"][0]["id"], "q0");
    assert_eq!(payload["questions"][1]["id"], "q1");
    let mut answers = BTreeMap::new();
    answers.insert("q0".into(), AnswerValue::Single("a".into()));
    answers.insert("q1".into(), AnswerValue::Single("b".into()));
    let line = requests
        .answer(&request_id, &DecisionPayload::Question { answers })
        .unwrap();
    assert_eq!(line["result"]["answers"][""], json!({"answers": ["b"]}));
}

#[test]
fn resolved_without_our_answer_closes_and_late_decision_is_not_applied() {
    let data = evidence_data("interrupt", 70);
    let mut requests = Requests::new();
    let (request_id, _, _) = open(&mut requests, &data, "orchestrator", None);
    assert!(requests.is_pending(&request_id));
    // Сервер снял запрос сам: задача 7 закроет карточку как cli_cancelled.
    assert_eq!(
        requests.on_resolved(&RpcId::Int(0)),
        Some(Resolved::Cleared {
            request_id: request_id.clone()
        })
    );
    assert!(!requests.is_pending(&request_id));
    assert_eq!(
        requests.answer(&request_id, &allow()),
        Err("request_not_pending")
    );
}

#[test]
fn decision_after_turn_end_is_undetermined() {
    let data = evidence_data("permissions", 27);
    let mut requests = Requests::new();
    let (request_id, _, _) = open(&mut requests, &data, "orchestrator", None);
    requests.answer(&request_id, &allow()).unwrap();
    // Конец хода: хозяин уже закрыл запросы, серверу — ничего.
    requests.drop_all();
    assert_eq!(requests.on_resolved(&RpcId::Int(0)), None);
    assert_eq!(
        requests.answer(&request_id, &deny()),
        Err("request_not_pending")
    );
}

#[tokio::test]
async fn pending_request_has_no_timeout() {
    let data = evidence_data("permissions", 27);
    let mut requests = Requests::new();
    let (request_id, _, _) = open(&mut requests, &data, "orchestrator", None);
    tokio::time::pause();
    tokio::time::advance(std::time::Duration::from_secs(30)).await;
    assert!(requests.is_pending(&request_id));
    let line = requests.answer(&request_id, &allow()).unwrap();
    assert_eq!(line["result"], json!({"decision": "accept"}));
}

#[test]
fn permissions_and_elicitation_requests_open_permission_cards() {
    let data = fixture_data("permissions_request", 1);
    let mut requests = Requests::new();
    let (request_id, kind, payload) = open(&mut requests, &data, "orchestrator", None);
    assert_eq!(kind, "permission");
    assert_eq!(request_id, "perm-1/6");
    assert_eq!(payload["tool_name"], "permissions");
    assert_eq!(payload["permissions"], json!({"sandbox": "read-only"}));
    assert_eq!(payload["reason"], "Need network?");
    assert_eq!(payload["cwd"], "/tmp/work");
    let line = requests.answer(&request_id, &allow()).unwrap();
    assert_eq!(
        line["result"],
        json!({"permissions": {"sandbox": "read-only"}, "scope": "turn"})
    );
    let data = fixture_data("permissions_request", 1);
    let mut requests = Requests::new();
    let (request_id, _, _) = open(&mut requests, &data, "orchestrator", None);
    let line = requests.answer(&request_id, &deny()).unwrap();
    assert_eq!(line["result"], json!({"permissions": {}, "scope": "turn"}));
    // Elicitation url: согласие без содержимого.
    let data = fixture_data("elicitation", 2);
    let mut requests = Requests::new();
    let (request_id, kind, payload) = open(&mut requests, &data, "orchestrator", None);
    assert_eq!(kind, "permission");
    assert_eq!(payload["tool_name"], "mcp_elicitation");
    assert_eq!(payload["server"], "s");
    assert_eq!(payload["url"], data["params"]["url"].clone());
    let line = requests.answer(&request_id, &allow()).unwrap();
    assert_eq!(
        line["result"],
        json!({"action": "accept", "content": null, "_meta": null})
    );
    let mut requests = Requests::new();
    let (request_id, _, _) = open(&mut requests, &data, "orchestrator", None);
    let line = requests.answer(&request_id, &deny()).unwrap();
    assert_eq!(
        line["result"],
        json!({"action": "decline", "content": null, "_meta": null})
    );
}

#[test]
fn form_and_verification_elicitations_are_declined_without_a_card() {
    // PWA не показывает вопрос и не собирает поля: согласие было бы вслепую и
    // без содержимого, поэтому любая форма и проверка пользователя — сразу отказ.
    for (line_no, mode) in [
        (1, "form"),
        (3, "form"),
        (4, "openai/userVerification"),
        (5, "openai/form"),
        (7, "form"),
        (8, "form"),
    ] {
        let data = fixture_data("elicitation", line_no);
        let mut requests = Requests::new();
        match requests.on_server_request(
            rpc_id(&data),
            data["method"].as_str().unwrap(),
            &data["params"],
            &RouteCtx {
                agent: "orchestrator",
                item: None,
            },
        ) {
            Intake::Reply(line) => {
                assert_eq!(line["id"], data["id"], "line {line_no}");
                assert_eq!(
                    line["result"],
                    json!({"action": "decline", "content": null, "_meta": null}),
                    "line {line_no}"
                );
            }
            other => panic!("line {line_no}: expected decline, got {other:?}"),
        }
        let diagnostics = requests.drain_diagnostics();
        assert!(
            matches!(
                diagnostics.as_slice(),
                [AdapterEvent::Diagnostic {
                    kind: "unsupported_elicitation",
                    event_type,
                    required: false, .. }] if event_type == mode
            ),
            "line {line_no}: {diagnostics:?}"
        );
    }
}

#[test]
fn mcp_tool_approval_opens_a_card_and_answers_only_the_owner_decision() {
    let data = fixture_data("elicitation", 6);
    let mut requests = Requests::new();
    let (request_id, kind, payload) = open(&mut requests, &data, "orchestrator", None);
    assert_eq!(kind, "permission");
    assert_eq!(payload["tool_name"], "mcp_elicitation");
    assert_eq!(payload["server"], "canterlot");
    assert_eq!(payload["mode"], "form");
    assert_eq!(payload["message"], data["params"]["message"]);
    let shown = payload["command"].as_str().expect("arguments on the card");
    assert!(shown.contains("Отвечай по-английски."), "{shown}");
    assert!(requests.drain_diagnostics().is_empty());
    // Разрешение только на этот вызов: без `persist` на сессию или навсегда.
    let line = requests.answer(&request_id, &allow()).unwrap();
    assert_eq!(
        line["result"],
        json!({"action": "accept", "content": {}, "_meta": null})
    );
    let mut requests = Requests::new();
    let (request_id, _, _) = open(&mut requests, &data, "orchestrator", None);
    let line = requests.answer(&request_id, &deny()).unwrap();
    assert_eq!(
        line["result"],
        json!({"action": "decline", "content": null, "_meta": null})
    );
    let mut requests = Requests::new();
    let (request_id, _, _) = open(&mut requests, &data, "orchestrator", None);
    assert_eq!(
        requests.refuse(&request_id).unwrap()["result"],
        json!({"action": "decline", "content": null, "_meta": null})
    );
}

#[test]
fn refused_requests_never_answer_allow_and_are_forgotten() {
    for (name, line_no, expected) in [
        (
            "elicitation",
            2,
            json!({"action": "decline", "content": null, "_meta": null}),
        ),
        (
            "permissions_request",
            1,
            json!({"permissions": {}, "scope": "turn"}),
        ),
        ("question_free_text", 1, json!({"answers": {}})),
    ] {
        let data = fixture_data(name, line_no);
        let mut requests = Requests::new();
        let (request_id, _, _) = open(&mut requests, &data, "orchestrator", None);
        let line = requests.refuse(&request_id).expect("reply");
        assert_eq!(line["id"], data["id"], "{name}");
        assert_eq!(line["result"], expected, "{name}");
        assert!(!requests.is_pending(&request_id), "{name}");
        assert!(requests.refuse(&request_id).is_none(), "{name}");
    }
}

#[test]
fn only_unanswered_subagent_requests_are_refused_at_the_turn_end() {
    let data = fixture_data("elicitation", 2);
    let mut requests = Requests::new();
    let (main_id, _, _) = open(&mut requests, &data, "orchestrator", None);
    let mut child = data.clone();
    child["id"] = json!(70);
    let (child_id, _, _) = open(&mut requests, &child, "subagent", None);
    let lines = requests.refuse_subagents();
    assert_eq!(lines.len(), 1);
    assert_eq!(lines[0]["id"], 70);
    assert!(!requests.is_pending(&child_id));
    assert!(requests.is_pending(&main_id));
}

#[test]
fn unsupported_server_requests_get_an_error_reply() {
    let mut requests = Requests::new();
    for line_no in [1, 2] {
        let data = fixture_data("unknown_server_request", line_no);
        match requests.on_server_request(
            rpc_id(&data),
            data["method"].as_str().unwrap(),
            &data["params"],
            &RouteCtx {
                agent: "orchestrator",
                item: None,
            },
        ) {
            Intake::Reply(line) => {
                assert_eq!(line["error"]["code"], -32601);
                assert_eq!(line["id"], data["id"]);
            }
            other => panic!("expected error reply, got {other:?}"),
        }
    }
    let diagnostics = requests.drain_diagnostics();
    assert_eq!(diagnostics.len(), 2);
    assert!(diagnostics.iter().all(|event| matches!(
        event,
        AdapterEvent::Diagnostic {
            kind: "unsupported_server_request",
            required: false,
            ..
        }
    )));
    for event in &diagnostics {
        let AdapterEvent::Diagnostic { field_names, .. } = event else {
            unreachable!()
        };
        assert!(
            field_names.windows(2).all(|pair| pair[0] < pair[1]),
            "{field_names:?}"
        );
        assert!(field_names.len() <= 32);
    }
    // Повтор того же метода новой диагностики не даёт.
    let data = fixture_data("unknown_server_request", 1);
    match requests.on_server_request(
        RpcId::Int(99),
        data["method"].as_str().unwrap(),
        &data["params"],
        &RouteCtx {
            agent: "orchestrator",
            item: None,
        },
    ) {
        Intake::Reply(_) => {}
        other => panic!("expected error reply, got {other:?}"),
    }
    assert!(requests.drain_diagnostics().is_empty());
}

#[test]
fn auto_run_items_are_marked_cli_policy_except_under_never() {
    // Два вызова без запросов под on-request + readOnly — с меткой.
    assert_eq!(
        cli_policy_mark(
            &json!("on-request"),
            &json!({"networkAccess": false, "type": "readOnly"})
        ),
        Some("cli_policy")
    );
    assert_eq!(
        cli_policy_mark(&json!("on-request"), &json!("read-only")),
        Some("cli_policy")
    );
    // Та же политика, но dangerFullAccess — без метки (там всё разрешено).
    assert_eq!(
        cli_policy_mark(&json!("on-request"), &json!({"type": "dangerFullAccess"})),
        None
    );
    assert_eq!(
        cli_policy_mark(&json!("on-request"), &json!("danger-full-access")),
        None
    );
    // Effective.approval_policy = "never" — без метки.
    assert_eq!(
        cli_policy_mark(&json!("never"), &json!({"type": "readOnly"})),
        None
    );
    // Запрошенный пункт (ev/permissions.jsonl:31) вверх по потоку исключается:
    // переводчик ставит approved_by_cli=false, метка не вызывается.
    let data = evidence_data("permissions", 31);
    assert_eq!(data["method"], "item/completed");
}

#[test]
fn payload_and_answers_never_appear_in_debug() {
    let data = evidence_data("permissions", 27);
    let mut requests = Requests::new();
    let (_, _, _) = open(&mut requests, &data, "orchestrator", None);
    let debug = format!("{requests:?}");
    assert!(!debug.contains("touch"), "{debug}");
    assert!(!debug.contains("May I run"), "{debug}");
    let data = evidence_data("question_default_mode", 28);
    let mut requests = Requests::new();
    let (request_id, _, _) = open(&mut requests, &data, "orchestrator", None);
    let line = requests
        .answer(&request_id, &single_answer("color_preference", "Blue"))
        .unwrap();
    let intake = Intake::Reply(line);
    let debug = format!("{intake:?}");
    assert!(!debug.contains("Blue"), "{debug}");
    let debug = format!(
        "{:?}",
        Resolved::Ours {
            request_id: "exec-1/0".into()
        }
    );
    assert!(debug.contains("exec-1/0"));
}

// Коллизии RPC id сервера: занятый типизированный id нельзя ни
// перезаписать, ни ответить на него от чужого имени.

fn cmd_params(item_id: &str, command: &str) -> Value {
    json!({
        "threadId": "thread-main",
        "turnId": "turn-main",
        "itemId": item_id,
        "command": command,
        "cwd": "/tmp/work",
        "reason": "run it",
    })
}

fn send(requests: &mut Requests, id: RpcId, method: &str, params: &Value) -> &'static str {
    match requests.on_server_request(
        id,
        method,
        params,
        &RouteCtx {
            agent: "orchestrator",
            item: None,
        },
    ) {
        Intake::Open(_) => "open",
        Intake::Reply(_) => "reply",
        _ => "other",
    }
}

fn open_cmd(requests: &mut Requests, id: RpcId, item_id: &str, command: &str) -> String {
    let params = cmd_params(item_id, command);
    match requests.on_server_request(
        id,
        "item/commandExecution/requestApproval",
        &params,
        &RouteCtx {
            agent: "orchestrator",
            item: None,
        },
    ) {
        Intake::Open(AdapterEvent::RequestOpened { request_id, .. }) => request_id,
        other => panic!(
            "expected Open, got tag {}",
            match other {
                Intake::Open(_) => "open",
                Intake::Reply(_) => "reply",
                _ => "other",
            }
        ),
    }
}

fn resolved_tag(resolved: &Option<Resolved>) -> &'static str {
    match resolved {
        Some(Resolved::Ours { .. }) => "ours",
        Some(Resolved::Cleared { .. }) => "cleared",
        _ => "other",
    }
}

fn has_collision_diagnostic(requests: &mut Requests) -> bool {
    requests.drain_diagnostics().iter().any(|event| {
        matches!(
            event,
            AdapterEvent::Diagnostic {
                kind: "rpc_id_collision",
                required: false,
                ..
            }
        )
    })
}

#[test]
fn unsupported_method_on_pending_rpc_id_gets_no_reply_and_does_not_steal_it() {
    let mut requests = Requests::new();
    let request_id = open_cmd(&mut requests, RpcId::Int(0), "exec-1", "first");
    let params = json!({"itemId": "dyn-1", "tool": "fancy", "marker": "MARKER-ARG"});
    assert_eq!(
        send(&mut requests, RpcId::Int(0), "item/tool/call", &params),
        "other",
        "unknown method must not answer on the occupied id"
    );
    assert!(requests.is_pending(&request_id));
    let diagnostics = requests.drain_diagnostics();
    assert!(
        diagnostics.iter().any(|event| {
            matches!(
                event,
                AdapterEvent::Diagnostic {
                    kind: "rpc_id_collision",
                    required: false,
                    ..
                }
            )
        }),
        "conflicting reuse is diagnosed: {diagnostics:?}"
    );
    assert!(
        !format!("{diagnostics:?}").contains("MARKER-ARG"),
        "raw args stay out of diagnostics"
    );
    assert!(
        !format!("{diagnostics:?}").contains("item/tool/call"),
        "untrusted method stays out of diagnostics: {diagnostics:?}"
    );
    // После конфликта на том же типизированном id ответ не доказуемо принадлежит
    // первому запросу: ни решения, ни отказа на провод.
    assert_eq!(
        requests.answer(&request_id, &allow()),
        Err("rpc_id_collision")
    );
    assert!(requests.refuse(&request_id).is_none());
}

#[test]
fn immediate_reply_reserves_the_id_until_resolved() {
    let mut requests = Requests::new();
    let params = json!({"threadId": "thread-main"});
    assert_eq!(
        send(
            &mut requests,
            RpcId::Int(0),
            "attestation/generate",
            &params
        ),
        "reply"
    );
    assert!(!requests.drain_diagnostics().is_empty());
    // Тот же кадр повторно: второго ответа на id нет.
    assert_eq!(
        send(
            &mut requests,
            RpcId::Int(0),
            "attestation/generate",
            &params
        ),
        "other"
    );
    assert!(requests.drain_diagnostics().is_empty());
    // Другой запрос на тот же id до resolved — конфликт, не новое разрешение.
    assert_eq!(
        send(
            &mut requests,
            RpcId::Int(0),
            "item/commandExecution/requestApproval",
            &cmd_params("exec-1", "first"),
        ),
        "other"
    );
    assert!(has_collision_diagnostic(&mut requests));
    assert_eq!(requests.on_resolved(&RpcId::Int(0)), None);
    let request_id = open_cmd(&mut requests, RpcId::Int(0), "exec-1", "first");
    assert!(requests.is_pending(&request_id));
}

#[test]
fn nested_params_with_same_flattened_text_are_not_a_retransmit() {
    let mut requests = Requests::new();
    let first = json!({"v": [["ab"], ["c"]]});
    let second = json!({"v": [["a"], ["bc"]]});
    assert_eq!(
        send(&mut requests, RpcId::Int(0), "attestation/generate", &first),
        "reply"
    );
    assert_eq!(
        send(
            &mut requests,
            RpcId::Int(0),
            "attestation/generate",
            &second
        ),
        "other"
    );
    assert!(has_collision_diagnostic(&mut requests));
}

#[test]
fn numbering_occupied_rpc_id_by_another_approval_opens_no_second_card() {
    let mut requests = Requests::new();
    let first = open_cmd(&mut requests, RpcId::Int(0), "exec-1", "first");
    assert_eq!(
        send(
            &mut requests,
            RpcId::Int(0),
            "item/commandExecution/requestApproval",
            &cmd_params("exec-2", "second-secret"),
        ),
        "other"
    );
    assert!(requests.is_pending(&first));
    assert!(!requests.is_pending("exec-2/0"));
    assert!(has_collision_diagnostic(&mut requests));
    // Два разных запроса на одном проводе: решению не доказуемо, кому оно.
    assert_eq!(requests.answer(&first, &allow()), Err("rpc_id_collision"));
    assert!(requests.refuse(&first).is_none());
}

#[test]
fn identical_retransmit_is_ignored_without_second_card_reply_or_diagnostic() {
    let mut requests = Requests::new();
    let first = open_cmd(&mut requests, RpcId::Int(0), "exec-1", "first");
    assert_eq!(
        send(
            &mut requests,
            RpcId::Int(0),
            "item/commandExecution/requestApproval",
            &cmd_params("exec-1", "first"),
        ),
        "other"
    );
    assert!(requests.drain_diagnostics().is_empty());
    assert!(requests.is_pending(&first));
    let line = requests.answer(&first, &allow()).unwrap();
    assert_eq!(line["result"], json!({"decision": "accept"}));
}

#[test]
fn same_rpc_id_same_item_but_different_command_is_a_conflict() {
    let mut requests = Requests::new();
    let first = open_cmd(&mut requests, RpcId::Int(0), "exec-1", "first");
    assert_eq!(
        send(
            &mut requests,
            RpcId::Int(0),
            "item/commandExecution/requestApproval",
            &cmd_params("exec-1", "second-secret"),
        ),
        "other"
    );
    assert!(has_collision_diagnostic(&mut requests));
    assert_eq!(requests.answer(&first, &deny()), Err("rpc_id_collision"));
}

#[test]
fn string_zero_collides_with_numeric_zero_on_the_render_key() {
    let mut requests = Requests::new();
    let first = open_cmd(&mut requests, RpcId::Int(0), "exec-1", "first");
    assert_eq!(first, "exec-1/0");
    assert_eq!(
        send(
            &mut requests,
            RpcId::Str("0".into()),
            "item/commandExecution/requestApproval",
            &cmd_params("exec-1", "second-secret"),
        ),
        "other"
    );
    assert!(has_collision_diagnostic(&mut requests));
    requests.answer(&first, &allow()).unwrap();
    assert_eq!(
        requests.on_resolved(&RpcId::Int(0)),
        Some(Resolved::Ours {
            request_id: first.clone()
        })
    );
    // Строковый id забронирован отказавшейся попыткой независимо: resolved
    // числового id его не освобождает, освобождает только его собственный.
    assert_eq!(
        send(
            &mut requests,
            RpcId::Str("0".into()),
            "item/commandExecution/requestApproval",
            &cmd_params("exec-1", "second-secret"),
        ),
        "other"
    );
    assert_eq!(requests.on_resolved(&RpcId::Str("0".into())), None);
    let second = open_cmd(
        &mut requests,
        RpcId::Str("0".into()),
        "exec-1",
        "second-secret",
    );
    assert!(requests.is_pending(&second));
}

#[test]
fn slash_in_item_id_can_collide_render_keys_and_is_rejected() {
    let mut requests = Requests::new();
    let first = open_cmd(&mut requests, RpcId::Int(1), "a/0", "first");
    assert_eq!(first, "a/0/1");
    assert_eq!(
        send(
            &mut requests,
            RpcId::Str("0/1".into()),
            "item/commandExecution/requestApproval",
            &cmd_params("a", "second-secret"),
        ),
        "other"
    );
    assert!(has_collision_diagnostic(&mut requests));
    let line = requests.answer(&first, &allow()).unwrap();
    assert_eq!(line["id"], 1);
    assert_eq!(line["result"], json!({"decision": "accept"}));
    assert_eq!(
        requests.on_resolved(&RpcId::Int(1)),
        Some(Resolved::Ours {
            request_id: first.clone()
        })
    );
    // Заблокированный строковый id бронирует сам себя: ни ответа, ни карточки,
    // пока не придёт его собственный resolved.
    assert_eq!(
        send(
            &mut requests,
            RpcId::Str("0/1".into()),
            "attestation/generate",
            &json!({"threadId": "thread-main"}),
        ),
        "other"
    );
    assert_eq!(requests.on_resolved(&RpcId::Str("0/1".into())), None);
    let second = open_cmd(
        &mut requests,
        RpcId::Str("0/1".into()),
        "a",
        "second-secret",
    );
    assert!(requests.is_pending(&second));
}

#[test]
fn answered_but_unresolved_rpc_id_stays_occupied() {
    let mut requests = Requests::new();
    let first = open_cmd(&mut requests, RpcId::Int(0), "exec-1", "first");
    requests.answer(&first, &allow()).unwrap();
    // Повтор и чужой метод на тот же id: ни второй карточки, ни второго ответа.
    assert_eq!(
        send(
            &mut requests,
            RpcId::Int(0),
            "item/commandExecution/requestApproval",
            &cmd_params("exec-1", "first"),
        ),
        "other"
    );
    assert_eq!(
        send(
            &mut requests,
            RpcId::Int(0),
            "item/tool/call",
            &json!({"itemId": "dyn-1"}),
        ),
        "other"
    );
    // Конфликт наблюдён после записи решения: повторного ответа нет, а resolved
    // исход уже записанного решения не доказывает.
    assert_eq!(requests.answer(&first, &allow()), Err("rpc_id_collision"));
    assert_eq!(
        resolved_tag(&requests.on_resolved(&RpcId::Int(0))),
        "other",
        "ambiguous resolved is not proof of our decision"
    );
    // После resolved id свободен для настоящего нового запроса.
    let second = open_cmd(&mut requests, RpcId::Int(0), "exec-2", "next");
    assert!(requests.is_pending(&second));
}

#[test]
fn declined_elicitation_on_pending_rpc_id_gets_no_reply() {
    let mut requests = Requests::new();
    let first = open_cmd(&mut requests, RpcId::Int(0), "exec-1", "first");
    let params = json!({
        "serverName": "s",
        "threadId": "thread-main",
        "turnId": "turn-main",
        "mode": "form",
        "message": "Continue?",
        "requestedSchema": {"type": "object", "properties": {"token": {"type": "string"}}},
    });
    assert_eq!(
        send(
            &mut requests,
            RpcId::Int(0),
            "mcpServer/elicitation/request",
            &params,
        ),
        "other"
    );
    assert!(requests.is_pending(&first));
    assert_eq!(requests.answer(&first, &allow()), Err("rpc_id_collision"));
}

#[test]
fn refused_rpc_id_stays_occupied_until_resolved() {
    let mut requests = Requests::new();
    let first = open_cmd(&mut requests, RpcId::Int(0), "exec-1", "first");
    let line = requests.refuse(&first).expect("refusal reply");
    assert_eq!(line["result"], json!({"decision": "decline"}));
    assert!(!requests.is_pending(&first));
    // До resolved тот же id новый запрос не открывает: поздний resolved
    // отказанного запроса закрыл бы чужую карточку.
    assert_eq!(
        send(
            &mut requests,
            RpcId::Int(0),
            "item/commandExecution/requestApproval",
            &cmd_params("exec-2", "next"),
        ),
        "other"
    );
    assert_eq!(requests.on_resolved(&RpcId::Int(0)), None);
    let second = open_cmd(&mut requests, RpcId::Int(0), "exec-2", "next");
    assert!(requests.is_pending(&second));
}

#[test]
fn refused_render_key_cannot_be_recycled_by_another_typed_id() {
    let mut requests = Requests::new();
    let first = open_cmd(&mut requests, RpcId::Int(0), "exec-1", "first");
    assert_eq!(first, "exec-1/0");
    requests.refuse(&first).unwrap();
    // Тот же рендер-ключ другим типизированным id: прежнее надгробие на Int(0)
    // ещё живо, и поздний resolved по нему не должен встретить новый запрос.
    assert_eq!(
        send(
            &mut requests,
            RpcId::Str("0".into()),
            "item/commandExecution/requestApproval",
            &cmd_params("exec-1", "second"),
        ),
        "other"
    );
    assert!(!requests.is_pending("exec-1/0"));
    assert_eq!(requests.on_resolved(&RpcId::Int(0)), None);
    assert!(!requests.is_pending("exec-1/0"));
    // Resolved числового id строковый не освобождает: попытка заблокирована
    // собственным бронированием строкового id до его собственного resolved.
    assert_eq!(
        send(
            &mut requests,
            RpcId::Str("0".into()),
            "item/commandExecution/requestApproval",
            &cmd_params("exec-1", "second"),
        ),
        "other"
    );
    assert_eq!(requests.on_resolved(&RpcId::Str("0".into())), None);
    // После resolved ключ свободен и для строкового id.
    let second = open_cmd(&mut requests, RpcId::Str("0".into()), "exec-1", "second");
    assert!(requests.is_pending(&second));
    let line = requests.answer(&second, &allow()).unwrap();
    assert_eq!(line["id"], "0");
}

#[test]
fn refused_slash_render_key_cannot_be_recycled() {
    let mut requests = Requests::new();
    let first = open_cmd(&mut requests, RpcId::Int(1), "a/0", "first");
    assert_eq!(first, "a/0/1");
    requests.refuse(&first).unwrap();
    assert_eq!(
        send(
            &mut requests,
            RpcId::Str("0/1".into()),
            "item/commandExecution/requestApproval",
            &cmd_params("a", "second"),
        ),
        "other"
    );
    assert_eq!(requests.on_resolved(&RpcId::Int(1)), None);
    assert!(!requests.is_pending("a/0/1"));
    // Строковый id остался забронированным собственной попыткой.
    assert_eq!(
        send(
            &mut requests,
            RpcId::Str("0/1".into()),
            "item/commandExecution/requestApproval",
            &cmd_params("a", "second"),
        ),
        "other"
    );
    assert_eq!(requests.on_resolved(&RpcId::Str("0/1".into())), None);
    let second = open_cmd(&mut requests, RpcId::Str("0/1".into()), "a", "second");
    assert!(requests.is_pending(&second));
}

#[test]
fn same_render_key_in_a_new_generation_cannot_be_recycled() {
    let mut requests = Requests::new();
    let stale = open_cmd(&mut requests, RpcId::Int(0), "exec-1", "first");
    requests.next_generation();
    // Новый процесс с тем же элементом и id: карточка не открывается, а действие
    // по старой карточке новому запросу не отвечает.
    assert_eq!(
        send(
            &mut requests,
            RpcId::Int(0),
            "item/commandExecution/requestApproval",
            &cmd_params("exec-1", "second"),
        ),
        "other"
    );
    assert_eq!(
        requests.answer(&stale, &allow()),
        Err("request_not_pending")
    );
    assert!(requests.is_pending(&stale));
}

#[test]
fn render_blocked_typed_id_stays_reserved_in_both_orders() {
    // Сначала числовой, потом строковый с тем же ключом.
    let mut requests = Requests::new();
    let first = open_cmd(&mut requests, RpcId::Int(0), "exec-1", "first");
    assert_eq!(
        send(
            &mut requests,
            RpcId::Str("0".into()),
            "item/commandExecution/requestApproval",
            &cmd_params("exec-1", "second"),
        ),
        "other"
    );
    // Неподдержанный метод на забронированном строковом id ответа не получает,
    // а другое разрешение на нём карточку не открывает.
    assert_eq!(
        send(
            &mut requests,
            RpcId::Str("0".into()),
            "attestation/generate",
            &json!({"threadId": "thread-main"}),
        ),
        "other"
    );
    assert_eq!(
        send(
            &mut requests,
            RpcId::Str("0".into()),
            "item/commandExecution/requestApproval",
            &cmd_params("exec-2", "third"),
        ),
        "other"
    );
    assert!(!requests.is_pending("exec-2/0"));
    // Первое числовое разрешение по-прежнему отвечаемо.
    let line = requests.answer(&first, &allow()).unwrap();
    assert_eq!(line["id"], 0);
    assert_eq!(line["result"], json!({"decision": "accept"}));

    // Зеркально: сначала строковый, потом числовой.
    let mut requests = Requests::new();
    let first = open_cmd(&mut requests, RpcId::Str("0".into()), "exec-1", "first");
    assert_eq!(
        send(
            &mut requests,
            RpcId::Int(0),
            "item/commandExecution/requestApproval",
            &cmd_params("exec-1", "second"),
        ),
        "other"
    );
    assert_eq!(
        send(
            &mut requests,
            RpcId::Int(0),
            "item/tool/call",
            &json!({"itemId": "dyn-1"}),
        ),
        "other"
    );
    assert_eq!(
        send(
            &mut requests,
            RpcId::Int(0),
            "item/commandExecution/requestApproval",
            &cmd_params("exec-2", "third"),
        ),
        "other"
    );
    let line = requests.answer(&first, &allow()).unwrap();
    assert_eq!(line["id"], "0");
    assert_eq!(line["result"], json!({"decision": "accept"}));
}

#[test]
fn capacity_latch_survives_a_freed_slot_until_the_next_generation() {
    let mut requests = Requests::new();
    let params = json!({"threadId": "thread-main"});
    let pending_id = open_cmd(&mut requests, RpcId::Int(0), "exec-1", "first");
    requests.answer(&pending_id, &allow()).unwrap();
    for id in 1..1024 {
        assert_eq!(
            send(
                &mut requests,
                RpcId::Int(id),
                "attestation/generate",
                &params
            ),
            "reply",
            "id {id} fits"
        );
    }
    requests.drain_diagnostics();
    // Бронирований больше нет места: новый id отклонён по исчерпанию.
    assert_eq!(
        send(
            &mut requests,
            RpcId::Int(2000),
            "attestation/generate",
            &params
        ),
        "other"
    );
    // Обычное разрешение известного бронирования по-прежнему действительно.
    assert_eq!(
        requests.on_resolved(&RpcId::Int(0)),
        Some(Resolved::Ours {
            request_id: pending_id.clone()
        })
    );
    // Освободившийся слот отклонённый id не воскрешает: защёлка держится.
    assert_eq!(
        send(
            &mut requests,
            RpcId::Int(2000),
            "attestation/generate",
            &params
        ),
        "other",
        "a dropped-at-capacity id must not become answerable later"
    );
    assert_eq!(
        send(
            &mut requests,
            RpcId::Int(2000),
            "item/commandExecution/requestApproval",
            &cmd_params("exec-9", "late"),
        ),
        "other"
    );
    assert!(!requests.is_pending("exec-9/2000"));
    // Сброс защёлки — только новое поколение процесса.
    requests.next_generation();
    assert_eq!(
        send(
            &mut requests,
            RpcId::Int(2000),
            "attestation/generate",
            &params
        ),
        "reply"
    );
}

#[test]
fn reservations_are_bounded_and_exhaustion_fails_closed() {
    let mut requests = Requests::new();
    let params = json!({"threadId": "thread-main"});
    let mut dropped = false;
    for id in 0..4096 {
        if send(
            &mut requests,
            RpcId::Int(id),
            "attestation/generate",
            &params,
        ) != "reply"
        {
            dropped = true;
            break;
        }
    }
    assert!(dropped, "reservations must stop before unbounded growth");
    // Вытеснения нет: первый занятый id по-прежнему занят.
    assert_eq!(
        send(
            &mut requests,
            RpcId::Int(0),
            "attestation/generate",
            &params
        ),
        "other"
    );
}

#[test]
fn new_generation_frees_rpc_id_but_stale_pending_cannot_be_answered() {
    let mut requests = Requests::new();
    let stale = open_cmd(&mut requests, RpcId::Int(0), "exec-old", "first");
    requests.next_generation();
    // Ответ старому процессу уйдёт новому с тем же id — чужому получателю.
    assert_eq!(
        requests.answer(&stale, &allow()),
        Err("request_not_pending")
    );
    assert!(requests.refuse(&stale).is_none());
    let fresh = open_cmd(&mut requests, RpcId::Int(0), "exec-new", "next");
    assert!(requests.is_pending(&fresh));
    let line = requests.answer(&fresh, &allow()).unwrap();
    assert_eq!(line["id"], 0);
    assert_eq!(line["result"], json!({"decision": "accept"}));
    assert_eq!(
        requests.on_resolved(&RpcId::Int(0)),
        Some(Resolved::Ours {
            request_id: fresh.clone()
        })
    );
}

fn dynamic_call_params(call_id: &str, option_ids: &[&str]) -> Value {
    json!({
        "threadId": "thread-main",
        "turnId": "turn-main",
        "callId": call_id,
        "namespace": null,
        "tool": "canterlot_ask_multiple_choice",
        "supportedResultFormat": "structuredContent",
        "arguments": {
            "question": "Pick?",
            "options": option_ids.iter().map(|id| json!({"id": id, "label": id.to_uppercase()})).collect::<Vec<_>>(),
        }
    })
}

fn open_dynamic_call(requests: &mut Requests, id: RpcId, card_id: &str) -> (String, String, Value) {
    let params = dynamic_call_params("call-1", &["alpha", "beta", "gamma"]);
    let question =
        canterlot_worker::adapter::codex::multiple_choice::MultipleChoiceQuestion::parse_arguments(
            &params["arguments"],
        )
        .expect("arguments");
    match requests.open_dynamic(
        id,
        "item/tool/call",
        &params,
        card_id.to_owned(),
        question,
        "call-1".into(),
        "thread-main".into(),
        "turn-main".into(),
        Uuid::now_v7(),
        params["arguments"].clone(),
    ) {
        Intake::Open(AdapterEvent::RequestOpened {
            request_id,
            kind,
            payload,
        }) => (request_id, kind, payload),
        other => panic!("expected dynamic Open, got {other:?}"),
    }
}

fn multiple_labels(labels: &[&str]) -> DecisionPayload {
    DecisionPayload::Question {
        answers: BTreeMap::from([(
            "q0".to_owned(),
            AnswerValue::Multiple(labels.iter().map(|s| (*s).to_owned()).collect()),
        )]),
    }
}

#[test]
fn dynamic_question_opens_typed_card_and_returns_only_selected_ids() {
    let mut requests = Requests::new();
    let card_id = format!("dyn-{}", Uuid::now_v7());
    let (request_id, kind, payload) = open_dynamic_call(&mut requests, RpcId::Int(0), &card_id);
    assert_eq!(request_id, card_id);
    assert_eq!(kind, "question");
    assert_eq!(payload["questions"][0]["id"], "q0");
    assert_eq!(payload["questions"][0]["multi_select"], true);
    assert_eq!(payload["questions"][0]["allow_custom"], false);
    assert_eq!(
        payload["questions"][0]["header"],
        "Ответ сохранится в истории и может попасть в ветку. Не передавайте секреты"
    );
    assert!(requests.has_dynamic_pending());
    assert_eq!(
        requests.dynamic_expectation(&request_id).unwrap().selected,
        None
    );
    let line = requests
        .answer(&request_id, &multiple_labels(&["GAMMA", "ALPHA"]))
        .unwrap();
    assert_eq!(line["id"], 0);
    assert_eq!(
        line["result"],
        json!({"success": true, "structuredContent": {"selected": ["gamma", "alpha"]}})
    );
    assert_eq!(
        requests.dynamic_expectation(&request_id).unwrap().selected,
        Some(vec!["gamma".into(), "alpha".into()])
    );
    assert_eq!(
        requests.answer(&request_id, &multiple_labels(&["BETA"])),
        Err("request_not_pending")
    );
    assert!(!format!("{requests:?}").contains("GAMMA"));
    assert!(!format!("{line:?}").contains("question"));
}

#[test]
fn dynamic_question_rejects_forged_answers_and_refusals_keep_the_id() {
    let mut requests = Requests::new();
    let card_id = format!("dyn-{}", Uuid::now_v7());
    let (request_id, ..) = open_dynamic_call(&mut requests, RpcId::Int(0), &card_id);
    for decision in [
        multiple_labels(&[]),
        multiple_labels(&["alpha"]),
        multiple_labels(&["ALPHA", "ALPHA"]),
        multiple_labels(&["Custom"]),
        DecisionPayload::Permission {
            behavior: PermissionBehavior::Allow,
            message: None,
        },
    ] {
        assert_eq!(
            requests.answer(&request_id, &decision),
            Err("decision_mismatch")
        );
    }
    let refusal = requests.refuse(&request_id).expect("dynamic refusal");
    assert_eq!(refusal["id"], 0);
    assert_eq!(
        refusal["result"],
        json!({"success": false, "errorMessage": "Multiple-choice question was closed."})
    );
    assert!(!requests.has_dynamic_pending());
    // До конца поколения id остаётся занятым: повтор кадра не открывает карточку.
    let params = dynamic_call_params("call-1", &["alpha", "beta"]);
    let question =
        canterlot_worker::adapter::codex::multiple_choice::MultipleChoiceQuestion::parse_arguments(
            &params["arguments"],
        )
        .unwrap();
    assert!(matches!(
        requests.open_dynamic(
            RpcId::Int(0),
            "item/tool/call",
            &params,
            format!("dyn-{}", Uuid::now_v7()),
            question,
            "call-1".into(),
            "thread-main".into(),
            "turn-main".into(),
            Uuid::now_v7(),
            params["arguments"].clone(),
        ),
        Intake::Dropped { .. }
    ));
}

#[test]
fn dynamic_and_native_requests_share_rpc_id_reservation_in_both_orders() {
    let mut requests = Requests::new();
    let first = open_cmd(&mut requests, RpcId::Int(0), "exec-1", "first");
    let params = dynamic_call_params("call-1", &["alpha", "beta"]);
    assert!(matches!(
        requests.refuse_dynamic_call(RpcId::Int(0), "item/tool/call", &params),
        Intake::Dropped { .. }
    ));
    assert!(requests.is_pending(&first));
    assert_eq!(requests.answer(&first, &allow()), Err("rpc_id_collision"));

    let mut requests = Requests::new();
    let card_id = format!("dyn-{}", Uuid::now_v7());
    let dynamic = open_dynamic_call(&mut requests, RpcId::Int(0), &card_id);
    assert_eq!(dynamic.0, card_id);
    assert_eq!(
        send(
            &mut requests,
            RpcId::Int(0),
            "item/commandExecution/requestApproval",
            &cmd_params("exec-2", "second-secret"),
        ),
        "other"
    );
    assert_eq!(
        requests.answer(&card_id, &multiple_labels(&["ALPHA"])),
        Err("rpc_id_collision")
    );
}

#[test]
fn dynamic_reservation_survives_terminal_and_stray_resolved_until_new_process() {
    let mut requests = Requests::new();
    let card_id = format!("dyn-{}", Uuid::now_v7());
    let (request_id, ..) = open_dynamic_call(&mut requests, RpcId::Int(0), &card_id);
    let line = requests
        .answer(&request_id, &multiple_labels(&["ALPHA"]))
        .unwrap();
    assert_eq!(
        line["result"]["structuredContent"]["selected"],
        json!(["alpha"])
    );
    assert!(requests.retire_dynamic(&request_id));
    // Чужой resolved не снимает надгробие уже завершённого динамического id.
    assert_eq!(requests.on_resolved(&RpcId::Int(0)), None);
    let params = dynamic_call_params("call-1", &["alpha", "beta", "gamma"]);
    // Точный поздний повтор того же кадра не получает второго ответа.
    assert!(matches!(
        requests.refuse_dynamic_call(RpcId::Int(0), "item/tool/call", &params),
        Intake::Dropped {
            conflict: false,
            ..
        }
    ));
    // Конфликтующее переиспользование того же id тоже отбрасывается.
    let other = dynamic_call_params("call-2", &["alpha", "beta"]);
    assert!(matches!(
        requests.refuse_dynamic_call(RpcId::Int(0), "item/tool/call", &other),
        Intake::Dropped { conflict: true, .. }
    ));
    // Строковый "0" — отдельный адресат и не занят числовым 0.
    match requests.refuse_dynamic_call(RpcId::Str("0".into()), "item/tool/call", &params) {
        Intake::Reply(reply) => assert_eq!(reply["id"], json!("0")),
        other => panic!("string id must be independent: {other:?}"),
    }
    // Реальная замена процесса начинает нумерацию заново.
    requests.next_generation();
    let fresh_card = format!("dyn-{}", Uuid::now_v7());
    let (fresh_id, ..) = open_dynamic_call(&mut requests, RpcId::Int(0), &fresh_card);
    assert_eq!(fresh_id, fresh_card);
}

#[test]
fn dynamic_end_of_turn_keeps_native_reservations_with_dyn_like_request_ids() {
    let mut requests = Requests::new();
    let native = open_cmd(&mut requests, RpcId::Int(0), "dyn-source", "ls");
    assert_eq!(native, "dyn-source/0");
    requests.end_dynamic_turn();
    assert!(requests.is_pending(&native));
    assert_eq!(
        requests.answer(&native, &allow()).unwrap()["result"]["decision"],
        "accept"
    );
}

#[test]
fn conflict_after_dynamic_answer_is_ambiguous_through_proof_wait() {
    let mut requests = Requests::new();
    let card_id = format!("dyn-{}", Uuid::now_v7());
    let (request_id, ..) = open_dynamic_call(&mut requests, RpcId::Int(0), &card_id);
    requests
        .answer(&request_id, &multiple_labels(&["ALPHA"]))
        .unwrap();
    assert!(!requests.is_ambiguous(&request_id));
    let params = json!({
        "threadId": "thread-main",
        "turnId": "turn-main",
        "itemId": "exec-conflict",
        "command": "ls",
        "cwd": "/tmp",
    });
    assert!(matches!(
        requests.on_server_request(
            RpcId::Int(0),
            "item/commandExecution/requestApproval",
            &params,
            &RouteCtx {
                agent: "orchestrator",
                item: None
            },
        ),
        Intake::Dropped { conflict: true, .. }
    ));
    assert!(requests.is_ambiguous(&request_id));
    assert_eq!(requests.on_resolved(&RpcId::Int(0)), None);
}

#[test]
fn native_wait_phase_counts_only_outstanding_current_unambiguous_unanswered_requests() {
    let mut requests = Requests::new();
    assert!(requests.native_wait_phase().is_none());
    let perm = open_cmd(&mut requests, RpcId::Int(99), "exec-wait", "ls");
    assert!(matches!(
        requests.native_wait_phase(),
        Some(Phase::AwaitingPermission)
    ));
    let question = evidence_data("question_default_mode", 28);
    let (question_id, _, payload) = open(&mut requests, &question, "orchestrator", None);
    assert!(matches!(
        requests.native_wait_phase(),
        Some(Phase::AwaitingPermission)
    ));
    requests.answer(&perm, &allow()).unwrap();
    assert!(
        matches!(requests.native_wait_phase(), Some(Phase::AwaitingAnswer)),
        "answered permission awaiting resolved is no longer an outstanding wait"
    );
    let answers: BTreeMap<String, AnswerValue> = payload["questions"]
        .as_array()
        .unwrap()
        .iter()
        .map(|q| {
            let id = q["id"].as_str().unwrap().to_owned();
            let label = q["options"][0]["label"].as_str().unwrap().to_owned();
            (id, AnswerValue::Single(label))
        })
        .collect();
    requests
        .answer(&question_id, &DecisionPayload::Question { answers })
        .unwrap();
    assert!(requests.native_wait_phase().is_none());
    assert_eq!(
        requests.on_resolved(&RpcId::Int(99)),
        Some(Resolved::Ours {
            request_id: perm.clone(),
        })
    );

    let _old = open_cmd(&mut requests, RpcId::Int(100), "exec-old", "old");
    assert!(matches!(
        requests.native_wait_phase(),
        Some(Phase::AwaitingPermission)
    ));
    requests.next_generation();
    assert!(
        requests.native_wait_phase().is_none(),
        "old-generation pending must not count as a current wait"
    );

    let open = open_cmd(&mut requests, RpcId::Int(101), "exec-collision", "first");
    assert!(matches!(
        requests.native_wait_phase(),
        Some(Phase::AwaitingPermission)
    ));
    assert_eq!(
        send(
            &mut requests,
            RpcId::Int(101),
            "item/commandExecution/requestApproval",
            &cmd_params("exec-other", "second"),
        ),
        "other"
    );
    assert!(
        requests.native_wait_phase().is_none(),
        "ambiguous closed native request must not keep a false wait"
    );
    assert!(requests.is_pending(&open));
}

#[test]
fn retired_dynamic_rpc_ids_do_not_fill_live_capacity_or_allow_replay() {
    let mut requests = Requests::new();
    const CALLS: i64 = 1100;
    for i in 0..CALLS {
        let card_id = format!("dyn-{}", Uuid::now_v7());
        let (request_id, ..) = open_dynamic_call(&mut requests, RpcId::Int(i), &card_id);
        assert!(requests.retire_dynamic(&request_id));
    }
    assert!(requests.native_wait_phase().is_none());
    let oldest_params = dynamic_call_params("call-1", &["alpha", "beta", "gamma"]);
    assert!(
        matches!(
            requests.refuse_dynamic_call(RpcId::Int(0), "item/tool/call", &oldest_params),
            Intake::Dropped { .. }
        ),
        "delayed replay of oldest retired dynamic RPC must get no reply"
    );
    assert_eq!(
        requests.on_resolved(&RpcId::Int(0)),
        None,
        "stray resolved must not clear retired replay protection"
    );
    assert!(matches!(
        requests.refuse_dynamic_call(RpcId::Int(0), "item/tool/call", &oldest_params),
        Intake::Dropped { .. }
    ));
    match requests.refuse_dynamic_call(RpcId::Str("0".into()), "item/tool/call", &oldest_params) {
        Intake::Reply(line) => assert_eq!(line["id"], json!("0")),
        other => panic!("typed string id must stay independent: {other:?}"),
    }
    let native = open_cmd(&mut requests, RpcId::Int(2000), "exec-fresh", "ls");
    assert_eq!(native, "exec-fresh/2000");
    assert!(matches!(
        requests.native_wait_phase(),
        Some(Phase::AwaitingPermission)
    ));
    assert_eq!(
        requests.answer(&native, &allow()).unwrap()["result"]["decision"],
        "accept"
    );
}

#[test]
fn retired_dynamic_saturation_refuses_new_dynamic_fixed_without_blocking_native() {
    let mut requests = Requests::new();
    let params = dynamic_call_params("call-1", &["alpha", "beta", "gamma"]);
    for index in 0..4096_i64 {
        let id = RpcId::Int(index * 2);
        assert!(matches!(
            requests.refuse_dynamic_call(id, "item/tool/call", &params),
            Intake::Reply(_)
        ));
    }
    // Следующий несовпадающий диапазон исчерпывает компактный предел и
    // переводит новые динамические вызовы в фиксированный отказ, не в зависание.
    assert!(matches!(
        requests.refuse_dynamic_call(
            RpcId::Int(8192),
            "item/tool/call",
            &params
        ),
        Intake::Reply(line) if line["result"]["success"] == false
    ));
    let card_id = format!("dyn-{}", Uuid::now_v7());
    let question =
        canterlot_worker::adapter::codex::multiple_choice::MultipleChoiceQuestion::parse_arguments(
            &params["arguments"],
        )
        .expect("arguments");
    match requests.open_dynamic(
        RpcId::Int(9000),
        "item/tool/call",
        &params,
        card_id,
        question,
        "call-1".into(),
        "thread-main".into(),
        "turn-main".into(),
        Uuid::now_v7(),
        params["arguments"].clone(),
    ) {
        Intake::Reply(line) => {
            assert_eq!(line["id"], json!(9000));
            assert_eq!(line["result"]["success"], false);
        }
        other => panic!("saturated dynamic call must receive fixed refusal: {other:?}"),
    }
    let native = open_cmd(&mut requests, RpcId::Int(9001), "exec-after-cap", "ls");
    assert_eq!(native, "exec-after-cap/9001");
    assert!(matches!(
        requests.native_wait_phase(),
        Some(Phase::AwaitingPermission)
    ));
    assert_eq!(
        requests.answer(&native, &allow()).unwrap()["result"]["decision"],
        "accept"
    );
}

#[test]
fn open_dynamic_refusal_skips_answered_and_ambiguous_requests() {
    let mut requests = Requests::new();
    let answered_card = format!("dyn-{}", Uuid::now_v7());
    let (answered_id, ..) = open_dynamic_call(&mut requests, RpcId::Int(0), &answered_card);
    requests
        .answer(&answered_id, &multiple_labels(&["alpha"]))
        .unwrap();
    let ambiguous_card = format!("dyn-{}", Uuid::now_v7());
    let (ambiguous_id, ..) = open_dynamic_call(&mut requests, RpcId::Int(1), &ambiguous_card);
    assert_eq!(
        send(
            &mut requests,
            RpcId::Int(1),
            "item/commandExecution/requestApproval",
            &cmd_params("exec-other", "second"),
        ),
        "other"
    );
    assert!(requests.is_ambiguous(&ambiguous_id));
    let open_card = format!("dyn-{}", Uuid::now_v7());
    let (open_id, ..) = open_dynamic_call(&mut requests, RpcId::Int(2), &open_card);
    let lines = requests.refuse_open_dynamic_requests();
    assert_eq!(
        lines.len(),
        1,
        "only unambiguous open dynamic is refused: {lines:?}"
    );
    assert_eq!(lines[0]["id"], json!(2));
    assert_eq!(lines[0]["result"]["success"], false);
    assert!(!requests.is_pending(&open_id));
    assert!(
        requests.is_pending(&answered_id),
        "answered dynamic id is not removed or rewritten"
    );
    assert!(
        requests.is_pending(&ambiguous_id),
        "collided dynamic id is not removed or rewritten"
    );
}

#[test]
fn end_dynamic_turn_retires_open_dynamic_rpcs_without_touching_native_pending() {
    let mut requests = Requests::new();
    let native = open_cmd(&mut requests, RpcId::Int(1), "exec-native", "ls");
    let card_id = format!("dyn-{}", Uuid::now_v7());
    let (dynamic_id, ..) = open_dynamic_call(&mut requests, RpcId::Int(0), &card_id);
    requests.end_dynamic_turn();
    assert!(requests.is_pending(&native), "native pending must survive");
    assert!(!requests.is_pending(&dynamic_id));
    let params = dynamic_call_params("call-1", &["alpha", "beta", "gamma"]);
    assert!(matches!(
        requests.refuse_dynamic_call(RpcId::Int(0), "item/tool/call", &params),
        Intake::Dropped { .. }
    ));
    assert!(matches!(
        requests.native_wait_phase(),
        Some(Phase::AwaitingPermission)
    ));
}

#[test]
fn dynamic_refusal_is_fixed_and_bounded_without_raw_arguments() {
    let mut requests = Requests::new();
    let params = json!({
        "threadId": "thread-main",
        "turnId": "turn-main",
        "callId": "call-1",
        "namespace": null,
        "tool": "canterlot_ask_multiple_choice",
        "supportedResultFormat": "structuredContent",
        "arguments": {"question": "SECRET-ARG", "options": []},
    });
    match requests.refuse_dynamic_call(RpcId::Int(0), "item/tool/call", &params) {
        Intake::Reply(line) => {
            assert_eq!(
                line["result"],
                json!({"success": false, "errorMessage": "Multiple-choice questions are not available in this session."})
            );
            assert!(!format!("{line:?}").contains("SECRET-ARG"));
        }
        other => panic!("expected fixed refusal, got {other:?}"),
    }
    assert!(requests.drain_diagnostics().is_empty());
    // Чужой resolved не снимает бронирование немедленного динамического отказа.
    assert_eq!(requests.on_resolved(&RpcId::Int(0)), None);
    // Повтор того же кадра не отвечает второй раз.
    assert!(matches!(
        requests.refuse_dynamic_call(RpcId::Int(0), "item/tool/call", &params),
        Intake::Dropped {
            conflict: false,
            ..
        }
    ));
}

#[test]
fn elicitations_without_item_id_get_distinct_ids_after_an_app_server_restart() {
    let data = fixture_data("elicitation", 2);
    let mut requests = Requests::new();
    let (first, _, _) = open(&mut requests, &data, "orchestrator", None);
    // Новый app-server снова нумерует серверные запросы с нуля.
    requests.next_generation();
    let (second, _, _) = open(&mut requests, &data, "orchestrator", None);
    assert_ne!(first, second);
    assert!(requests.is_pending(&first) && requests.is_pending(&second));
    // Запрос с itemId держит прежнюю форму `<itemId>/<rpc id>`.
    let data = fixture_data("permissions_request", 1);
    let (with_item, _, _) = open(&mut requests, &data, "orchestrator", None);
    assert_eq!(with_item, "perm-1/6");
}
