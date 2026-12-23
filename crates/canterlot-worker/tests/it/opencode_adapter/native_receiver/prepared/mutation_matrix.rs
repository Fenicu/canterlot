//! Детерминированная матрица границ нативных мутаций OpenCode:
//! разрешения и вопросы, вливание, сжатие, старт, возобновление, занятость
//! каталога, журнал оболочек и запрет повтора через перенаправление.

use super::*;
use canterlot_proto::requests::{AnswerValue, DecisionPayload};
use std::{io::Write as _, os::unix::fs::MetadataExt as _};
use tokio::net::UnixListener;

fn native_scenario(mode: PermissionMode) -> Script {
    native_script(with_go_session_reply(resumable(ready()).0, mode))
}

fn idle_script() -> Script {
    native_script(with_go_session_reply(
        resumable(session_only()).0,
        PermissionMode::Bypass,
    ))
}

fn hold_get(script: &mut Script, route: &str, gate: &Path) {
    let row = script
        .routes
        .iter_mut()
        .find(|row| row.method == "GET" && row.path == route)
        .unwrap_or_else(|| panic!("GET {route} route"));
    row.replies[0].release_socket = Some(gate.to_path_buf());
}

fn primary(local: &Local) -> PathBuf {
    local.roots[TARGET].join(".local/share/opencode/opencode.db")
}

fn seed_primary(local: &Local) -> PathBuf {
    let path = primary(local);
    fs::write(&path, b"synthetic primary").unwrap();
    path
}

fn replace_file(path: &Path) {
    let replacement = path.with_extension("replacement");
    let inode = fs::metadata(path).unwrap().ino();
    fs::copy(path, &replacement).unwrap();
    fs::rename(replacement, path).unwrap();
    assert_ne!(fs::metadata(path).unwrap().ino(), inode);
}

async fn during_reply(listener: UnixListener, gate: &Path, change: impl FnOnce()) {
    let (connection, _) = tokio::time::timeout(WAIT, listener.accept())
        .await
        .expect("scripted request did not reach the barrier")
        .unwrap();
    fs::remove_file(gate).unwrap();
    change();
    drop(connection);
}

async fn release_only(listener: UnixListener, gate: &Path) {
    let (connection, _) = tokio::time::timeout(WAIT, listener.accept())
        .await
        .expect("scripted request did not reach the barrier")
        .unwrap();
    fs::remove_file(gate).unwrap();
    drop(connection);
}

fn prompt_step(script: &Script) -> usize {
    script
        .steps
        .iter()
        .position(|step| {
            step.expected_path()
                .is_some_and(|path| path.ends_with("/prompt"))
        })
        .expect("prompt step")
}

fn count_post_ending(requests: &[Value], suffix: &str) -> usize {
    requests
        .iter()
        .filter(|request| request["method"] == "POST" && path_of(request).ends_with(suffix))
        .count()
}

#[derive(Clone, Copy)]
enum Change {
    Primary,
    Source,
    Wal,
}

fn apply_change(change: Change, local: &Local, primary: &Path) {
    match change {
        Change::Primary => replace_file(primary),
        Change::Source => local.rotate_source(TARGET),
        Change::Wal => {
            fs::write(primary.with_file_name("opencode.db-wal"), b"synthetic WAL").unwrap();
        }
    }
}

// T1: Allow не проходит при подмене основной базы во время GET /api/model;
// последующий Deny остаётся доступен. Контроль — создание WAL.
async fn permission_during_model(control: bool) {
    let (mut bench, local, _) = fixture();
    seed_primary(&local);
    let gate = bench.fake.dir.path().join("permission-model.sock");
    let mut script = native_script(with_go_session_reply(
        resumable(permission_script(vec![(reply_204(), false)])).0,
        PermissionMode::Ask,
    ));
    hold_get(&mut script, "/api/model", &gate);
    bench.fake.rewrite(script);
    configure(&mut bench, &local, local.pins[TARGET].clone());
    bench.spec.permission_mode = "ask".into();
    bench.start_ok().await;
    let input = bench.input("permission held at model lookup");
    bench.accepted(&input).await;
    let (request, payload, _) = bench.until_request().await;
    assert!(request.starts_with("per_"), "{request}");
    assert_eq!(payload["tool_name"], "shell");
    let listener = UnixListener::bind(&gate).unwrap();
    let primary = primary(&local);
    let mark = bench.fake.requests().len();
    let allow_decision = allow();
    let (outcome, ()) = tokio::join!(
        bench.deliver(&request, &allow_decision),
        during_reply(listener, &gate, || {
            if control {
                apply_change(Change::Wal, &local, &primary);
            } else {
                apply_change(Change::Primary, &local, &primary);
            }
        }),
    );
    let requests = bench.since(mark);
    let reply_suffix = format!("/permission/{request}/reply");
    assert!(
        find_exact(&requests, "GET", "/api/model").is_some(),
        "GET /api/model did not reach the barrier: {requests:?}"
    );
    if control {
        assert!(
            matches!(outcome, DecisionOutcome::Applied(_)),
            "{outcome:?}"
        );
        let replies: Vec<_> = requests
            .iter()
            .filter(|request| {
                request["method"] == "POST" && path_of(request).ends_with(&reply_suffix)
            })
            .collect();
        assert_eq!(replies.len(), 1, "{requests:?}");
        assert_eq!(replies[0]["body"]["decision"], "once");
        bench.until_finished(input.command_id).await;
    } else {
        assert!(
            matches!(&outcome, DecisionOutcome::NotApplied(reason) if reason == "native_go_login_changed"),
            "{outcome:?}"
        );
        assert_eq!(
            count_post_ending(&requests, &reply_suffix),
            0,
            "Allow reached the server after primary replacement: {requests:?}"
        );
        let deny_mark = bench.fake.requests().len();
        let deny_decision = deny(None);
        let denied = bench.deliver(&request, &deny_decision).await;
        assert!(matches!(denied, DecisionOutcome::Applied(_)), "{denied:?}");
        let denied_requests = bench.since(deny_mark);
        let replies: Vec<_> = denied_requests
            .iter()
            .filter(|request| {
                request["method"] == "POST" && path_of(request).ends_with(&reply_suffix)
            })
            .collect();
        assert_eq!(replies.len(), 1, "{denied_requests:?}");
        assert_eq!(replies[0]["body"]["decision"], "reject");
        bench.until_finished(input.command_id).await;
    }
    bench.close(CloseMode::Graceful).await;
    local.assert_no_key_opens();
}

#[tokio::test]
async fn permission_allow_blocked_when_primary_replaced_during_model_lookup() {
    permission_during_model(false).await;
}

#[tokio::test]
async fn permission_allow_allowed_when_wal_created_during_model_lookup() {
    permission_during_model(true).await;
}

fn answer_echo(answer: Value) -> Reply {
    Reply {
        body: Some(json!({"answer": answer})),
        ..Default::default()
    }
}

fn single_answer(id: &str, value: &str) -> DecisionPayload {
    DecisionPayload::Question {
        answers: std::iter::once((id.to_owned(), AnswerValue::Single(value.to_owned()))).collect(),
    }
}

fn single_question_script() -> Script {
    question_script(vec![QuestionCase {
        edit_asked: Some(|form: &mut Value| {
            form["fields"].as_array_mut().unwrap().truncate(1);
        }),
        end: QuestionEnd::Answered(answer_echo(json!({"q0": "Blue"}))),
    }])
}

// T2: ответ на форму вопроса не проходит при подмене базы во время /api/model;
// отказ `refuse_request` по-прежнему отправляет DELETE формы.
async fn question_during_model(control: bool) {
    let (mut bench, local, _) = fixture();
    seed_primary(&local);
    let gate = bench.fake.dir.path().join("question-model.sock");
    let delete_gate = bench.fake.dir.path().join("question-delete.sock");
    let mut script = native_script(with_go_session_reply(
        resumable(single_question_script()).0,
        PermissionMode::Bypass,
    ));
    hold_get(&mut script, "/api/model", &gate);
    let recorded = session_of(&script);
    script.set_route(
        "DELETE",
        &format!("/api/session/{recorded}/form/frm_clone000"),
        vec![Reply {
            status: 204,
            release_socket: Some(delete_gate.clone()),
            ..Default::default()
        }],
    );
    bench.fake.rewrite(script);
    configure(&mut bench, &local, local.pins[TARGET].clone());
    bench.start_ok().await;
    let input = bench.input("question held at model lookup");
    bench.accepted(&input).await;
    let (request, payload, _) = bench.until_request().await;
    assert!(request.starts_with("frm_"), "{request}");
    assert_eq!(payload["questions"].as_array().unwrap().len(), 1);
    assert_eq!(payload["questions"][0]["id"], "q0");
    let listener = UnixListener::bind(&gate).unwrap();
    let primary = primary(&local);
    let mark = bench.fake.requests().len();
    let decision = single_answer("q0", "Blue");
    let (outcome, ()) = tokio::join!(
        bench.deliver(&request, &decision),
        during_reply(listener, &gate, || {
            if control {
                apply_change(Change::Wal, &local, &primary);
            } else {
                apply_change(Change::Primary, &local, &primary);
            }
        }),
    );
    let requests = bench.since(mark);
    let reply_suffix = format!("/form/{request}/reply");
    assert!(
        find_exact(&requests, "GET", "/api/model").is_some(),
        "GET /api/model did not reach the barrier: {requests:?}"
    );
    if control {
        assert!(
            matches!(outcome, DecisionOutcome::Applied(_)),
            "{outcome:?}"
        );
        let replies: Vec<_> = requests
            .iter()
            .filter(|request| {
                request["method"] == "POST" && path_of(request).ends_with(&reply_suffix)
            })
            .collect();
        assert_eq!(replies.len(), 1, "{requests:?}");
        assert_eq!(replies[0]["body"], json!({"answer": {"q0": "Blue"}}));
        bench.until_finished(input.command_id).await;
    } else {
        assert!(
            matches!(&outcome, DecisionOutcome::NotApplied(reason) if reason == "native_go_login_changed"),
            "{outcome:?}"
        );
        assert_eq!(
            count_post_ending(&requests, &reply_suffix),
            0,
            "question answer reached the server after primary replacement: {requests:?}"
        );
        let delete_listener = UnixListener::bind(&delete_gate).unwrap();
        let delete_path = format!("/api/session/{}/form/{request}", bench.fake.session());
        let marker = bench.fake.requests().len();
        let (_, ()) = tokio::join!(
            bench.adapter.refuse_request(&request, "test refusal"),
            release_only(delete_listener, &delete_gate),
        );
        let cancelled = bench.since(marker);
        let delete = find_exact(&cancelled, "DELETE", &delete_path)
            .unwrap_or_else(|| panic!("form refusal did not send DELETE: {cancelled:?}"));
        assert!(
            delete["query"]
                .as_str()
                .unwrap_or_default()
                .contains("message="),
            "{delete}"
        );
    }
    bench.close(CloseMode::Graceful).await;
    local.assert_no_key_opens();
}

#[tokio::test]
async fn question_answer_blocked_when_primary_replaced_during_model_lookup() {
    question_during_model(false).await;
}

#[tokio::test]
async fn question_answer_allowed_when_wal_created_during_model_lookup() {
    question_during_model(true).await;
}

fn steer_script(reply: Reply, bind: bool) -> Script {
    let mut script = native_scenario(PermissionMode::Bypass);
    let position = prompt_step(&script);
    let path = script.steps[position].expected_path().unwrap().to_owned();
    let binds = if bind {
        [("msg_steer_bind".to_owned(), "/id".to_owned())]
            .into_iter()
            .collect()
    } else {
        Default::default()
    };
    script.steps.insert(
        position + 1,
        Step::Expect {
            method: "POST".into(),
            path,
            reply,
            bind: binds,
        },
    );
    script
}

async fn steer_during_model(change: Change) {
    let (mut bench, local, _) = fixture();
    seed_primary(&local);
    let gate = bench.fake.dir.path().join("steer-model.sock");
    let mut script = steer_script(
        Reply {
            body: Some(json!({"data": {"id": "msg_steer_bind"}})),
            ..Default::default()
        },
        true,
    );
    hold_get(&mut script, "/api/model", &gate);
    bench.fake.rewrite(script);
    configure(&mut bench, &local, local.pins[TARGET].clone());
    bench.start_ok().await;
    let first = bench.input("running turn");
    bench.accepted(&first).await;
    let mark = bench.fake.requests().len();
    let second = bench.input("steer held at model lookup");
    let listener = UnixListener::bind(&gate).unwrap();
    let primary = primary(&local);
    let (outcome, ()) = tokio::join!(
        tokio::time::timeout(WAIT, bench.adapter.steer(&second)),
        during_reply(listener, &gate, || {
            apply_change(change, &local, &primary);
        }),
    );
    let outcome = outcome.expect("steer must finish");
    let requests = bench.since(mark);
    assert!(
        find_exact(&requests, "GET", "/api/model").is_some(),
        "GET /api/model did not reach the barrier: {requests:?}"
    );
    let steers: Vec<_> = requests
        .iter()
        .filter(|request| {
            request["method"] == "POST"
                && path_of(request).ends_with("/prompt")
                && request["body"]["delivery"] == "steer"
        })
        .collect();
    match change {
        Change::Wal => {
            assert!(
                matches!(&outcome, SteerOutcome::Accepted(proof) if proof.command_id == second.command_id),
                "{outcome:?}"
            );
            assert_eq!(steers.len(), 1, "{requests:?}");
            assert_eq!(steers[0]["body"]["text"], second.text);
        }
        Change::Primary | Change::Source => {
            assert!(matches!(outcome, SteerOutcome::Rejected(_)), "{outcome:?}");
            assert_eq!(
                steers.len(),
                0,
                "steer reached the server after identity change: {requests:?}"
            );
        }
    }
    bench.close(CloseMode::Graceful).await;
    local.assert_no_key_opens();
}

#[tokio::test]
async fn steer_blocked_when_primary_replaced_during_model_lookup() {
    steer_during_model(Change::Primary).await;
}

#[tokio::test]
async fn steer_blocked_when_source_rotated_during_model_lookup() {
    steer_during_model(Change::Source).await;
}

#[tokio::test]
async fn steer_allowed_when_wal_created_during_model_lookup() {
    steer_during_model(Change::Wal).await;
}

// T3 part B: заблокированный POST вливания не повторяется.
#[tokio::test]
async fn locked_native_steer_post_is_not_replayed() {
    let (mut bench, local, _) = fixture();
    seed_primary(&local);
    let mut script = native_scenario(PermissionMode::Bypass);
    let position = prompt_step(&script);
    let path = script.steps[position].expected_path().unwrap().to_owned();
    let locked = Reply {
        status: 500,
        body: Some(json!({"_tag": "UnknownError", "message": "Failed to execute statement"})),
        ..Default::default()
    };
    let accepted = Reply {
        body: Some(json!({"data": {"id": "msg_steer_bind"}})),
        ..Default::default()
    };
    let bind = [("msg_steer_bind".to_owned(), "/id".to_owned())]
        .into_iter()
        .collect();
    script.steps.insert(
        position + 1,
        Step::Expect {
            method: "POST".into(),
            path: path.clone(),
            reply: locked,
            bind: Default::default(),
        },
    );
    script.steps.insert(
        position + 2,
        Step::Expect {
            method: "POST".into(),
            path,
            reply: accepted,
            bind,
        },
    );
    bench.fake.rewrite(script);
    configure(&mut bench, &local, local.pins[TARGET].clone());
    bench.adapter.set_db_lock_delays(vec![Duration::ZERO]);
    bench.start_ok().await;
    let first = bench.input("running turn");
    bench.accepted(&first).await;
    let mark = bench.fake.requests().len();
    let second = bench.input("locked steer");
    let outcome = tokio::time::timeout(WAIT, bench.adapter.steer(&second))
        .await
        .expect("steer must finish");
    let requests = bench.since(mark);
    let steers: Vec<_> = requests
        .iter()
        .filter(|request| {
            request["method"] == "POST"
                && path_of(request).ends_with("/prompt")
                && request["body"]["delivery"] == "steer"
        })
        .collect();
    assert_eq!(
        steers.len(),
        1,
        "locked native steer was replayed: {requests:?}"
    );
    assert_eq!(steers[0]["body"]["text"], second.text);
    assert!(!matches!(outcome, SteerOutcome::Accepted(_)), "{outcome:?}");
    bench.close(CloseMode::Graceful).await;
    local.assert_no_key_opens();
}

fn compact_script() -> Script {
    let mut script = idle_script();
    let recorded = session_of(&script);
    script.steps.push(Step::Expect {
        method: "POST".into(),
        path: format!("/api/session/{recorded}/compact"),
        reply: Reply {
            body: Some(json!({"data": {"id": "msg_compact_bind"}})),
            ..Default::default()
        },
        bind: [("msg_compact_bind".to_owned(), "/id".to_owned())]
            .into_iter()
            .collect(),
    });
    script
}

async fn compact_during_model(change: Change) {
    let (mut bench, local, _) = fixture();
    seed_primary(&local);
    let gate = bench.fake.dir.path().join("compact-model.sock");
    let mut script = compact_script();
    hold_get(&mut script, "/api/model", &gate);
    bench.fake.rewrite(script);
    configure(&mut bench, &local, local.pins[TARGET].clone());
    bench.start_ok().await;
    let mark = bench.fake.requests().len();
    let listener = UnixListener::bind(&gate).unwrap();
    let primary = primary(&local);
    let (outcome, ()) = tokio::join!(
        tokio::time::timeout(WAIT, bench.adapter.compact(Uuid::now_v7())),
        during_reply(listener, &gate, || {
            apply_change(change, &local, &primary);
        }),
    );
    let outcome = outcome.expect("compact must finish");
    let requests = bench.since(mark);
    assert!(
        find_exact(&requests, "GET", "/api/model").is_some(),
        "GET /api/model did not reach the barrier: {requests:?}"
    );
    let compacts = requests
        .iter()
        .filter(|request| request["method"] == "POST" && path_of(request).ends_with("/compact"))
        .collect::<Vec<_>>();
    match change {
        Change::Wal => {
            assert_eq!(outcome, CompactOutcome::Accepted, "{outcome:?}");
            assert_eq!(compacts.len(), 1, "{requests:?}");
            assert_eq!(compacts[0]["body"]["delivery"], "queue");
        }
        Change::Primary | Change::Source => {
            assert_eq!(outcome, CompactOutcome::Failed, "{outcome:?}");
            assert_eq!(
                compacts.len(),
                0,
                "compact reached the server after identity change: {requests:?}"
            );
            assert_eq!(session_effects(&requests), 0);
        }
    }
    bench.close(CloseMode::Graceful).await;
    local.assert_no_key_opens();
}

#[tokio::test]
async fn compact_blocked_when_primary_replaced_during_model_lookup() {
    compact_during_model(Change::Primary).await;
}

#[tokio::test]
async fn compact_blocked_when_source_rotated_during_model_lookup() {
    compact_during_model(Change::Source).await;
}

#[tokio::test]
async fn compact_allowed_when_wal_created_during_model_lookup() {
    compact_during_model(Change::Wal).await;
}

// T5 part A/B: двухшаговая подмена базы на старте и отсутствие повтора POST /api/session.
async fn startup_two_step(control: bool) {
    let (mut bench, local, _) = fixture();
    let info_gate = bench.fake.dir.path().join("info.sock");
    let model_gate = bench.fake.dir.path().join("model.sock");
    let mut script = idle_script();
    hold_get(&mut script, "/api/info", &info_gate);
    hold_get(&mut script, "/api/model", &model_gate);
    bench.fake.rewrite(script);
    configure(&mut bench, &local, local.pins[TARGET].clone());
    let info_listener = UnixListener::bind(&info_gate).unwrap();
    let model_listener = UnixListener::bind(&model_gate).unwrap();
    let primary = primary(&local);
    let action = async {
        let (connection, _) = tokio::time::timeout(WAIT, info_listener.accept())
            .await
            .expect("GET /api/info did not reach the barrier")
            .unwrap();
        fs::remove_file(&info_gate).unwrap();
        fs::write(&primary, b"first synthetic primary").unwrap();
        drop(connection);
        let (connection, _) = tokio::time::timeout(WAIT, model_listener.accept())
            .await
            .expect("GET /api/model did not reach the barrier")
            .unwrap();
        fs::remove_file(&model_gate).unwrap();
        if control {
            fs::write(primary.with_file_name("opencode.db-wal"), b"synthetic WAL").unwrap();
        } else {
            replace_file(&primary);
        }
        drop(connection);
    };
    let (result, ()) = tokio::join!(bench.start(), action);
    let requests = bench.fake.requests();
    assert!(find_exact(&requests, "GET", "/api/info").is_some());
    assert!(find_exact(&requests, "GET", "/api/model").is_some());
    if control {
        assert!(result.is_ok(), "{result:?}");
        assert!(find_exact(&requests, "POST", "/api/session").is_some());
        bench.close(CloseMode::Graceful).await;
    } else {
        assert!(
            matches!(
                result,
                Err(AdapterError::StartFailed("native_go_login_changed"))
            ),
            "{result:?}"
        );
        assert_eq!(
            session_effects(&requests),
            0,
            "session created after DB replacement"
        );
        assert_eq!(count_post_ending(&requests, "/api/session"), 0);
        bench.fake.wait_gone().await;
    }
    local.assert_no_key_opens();
}

#[tokio::test]
async fn startup_rejects_primary_replaced_between_info_and_model_lookup() {
    startup_two_step(false).await;
}

#[tokio::test]
async fn startup_allows_first_primary_creation_then_wal_churn() {
    startup_two_step(true).await;
}

#[tokio::test]
async fn startup_locked_session_create_is_not_replayed() {
    let (mut bench, local, _) = fixture();
    let mut script = idle_script();
    let position = script
        .steps
        .iter()
        .position(|step| {
            matches!(step, Step::Expect { method, path, .. }
                if method == "POST" && path == "/api/session")
        })
        .expect("session create step");
    script.steps.insert(
        position,
        Step::Expect {
            method: "POST".into(),
            path: "/api/session".into(),
            reply: Reply {
                status: 500,
                body: Some(
                    json!({"_tag": "UnknownError", "message": "Failed to execute statement"}),
                ),
                ..Default::default()
            },
            bind: Default::default(),
        },
    );
    bench.fake.rewrite(script);
    configure(&mut bench, &local, local.pins[TARGET].clone());
    bench.adapter.set_db_lock_delays(vec![Duration::ZERO]);
    let result = bench.start().await;
    let requests = bench.fake.requests();
    let creates = count_post_ending(&requests, "/api/session");
    assert_eq!(
        creates, 1,
        "locked native session create was replayed: {requests:?}"
    );
    assert!(
        matches!(
            result,
            Err(AdapterError::StartFailed("session_create_failed"))
        ),
        "{result:?}"
    );
    bench.fake.wait_gone().await;
    local.assert_no_key_opens();
}

// T6: подмена базы во время GET /api/session/{id} при возобновлении блокирует PATCH и POST /model.
async fn resume_during_session_get(control: bool) {
    let (mut bench, local, _) = fixture();
    seed_primary(&local);
    bench.fake.rewrite(idle_script());
    configure(&mut bench, &local, local.pins[TARGET].clone());
    let fresh = bench.start_ok().await;
    let id = fresh.native_conversation_id.clone();
    bench.close(CloseMode::Graceful).await;
    bench.fake.wait_gone().await;

    let gate = bench.fake.dir.path().join("resume-session.sock");
    let mut resume = resume_script_for(&id);
    hold_get(&mut resume, &format!("/api/session/{id}"), &gate);
    bench.fake.rewrite(resume);
    bench.spec.execution_id = Uuid::now_v7();
    bench.spec.native_conversation_id = Some(id.clone());
    configure(&mut bench, &local, local.pins[TARGET].clone());
    let mark = bench.fake.requests().len();
    let listener = UnixListener::bind(&gate).unwrap();
    let primary = primary(&local);
    let (result, ()) = tokio::join!(
        bench.start(),
        during_reply(listener, &gate, || {
            if control {
                fs::write(primary.with_file_name("opencode.db-wal"), b"synthetic WAL").unwrap();
            } else {
                replace_file(&primary);
            }
        }),
    );
    let requests = bench.since(mark);
    assert!(
        find_exact(&requests, "GET", &format!("/api/session/{id}")).is_some(),
        "GET /api/session/{id} did not reach the barrier: {requests:?}"
    );
    if control {
        let resumed = result.expect("resume after WAL churn");
        assert_eq!(resumed.native_conversation_id, id);
        assert!(find_exact(&requests, "PATCH", &format!("/api/session/{id}")).is_some());
        assert!(find_exact(&requests, "POST", &format!("/api/session/{id}/model")).is_some());
        prompt(
            &mut bench,
            &resumed.native_conversation_id,
            "resumed after WAL",
        )
        .await;
        bench.close(CloseMode::Graceful).await;
    } else {
        assert!(
            matches!(
                result,
                Err(AdapterError::StartFailed("native_go_login_changed"))
            ),
            "{result:?}"
        );
        assert_eq!(
            session_effects(&requests),
            0,
            "resume mutated after primary replacement: {requests:?}"
        );
        assert!(find_exact(&requests, "PATCH", &format!("/api/session/{id}")).is_none());
        assert!(find_exact(&requests, "POST", &format!("/api/session/{id}/model")).is_none());
        bench.fake.wait_gone().await;
    }
    local.assert_no_key_opens();
}

#[tokio::test]
async fn resume_rejects_primary_replaced_while_session_get_is_held() {
    resume_during_session_get(false).await;
}

#[tokio::test]
async fn resume_allows_wal_created_while_session_get_is_held() {
    resume_during_session_get(true).await;
}

// T7: временная занятость каталога отклоняет ввод без эффектов и не отравляет сессию.
#[tokio::test]
async fn transient_catalog_busy_rejects_prompt_without_poisoning_session() {
    let (mut bench, local, _) = fixture();
    seed_primary(&local);
    bench.fake.rewrite(native_scenario(PermissionMode::Bypass));
    configure(&mut bench, &local, local.pins[TARGET].clone());
    bench.start_ok().await;
    let catalog = canterlot_worker::machine::go_native::acquire_profile_lease(
        &local.config.data_dir,
        &local.pins[TARGET].native_profile_id,
    )
    .expect("exclusive catalog lease");
    let mark = bench.fake.requests().len();
    let first = bench.input("blocked by catalog probe");
    let outcome = bench.transmit(&first).await;
    let requests = bench.since(mark);
    assert!(
        matches!(&outcome, TransmitOutcome::Rejected(reason) if reason == "local_native_busy"),
        "{outcome:?}"
    );
    assert_eq!(session_effects(&requests), 0);
    assert_eq!(count_post_ending(&requests, "/prompt"), 0);
    drop(catalog);
    let second = bench.input("after catalog probe");
    let outcome = bench.transmit(&second).await;
    assert!(
        matches!(outcome, TransmitOutcome::Accepted(_)),
        "{outcome:?}"
    );
    let requests = bench.since(mark);
    let prompts: Vec<_> = requests
        .iter()
        .filter(|request| request["method"] == "POST" && path_of(request).ends_with("/prompt"))
        .collect();
    assert_eq!(prompts.len(), 1, "{requests:?}");
    assert_eq!(prompts[0]["body"]["text"], second.text);
    bench.until_finished(second.command_id).await;
    bench.close(CloseMode::Graceful).await;
    local.assert_no_key_opens();
}

// T8: журнал оболочек лежит в приватном каталоге данных воркера, а не в подготовленном корне.
#[tokio::test]
async fn shell_journal_stays_out_of_prepared_root_and_next_prompt_succeeds() {
    let (mut bench, local, _) = fixture();
    seed_primary(&local);
    let mut script = native_script(with_go_session_reply(
        resumable(two_turns()).0,
        PermissionMode::Bypass,
    ));
    script.set_route(
        "GET",
        "/api/shell",
        vec![Reply {
            body: Some(json!({"data": []})),
            ..Default::default()
        }],
    );
    let recorded = session_of(&script);
    let finish = script
        .steps
        .iter()
        .position(|step| {
            matches!(step, Step::Emit { events }
                if events.iter().any(|event| event["type"] == "session.execution.succeeded"))
        })
        .expect("first turn finish step");
    let Step::Emit { events } = &mut script.steps[finish] else {
        unreachable!()
    };
    let terminal = events
        .iter()
        .position(|event| event["type"] == "session.execution.succeeded")
        .unwrap();
    events.insert(
        terminal,
        json!({"type": "shell.created", "data": {"sessionID": recorded, "id": "sh_synthetic"}}),
    );
    bench.fake.rewrite(script);
    configure(&mut bench, &local, local.pins[TARGET].clone());
    let started = bench.start_ok().await;
    let first = bench.input("turn with shell");
    bench.accepted(&first).await;
    bench.until_finished(first.command_id).await;

    let root_shells = local.roots[TARGET].join("shells");
    let journal_dir = local
        .config
        .data_dir
        .join("go-native-opencode-shells")
        .join(&local.pins[TARGET].native_profile_id);
    let journal = journal_dir.join(format!("{}.json", started.native_conversation_id));
    tokio::time::timeout(WAIT, async {
        loop {
            if root_shells.exists() || journal.exists() {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("shell journal was not written");
    assert!(
        !root_shells.exists(),
        "shell journal escaped into prepared root"
    );
    assert!(
        journal.exists(),
        "shell journal missing at {}",
        journal.display()
    );
    let file = fs::symlink_metadata(&journal).unwrap();
    assert!(file.is_file(), "journal is not a regular file");
    assert_eq!(
        file.permissions().mode() & 0o077,
        0,
        "journal file is not private"
    );
    let dir = fs::symlink_metadata(&journal_dir).unwrap();
    assert!(dir.is_dir(), "journal profile dir is not a directory");
    assert_eq!(
        dir.permissions().mode() & 0o077,
        0,
        "journal profile dir is not private"
    );
    let parent = fs::symlink_metadata(journal_dir.parent().unwrap()).unwrap();
    assert!(parent.is_dir());
    assert_eq!(
        parent.permissions().mode() & 0o077,
        0,
        "journal parent dir is not private"
    );
    let entries: Value = serde_json::from_slice(&fs::read(&journal).unwrap()).unwrap();
    assert!(entries.is_array(), "{entries:?}");

    let second = bench.input("turn after shell journal");
    let outcome = bench.transmit(&second).await;
    assert!(
        matches!(outcome, TransmitOutcome::Accepted(_)),
        "next prompt after shell journal: {outcome:?}"
    );
    bench.until_finished(second.command_id).await;
    bench.close(CloseMode::Graceful).await;
    local.assert_no_key_opens();
}

// T9: правка auth.json на месте и symlink STAMP на старте закрывают создание сессии.
async fn startup_blocked_by(
    change: impl FnOnce(&Local, &Path),
) -> (Result<Started, AdapterError>, Local) {
    let (mut bench, local, _) = fixture();
    seed_primary(&local);
    let gate = bench.fake.dir.path().join("startup-info.sock");
    let mut script = idle_script();
    hold_get(&mut script, "/api/info", &gate);
    bench.fake.rewrite(script);
    configure(&mut bench, &local, local.pins[TARGET].clone());
    let listener = UnixListener::bind(&gate).unwrap();
    let root = local.roots[TARGET].clone();
    let (result, ()) = tokio::join!(
        bench.start(),
        during_reply(listener, &gate, || change(&local, &root)),
    );
    let requests = bench.fake.requests();
    assert!(
        find_exact(&requests, "GET", "/api/info").is_some(),
        "GET /api/info did not reach the barrier: {requests:?}"
    );
    assert_eq!(
        session_effects(&requests),
        0,
        "session mutation on rejected startup"
    );
    assert_eq!(count_post_ending(&requests, "/api/session"), 0);
    bench.fake.wait_gone().await;
    local.assert_no_key_opens();
    (result, local)
}

#[tokio::test]
async fn startup_in_place_auth_change_blocks_session_create() {
    let (result, local) = startup_blocked_by(|local, root| {
        let auth = root.join(".local/share/opencode/auth.json");
        let before = fs::metadata(&auth).unwrap();
        {
            let mut file = fs::OpenOptions::new().append(true).open(&auth).unwrap();
            file.write_all(b"x").unwrap();
        }
        let after = fs::metadata(&auth).unwrap();
        assert_eq!(before.ino(), after.ino(), "append must preserve inode");
        assert!(after.len() > before.len());
        let _ = local;
    })
    .await;
    assert!(
        matches!(
            result,
            Err(AdapterError::StartFailed("native_go_login_changed"))
        ),
        "{result:?}"
    );
    local.assert_no_key_opens();
}

#[tokio::test]
async fn startup_stamp_symlink_blocks_session_create() {
    let (result, local) = startup_blocked_by(|local, root| {
        let stamp = root.join(STAMP);
        let source = local.roots[TARGET].join("stamp-copy");
        let bytes = fs::read(&stamp).unwrap();
        fs::write(&source, bytes).unwrap();
        let link = local.roots[TARGET].join("stamp-link.tmp");
        std::os::unix::fs::symlink(&source, &link).unwrap();
        fs::rename(&link, &stamp).unwrap();
        assert!(
            fs::symlink_metadata(&stamp)
                .unwrap()
                .file_type()
                .is_symlink()
        );
    })
    .await;
    assert!(
        matches!(
            result,
            Err(AdapterError::StartFailed("native_go_login_invalid"))
        ),
        "{result:?}"
    );
    local.assert_no_key_opens();
}

// T10: обычный и управляемый режимы сохраняют повтор POST /prompt на замке базы.
fn locked_prompt_script(mut script: Script) -> Script {
    let position = prompt_step(&script);
    let path = script.steps[position].expected_path().unwrap().to_owned();
    script.steps.insert(
        position,
        Step::Expect {
            method: "POST".into(),
            path,
            reply: Reply {
                status: 500,
                body: Some(
                    json!({"_tag": "UnknownError", "message": "Failed to execute statement"}),
                ),
                ..Default::default()
            },
            bind: Default::default(),
        },
    );
    script
}

async fn locked_prompt_retried(mut bench: Bench) {
    bench.adapter.set_db_lock_delays(vec![Duration::ZERO]);
    bench.start_ok().await;
    let input = bench.input("locked compatibility prompt");
    let outcome = tokio::time::timeout(WAIT, bench.adapter.transmit(&input, &bench.group))
        .await
        .expect("transmit must finish");
    assert!(
        matches!(outcome, TransmitOutcome::Accepted(_)),
        "ordinary/managed prompt retry: {outcome:?}"
    );
    let requests = bench.fake.requests();
    let prompts: Vec<_> = requests
        .iter()
        .filter(|request| request["method"] == "POST" && path_of(request).ends_with("/prompt"))
        .collect();
    assert_eq!(
        prompts.len(),
        2,
        "locked prompt must be retried once: {requests:?}"
    );
    assert_eq!(prompts[0]["body"]["text"], input.text);
    assert_eq!(prompts[1]["body"]["text"], input.text);
    bench.until_finished(input.command_id).await;
    bench.close(CloseMode::Graceful).await;
}

#[tokio::test]
async fn ordinary_and_managed_locked_prompt_posts_are_retried() {
    locked_prompt_retried(Bench::new(locked_prompt_script(ready()))).await;
    let managed = use_go_profile(
        Bench::new(locked_prompt_script(go_registry_model_script(
            PermissionMode::Bypass,
        ))),
        "bypass",
    );
    locked_prompt_retried(managed).await;
}

// T11: нативная мутация не повторяется по redirect; обычный и управляемый режимы следуют ему.
fn redirect_prompt_script(mut script: Script) -> Script {
    let position = prompt_step(&script);
    if let Step::Expect { reply, bind, .. } = &mut script.steps[position] {
        *reply = Reply {
            status: 307,
            location: Some("/api/redirect-target".into()),
            ..Default::default()
        };
        bind.clear();
    }
    script.steps.insert(
        position + 1,
        Step::Expect {
            method: "POST".into(),
            path: "/api/redirect-target".into(),
            reply: Reply {
                body: Some(json!({"data": {"id": "msg_redirect_target"}})),
                ..Default::default()
            },
            bind: [("msg_redirect_target".to_owned(), "/id".to_owned())]
                .into_iter()
                .collect(),
        },
    );
    script
}

#[tokio::test]
async fn native_prompt_redirect_is_not_replayed() {
    let (mut bench, local, _) = fixture();
    seed_primary(&local);
    bench.fake.rewrite(redirect_prompt_script(native_scenario(
        PermissionMode::Bypass,
    )));
    configure(&mut bench, &local, local.pins[TARGET].clone());
    let started = bench.start_ok().await;
    let mark = bench.fake.requests().len();
    let input = bench.input("redirected native prompt");
    let outcome = bench.transmit(&input).await;
    let requests = bench.since(mark);
    assert!(
        find_exact(
            &requests,
            "POST",
            &format!("/api/session/{}/prompt", started.native_conversation_id)
        )
        .is_some(),
        "native prompt missing: {requests:?}"
    );
    assert_eq!(
        count_post_ending(&requests, "/prompt"),
        1,
        "native prompt was sent more than once: {requests:?}"
    );
    assert!(
        find_exact(&requests, "POST", "/api/redirect-target").is_none(),
        "native mutation was replayed via redirect: {requests:?}"
    );
    assert!(
        !matches!(outcome, TransmitOutcome::Accepted(_)),
        "{outcome:?}"
    );
    bench.close(CloseMode::Graceful).await;
    local.assert_no_key_opens();
}

async fn redirect_is_followed(mut bench: Bench) {
    bench.start_ok().await;
    let mark = bench.fake.requests().len();
    let input = bench.input("redirect compatibility prompt");
    let outcome = tokio::time::timeout(WAIT, bench.adapter.transmit(&input, &bench.group))
        .await
        .expect("transmit must finish");
    assert!(
        matches!(outcome, TransmitOutcome::Accepted(_)),
        "ordinary/managed redirect behavior: {outcome:?}"
    );
    let requests = bench.since(mark);
    assert_eq!(
        count_post_ending(&requests, "/api/redirect-target"),
        1,
        "ordinary/managed client must retain redirect behavior: {requests:?}"
    );
    bench.close(CloseMode::Graceful).await;
}

#[tokio::test]
async fn ordinary_and_managed_prompt_redirect_is_followed() {
    redirect_is_followed(Bench::new(redirect_prompt_script(ready()))).await;
    let managed = use_go_profile(
        Bench::new(redirect_prompt_script(go_registry_model_script(
            PermissionMode::Bypass,
        ))),
        "bypass",
    );
    redirect_is_followed(managed).await;
}
