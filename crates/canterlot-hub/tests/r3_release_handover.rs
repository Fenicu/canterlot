//! Контроль обычной доски и доставки результатов на исходной версии хаба.
#![forbid(unsafe_code)]

#[path = "r3_release_handover/fixture.rs"]
mod fixture;

use std::time::Duration;

use canterlot_hub::session_tools::{ToolErrorCode as Code, plan};
use fixture::{Fixture, finish_input, start, stop};
use serde_json::json;
use uuid::Uuid;

#[tokio::test]
async fn ordinary_adoption_requires_stopped_source_and_keeps_other_authorities() {
    let pool = canterlot_hub::testkit::db().await;
    let f = Fixture::new(pool.clone()).await;
    let source = f.source.conversation_id;
    let recipient = f.recipient.conversation_id;
    let executor = f.child(f.source).await;
    let other_child = f.child(f.source).await;
    let other_execution = start(&pool, f.source.owner_id, other_child).await;

    let added = f
        .call(
            f.source,
            "plan.add",
            json!({"tasks": [{"title": "Проверка"}, {"title": "Закрытая задача"}]}),
        )
        .await
        .unwrap();
    let mut tx = pool.begin().await.unwrap();
    let task = plan::resolve_for_spawn_in_tx(&mut tx, f.source.owner_id, source, 1)
        .await
        .unwrap();
    assert_eq!(added["tasks"][0]["id"], json!(task));
    assert_eq!(
        plan::link_child_in_tx(&mut tx, source, executor, task, Uuid::now_v7())
            .await
            .unwrap(),
        plan::LinkOutcome::Linked { number: 1 }
    );
    tx.commit().await.unwrap();
    let closed = f
        .call(
            f.source,
            "plan.update",
            json!({"number": 2, "state": "done"}),
        )
        .await
        .unwrap();
    let resident = f
        .call(
            f.recipient,
            "plan.add",
            json!({"tasks": [{"title": "Своя задача"}]}),
        )
        .await
        .unwrap();

    let board = || async {
        sqlx::query_as::<_, (Uuid, Uuid, i32, String, i64, Option<Uuid>)>(
            "select id,orchestrator_conversation_id,number,state,revision,executor_conversation_id
             from plan_tasks order by id",
        )
        .fetch_all(&pool)
        .await
        .unwrap()
    };
    let stop_commands = || async {
        sqlx::query_as::<_, (Uuid, Uuid, Uuid, bool)>(
            "select id,conversation_id,execution_id,(payload->>'force')::boolean
             from commands where kind='stop_execution' order by id",
        )
        .fetch_all(&pool)
        .await
        .unwrap()
    };
    let adopt = || {
        f.call(
            f.recipient,
            "plan.adopt",
            json!({"from_session_id": source}),
        )
    };
    let before = board().await;
    let denied = adopt().await.unwrap_err();
    assert_eq!(denied.code, Code::InvalidArguments);
    assert!(denied.message.contains("still running"), "{denied:?}");
    assert_eq!(
        board().await,
        before,
        "the live-source denial leaves both boards intact"
    );

    for child in [executor, other_child] {
        let visible = f
            .session_call(f.recipient, "sessions.inspect", child)
            .await
            .unwrap();
        assert_eq!(visible["session"]["id"], json!(child));
        let denied = f
            .session_call(f.recipient, "sessions.accept", child)
            .await
            .unwrap_err();
        assert_eq!(denied.code, Code::NotParent);
    }
    let denied = f
        .session_call(f.recipient, "sessions.stop", other_child)
        .await
        .unwrap_err();
    assert_eq!(denied.code, Code::NotParent);
    assert!(stop_commands().await.is_empty());

    let stopped = f
        .session_call(f.source, "sessions.stop", other_child)
        .await
        .unwrap();
    assert_eq!(stopped["status"], "stopping");
    let stop_id: Uuid = serde_json::from_value(stopped["command_id"].clone()).unwrap();
    assert_eq!(
        stop_commands().await,
        [(stop_id, other_child, other_execution, false)]
    );

    stop(&pool, f.source.execution_id).await;
    assert_eq!(
        adopt().await.unwrap()["moved"],
        json!([{"from": 1, "to": 2}])
    );
    let after = board().await;
    assert_eq!(after.len(), before.len());
    for row in &before {
        let moved = after.iter().find(|saved| saved.0 == row.0).unwrap();
        if row.0 == task {
            assert_eq!(
                moved,
                &(task, recipient, 2, row.3.clone(), row.4 + 1, Some(executor))
            );
        } else {
            assert_eq!(moved, row);
        }
    }
    let old_number = f
        .call(f.recipient, "plan.list", json!({"number": 1}))
        .await
        .unwrap();
    assert_eq!(old_number["tasks"][0]["id"], resident["tasks"][0]["id"]);
    let history = sqlx::query_scalar::<_, String>("select state from plan_tasks where id=$1")
        .bind(
            closed["task"]["id"]
                .as_str()
                .unwrap()
                .parse::<Uuid>()
                .unwrap(),
        )
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(history, "done");

    let denied = f
        .session_call(f.recipient, "sessions.stop", executor)
        .await
        .unwrap_err();
    assert_eq!(denied.code, Code::NotParent);
    let accepted = f
        .session_call(f.recipient, "sessions.accept", executor)
        .await
        .unwrap();
    assert_eq!(accepted["status"], "done");
    assert_eq!(
        f.session_call(f.recipient, "sessions.accept", other_child)
            .await
            .unwrap_err()
            .code,
        Code::NotParent
    );
    let archived: Vec<(Uuid, bool, bool, Option<Uuid>)> = sqlx::query_as(
        "select id,accepted_at is not null,archived_at is not null,parent_conversation_id
         from conversations where id=any($1) order by id",
    )
    .bind([executor, other_child])
    .fetch_all(&pool)
    .await
    .unwrap();
    let mut expected = vec![
        (executor, true, true, Some(source)),
        (other_child, false, false, Some(source)),
    ];
    expected.sort();
    assert_eq!(archived, expected);
    let linked = f
        .call(f.recipient, "plan.list", json!({"number": 2}))
        .await
        .unwrap();
    assert_eq!(linked["tasks"][0]["id"], json!(task));
    assert_eq!(linked["tasks"][0]["state"], "done");
    assert_eq!(
        stop_commands().await,
        [(stop_id, other_child, other_execution, false)]
    );
}

#[tokio::test]
async fn open_wait_claims_only_its_own_event_before_projection() {
    let pool = canterlot_hub::testkit::db().await;
    let f = Fixture::new(pool.clone()).await;
    let target = f.pending_target().await;
    let independent = f.pending_target().await;
    f.subscribe_pending(f.source, target).await;
    f.subscribe_pending(f.source, independent).await;
    f.subscribe_pending(f.recipient, target).await;
    let independent_before = f.subscription(f.source, independent).await;
    let recipient_before = f.subscription(f.recipient, target).await;

    // Блокировка чтения подтверждает, что вызов уже открыт, пока завершение ввода
    // ещё не зафиксировано. Только этот testkit-клон использует таблицу.
    let mut completion = pool.begin().await.unwrap();
    sqlx::query("lock table conversation_derived in access exclusive mode")
        .execute(&mut *completion)
        .await
        .unwrap();
    let blocker: i32 = sqlx::query_scalar("select pg_backend_pid()")
        .fetch_one(&mut *completion)
        .await
        .unwrap();
    let wait = f.call(
        f.source,
        "sessions.wait",
        json!({"session_id": target, "timeout_seconds": 30}),
    );
    tokio::pin!(wait);
    let waiting_on_completion = async {
        let mut observer = pool.acquire().await.unwrap();
        loop {
            let blocked: bool = sqlx::query_scalar(
                "select exists(select 1 from pg_locks
                 where not granted and relation='conversation_derived'::regclass
                   and $1=any(pg_blocking_pids(pid)))",
            )
            .bind(blocker)
            .fetch_one(&mut *observer)
            .await
            .unwrap();
            if blocked {
                break;
            }
        }
    };
    tokio::select! {
        result = &mut wait => panic!("wait returned before completion was committed: {result:?}"),
        signal = tokio::time::timeout(Duration::from_secs(10), waiting_on_completion) => {
            signal.expect("the open wait must reach the fixture's database barrier");
        }
    }
    finish_input(&mut completion, target).await;
    completion.commit().await.unwrap();
    let result = wait.await.unwrap();
    assert_eq!(result["state"], "idle", "{result}");
    assert_eq!(result["timed_out"], false);
    assert_eq!(result["event_suppressed"], true);
    assert!(
        result["summary"]
            .as_str()
            .unwrap()
            .contains(&target.to_string())
    );

    let claimed = f.subscription(f.source, target).await;
    assert_eq!(claimed["closed_reason"], "idle");
    assert!(!claimed["closed_at"].is_null());
    let fingerprint = claimed["last_fingerprint"].as_str().unwrap();
    assert_eq!(
        f.subscription(f.source, independent).await,
        independent_before
    );
    assert_eq!(f.subscription(f.recipient, target).await, recipient_before);
    assert!(f.jobs().await.is_empty());
    assert!(f.deliveries().await.is_empty());

    finish_input(&mut *pool.acquire().await.unwrap(), independent).await;
    for target in [target, independent] {
        f.refresh(target, f.at).await;
        f.refresh(target, f.at).await;
    }
    let mut pending = vec![
        (f.source.conversation_id, independent, "pending".to_owned()),
        (f.recipient.conversation_id, target, "pending".to_owned()),
    ];
    pending.sort();
    assert_eq!(f.jobs().await, pending);
    assert_eq!(
        f.subscription(f.recipient, target).await["last_fingerprint"],
        fingerprint
    );
    assert_eq!(f.subscription(f.source, target).await, claimed);

    f.dispatch_results(2).await;
    let fired: Vec<_> = pending
        .iter()
        .map(|(recipient, target, _)| (*recipient, *target, "fired".to_owned()))
        .collect();
    let delivered: Vec<_> = pending
        .iter()
        .map(|(recipient, target, _)| (*recipient, *target, "idle".to_owned()))
        .collect();
    assert_eq!(f.jobs().await, fired);
    assert_eq!(f.deliveries().await, delivered);
}

#[tokio::test]
async fn projected_completion_survives_wait_and_fresh_subscriber_gets_one_immediate_answer() {
    let pool = canterlot_hub::testkit::db().await;
    let f = Fixture::new(pool.clone()).await;
    let target = f.pending_target().await;
    f.subscribe_pending(f.source, target).await;
    finish_input(&mut *pool.acquire().await.unwrap(), target).await;
    f.refresh(target, f.at).await;

    let projected = f.subscription(f.source, target).await;
    assert_eq!(projected["closed_reason"], "idle");
    let fingerprint = projected["last_fingerprint"].as_str().unwrap();
    let mut jobs = vec![(f.source.conversation_id, target, "pending".to_owned())];
    assert_eq!(f.jobs().await, jobs);
    let observed = f
        .session_call(f.source, "sessions.wait", target)
        .await
        .unwrap();
    assert_eq!(observed["state"], "idle");
    assert_eq!(observed["timed_out"], false);
    assert_eq!(observed["event_suppressed"], false);
    assert_eq!(f.subscription(f.source, target).await, projected);

    let fresh = f
        .session_call(f.recipient, "sessions.subscribe", target)
        .await
        .unwrap();
    assert_eq!(fresh["subscribed"], true);
    assert_eq!(fresh["current_state"], "idle");
    let recorded = f.subscription(f.recipient, target).await;
    assert_eq!(recorded["last_fingerprint"], fingerprint);
    assert!(recorded["closed_at"].is_null());
    f.refresh(target, f.at).await;
    assert_eq!(f.subscription(f.recipient, target).await, recorded);
    assert_eq!(f.jobs().await, jobs);
    assert!(f.deliveries().await.is_empty());

    f.dispatch_results(1).await;
    jobs[0].2 = "fired".to_owned();
    assert_eq!(f.jobs().await, jobs);
    assert_eq!(
        f.deliveries().await,
        [(f.source.conversation_id, target, "idle".to_owned())]
    );
}
