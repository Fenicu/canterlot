use super::*;
use axum::{
    extract::Request,
    http::StatusCode,
    middleware::{self, Next},
    response::{IntoResponse, Response},
};
use canterlot_hub::{
    http,
    testkit::{self, FakeSession, TestClient},
};
use canterlot_proto::worker::v1::control_down;

#[derive(Debug, PartialEq, sqlx::FromRow)]
struct Job {
    id: Uuid,
    state: String,
    run_at: DateTime<Utc>,
    payload: Value,
    epoch: i64,
    current_epoch: i64,
}

async fn jobs(pool: &PgPool, id: Uuid) -> Vec<Job> {
    sqlx::query_as(
        "select j.id,j.state,j.run_at,j.payload,w.hold_generation as epoch,
                h.generation as current_epoch
           from scheduled_jobs j
           join quota_wake_epochs w on w.job_id=j.id
           join quota_hold_epochs h on h.conversation_id=j.conversation_id and h.reason_key=w.reason_key
          where j.conversation_id=$1 and j.kind='wake'
          order by j.created_at,j.id",
    )
    .bind(id)
    .fetch_all(pool)
    .await
    .unwrap()
}

async fn auto_resume(f: &Fixture, method: Method, key: &str, outcome: &str) {
    let response = f
        .client
        .send(method, &f.path("/auto-resume"), Some(key), None)
        .await;
    assert_eq!(response.status, StatusCode::OK, "{key}");
    assert_eq!(response.json::<String>(), outcome, "{key}");
}

async fn lose_auto_resume_response(f: &Fixture, method: Method, key: &str) {
    let router = http::router(f.state.clone()).layer(middleware::from_fn(
        |request: Request, next: Next| async move {
            let committed: Response = next.run(request).await;
            assert_eq!(committed.status(), StatusCode::OK);
            StatusCode::BAD_GATEWAY.into_response()
        },
    ));
    let lost = TestClient::in_process(router)
        .as_owner()
        .send(method, &f.path("/auto-resume"), Some(key), None)
        .await;
    assert_eq!(lost.status, StatusCode::BAD_GATEWAY);
    assert!(lost.body.is_empty());
}

async fn snapshot_queue(f: &Fixture) -> Value {
    let response = f
        .client
        .send(Method::GET, &f.path("/snapshot"), None, None)
        .await;
    assert_eq!(response.status, StatusCode::OK);
    response.json::<Value>()["data"]["queue"].clone()
}

async fn queue_events(f: &Fixture) -> Vec<canterlot_hub::events::WireEvent> {
    use canterlot_hub::events::{self, ReadAfter, Scope};

    let scope = Scope::Conversation {
        id: f.seed.conversation_id,
    };
    let ReadAfter::Events(stored) = events::read_after(&f.pool, &scope, 0, 100).await.unwrap()
    else {
        panic!("expected retained conversation events");
    };
    events::project_for_client(stored)
        .into_iter()
        .filter(|event| event.kind == "queue_state_changed")
        .collect()
}

fn assert_revision_changed(before: &Value, after: &Value, event: &Value, field: &str) {
    assert_ne!(
        before[field], after[field],
        "{field} must distinguish identical reasons after missed transitions"
    );
    let parse = |value: &Value| value.as_str().unwrap().parse::<u64>().unwrap();
    assert_eq!(parse(&after[field]), parse(&before[field]) + 2);
    assert_eq!(event[field], after[field]);
}

async fn assert_cancelled(f: &Fixture, window: Window, reset: DateTime<Utc>) {
    let id = f.seed.conversation_id;
    assert_eq!(
        pause_reasons(&f.pool, id).await,
        vec![PauseReason::LimitReached {
            provider: Some("claude".into()),
            account: "owner".into(),
            window: Some(window.as_str().into()),
            resets_at: Some(reset),
            unmetered: false,
            model: None,
        }]
    );
    assert!(hold_reasons(&f.pool, id).await.is_empty());
    assert!(!resume_pending(&f.pool, id).await);
    assert!(!crunch_enabled(&f.pool, id).await);
}

async fn assert_armed(pool: &PgPool, id: Uuid, window: Window, reset: DateTime<Utc>) {
    assert!(pause_reasons(pool, id).await.is_empty());
    assert_eq!(
        hold_reasons(pool, id).await,
        vec![HoldReason::QuotaExhausted {
            provider: "claude".into(),
            account: "owner".into(),
            window: window.as_str().into(),
            wake_at: reset,
            unmetered: false,
        }]
    );
    assert!(resume_pending(pool, id).await);
}

#[tokio::test]
async fn fired_five_hour_history_does_not_shadow_weekly_cancellation() {
    let pool = testkit::db().await;
    let mut f = Fixture::new(pool.clone()).await;
    let id = f.seed.conversation_id;
    let execution = live(&f).await;
    let registry = Registry::new(Default::default());
    let FakeSession {
        mut commands,
        lease: _lease,
    } = testkit::fake_session(&registry, f.seed.machine_id, &["pilot_v1"], true);
    let scheduler = Scheduler::new(pool.clone(), Dispatcher::channel().0, Default::default())
        .with_limits(registry, LimitsConfig::default());

    let at = now();
    let reset = at + TimeDelta::hours(1);
    let sibling_reset = reset + TimeDelta::hours(5);
    plain_stop(&f, execution, "claude", Window::FiveHour, Some(reset), at).await;
    auto_resume(&f, Method::POST, "arm-five-hour", "armed").await;
    let first = jobs(&pool, id).await.pop().unwrap();
    let report = scheduler.tick(first.run_at).await.unwrap();
    assert_eq!(report.retried, 1);

    // Ответ внешнего опросчика заменён точным показанием в штатном обработчике.
    let poll = commands.try_recv().expect("wake requested a limits poll");
    assert!(matches!(
        poll.msg,
        Some(control_down::Msg::PollLimits(poll))
            if poll.provider == "claude" && poll.account == "owner" && !poll.owner_refresh
    ));
    let retry = jobs(&pool, id).await.pop().unwrap().run_at;
    observe(
        &f,
        "claude",
        Window::FiveHour,
        20,
        Some(sibling_reset),
        retry,
    )
    .await;
    scheduler.tick(retry).await.unwrap();
    let fired = jobs(&pool, id).await.pop().unwrap();
    assert_eq!(fired.id, first.id);
    assert_eq!(fired.state, "fired");
    let wake = vec![LimitsConfig::default().default_resume_text];
    assert_eq!(wake_texts(&pool, id).await, wake);

    let stopped_at = retry + TimeDelta::minutes(1);
    let weekly_reset = stopped_at + TimeDelta::hours(2);
    plain_stop(
        &f,
        execution,
        "claude",
        Window::Weekly,
        Some(weekly_reset),
        stopped_at,
    )
    .await;
    auto_resume(&f, Method::POST, "arm-weekly", "armed").await;

    // Второй разговор того же владельца ждёт другого окна на той же машине.
    let sibling = testkit::seed_conversation(&pool, f.seed.owner_id, f.seed.machine_id).await;
    f.seed.conversation_id = sibling;
    let sibling_execution = live(&f).await;
    plain_stop(
        &f,
        sibling_execution,
        "claude",
        Window::FiveHour,
        Some(sibling_reset),
        stopped_at,
    )
    .await;
    auto_resume(&f, Method::POST, "arm-sibling", "armed").await;
    f.seed.conversation_id = id;
    let sibling_jobs = jobs(&pool, sibling).await;
    assert_eq!(sibling_jobs.len(), 1);
    assert_eq!(sibling_jobs[0].state, "pending");
    assert_armed(&pool, sibling, Window::FiveHour, sibling_reset).await;

    let before = jobs(&pool, id).await;
    let [historical, weekly] = before.as_slice() else {
        panic!("expected fired and pending jobs, got {before:?}");
    };
    assert_eq!(historical, &fired);
    assert_eq!(historical.payload["window"], "five_hour");
    assert_eq!(historical.payload["one_shot"], true);
    assert_eq!(weekly.state, "pending");
    assert_eq!(weekly.payload["window"], "weekly");
    assert_eq!(weekly.payload["one_shot"], true);
    assert_eq!(weekly.epoch, weekly.current_epoch);
    assert_armed(&pool, id, Window::Weekly, weekly_reset).await;

    auto_resume(&f, Method::DELETE, "cancel-weekly", "cancelled").await;
    assert_cancelled(&f, Window::Weekly, weekly_reset).await;
    let after = jobs(&pool, id).await;
    assert_eq!(after.len(), 2);
    assert_eq!(after[0], fired);
    assert_eq!(after[1].id, weekly.id);
    assert_eq!(after[1].state, "cancelled");
    assert_eq!(after[1].epoch, weekly.epoch);
    assert_eq!(after[1].current_epoch, weekly.current_epoch + 1);

    let due = scheduler.tick(weekly.run_at).await.unwrap();
    assert_eq!(due.fired + due.retried + due.cancelled + due.failed, 0);
    assert!(commands.try_recv().is_err());
    assert_eq!(jobs(&pool, id).await, after);
    assert_eq!(wake_texts(&pool, id).await, wake);
    assert_cancelled(&f, Window::Weekly, weekly_reset).await;

    assert_eq!(jobs(&pool, sibling).await, sibling_jobs);
    assert_armed(&pool, sibling, Window::FiveHour, sibling_reset).await;
    assert!(wake_texts(&pool, sibling).await.is_empty());
    observe(
        &f,
        "claude",
        Window::FiveHour,
        20,
        Some(sibling_reset + TimeDelta::hours(5)),
        sibling_reset,
    )
    .await;
    scheduler.tick(sibling_jobs[0].run_at).await.unwrap();
    assert_eq!(jobs(&pool, sibling).await[0].state, "fired");
    assert_eq!(wake_texts(&pool, sibling).await, wake);
    assert_eq!(wake_texts(&pool, id).await, wake);
}

#[tokio::test]
async fn lost_cancel_response_replays_success_without_cancelling_identical_rearm() {
    let pool = testkit::db().await;
    let f = Fixture::new(pool.clone()).await;
    let id = f.seed.conversation_id;
    let execution = live(&f).await;
    let at = now();
    let reset = at + TimeDelta::hours(1);
    plain_stop(&f, execution, "claude", Window::FiveHour, Some(reset), at).await;
    auto_resume(&f, Method::POST, "arm-original", "armed").await;
    let original = jobs(&pool, id).await.pop().unwrap();
    let before = snapshot_queue(&f).await;
    assert_eq!(before, snapshot_queue(&f).await);

    // Прокси теряет ответ после выполнения DELETE. Для PWA 502 без конверта — сетевая ошибка.
    lose_auto_resume_response(&f, Method::DELETE, "cancel-lost").await;
    assert_cancelled(&f, Window::FiveHour, reset).await;
    let cancelled = jobs(&pool, id).await;
    assert_eq!(cancelled[0].id, original.id);
    assert_eq!(cancelled[0].state, "cancelled");
    assert_eq!(cancelled[0].current_epoch, original.epoch + 1);

    auto_resume(&f, Method::POST, "arm-identical-timing", "armed").await;
    let rearmed = jobs(&pool, id).await;
    let [old, new] = rearmed.as_slice() else {
        panic!("expected two generations of wake job, got {rearmed:?}");
    };
    assert_eq!(old.id, original.id);
    assert_eq!(old.state, "cancelled");
    assert_ne!(new.id, old.id);
    assert_eq!(new.state, "pending");
    assert_eq!(new.run_at, original.run_at);
    assert_eq!(new.payload, original.payload);
    assert_eq!(new.epoch, cancelled[0].current_epoch + 1);
    assert_eq!(new.epoch, new.current_epoch);

    let after = snapshot_queue(&f).await;
    let event = queue_events(&f).await.pop().unwrap();
    assert_eq!(before["hold_reasons"], after["hold_reasons"]);
    assert_eq!(before["pause_reasons"], after["pause_reasons"]);
    assert_eq!(after["hold_reasons"], event.payload["hold_reasons"]);
    auto_resume(&f, Method::DELETE, "cancel-lost", "cancelled").await;
    assert_eq!(jobs(&pool, id).await, rearmed);
    assert_armed(&pool, id, Window::FiveHour, reset).await;

    auto_resume(&f, Method::DELETE, "cancel-fresh", "cancelled").await;
    assert_cancelled(&f, Window::FiveHour, reset).await;
    let finished = jobs(&pool, id).await;
    assert_eq!(finished.len(), 2);
    assert_eq!(finished[0].state, "cancelled");
    assert_eq!(finished[1].id, new.id);
    assert_eq!(finished[1].state, "cancelled");
    assert_eq!(finished[1].current_epoch, new.epoch + 1);
    auto_resume(&f, Method::DELETE, "cancel-nothing-pending", "not_pending").await;
    tick(&pool, new.run_at).await;
    assert_eq!(jobs(&pool, id).await, finished);
    assert!(wake_texts(&pool, id).await.is_empty());

    assert_revision_changed(
        &before,
        &after,
        &event.payload,
        "auto_resume_cancel_revision",
    );
}

#[tokio::test]
async fn lost_arm_response_distinguishes_identically_restored_pause() {
    let pool = testkit::db().await;
    let f = Fixture::new(pool.clone()).await;
    let id = f.seed.conversation_id;
    let execution = live(&f).await;
    let empty = snapshot_queue(&f).await;
    assert_eq!(empty["auto_resume_arm_revision"], "0");
    assert_eq!(empty["auto_resume_cancel_revision"], "0");
    let at = now();
    let reset = at + TimeDelta::hours(1);
    plain_stop(&f, execution, "claude", Window::FiveHour, Some(reset), at).await;
    let before = snapshot_queue(&f).await;
    assert_eq!(before, snapshot_queue(&f).await);

    lose_auto_resume_response(&f, Method::POST, "arm-lost").await;
    assert_armed(&pool, id, Window::FiveHour, reset).await;
    let original = jobs(&pool, id).await.pop().unwrap();
    auto_resume(&f, Method::DELETE, "cancel-elsewhere", "cancelled").await;
    assert_cancelled(&f, Window::FiveHour, reset).await;
    let after = snapshot_queue(&f).await;
    let event = queue_events(&f).await.pop().unwrap();
    assert_eq!(before["pause_reasons"], after["pause_reasons"]);
    assert_eq!(before["hold_reasons"], after["hold_reasons"]);
    assert_eq!(after["pause_reasons"], event.payload["pause_reasons"]);

    auto_resume(&f, Method::POST, "arm-lost", "armed").await;
    assert_cancelled(&f, Window::FiveHour, reset).await;
    assert_eq!(snapshot_queue(&f).await, after);
    auto_resume(&f, Method::POST, "arm-fresh", "armed").await;
    assert_armed(&pool, id, Window::FiveHour, reset).await;
    let armed = jobs(&pool, id).await;
    let new = armed.iter().find(|job| job.state == "pending").unwrap();
    assert_ne!(original.id, new.id);
    assert_eq!(original.run_at, new.run_at);
    assert_eq!(original.payload, new.payload);

    let replayed = queue_events(&f).await;
    let retained = replayed
        .iter()
        .find(|stored| stored.id == event.id)
        .unwrap();
    assert_eq!(retained.payload, event.payload);
    assert_ne!(
        replayed.last().unwrap().payload["auto_resume_arm_revision"],
        retained.payload["auto_resume_arm_revision"]
    );
    assert_revision_changed(&before, &after, &event.payload, "auto_resume_arm_revision");
}
