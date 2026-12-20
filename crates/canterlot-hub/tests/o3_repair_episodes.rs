//! Штатная история поручений, на которой можно проверить допуск к исправлению.

#[path = "o3_repair_episodes/fixture.rs"]
mod fixture;

use canterlot_hub::{model::ExecutionState, session_tools::Caller, testkit};
use fixture::{Fixture, id, spawn_args};
use serde_json::json;
use uuid::Uuid;

#[tokio::test]
async fn ordinary_assignment_keeps_identity_across_owner_restarts_and_interruption() {
    let pool = testkit::db().await;
    let mut f = Fixture::new(pool).await;
    let board = f.board;
    let added = f
        .act(
            board,
            "plan.add",
            json!({"tasks": [
                {"title": "Check parser"}, {"title": "Check index"}
            ]}),
        )
        .await;
    assert_eq!(added["numbers"], json!([1, 2]));

    let sibling = f
        .act(board, "sessions.spawn", spawn_args("sibling", 2))
        .await;
    assert_eq!(sibling["plan_task"], json!({"number": 2, "linked": true}));
    let sibling = id(&sibling, "session_id");
    let sibling_execution = f.take_start(sibling, 1, "sibling").await;
    f.stop(sibling_execution, "normal_exit").await;
    let accepted = f
        .act(board, "sessions.accept", json!({"session_id": sibling}))
        .await;
    assert_eq!(accepted["status"], "done", "{accepted}");
    let done = f.task(board, 2).await;
    assert_eq!(done.state, "done");
    assert_eq!(done.attempts, 1);
    assert_eq!(done.executor_conversation_id, Some(sibling));
    f.act(board, "sessions.accept", json!({"session_id": sibling}))
        .await;
    assert_eq!(f.task(board, 2).await, done);
    assert_eq!(f.child_starts().await.len(), 1);
    println!("Sibling accepted once; accept replay preserved the task revision and one start");

    let discovered = f
        .act(board, "sessions.spawn", spawn_args("repair", 1))
        .await;
    assert_eq!(
        discovered["plan_task"],
        json!({"number": 1, "linked": true})
    );
    let child = id(&discovered, "session_id");
    let discovery = f.take_start(child, 1, "repair").await;
    f.stop(discovery, "normal_exit").await;
    let linked = f.task(board, 1).await;
    assert_eq!(linked.executor_conversation_id, Some(child));
    assert_eq!(linked.attempts, 1);
    let observations = [
        "PARSE-A discovery: empty records are rejected at fixture revision A",
        "PARSE-A check at revision B: empty records are still rejected",
        "PARSE-A check at revision C: fixture host rebooted before the check completed",
        "PARSE-A check at revision D: empty records are still rejected",
    ];
    let mut findings = Vec::new();
    let mut ids = vec![discovery];
    for (index, observation) in observations.into_iter().enumerate() {
        let generation = (index + 1) as i64;
        if index != 0 {
            let key = format!("ordinary-resume-{generation}");
            let start = f.resume(child, &key).await;
            let replay = f.resume(child, &key).await;
            assert_eq!(start.generation, generation);
            assert_eq!(replay.generation, generation);
            assert_eq!(replay.execution_id, start.execution_id);
            assert_eq!(replay.command_id, start.command_id);
            assert!(!ids.contains(&start.execution_id));
            let started = f.take_start(child, generation, "repair").await;
            assert_eq!(started, start.execution_id);
            ids.push(started);
            if generation == 3 {
                f.report(started, ExecutionState::Stopped, Some("machine_rebooted"))
                    .await;
            } else {
                f.stop(started, "normal_exit").await;
            }
        }

        // Заметка распорядителя и завершение процесса дают историю, но не решение по проблеме.
        let prior = f.task(board, 1).await;
        findings.push(observation);
        let args = json!({"number": 1, "findings": findings});
        let edit = f.act(board, "plan.update", args.clone()).await;
        assert_eq!(edit["status"], "updated");
        let replay = f.act(board, "plan.update", args).await;
        assert_eq!(replay["status"], "unchanged");
        let task = f.task(board, 1).await;
        assert_eq!(task.id, linked.id);
        assert_eq!(task.executor_conversation_id, Some(child));
        assert_eq!(task.attempts, 1);
        assert_eq!(task.revision, prior.revision + 1);
        assert_eq!(task.findings, json!(findings));
        assert_eq!(f.task(board, 2).await, done);
        assert_eq!(f.child_starts().await.len(), index + 2);
        f.no_frames();
        println!(
            "{observation}; subject executions={generation}, board links=1, findings={}, total start commands={}",
            findings.len(),
            index + 2
        );
    }

    let history: Vec<(Uuid, i64, String, String)> = sqlx::query_as(
        "select id,generation,state,outcome from executions where conversation_id=$1 order by generation",
    )
    .bind(child)
    .fetch_all(&f.pool)
    .await
    .unwrap();
    assert_eq!(history.len(), 4);
    for ((id, generation, state, outcome), (index, expected_id)) in
        history.iter().zip(ids.iter().enumerate())
    {
        assert_eq!(id, expected_id);
        assert_eq!(*generation, (index + 1) as i64);
        assert_eq!(state, "stopped");
        assert_eq!(
            outcome,
            if index == 2 {
                "machine_rebooted"
            } else {
                "normal_exit"
            }
        );
    }
}

#[tokio::test]
async fn queued_assignment_tracks_task_identity_over_rename_and_board_adoption() {
    let pool = testkit::db().await;
    let mut f = Fixture::new(pool).await;
    let board = f.board;
    f.act(
        board,
        "plan.add",
        json!({"tasks": [{"title": "Check parser"}]}),
    )
    .await;
    let first = f
        .act(board, "sessions.spawn", spawn_args("repair", 1))
        .await;
    assert_eq!(first["plan_task"], json!({"number": 1, "linked": true}));
    let first = id(&first, "session_id");
    let running = f.take_start(first, 1, "repair").await;
    let original = f.task(board, 1).await;

    let caller = Caller {
        call_id: Uuid::now_v7(),
        ..board
    };
    let args = spawn_args("repair", 1);
    let queued = f.call(caller, "sessions.spawn", args.clone()).await;
    assert_eq!(queued["status"], "queued", "{queued}");
    assert_eq!(queued["reason"], "concurrency");
    let queue = id(&queued, "queue_id");
    let row = f.queue(queue).await;
    assert_eq!(row.child_id, None);
    assert_eq!(row.spec["args"]["plan_task_id"], json!(original.id));
    assert_eq!(f.task(board, 1).await, original);
    assert_eq!(f.child_starts().await.len(), 1);

    f.act(
        board,
        "plan.update",
        json!({"number": 1, "title": "Check empty parser records"}),
    )
    .await;
    let renamed = f.task(board, 1).await;
    assert_eq!(renamed.id, original.id);
    assert_eq!(renamed.attempts, original.attempts);
    assert_eq!(renamed.revision, original.revision + 1);
    assert_eq!(renamed.executor_conversation_id, Some(first));
    assert_eq!(
        id(
            &f.call(caller, "sessions.spawn", args.clone()).await,
            "queue_id"
        ),
        queue
    );

    f.stop(running, "normal_exit").await;
    let due = f.due(queue).await;
    let wake = f.wake(queue, due).await;
    assert_eq!(wake["started"], true, "{wake}");
    let row = f.queue(queue).await;
    assert_eq!(row.state, "started");
    let second = row.child_id.unwrap();
    assert_ne!(second, first);
    let replay = f.call(caller, "sessions.spawn", args.clone()).await;
    assert_eq!(replay["status"], "started");
    assert_eq!(replay["session_id"], json!(second));
    f.wake(queue, due).await;
    assert_eq!(f.queue(queue).await.child_id, Some(second));
    assert_eq!(f.child_starts().await.len(), 2);
    f.take_start(second, 1, "repair").await;
    let reassigned = f.task(board, 1).await;
    assert_eq!(reassigned.id, original.id);
    assert_eq!(reassigned.attempts, original.attempts + 1);
    assert_eq!(reassigned.executor_conversation_id, Some(second));
    assert_eq!(reassigned.title, "Check empty parser records");
    println!("Rename: same task and queue; exactly one dispatch after release and replay");

    let next = f.act(board, "sessions.spawn", args).await;
    assert_eq!(next["status"], "queued", "{next}");
    assert_eq!(next["reason"], "concurrency");
    let outstanding = id(&next, "queue_id");
    assert_ne!(outstanding, queue);
    assert_eq!(
        f.queue(outstanding).await.spec["args"]["plan_task_id"],
        json!(original.id)
    );

    let recipient = testkit::seed_conversation(&f.pool, board.owner_id, board.machine_id).await;
    let recipient = f.start_board(recipient).await;
    f.act(
        recipient,
        "plan.add",
        json!({"tasks": [{"title": "Check index"}]}),
    )
    .await;
    f.stop(board.execution_id, "user_stop").await;
    let adopted = f
        .act(
            recipient,
            "plan.adopt",
            json!({"from_session_id": board.conversation_id}),
        )
        .await;
    assert_eq!(adopted["moved"], json!([{"from": 1, "to": 2}]));
    let moved = f.task(recipient, 2).await;
    assert_eq!(moved.id, original.id);
    assert_eq!(
        moved.orchestrator_conversation_id,
        recipient.conversation_id
    );
    assert_eq!(moved.number, 2);
    assert_eq!(moved.title, renamed.title);
    assert_eq!(moved.attempts, reassigned.attempts);
    assert_eq!(moved.executor_conversation_id, Some(second));
    assert_eq!(moved.revision, reassigned.revision + 1);
    let row = f.queue(outstanding).await;
    assert_eq!(row.parent_id, board.conversation_id);
    assert_eq!(row.state, "queued");
    assert_eq!(row.child_id, None);
    assert_eq!(row.spec["args"]["plan_task_id"], json!(moved.id));
    let replay = f
        .act(
            recipient,
            "plan.adopt",
            json!({"from_session_id": board.conversation_id}),
        )
        .await;
    assert_eq!(replay["moved"], json!([]));
    assert_eq!(f.task(recipient, 2).await, moved);
    assert_eq!(f.child_starts().await.len(), 2);
    f.no_frames();

    let independent = f
        .act(recipient, "sessions.spawn", spawn_args("sibling", 1))
        .await;
    assert_eq!(
        independent["plan_task"],
        json!({"number": 1, "linked": true})
    );
    let independent = id(&independent, "session_id");
    f.take_start(independent, 1, "sibling").await;
    assert_eq!(f.task(recipient, 2).await, moved);
    assert_eq!(f.queue(outstanding).await.child_id, None);
    assert_eq!(f.child_starts().await.len(), 3);
    println!(
        "Adoption: task 1 became task 2 with 2 links, old queue has 0 starts, independent task has 1 start"
    );
}
