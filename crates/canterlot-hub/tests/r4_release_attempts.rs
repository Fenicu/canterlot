//! Наблюдаемые границы выдачи и приёма на обычной доске.

#[path = "r4_release_attempts/fixture.rs"]
mod fixture;

use std::{future::Future, pin::Pin};

use axum::http::Method;
use canterlot_hub::{session_tools::Caller, testkit};
use canterlot_proto::worker::v1::command;
use chrono::{DateTime, Utc};
use fixture::{Delegate, Fixture, id};
use serde_json::{Value, json};
use uuid::Uuid;

// Создаёт будущее фазы в отдельном кадре, чтобы его временное значение не
// оставалось в кадре опроса теста.
#[inline(never)]
fn boxed_phase<F, Fut>(make: F) -> Pin<Box<Fut>>
where
    F: FnOnce() -> Fut,
    Fut: Future,
{
    Box::pin(make())
}

fn assignment(task: &Value, task_id: Uuid, number: i32, attempts: i32, executor: Option<Uuid>) {
    assert_eq!(task["id"], json!(task_id));
    assert_eq!(task["number"], number);
    assert_eq!(task["attempts"], attempts);
    assert_eq!(task["executor_id"], json!(executor));
}

async fn live_turn(f: &mut Fixture, number: i32, brief: &str) -> (Delegate, fixture::Turn) {
    let child = f.spawn(number, brief).await;
    let mut delegate = f.prepared(child).await;
    f.running(&mut delegate).await;
    let turn = f.deliver(&delegate).await;
    f.receipts(&mut delegate, &turn).await;
    (delegate, turn)
}

async fn acknowledge_stop(f: &Fixture, delegate: &mut Delegate, outcome: &str) {
    let facts = [
        delegate.status("stopping", ""),
        delegate.status("stopped", outcome),
    ];
    f.record(delegate, facts).await;
    assert_eq!(f.execution_state(delegate).await, "stopped");
}

async fn complete_accept(f: &mut Fixture, delegate: &mut Delegate) {
    let jobs = f.cleanup(delegate.conversation).await;
    let [(_, state, due)] = jobs.as_slice() else {
        panic!("one cleanup job is expected: {jobs:?}");
    };
    assert_eq!(state, "pending");
    let commands = f.command_ids(delegate.conversation, "stop_execution").await;
    let [stop] = commands.as_slice() else {
        panic!("one stop command is expected: {commands:?}");
    };
    let frame = f.hand_off(*stop).await;
    assert_eq!(frame.execution_id, delegate.execution.to_string());
    assert!(matches!(frame.kind, Some(command::Kind::StopExecution(_))));
    acknowledge_stop(f, delegate, "user_stop").await;
    assert_eq!(f.marks(delegate.conversation).await, (false, false));
    let now = (*due).max(f.clock().await);
    f.tick(now).await;
    assert_eq!(f.marks(delegate.conversation).await, (true, true));
    let settled = f.cleanup(delegate.conversation).await;
    assert_eq!(settled.len(), 1);
    assert_eq!(settled[0].0, jobs[0].0);
    assert_eq!(settled[0].1, "fired");
    assert_eq!(
        f.command_ids(delegate.conversation, "stop_execution").await,
        commands
    );
    assert!(
        f.command_ids(delegate.conversation, "remove_worktree")
            .await
            .is_empty()
    );
}

async fn create_scenario_fixture() -> Fixture {
    let pool = testkit::db().await;
    Fixture::new(pool, true).await
}

async fn seed_scenario_tasks(f: &Fixture) -> Uuid {
    f.add("Проверить образец").await;
    id(&f.add("Проверить формат").await, "id")
}

async fn start_control_turn(f: &mut Fixture) -> (Delegate, fixture::Turn) {
    live_turn(f, 1, "Control brief").await
}

async fn refresh_and_check_activity(f: &Fixture, control: &Delegate) {
    f.refresh_at(control, f.clock().await).await;
    let activity: String = sqlx::query_scalar(
        "select activity_state from conversation_derived where conversation_id=$1",
    )
    .bind(control.conversation)
    .fetch_one(&f.pool)
    .await
    .unwrap();
    assert_eq!(activity, "working", "the control turn must occupy the pair");
}

async fn assert_control_task_and_input(f: &Fixture, control: &Delegate) {
    assert_eq!(f.task(1).await["state"], "in_progress");
    assert_eq!(f.input_state(control).await, "accepted");
}

async fn read_waiting_task(f: &Fixture, task_id: Uuid) -> Value {
    let waiting = f.task(2).await;
    assignment(&waiting, task_id, 2, 0, None);
    assert_eq!(waiting["state"], "waiting");
    waiting
}

async fn submit_queued_spawn(f: &Fixture) -> (Caller, Value, Uuid) {
    let caller = f.caller();
    let args = Fixture::spawn_args(2, "Queued brief");
    let submit = || f.call_from(&caller, "sessions.spawn", args.clone());
    let reply = submit().await.unwrap();
    assert_eq!(reply["status"], "queued", "{reply}");
    assert_eq!(reply["reason"], "concurrency");
    assert_eq!(reply["position"], 1);
    let queue_id = id(&reply, "queue_id");
    assert_eq!(submit().await.unwrap()["queue_id"], json!(queue_id));
    (caller, args, queue_id)
}

async fn read_queued_request(
    f: &Fixture,
    task_id: Uuid,
    caller: &Caller,
    queue_id: Uuid,
) -> DateTime<Utc> {
    let queued = f.queue(queue_id).await;
    assert_eq!(queued.call_id, caller.call_id);
    assert_eq!(queued.spec["args"]["plan_task_id"], json!(task_id));
    assert_eq!(queued.state, "queued");
    assert_eq!(queued.child_id, None);
    queued.not_before
}

async fn assert_waiting_task_unchanged(f: &Fixture, waiting: Value) {
    assert_eq!(f.task(2).await, waiting);
}

async fn assert_queue_waits_without_board_edits(f: &Fixture, task_id: Uuid, queue_id: Uuid) {
    assert_eq!(f.edits(task_id).await.len(), 1);
    assert_eq!(f.queue_events(queue_id).await, ["queued"]);
}

async fn assert_only_control_started(f: &Fixture, control: &Delegate) {
    assert_eq!(
        f.starts().await,
        [(control.start, control.conversation, control.execution)]
    );
}

async fn report_and_settle_control(
    f: &Fixture,
    control: &mut Delegate,
    control_turn: &fixture::Turn,
) -> Uuid {
    let control_report = f.report(control, control_turn, "Control result").await;
    f.settle(control).await;
    control_report
}

async fn assert_control_in_review(f: &Fixture, control: &Delegate, control_report: Uuid) {
    let ready = f.task(1).await;
    assert_eq!(ready["state"], "in_review");
    assert_eq!(ready["report_block_id"], json!(control_report));
    assert_eq!(f.marks(control.conversation).await, (false, false));
}

async fn stop_control_delegate(f: &Fixture, control: &mut Delegate) {
    acknowledge_stop(f, control, "normal_exit").await;
}

async fn compute_queue_tick(
    f: &Fixture,
    task_id: Uuid,
    queue_id: Uuid,
    not_before: DateTime<Utc>,
) -> DateTime<Utc> {
    let now = not_before.max(f.clock().await);
    println!(
        "request {queue_id} queued for task {task_id}; control turn completed and executor stopped"
    );
    now
}

async fn tick_at(f: &Fixture, at: DateTime<Utc>) {
    f.tick(at).await;
}

async fn confirm_queue_issued_child(f: &Fixture, queue_id: Uuid, control: &Delegate) -> Uuid {
    let issued = f.queue(queue_id).await;
    assert_eq!(issued.state, "started", "{:?}", issued.result);
    let child = issued.child_id.expect("issued request owns a child");
    assert_ne!(child, control.conversation);
    child
}

async fn replay_spawn_request(
    f: &Fixture,
    queue_id: Uuid,
    caller: &Caller,
    args: Value,
    child: Uuid,
) {
    let replay = f.call_from(caller, "sessions.spawn", args).await.unwrap();
    assert_eq!(replay["status"], "started");
    assert_eq!(replay["session_id"], json!(child));
    assert_eq!(f.queue_events(queue_id).await, ["queued", "started"]);
}

async fn prepare_issued_delegate(f: &Fixture, child: Uuid, control: &Delegate) -> Delegate {
    let delegate = f.prepared(child).await;
    assert_eq!(f.starts().await.len(), 2);
    assert_ne!(control.execution, delegate.execution);
    assert_ne!(control.input_command, delegate.input_command);
    delegate
}

async fn assert_issued_delegate_task_and_input(
    f: &Fixture,
    task_id: Uuid,
    child: Uuid,
    delegate: &Delegate,
) -> Value {
    let linked = f.task(2).await;
    assignment(&linked, task_id, 2, 1, Some(child));
    assert_eq!(linked["state"], "in_progress");
    assert_eq!(linked["report_block_id"], Value::Null);
    assert_eq!(f.input_state(delegate).await, "queued");
    linked
}

async fn start_issued_delegate(f: &mut Fixture, delegate: &mut Delegate) {
    f.running(delegate).await;
}

async fn deliver_issued_brief(f: &mut Fixture, delegate: &Delegate) -> fixture::Turn {
    f.deliver(delegate).await
}

async fn accept_issued_receipts(f: &Fixture, delegate: &mut Delegate, turn: &fixture::Turn) {
    f.receipts(delegate, turn).await;
}

async fn assert_delivered_task_unchanged(f: &Fixture, linked: Value) {
    assert_eq!(f.task(2).await, linked);
}

async fn assert_delivery_edits_and_command(
    f: &Fixture,
    task_id: Uuid,
    child: Uuid,
    turn: &fixture::Turn,
) {
    assert_eq!(f.edits(task_id).await.len(), 2);
    assert_eq!(f.command_ids(child, "deliver_input").await, [turn.command]);
}

async fn report_issued_turn(f: &Fixture, delegate: &mut Delegate, turn: &fixture::Turn) -> Uuid {
    f.report(delegate, turn, "Queued result").await
}

async fn settle_issued_turn(f: &Fixture, delegate: &Delegate) -> DateTime<Utc> {
    f.settle(delegate).await
}

async fn assert_issued_turn_in_review(
    f: &Fixture,
    task_id: Uuid,
    child: Uuid,
    report: Uuid,
    control_report: Uuid,
) -> Value {
    let reviewed = f.task(2).await;
    assignment(&reviewed, task_id, 2, 1, Some(child));
    assert_eq!(reviewed["state"], "in_review");
    assert_eq!(reviewed["report_block_id"], json!(report));
    assert_ne!(report, control_report);
    assert_eq!(f.marks(child).await, (false, false));
    reviewed
}

async fn refresh_issued_review(f: &Fixture, delegate: &Delegate, quiet_at: DateTime<Utc>) {
    f.refresh_at(delegate, quiet_at).await;
}

async fn assert_issued_review_unchanged(f: &Fixture, task_id: Uuid, reviewed: Value) {
    assert_eq!(f.task(2).await, reviewed);
    assert_eq!(f.edits(task_id).await.len(), 3);
}

async fn assert_queue_did_not_repeat_issue(f: &Fixture, queue_id: Uuid) {
    assert_eq!(f.queue_events(queue_id).await, ["queued", "started"]);
    assert_eq!(f.starts().await.len(), 2);
}

#[tokio::test]
async fn ordinary_queued_intent_spawn_dispatch_receipt_and_review_are_distinct() {
    let mut f = boxed_phase(|| create_scenario_fixture()).await;
    let task_id = boxed_phase(|| seed_scenario_tasks(&f)).await;
    let (mut control, control_turn) = boxed_phase(|| start_control_turn(&mut f)).await;
    boxed_phase(|| refresh_and_check_activity(&f, &control)).await;
    boxed_phase(|| assert_control_task_and_input(&f, &control)).await;
    let waiting = boxed_phase(|| read_waiting_task(&f, task_id)).await;
    let (caller, args, queue_id) = boxed_phase(|| submit_queued_spawn(&f)).await;
    let not_before = boxed_phase(|| read_queued_request(&f, task_id, &caller, queue_id)).await;
    boxed_phase(|| assert_waiting_task_unchanged(&f, waiting)).await;
    boxed_phase(|| assert_queue_waits_without_board_edits(&f, task_id, queue_id)).await;
    boxed_phase(|| assert_only_control_started(&f, &control)).await;

    let control_report =
        boxed_phase(|| report_and_settle_control(&f, &mut control, &control_turn)).await;
    boxed_phase(|| assert_control_in_review(&f, &control, control_report)).await;
    boxed_phase(|| stop_control_delegate(&f, &mut control)).await;
    let now = boxed_phase(|| compute_queue_tick(&f, task_id, queue_id, not_before)).await;
    boxed_phase(|| tick_at(&f, now)).await;

    let child = boxed_phase(|| confirm_queue_issued_child(&f, queue_id, &control)).await;
    boxed_phase(|| replay_spawn_request(&f, queue_id, &caller, args, child)).await;
    let mut delegate = boxed_phase(|| prepare_issued_delegate(&f, child, &control)).await;
    let linked =
        boxed_phase(|| assert_issued_delegate_task_and_input(&f, task_id, child, &delegate)).await;

    boxed_phase(|| start_issued_delegate(&mut f, &mut delegate)).await;
    let turn = boxed_phase(|| deliver_issued_brief(&mut f, &delegate)).await;
    boxed_phase(|| accept_issued_receipts(&f, &mut delegate, &turn)).await;
    boxed_phase(|| assert_delivered_task_unchanged(&f, linked)).await;
    boxed_phase(|| assert_delivery_edits_and_command(&f, task_id, child, &turn)).await;

    let report = boxed_phase(|| report_issued_turn(&f, &mut delegate, &turn)).await;
    let quiet_at = boxed_phase(|| settle_issued_turn(&f, &delegate)).await;
    let reviewed =
        boxed_phase(|| assert_issued_turn_in_review(&f, task_id, child, report, control_report))
            .await;
    boxed_phase(|| refresh_issued_review(&f, &delegate, quiet_at)).await;
    boxed_phase(|| tick_at(&f, now)).await;
    boxed_phase(|| assert_issued_review_unchanged(&f, task_id, reviewed)).await;
    boxed_phase(|| assert_queue_did_not_repeat_issue(&f, queue_id)).await;
    println!(
        "task {task_id}, queue {queue_id}, delegate {child}, start {}, execution {}, input {}, dispatch {} attempt {}, report {report}; 1 queue transition to started, 1 input delivery, 1 review",
        delegate.start, delegate.execution, delegate.input, turn.command, turn.attempt
    );
}

#[tokio::test]
async fn ordinary_blocked_task_closes_only_when_its_current_delegate_is_accepted() {
    let pool = testkit::db().await;
    let mut f = Fixture::new(pool, false).await;
    let task_id = id(&f.add("Проверить ответ").await, "id");
    let (mut delegate, turn) = live_turn(&mut f, 1, "Blocked result brief").await;
    f.call(
        "plan.update",
        json!({"number": 1, "blocker": "Needs a decision"}),
    )
    .await;
    let blocked = f.task(1).await;
    assert_eq!(blocked["state"], "blocked");
    let report = f
        .report(&mut delegate, &turn, "Reported while blocked")
        .await;
    f.settle(&delegate).await;
    let submitted = f.task(1).await;
    assert_eq!(submitted["state"], "blocked");
    assert_eq!(submitted["blocker"], "Needs a decision");
    assert_eq!(submitted["revision"], blocked["revision"]);
    assert_eq!(submitted["report_block_id"], json!(report));

    let key = "accept-blocked-delegate";
    assert_eq!(
        f.accept(delegate.conversation, key).await,
        json!({"state": "stopping"})
    );
    assert_eq!(
        f.accept(delegate.conversation, key).await,
        json!({"state": "stopping"})
    );
    assert_eq!(f.marks(delegate.conversation).await, (false, false));
    assert_eq!(f.task(1).await, submitted);
    assert_eq!(f.edits(task_id).await.len(), 3);

    complete_accept(&mut f, &mut delegate).await;
    let done = f.task(1).await;
    assignment(&done, task_id, 1, 1, Some(delegate.conversation));
    assert_eq!(done["state"], "done");
    assert_eq!(done["blocker"], Value::Null);
    assert_eq!(done["report_block_id"], json!(report));
    assert_eq!(
        done["revision"].as_i64().unwrap(),
        blocked["revision"].as_i64().unwrap() + 1
    );
    assert_eq!(
        f.accept(delegate.conversation, key).await,
        json!({"state": "stopping"})
    );
    assert_eq!(
        f.accept(delegate.conversation, "read-accepted-delegate")
            .await,
        json!({"state": "done"})
    );
    assert_eq!(f.task(1).await, done);
    assert_eq!(f.edits(task_id).await.len(), 4);
    assert_eq!(f.cleanup(delegate.conversation).await.len(), 1);
    println!(
        "task {task_id}, delegate {}, execution {}, report {report}; 1 stop, 1 archive job, 1 board closure after acceptance",
        delegate.conversation, delegate.execution
    );
}

#[tokio::test]
async fn late_report_and_archive_of_replaced_ordinary_executor_leave_replacement_intact() {
    let pool = testkit::db().await;
    let mut f = Fixture::new(pool, false).await;
    let task_id = id(&f.add("Сверить выборку").await, "id");
    let (mut first, first_turn) = live_turn(&mut f, 1, "First brief").await;
    let findings = json!(["Observation made during the first assignment"]);
    f.call("plan.update", json!({"number": 1, "findings": findings}))
        .await;
    let initial = f.task(1).await;
    assignment(&initial, task_id, 1, 1, Some(first.conversation));
    assert_eq!(initial["report_block_id"], Value::Null);

    let (mut next, next_turn) = live_turn(&mut f, 1, "Replacement brief").await;
    let current = f.task(1).await;
    assignment(&current, task_id, 1, 2, Some(next.conversation));
    assert_eq!(current["state"], "in_progress");
    assert_eq!(current["report_block_id"], Value::Null);
    // Рабочее наблюдение принадлежит строке доски, у него нет происхождения попытки.
    assert_eq!(current["findings"], findings);
    assert_ne!(first.conversation, next.conversation);
    assert_ne!(first.execution, next.execution);
    assert_ne!(first_turn.command, next_turn.command);
    let events = f.edits(task_id).await;
    assert_eq!(events.len(), 4);

    let old_report = f.report(&mut first, &first_turn, "Late first result").await;
    f.settle(&first).await;
    assert_eq!(f.task(1).await, current);
    assert_eq!(f.edits(task_id).await, events);
    assert_eq!(f.marks(first.conversation).await, (false, false));
    assert_eq!(
        f.accept(first.conversation, "accept-first").await,
        json!({"state": "stopping"})
    );
    assert_eq!(f.task(1).await, current);
    complete_accept(&mut f, &mut first).await;
    f.assert_report(&first, &first_turn, old_report, "Late first result")
        .await;
    assert_eq!(
        f.accept(first.conversation, "accept-first").await,
        json!({"state": "stopping"})
    );
    assert_eq!(f.edits(task_id).await, events);
    assert_eq!(f.task(1).await, current);
    assert_eq!(f.marks(next.conversation).await, (false, false));
    assert_eq!(f.execution_state(&next).await, "running");
    assert!(
        f.command_ids(next.conversation, "stop_execution")
            .await
            .is_empty()
    );

    let new_report = f.report(&mut next, &next_turn, "Replacement result").await;
    f.settle(&next).await;
    let reviewed = f.task(1).await;
    assignment(&reviewed, task_id, 1, 2, Some(next.conversation));
    assert_eq!(reviewed["state"], "in_review");
    assert_eq!(reviewed["report_block_id"], json!(new_report));
    assert_ne!(new_report, old_report);
    assert_eq!(f.edits(task_id).await.len(), 5);
    println!(
        "task {task_id}, first/execution/input command/report {}/{}/{}/{old_report}, replacement {}/{}/{}/{new_report}; no board revision from first result or archive, 1 review from replacement",
        first.conversation,
        first.execution,
        first_turn.command,
        next.conversation,
        next.execution,
        next_turn.command
    );
}

#[tokio::test]
async fn ordinary_archive_and_plan_update_do_not_record_session_acceptance() {
    let pool = testkit::db().await;
    let mut f = Fixture::new(pool, false).await;
    let task_id = id(&f.add("Сверить строки").await, "id");
    let (mut delegate, turn) = live_turn(&mut f, 1, "Archive control brief").await;
    let report = f
        .report(&mut delegate, &turn, "Report before archive")
        .await;
    f.settle(&delegate).await;
    let reviewed = f.task(1).await;
    assert_eq!(reviewed["state"], "in_review");
    assert_eq!(reviewed["report_block_id"], json!(report));
    acknowledge_stop(&f, &mut delegate, "normal_exit").await;
    let path = format!("/api/v1/conversations/{}", delegate.conversation);
    let archived = f
        .http(
            Method::PATCH,
            &path,
            Some("ordinary-archive"),
            Some(json!({"archived": true})),
        )
        .await;
    assert_eq!(archived.status, 200, "{:?}", archived.body);
    assert_eq!(f.marks(delegate.conversation).await, (true, false));
    assert_eq!(f.task(1).await, reviewed);
    assert_eq!(f.edits(task_id).await.len(), 3);

    let legacy = json!({
        "number": 1,
        "title": "Сверить поля",
        "note": "Cross-checked with the sample",
        "findings": ["The sample has a header"],
        "state": "done"
    });
    let updated = f.call("plan.update", legacy.clone()).await;
    assert_eq!(updated["status"], "updated");
    let done = f.task(1).await;
    assignment(&done, task_id, 1, 1, Some(delegate.conversation));
    for field in ["title", "note", "findings", "state"] {
        assert_eq!(done[field], legacy[field]);
    }
    assert_eq!(done["report_block_id"], json!(report));
    assert_eq!(f.call("plan.update", legacy).await["status"], "unchanged");
    assert_eq!(f.task(1).await, done);
    assert_eq!(f.marks(delegate.conversation).await, (true, false));
    assert_eq!(f.edits(task_id).await.len(), 4);
    assert!(f.cleanup(delegate.conversation).await.is_empty());
    assert!(
        f.command_ids(delegate.conversation, "stop_execution")
            .await
            .is_empty()
    );
    println!(
        "task {task_id}, delegate {}, report {report}; ordinary archive, 1 mixed board edit, 0 session acceptances",
        delegate.conversation
    );
}

#[tokio::test]
async fn deleting_stopped_delegate_preserves_ordinary_task_and_assignment_count() {
    let pool = testkit::db().await;
    let mut f = Fixture::new(pool, false).await;
    let task_id = id(&f.add("Проверить метки").await, "id");
    let (mut delegate, turn) = live_turn(&mut f, 1, "Deletion control brief").await;
    let report = f
        .report(&mut delegate, &turn, "Private report for deletion")
        .await;
    f.settle(&delegate).await;
    let reviewed = f.task(1).await;
    assignment(&reviewed, task_id, 1, 1, Some(delegate.conversation));
    assert_eq!(reviewed["state"], "in_review");
    assert_eq!(reviewed["report_block_id"], json!(report));
    acknowledge_stop(&f, &mut delegate, "normal_exit").await;
    assert_eq!(f.marks(delegate.conversation).await, (false, false));

    let path = format!("/api/v1/conversations/{}", delegate.conversation);
    let trashed = f
        .http(Method::DELETE, &path, Some("trash-delegate"), None)
        .await;
    assert_eq!(trashed.status, 204, "{:?}", trashed.body);
    assert!(
        canterlot_hub::deletion::trashed(&f.pool, f.parent.owner_id, delegate.conversation)
            .await
            .unwrap()
    );
    let trash_path = format!("{path}/trash");
    let deleted = f
        .http(Method::DELETE, &trash_path, Some("purge-delegate"), None)
        .await;
    assert_eq!(deleted.status, 204, "{:?}", deleted.body);
    let preserved = f.task(1).await;
    assignment(&preserved, task_id, 1, 1, None);
    assert_eq!(preserved["state"], "in_review");
    assert_eq!(preserved["report_block_id"], Value::Null);
    assert_eq!(preserved["report_seq"], Value::Null);
    assert_eq!(
        preserved["revision"].as_i64().unwrap(),
        reviewed["revision"].as_i64().unwrap() + 1
    );
    assert!(
        canterlot_hub::deletion::tombstoned(&f.pool, f.parent.owner_id, delegate.conversation,)
            .await
            .unwrap()
    );
    let private_rows: (i64, i64) = sqlx::query_as(
        "select (select count(*) from blocks where block_id=$1),
                (select count(*) from runs where input_command_id=$2)",
    )
    .bind(report)
    .bind(turn.command)
    .fetch_one(&f.pool)
    .await
    .unwrap();
    assert_eq!(private_rows, (0, 0));
    let events = f.edits(task_id).await;
    assert_eq!(events.last().unwrap()["revision"], preserved["revision"]);
    assert!(
        events
            .iter()
            .all(|event| event["executor_id"] != json!(delegate.conversation))
    );
    assert!(f.starts().await.is_empty());
    let replay = f
        .http(Method::DELETE, &trash_path, Some("purge-delegate"), None)
        .await;
    assert_eq!(replay.status, 204, "{:?}", replay.body);
    assert_eq!(f.task(1).await, preserved);
    assert_eq!(f.edits(task_id).await, events);
    println!(
        "task {task_id}, deleted delegate {}, execution {}, private report {report}; 1 retained assignment count, 0 surviving private report/run rows, 0 replacements",
        delegate.conversation, delegate.execution
    );
}
