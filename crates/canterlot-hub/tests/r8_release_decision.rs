//! Исходные контроли повтора выдачи при изменении допуска к новым запускам.

#[path = "r8_release_decision/fixture.rs"]
mod fixture;

use canterlot_hub::testkit;
use fixture::{Fixture, INDEPENDENT, SELECTED, answer_id, request};
use serde_json::json;

#[tokio::test]
async fn committed_manual_spawn_replays_after_whitelist_change_but_a_fresh_call_needs_approval() {
    let pool = testkit::db().await;
    let mut f = Fixture::new(pool).await;
    let initial_revision = f.replace_whitelist(&[SELECTED, INDEPENDENT]).await;
    let args = request(SELECTED);
    let original = f.caller();

    // Первый ответ остаётся у стенда. Независимый получатель видит выдачу до повтора.
    let first = f.spawn(&original, &args).await;
    assert_eq!(first["status"], "started", "{first}");
    let child = answer_id(&first, "session_id");
    let original_key = format!("agent:{}", original.call_id);
    let issued = f.take_start(child, SELECTED, &original_key).await;
    f.assert_starts(&[issued]).await;

    let changed = f.replace_whitelist(&[INDEPENDENT]).await;
    assert_eq!(changed, initial_revision + 1);
    let replay = f.spawn(&original, &args).await;
    for field in ["status", "session_id", "model", "permission_mode"] {
        assert_eq!(replay[field], first[field], "historical {field}: {replay}");
    }
    f.assert_starts(&[issued]).await;

    let fresh = f.caller();
    assert_ne!(fresh.call_id, original.call_id);
    let pending = f.spawn(&fresh, &args).await;
    assert_eq!(pending["status"], "pending_approval", "{pending}");
    assert_eq!(pending["model"], SELECTED);
    assert!(pending["session_id"].is_null(), "{pending}");
    let approval = answer_id(&pending, "request_id");
    f.assert_approval(fresh.call_id, approval).await;
    f.assert_starts(&[issued]).await;

    let control = f.start_independent().await;
    f.assert_starts(&[issued, control]).await;

    assert_eq!(
        f.replace_whitelist(&[SELECTED, INDEPENDENT]).await,
        changed + 1
    );
    assert_eq!(f.spawn(&fresh, &args).await, pending);
    f.assert_approval(fresh.call_id, approval).await;
    f.assert_starts(&[issued, control]).await;
    println!(
        "manual call={} recovered child={} at whitelist revision={changed}; fresh call={} stayed pending as approval={approval}; two observed starts",
        original.call_id, child, fresh.call_id
    );
}

#[tokio::test]
async fn committed_queue_start_replays_after_whitelist_change_but_an_unissued_call_cannot_start() {
    let pool = testkit::db().await;
    let mut f = Fixture::new(pool).await;
    let initial_revision = f.replace_whitelist(&[SELECTED, INDEPENDENT]).await;
    let args = request(SELECTED);
    f.report_disk(12).await;
    let original = f.caller();
    let queue_id = f.enqueue(&original, &args).await;
    f.assert_starts(&[]).await;

    f.report_disk(90).await;
    assert_eq!(
        f.dequeue(queue_id).await,
        json!({"started": true, "blocked": 0})
    );
    let committed = f.queue(queue_id, original.call_id).await;
    assert_eq!(committed.state, "started");
    assert_eq!(committed.result, None);
    let child = committed.child_id.expect("committed queue child");
    let issued = f
        .take_start(child, SELECTED, &format!("spawnq:{queue_id}"))
        .await;
    f.assert_starts(&[issued]).await;

    f.report_disk(12).await;
    let unissued = f.caller();
    assert_ne!(unissued.call_id, original.call_id);
    let waiting_id = f.enqueue(&unissued, &args).await;
    assert_ne!(waiting_id, queue_id);
    f.report_disk(90).await;
    let changed = f.replace_whitelist(&[INDEPENDENT]).await;
    assert_eq!(changed, initial_revision + 1);

    let historical = f.spawn(&original, &args).await;
    assert_eq!(historical["status"], "started", "{historical}");
    assert_eq!(historical["queue_id"], json!(queue_id), "{historical}");
    assert_eq!(historical["session_id"], json!(child), "{historical}");
    assert_eq!(historical["model"], SELECTED);
    assert_eq!(
        f.queue(queue_id, original.call_id).await.child_id,
        Some(child)
    );
    f.assert_starts(&[issued]).await;
    assert_eq!(
        f.dequeue(waiting_id).await,
        json!({"started": false, "blocked": 0})
    );
    let failed = f.queue(waiting_id, unissued.call_id).await;
    assert_eq!(failed.state, "failed");
    assert_eq!(failed.child_id, None);
    assert_eq!(failed.result.as_ref().unwrap()["code"], "not_in_whitelist");
    let refusal = f.spawn(&unissued, &args).await;
    assert_eq!(refusal["status"], "failed", "{refusal}");
    assert_eq!(refusal["queue_id"], json!(waiting_id), "{refusal}");
    assert_eq!(refusal["reason"], failed.result.unwrap());
    f.assert_starts(&[issued]).await;

    let fresh = f.caller();
    let pending = f.spawn(&fresh, &args).await;
    assert_eq!(pending["status"], "pending_approval", "{pending}");
    f.assert_approval(fresh.call_id, answer_id(&pending, "request_id"))
        .await;
    f.assert_starts(&[issued]).await;
    let control = f.start_independent().await;
    f.assert_starts(&[issued, control]).await;

    assert_eq!(
        f.replace_whitelist(&[SELECTED, INDEPENDENT]).await,
        changed + 1
    );
    assert_eq!(f.spawn(&unissued, &args).await, refusal);
    assert_eq!(f.spawn(&original, &args).await, historical);
    f.assert_starts(&[issued, control]).await;
    println!(
        "queue call={} recovered queue={queue_id} and child={child} at whitelist revision={changed}; unissued call={} failed at queue={waiting_id}; fresh call={} requires approval; two observed starts",
        original.call_id, unissued.call_id, fresh.call_id
    );
}
