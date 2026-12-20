//! Контрольные сценарии штатной очереди запусков и обычной доски.

#[path = "o2_assignment_groups/fixture.rs"]
mod fixture;

use canterlot_hub::{
    inplace_jobs::facts,
    model::ExecutionState,
    outbox::CommandRow,
    scheduler::{ClaimedJob, JobKind},
    testkit,
};
use canterlot_proto::worker::v1::{JobFinished, JobOutcome, JobStarted, command};
use chrono::{DateTime, Utc};
use fixture::{ALTERNATE, Fixture, PRIMARY, id, routed};
use serde_json::{Value, json};
use tokio::sync::Barrier;
use uuid::Uuid;

async fn start_frame(f: &mut Fixture, row: &CommandRow, child: Uuid, model: &str) -> Uuid {
    assert_eq!(row.conversation_id, Some(child));
    let frame = f.take_command(row).await;
    let Some(command::Kind::StartExecution(start)) = frame.kind else {
        panic!("{frame:?}")
    };
    assert_eq!(start.conversation_id, child.to_string());
    assert_eq!(start.model, model);
    let execution = row.execution_id.unwrap();
    assert_eq!(f.execution_state(execution).await, "created");
    execution
}

async fn report_running(f: &Fixture, execution: Uuid) {
    f.report_execution(execution, ExecutionState::Starting, None)
        .await;
    f.report_execution(execution, ExecutionState::Running, None)
        .await;
}

#[tokio::test]
async fn legacy_pair_limit_serializes_contenders_and_fifo_wakeups_with_replay() {
    let pool = testkit::db().await;
    let mut f = Fixture::new(pool, 10).await;
    f.plan(4).await;
    f.set_routes(&[("work", PRIMARY), ("independent", ALTERNATE)])
        .await;
    let control = f
        .parent_call("sessions.spawn", routed("independent", 4))
        .await;
    assert_eq!(control["status"], "started", "{control}");
    let independent = id(&control, "session_id");
    f.assert_task(4, "in_progress", Some(independent)).await;
    let starts = f.commands("start_execution").await;
    assert_eq!(starts.len(), 1);
    let independent_exec = start_frame(&mut f, &starts[0], independent, ALTERNATE).await;
    report_running(&f, independent_exec).await;

    let barrier = Barrier::new(2);
    let first = f.caller();
    let second = f.caller();
    let submit = |caller, number| {
        let f = &f;
        let barrier = &barrier;
        async move {
            barrier.wait().await;
            f.call(&caller, "sessions.spawn", routed("work", number))
                .await
        }
    };
    let (a, b) = tokio::join!(submit(first, 1), submit(second, 2));
    let ((winner_task, winner), (waiter_task, waiter, waiting_caller)) =
        match (a["status"].as_str(), b["status"].as_str()) {
            (Some("started"), Some("queued")) => ((1, a), (2, b, second)),
            (Some("queued"), Some("started")) => ((2, b), (1, a, first)),
            _ => panic!("expected one start and one queue admission, got {a} and {b}"),
        };
    let winner = id(&winner, "session_id");
    let head = id(&waiter, "queue_id");
    assert_eq!(waiter["reason"], "concurrency");
    assert_eq!(waiter["position"], 1);
    f.assert_task(winner_task, "in_progress", Some(winner))
        .await;
    f.assert_task(waiter_task as i32, "waiting", None).await;

    let tail_answer = f.parent_call("sessions.spawn", routed("work", 3)).await;
    assert_eq!(tail_answer["status"], "queued");
    assert_eq!(tail_answer["position"], 2);
    let tail = id(&tail_answer, "queue_id");
    assert_ne!(head, tail);
    let replay = f
        .call(
            &waiting_caller,
            "sessions.spawn",
            routed("work", waiter_task),
        )
        .await;
    assert_eq!(replay["queue_id"], json!(head));
    assert_eq!(replay["position"], 1);
    assert_eq!(f.queue_events(head).await, ["queued"]);

    let starts = f.commands("start_execution").await;
    assert_eq!(starts.len(), 2);
    let winner_row = starts
        .iter()
        .find(|row| row.conversation_id == Some(winner))
        .unwrap();
    let winner_exec = start_frame(&mut f, winner_row, winner, PRIMARY).await;
    report_running(&f, winner_exec).await;
    f.report_execution(winner_exec, ExecutionState::Stopping, None)
        .await;
    f.report_execution(winner_exec, ExecutionState::Stopped, Some("normal_exit"))
        .await;

    let now = f.due(&[head, tail]).await;
    let (a, b) = tokio::join!(f.dequeue(tail, now), f.dequeue(head, now));
    assert_eq!(
        [a["started"].as_bool(), b["started"].as_bool()]
            .into_iter()
            .filter(|started| *started == Some(true))
            .count(),
        1,
        "{a} / {b}"
    );
    let row = f.queue(head).await;
    assert_eq!(row.state, "started");
    let next = row.child_id.expect("the first accepted waiter wins");
    assert_eq!(f.queue(tail).await.child_id, None);
    assert_eq!(f.queue(tail).await.state, "queued");
    f.assert_task(waiter_task as i32, "in_progress", Some(next))
        .await;
    f.assert_task(3, "waiting", None).await;
    assert_eq!(f.queue_events(head).await, ["queued", "started"]);
    let replay = f
        .call(
            &waiting_caller,
            "sessions.spawn",
            routed("work", waiter_task),
        )
        .await;
    assert_eq!(replay["status"], "started");
    assert_eq!(replay["session_id"], json!(next));

    let starts = f.commands("start_execution").await;
    assert_eq!(starts.len(), 3);
    let next_row = starts
        .iter()
        .find(|row| row.conversation_id == Some(next))
        .unwrap();
    let next_exec = start_frame(&mut f, next_row, next, PRIMARY).await;
    assert_ne!(winner_exec, next_exec);
    assert_eq!(f.execution_state(independent_exec).await, "running");
    let notes = f.queue_notes().await;
    assert_eq!(notes.len(), 1, "{notes:?}");
    assert_eq!(notes[0]["state"], "started");
    assert_eq!(notes[0]["child_id"], json!(next));
    println!(
        "pair contention: 1 start and 1 queued, FIFO wakeups: 1 start and 1 remains queued, replay: same queue and execution, 1 start note"
    );
}

#[tokio::test]
async fn accepted_legacy_queue_rechecks_routes_and_uses_current_candidate() {
    let pool = testkit::db().await;
    let mut f = Fixture::new(pool, 10).await;
    f.plan(3).await;
    let original = [("retired", PRIMARY), ("retained", PRIMARY)];
    f.set_routes(&original).await;
    let admitted = f.parent_call("sessions.spawn", routed("retained", 1)).await;
    assert_eq!(admitted["status"], "started");
    let active = id(&admitted, "session_id");
    let starts = f.commands("start_execution").await;
    assert_eq!(starts.len(), 1);
    let active_exec = start_frame(&mut f, &starts[0], active, PRIMARY).await;
    report_running(&f, active_exec).await;

    let retired_caller = f.caller();
    let request = routed("retired", 2);
    let retired = f
        .call(&retired_caller, "sessions.spawn", request.clone())
        .await;
    let retained = f.parent_call("sessions.spawn", routed("retained", 3)).await;
    for answer in [&retired, &retained] {
        assert_eq!(answer["status"], "queued", "{answer}");
        assert_eq!(answer["reason"], "concurrency");
    }
    let retired = id(&retired, "queue_id");
    let retained = id(&retained, "queue_id");
    assert_eq!(f.commands("start_execution").await.len(), 1);
    f.assert_task(2, "waiting", None).await;
    f.assert_task(3, "waiting", None).await;

    f.set_routes(&[("retained", ALTERNATE)]).await;
    let now = f.due(&[retired, retained]).await;
    assert_eq!(f.dequeue(retained, now).await["started"], true);
    let row = f.queue(retired).await;
    assert_eq!(row.state, "failed");
    assert_eq!(row.child_id, None);
    assert_eq!(row.result.unwrap()["code"], "task_type_unknown");
    assert_eq!(f.queue_events(retired).await, ["queued", "failed"]);
    f.assert_task(2, "waiting", None).await;
    let retained_row = f.queue(retained).await;
    assert_eq!(retained_row.state, "started");
    let child = retained_row.child_id.unwrap();
    f.assert_task(3, "in_progress", Some(child)).await;
    f.assert_task(1, "in_progress", Some(active)).await;
    assert_eq!(f.execution_state(active_exec).await, "running");

    let starts = f.commands("start_execution").await;
    assert_eq!(starts.len(), 2);
    let child_row = starts
        .iter()
        .find(|row| row.conversation_id == Some(child))
        .unwrap();
    assert_ne!(
        start_frame(&mut f, child_row, child, ALTERNATE).await,
        active_exec
    );
    f.set_routes(&original).await;
    assert_eq!(f.dequeue(retired, now).await["started"], false);
    let replay = f.call(&retired_caller, "sessions.spawn", request).await;
    assert_eq!(replay["queue_id"], json!(retired));
    assert_eq!(replay["status"], "failed");
    assert_eq!(f.commands("start_execution").await.len(), 2);
    let notes = f.queue_notes().await;
    assert_eq!(notes.len(), 2, "{notes:?}");
    assert!(
        notes
            .iter()
            .any(|note| note["state"] == "failed" && note["detail"] == "task_type_unknown")
    );
    assert!(
        notes
            .iter()
            .any(|note| note["state"] == "started" && note["child_id"] == json!(child))
    );
    println!(
        "routing change: removed route failed with task_type_unknown, retained route sent the alternate model, old execution stayed running, 2 outcome notes"
    );
}

#[tokio::test]
async fn withdrawing_a_rate_limited_spawn_and_stopping_an_execution_have_separate_effects() {
    let pool = testkit::db().await;
    let mut f = Fixture::new(pool, 1).await;
    f.plan(3).await;
    let spawn = |number| json!({"harness":"opencode","model":PRIMARY,"brief":"Synthetic", "plan_task":number});
    let admitted = f.parent_call("sessions.spawn", spawn(1)).await;
    assert_eq!(admitted["status"], "started", "{admitted}");
    let active = id(&admitted, "session_id");
    let starts = f.commands("start_execution").await;
    assert_eq!(starts.len(), 1);
    let execution = start_frame(&mut f, &starts[0], active, PRIMARY).await;
    report_running(&f, execution).await;
    let caller = f.caller();
    let withdraw = f.call(&caller, "sessions.spawn", spawn(2)).await;
    let keep = f.parent_call("sessions.spawn", spawn(3)).await;
    for answer in [&withdraw, &keep] {
        assert_eq!(answer["status"], "queued", "{answer}");
        assert_eq!(answer["reason"], "rate");
    }
    let withdrawn = id(&withdraw, "queue_id");
    let keep = id(&keep, "queue_id");
    let cancel = f
        .parent_call("spawn_queue.cancel", json!({"queue_id":withdrawn}))
        .await;
    assert_eq!(cancel["status"], "cancelled");
    assert_eq!(f.queue(withdrawn).await.child_id, None);
    assert_eq!(
        f.call(&caller, "sessions.spawn", spawn(2)).await["status"],
        "cancelled"
    );
    assert_eq!(f.queue_events(withdrawn).await, ["queued", "cancelled"]);
    assert_eq!(f.queue(keep).await.state, "queued");
    assert_eq!(f.commands("start_execution").await.len(), 1);
    assert!(f.commands("stop_execution").await.is_empty());
    assert_eq!(f.execution_state(execution).await, "running");

    let stop = f
        .parent_call("sessions.stop", json!({"session_id":active}))
        .await;
    assert_eq!(stop["status"], "stopping", "{stop}");
    let stops = f.commands("stop_execution").await;
    assert_eq!(stops.len(), 1);
    assert_eq!(stops[0].id, id(&stop, "command_id"));
    assert_eq!(stops[0].execution_id, Some(execution));
    assert_eq!(f.queue(keep).await.state, "queued");
    let frame = f.take_command(&stops[0]).await;
    assert!(matches!(frame.kind, Some(command::Kind::StopExecution(_))));
    assert_eq!(
        f.execution_state(execution).await,
        "running",
        "transport handoff is not a stop fact"
    );
    f.report_execution(execution, ExecutionState::Stopping, None)
        .await;
    f.report_execution(execution, ExecutionState::Stopped, Some("user_stop"))
        .await;
    assert_eq!(f.execution_state(execution).await, "stopped");
    f.assert_task(2, "waiting", None).await;

    // Освобождаем окно частоты независимо от подтверждённой остановки.
    sqlx::query("update conversations set created_at=now()-interval '61 minutes' where id=$1")
        .bind(active)
        .execute(&f.pool)
        .await
        .unwrap();
    let now = f.due(&[keep]).await;
    assert_eq!(f.dequeue(keep, now).await["started"], true);
    let next = f.queue(keep).await.child_id.unwrap();
    f.assert_task(3, "in_progress", Some(next)).await;
    let starts = f.commands("start_execution").await;
    assert_eq!(starts.len(), 2);
    let row = starts
        .iter()
        .find(|row| row.conversation_id == Some(next))
        .unwrap();
    assert_ne!(start_frame(&mut f, row, next, PRIMARY).await, execution);
    assert_eq!(f.queue(withdrawn).await.state, "cancelled");
    assert_eq!(f.queue_events(withdrawn).await, ["queued", "cancelled"]);
    let notes = f.queue_notes().await;
    assert_eq!(notes.len(), 1, "{notes:?}");
    assert_eq!(notes[0]["child_id"], json!(next));
    println!(
        "withdrawal: 0 stop commands and 0 new starts, explicit stop: 1 targeted command, later wake: 1 unrelated start and 1 note"
    );
}

#[tokio::test]
async fn successful_job_status_can_coexist_with_a_pending_result_message() {
    let pool = testkit::db().await;
    let mut f = Fixture::new(pool, 10).await;
    f.plan(1).await;
    let args = json!({"harness":"opencode","model":PRIMARY,"brief":"Synthetic","plan_task":1});
    let answer = f.parent_call("sessions.spawn", args).await;
    assert_eq!(answer["status"], "started");
    let child = id(&answer, "session_id");
    let starts = f.commands("start_execution").await;
    assert_eq!(starts.len(), 1);
    let execution_id = start_frame(&mut f, &starts[0], child, PRIMARY).await;
    report_running(&f, execution_id).await;
    let caller = canterlot_hub::session_tools::Caller {
        conversation_id: child,
        execution_id,
        ..f.caller()
    };
    let answer = f.call(&caller, "job.run", f.job_args()).await;
    assert_eq!(answer["state"], "dispatched", "{answer}");
    let job = id(&answer, "job_id");
    let cmd: CommandRow = sqlx::query_as(
        "select * from commands where machine_id=$1 and kind='start_inplace_job' and payload->>'job_id'=$2",
    )
    .bind(caller.machine_id).bind(job.to_string()).fetch_one(&f.pool).await.unwrap();
    let frame = f.take_command(&cmd).await;
    let Some(command::Kind::StartInPlaceJob(start)) = frame.kind else {
        panic!("{frame:?}")
    };
    assert_eq!(start.job_id, job.to_string());
    assert_eq!(start.attempt, 1);
    let mut tx = f.pool.begin().await.unwrap();
    facts::apply_started(
        &mut tx,
        caller.machine_id,
        &JobStarted {
            job_id: job.to_string(),
            attempt: 1,
            pid: 123,
            ..Default::default()
        },
        Uuid::now_v7(),
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();
    assert_eq!(
        f.call(&caller, "job.status", json!({"job_id":job})).await["state"],
        "running"
    );

    let result_inputs = || async {
        sqlx::query_scalar::<_, String>(
            "select state from inputs where conversation_id=$1 and origin->'event'->>'kind'='job_result'
             and origin->'event'->'details'->>'job_id'=$2",
        )
        .bind(child).bind(job.to_string()).fetch_all(&f.pool).await.unwrap()
    };
    let mut tx = f.pool.begin().await.unwrap();
    facts::apply_finished(
        &mut tx,
        caller.machine_id,
        &JobFinished {
            job_id: job.to_string(),
            attempt: 1,
            outcome: JobOutcome::Succeeded as i32,
            exit_code: Some(0),
            ..Default::default()
        },
        Uuid::now_v7(),
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();

    let status = f.call(&caller, "job.status", json!({"job_id":job})).await;
    assert_eq!(status["state"], "succeeded", "{status}");
    assert_eq!(status["exit_code"], 0);
    let pending: Vec<(Uuid, DateTime<Utc>, Value)> = sqlx::query_as(
        "select id,run_at,payload from scheduled_jobs where state='pending' and conversation_id=$1
         and payload->>'action'='job_result' and payload->>'job_id'=$2",
    )
    .bind(child)
    .bind(job.to_string())
    .fetch_all(&f.pool)
    .await
    .unwrap();
    let [(job_id, due, payload)] = pending.as_slice() else {
        panic!("expected one pending delivery: {pending:?}")
    };
    assert!(result_inputs().await.is_empty());
    f.assert_task(1, "in_progress", Some(child)).await;
    let scheduled = ClaimedJob {
        id: *job_id,
        kind: JobKind::SessionTask,
        owner_id: caller.owner_id,
        conversation_id: Some(child),
        run_at: *due,
        payload: payload.clone(),
        attempts: 0,
    };
    f.run_job(scheduled.clone(), *due).await;
    f.run_job(scheduled, *due).await;
    assert_eq!(result_inputs().await, ["queued"]);
    assert_eq!(f.execution_state(execution_id).await, "running");
    f.assert_task(1, "in_progress", Some(child)).await;
    println!(
        "terminal succeeded (exit 0) alongside 1 pending result job and 0 result inputs, delivery and replay leave 1 queued input and the original execution"
    );
}
