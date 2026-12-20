//! Штатные пути просмотра маршрута и ручной выдачи для сценариев выпуска.

#[path = "r6_release_availability/fixture.rs"]
mod fixture;

use canterlot_hub::{
    session_tools::{ToolErrorCode, spawn_queue::SpawnRefusalCode},
    testkit,
};
use fixture::{Fixture, INDEPENDENT, METERED, id, routed};
use serde_json::{Value, json};

fn assert_candidate(answer: &Value, model: &str, disk_blocked: bool) {
    assert_eq!(answer["decision"]["harness"], "opencode", "{answer}");
    assert_eq!(answer["decision"]["model"], model, "{answer}");
    assert_eq!(answer["guard"]["stale"], false, "{answer}");
    assert_eq!(answer["guard"]["blocked"], disk_blocked, "{answer}");
}

fn started(answer: &Value) -> uuid::Uuid {
    assert_eq!(answer["status"], "started", "{answer}");
    id(answer, "session_id")
}

fn queued(answer: &Value, reason: &str) -> uuid::Uuid {
    assert_eq!(answer["status"], "queued", "{answer}");
    assert_eq!(answer["reason"], reason, "{answer}");
    assert!(answer["session_id"].is_null(), "{answer}");
    id(answer, "queue_id")
}

#[tokio::test]
async fn manual_route_rechecks_weekly_limit_after_preview() {
    let pool = testkit::db().await;
    let mut f = Fixture::new(pool).await;
    let request = routed("metered");

    assert_candidate(&f.preview("metered").await.unwrap(), METERED, false);
    f.assert_issued(&[]).await;
    let control = started(&f.spawn(request.clone()).await);
    f.assert_issued(&[(control, METERED)]).await;

    assert_candidate(&f.preview("metered").await.unwrap(), METERED, false);
    f.quota(990, false).await;

    // Подаём тот же ручной выбор после обновления показания, без нового просмотра.
    let caller = f.caller();
    let answer = f
        .call(&caller, "sessions.spawn", request.clone())
        .await
        .unwrap();
    let queue_id = queued(&answer, "limits");
    let row = f.queue(queue_id).await;
    assert_eq!(row.state, "queued");
    assert_eq!(row.call_id, caller.call_id);
    assert_eq!(row.child_id, None);
    assert!(
        row.detail["detail"]
            .as_str()
            .unwrap()
            .contains("weekly 99% > 80%"),
        "{}",
        row.detail
    );
    f.assert_issued(&[(control, METERED)]).await;
    let refused = f.preview("metered").await.unwrap_err();
    assert_eq!(refused.code, ToolErrorCode::NoExecutorAvailable);
    assert!(refused.message.contains("weekly 99% > 80%"), "{refused:?}");

    assert_candidate(&f.preview("independent").await.unwrap(), INDEPENDENT, false);
    let independent = started(&f.spawn(routed("independent")).await);
    f.assert_issued(&[(control, METERED), (independent, INDEPENDENT)])
        .await;
    assert_eq!(f.tick(queue_id).await, json!({"started":false,"blocked":1}));
    let row = f.queue(queue_id).await;
    assert_eq!(row.state, "queued");
    assert_eq!(row.reason, "limits");
    assert_eq!(row.child_id, None);
    assert_eq!(row.result, None);
    f.assert_issued(&[(control, METERED), (independent, INDEPENDENT)])
        .await;

    f.quota(100, false).await;
    assert_eq!(f.tick(queue_id).await, json!({"started":true,"blocked":0}));
    let row = f.queue(queue_id).await;
    assert_eq!(row.state, "started");
    let resumed = row.child_id.unwrap();
    let replay = f.call(&caller, "sessions.spawn", request).await.unwrap();
    assert_eq!(started(&replay), resumed);
    f.assert_issued(&[
        (control, METERED),
        (independent, INDEPENDENT),
        (resumed, METERED),
    ])
    .await;
    println!(
        "weekly reading 10% -> 99% -> 10%: limits wait, independent command, original request resumed once; 3 child start commands"
    );
}

#[tokio::test]
async fn accepted_manual_route_rechecks_resource_and_quota_pause_at_dequeue() {
    let pool = testkit::db().await;
    let mut f = Fixture::new(pool).await;
    let control = started(&f.spawn(routed("metered")).await);
    f.assert_issued(&[(control, METERED)]).await;

    assert_candidate(&f.preview("metered").await.unwrap(), METERED, false);
    f.disk(12).await;
    assert_candidate(&f.preview("metered").await.unwrap(), METERED, true);
    let answer = f.spawn(routed("metered")).await;
    let queue_id = queued(&answer, "resources");
    let row = f.queue(queue_id).await;
    assert!(
        row.detail["detail"]
            .as_str()
            .unwrap()
            .contains("disk 12 GB free < 30 GB"),
        "{}",
        row.detail
    );
    assert_eq!(row.child_id, None);
    f.assert_issued(&[(control, METERED)]).await;

    // Освобождение места на диске не отменяет другую, более свежую причину ожидания.
    f.disk(90).await;
    f.quota(100, true).await;
    assert_eq!(f.tick(queue_id).await, json!({"started":false,"blocked":1}));
    let row = f.queue(queue_id).await;
    assert_eq!(row.state, "queued");
    assert_eq!(row.reason, "limits");
    assert!(
        row.detail["detail"]
            .as_str()
            .unwrap()
            .contains("quota paused"),
        "{}",
        row.detail
    );
    assert_eq!(row.child_id, None);
    assert_eq!(row.result, None);
    f.assert_issued(&[(control, METERED)]).await;

    assert_candidate(&f.preview("independent").await.unwrap(), INDEPENDENT, false);
    let independent = started(&f.spawn(routed("independent")).await);
    f.assert_issued(&[(control, METERED), (independent, INDEPENDENT)])
        .await;

    f.quota(100, false).await;
    assert_candidate(&f.preview("metered").await.unwrap(), METERED, false);
    assert_eq!(f.tick(queue_id).await, json!({"started":true,"blocked":0}));
    let row = f.queue(queue_id).await;
    assert_eq!(row.state, "started");
    let resumed = row.child_id.unwrap();
    f.assert_issued(&[
        (control, METERED),
        (independent, INDEPENDENT),
        (resumed, METERED),
    ])
    .await;
    println!(
        "disk wait -> quota reserve pause -> release: same queue item, independent command, 3 child start commands"
    );
}

#[tokio::test]
async fn manual_start_now_rechecks_authority_for_an_accepted_choice() {
    let pool = testkit::db().await;
    let mut f = Fixture::new(pool).await;
    let request = json!({"harness":"opencode","model":METERED,"brief":"Synthetic assignment"});
    let control = started(&f.spawn(request.clone()).await);
    f.assert_issued(&[(control, METERED)]).await;

    assert_candidate(&f.preview("metered").await.unwrap(), METERED, false);
    f.disk(12).await;
    let accepted = queued(&f.spawn(request.clone()).await, "resources");
    let revoked = queued(&f.spawn(request).await, "resources");
    f.assert_issued(&[(control, METERED)]).await;

    // Ручное действие владельца снимает ожидание стража, но требует действующего допуска.
    let override_start = f.start_now(accepted).await;
    assert_eq!(override_start.status, "started", "{override_start:?}");
    assert_eq!(override_start.refusal, None);
    let allowed = override_start.session_id.unwrap();
    assert_eq!(f.queue(accepted).await.child_id, Some(allowed));
    f.assert_issued(&[(control, METERED), (allowed, METERED)])
        .await;

    f.whitelist(&[INDEPENDENT]).await;
    let outcome = f.start_now(revoked).await;
    assert_eq!(outcome.status, "failed", "{outcome:?}");
    assert_eq!(outcome.queue_id, revoked);
    assert_eq!(outcome.session_id, None);
    let refusal = outcome.refusal.unwrap();
    assert_eq!(refusal.code, SpawnRefusalCode::NotInWhitelist);
    assert_eq!(refusal.state, "failed");
    assert_eq!(refusal.retry_at, None);
    let row = f.queue(revoked).await;
    assert_eq!(row.state, "failed");
    assert_eq!(row.child_id, None);
    assert_eq!(row.result.unwrap()["code"], "not_in_whitelist");
    f.assert_issued(&[(control, METERED), (allowed, METERED)])
        .await;

    f.disk(90).await;
    assert_candidate(&f.preview("independent").await.unwrap(), INDEPENDENT, false);
    let independent = started(&f.spawn(routed("independent")).await);
    f.whitelist(&[METERED, INDEPENDENT]).await;
    assert_eq!(f.start_now(revoked).await.status, "failed");
    f.assert_issued(&[
        (control, METERED),
        (allowed, METERED),
        (independent, INDEPENDENT),
    ])
    .await;
    println!(
        "start-now overrides disk guard but refuses revoked whitelist selection; 3 child start commands"
    );
}
