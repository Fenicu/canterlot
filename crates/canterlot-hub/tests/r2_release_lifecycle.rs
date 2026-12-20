//! Совместимость обычной доски. Действия над выпуском требуют другой оснастки.

#[path = "r2_release_lifecycle/board.rs"]
mod board;

use axum::http::StatusCode;
use board::Board;
use canterlot_hub::executions::StartedExecution;
use serde_json::{Value, json};

const TITLE: &str = "v2.4 · Импорт";
const EDIT: &str = "Проверять повторный импорт";
const ACCEPT_KEY: &str = "accept-delegate";

fn assert_transition(before: &Value, after: &Value, state: &str) {
    for field in [
        "id",
        "number",
        "orchestrator_id",
        "title",
        "executor_id",
        "attempts",
    ] {
        assert_eq!(after[field], before[field], "changed task field {field}");
    }
    assert_eq!(after["state"], state);
    assert_eq!(
        after["revision"].as_i64().unwrap(),
        before["revision"].as_i64().unwrap() + 1,
    );
}

async fn edit_note(board: &Board, before: &Value, state: &str) -> Value {
    let edit = board
        .call("plan.update", json!({"number": 1, "note": EDIT}))
        .await;
    assert_eq!(edit["status"], "updated");
    let edited = board.task(1).await;
    assert_transition(before, &edited, state);
    assert_eq!(edited["note"], EDIT);
    assert_eq!(edit["task"]["revision"], edited["revision"]);
    edited
}

async fn accept(board: &Board, expected: &str) {
    let response = board.accept(ACCEPT_KEY, json!({})).await;
    assert_eq!(response.status, StatusCode::OK, "{:?}", response.body);
    assert_eq!(response.json::<Value>(), json!({"state": expected}));
}

async fn initial_task(board: &Board) -> (Value, Value) {
    let task = board.add(TITLE).await;
    board.add("Проверить выгрузку").await;
    board.link(1).await;
    let linked = board.task(1).await;
    assert_eq!(linked["id"], task["id"]);
    assert_eq!(linked["executor_id"], json!(board.child));
    assert_eq!(linked["state"], "in_progress");
    assert_eq!(linked["attempts"], 1);
    let sibling = board.task(2).await;
    assert_eq!(sibling["state"], "waiting");
    (linked, sibling)
}

async fn check_replay(board: &Board, stored_answer: &str, current: &Value, sibling: &Value) {
    let work = board.child_work().await;
    let events = board.task_events(current).await;
    accept(board, stored_answer).await;
    let conflict = board.accept(ACCEPT_KEY, json!({"force": true})).await;
    assert_eq!(conflict.status, StatusCode::CONFLICT);
    assert_eq!(
        conflict.json::<Value>()["error"]["code"],
        "idempotency_conflict"
    );
    assert_eq!(board.task(1).await, *current);
    assert_eq!(board.task(2).await, *sibling);
    assert_eq!(board.task_events(current).await, events);
    assert_eq!(board.child_work().await, work);
}

#[tokio::test]
async fn ordinary_board_edit_before_owner_acceptance_survives_acceptance_and_replay() {
    let pool = canterlot_hub::testkit::db().await;
    let board = Board::new(pool).await;
    let (linked, sibling) = initial_task(&board).await;

    let edited = edit_note(&board, &linked, "in_progress").await;
    accept(&board, "done").await;
    let done = board.task(1).await;
    assert_transition(&edited, &done, "done");
    assert_eq!(done["note"], EDIT);
    assert!(board.accepted().await);
    let work = board.child_work().await;
    assert!(work.commands.is_empty());
    assert!(work.cleanup_jobs.is_empty());
    check_replay(&board, "done", &done, &sibling).await;
}

#[tokio::test]
async fn ordinary_board_acceptance_before_edit_keeps_the_later_revision_on_replay() {
    let pool = canterlot_hub::testkit::db().await;
    let board = Board::new(pool).await;
    let (linked, sibling) = initial_task(&board).await;

    accept(&board, "done").await;
    let done = board.task(1).await;
    assert_transition(&linked, &done, "done");
    assert!(board.accepted().await);
    let edited = edit_note(&board, &done, "done").await;

    let events = board.task_events(&edited).await;
    let tail = &events[events.len() - 2..];
    assert_eq!(tail[0]["revision"], done["revision"]);
    assert_eq!(tail[0]["note"], Value::Null);
    assert_eq!(tail[1]["revision"], edited["revision"]);
    assert_eq!(tail[1]["note"], EDIT);
    check_replay(&board, "done", &edited, &sibling).await;
}

async fn request_accept_while_running(board: &Board, linked: &Value, execution: &StartedExecution) {
    accept(board, "stopping").await;
    assert_eq!(board.task(1).await, *linked);
    assert!(!board.accepted().await);
    let work = board.child_work().await;
    assert_eq!(work.commands.len(), 2);
    assert_eq!(
        work.commands[0],
        (execution.command_id, "start_execution".into())
    );
    assert_eq!(work.commands[1].1, "stop_execution");
    assert_eq!(work.cleanup_jobs.len(), 1);
    assert_eq!(work.cleanup_jobs[0].1, "pending");
}

async fn cancel_task(board: &Board, before: &Value) -> Value {
    let cancelled = board
        .call("plan.update", json!({"number": 1, "state": "cancelled"}))
        .await;
    assert_eq!(cancelled["status"], "updated");
    let current = board.task(1).await;
    assert_transition(before, &current, "cancelled");
    assert_eq!(cancelled["task"]["revision"], current["revision"]);
    current
}

#[tokio::test]
async fn ordinary_board_cancellation_before_late_acceptance_keeps_the_task_cancelled() {
    let pool = canterlot_hub::testkit::db().await;
    let board = Board::new(pool).await;
    let execution = board.start_child().await;
    let (linked, sibling) = initial_task(&board).await;
    request_accept_while_running(&board, &linked, &execution).await;

    let cancelled = cancel_task(&board, &linked).await;
    let events = board.task_events(&cancelled).await;
    board.settle_accept(&execution).await;
    assert!(
        board.accepted().await,
        "the delayed session acceptance must settle"
    );
    assert_eq!(board.task(1).await, cancelled);
    assert_eq!(board.task_events(&cancelled).await, events);
    check_replay(&board, "stopping", &cancelled, &sibling).await;
}

#[tokio::test]
async fn ordinary_board_acceptance_settles_before_manual_cancellation() {
    let pool = canterlot_hub::testkit::db().await;
    let board = Board::new(pool).await;
    let execution = board.start_child().await;
    let (linked, sibling) = initial_task(&board).await;
    request_accept_while_running(&board, &linked, &execution).await;

    board.settle_accept(&execution).await;
    let done = board.task(1).await;
    assert_transition(&linked, &done, "done");
    assert!(board.accepted().await);
    let cancelled = cancel_task(&board, &done).await;
    assert!(board.accepted().await);
    let events = board.task_events(&cancelled).await;
    let tail = &events[events.len() - 2..];
    assert_eq!(tail[0]["state"], "done");
    assert_eq!(tail[1]["state"], "cancelled");
    check_replay(&board, "stopping", &cancelled, &sibling).await;
}

#[tokio::test]
async fn ordinary_board_archive_preserves_history_when_a_title_is_reused() {
    let pool = canterlot_hub::testkit::db().await;
    let board = Board::new(pool).await;
    let (linked, sibling) = initial_task(&board).await;
    let cancelled = cancel_task(&board, &linked).await;
    assert_eq!(cancelled["archived"], false);
    let archive = board.call("plan.archive", json!({"numbers": [1]})).await;
    assert_eq!(archive["archived"], json!([1]));
    let history = board.task(1).await;
    assert_eq!(history["archived"], true);
    for field in ["id", "number", "title", "state", "revision", "executor_id"] {
        assert_eq!(history[field], cancelled[field], "archive changed {field}");
    }

    let replacement = board.add(TITLE).await;
    assert_eq!(replacement["number"], 3);
    assert_ne!(replacement["id"], history["id"]);
    let replacement = board.task(3).await;
    assert_eq!(replacement["executor_id"], Value::Null);
    assert_eq!(replacement["attempts"], 0);
    assert_eq!(replacement["archived"], false);

    accept(&board, "done").await;
    assert!(board.accepted().await);
    assert_eq!(board.task(1).await, history);
    assert_eq!(board.task(3).await, replacement);
    let repeat_archive = board.call("plan.archive", json!({"numbers": [1]})).await;
    assert_eq!(repeat_archive["archived"], json!([]));
    let active = board.call("plan.list", json!({})).await;
    assert_eq!(active["tasks"], json!([sibling, replacement]));
    check_replay(&board, "done", &history, &sibling).await;
    assert_eq!(board.task(3).await, replacement);
}
