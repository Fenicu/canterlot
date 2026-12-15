use crate::support::{
    locks::{assert_free, pid, waiting_behind},
    task3::Run,
    task7 as support,
};

use axum::http::Method;
use canterlot_hub::{
    config::LimitsConfig,
    ingest::{Ingest, IngestOutcome, JournalKind},
    limits::{self, DataConfidence, Observation, ObservationSource, Window},
    model::HoldReason,
    session::Registry,
    testkit,
};
use canterlot_proto::worker::v1::{LimitObservation, LimitWindow, record_body::Body};
use chrono::{DateTime, TimeDelta, Utc};
use serde_json::{Value, json};
use sqlx::PgPool;
use support::Fixture;
use uuid::Uuid;

fn start() -> DateTime<Utc> {
    DateTime::from_timestamp_millis(Utc::now().timestamp_millis()).unwrap()
}

async fn put(f: &Fixture, key: &str, body: Value) -> axum::http::StatusCode {
    f.client
        .send(Method::PUT, "/api/v1/limit-settings", Some(key), Some(body))
        .await
        .status
}

async fn reserve(f: &Fixture, value: u16, key: &str) {
    assert_eq!(
        put(
            f,
            key,
            json!({"settings": {"warn_remaining_pct": 20, "danger_remaining_pct": 5, "reserve_remaining_pct": value}})
        )
        .await,
        200
    );
}

async fn observe(f: &Fixture, used: u16, resets_at: DateTime<Utc>, now: DateTime<Utc>) {
    let mut tx = f.pool.begin().await.unwrap();
    limits::record_observation_in_tx(
        &mut tx,
        f.seed.owner_id,
        &Observation {
            provider: "claude".into(),
            account: "owner".into(),
            window: Window::Weekly,
            used_permille: used,
            resets_at: Some(resets_at),
            observed_at: now,
            source: ObservationSource::Session,
            data_confidence: DataConfidence::Exact,
            machine_id: f.seed.machine_id,
            execution_id: None,
        },
        now,
        &LimitsConfig::default(),
        Uuid::now_v7(),
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();
}

async fn reserve_flag(pool: &PgPool) -> bool {
    sqlx::query_scalar(
        "select coalesce((select weekly_reserve_active from provider_limits where provider='claude'),false)",
    )
    .fetch_one(pool)
    .await
    .unwrap()
}

async fn held(f: &Fixture) -> bool {
    let holds: sqlx::types::Json<Vec<HoldReason>> =
        sqlx::query_scalar("select hold_reasons from queue_state where conversation_id=$1")
            .bind(f.seed.conversation_id)
            .fetch_one(&f.pool)
            .await
            .unwrap();
    holds.0.iter().any(
        |hold| matches!(hold, HoldReason::WeeklyReserve { provider, .. } if provider == "claude"),
    )
}

#[tokio::test]
async fn changing_the_reserve_releases_and_holds_immediately() {
    let pool = canterlot_hub::testkit::db().await;
    let f = Fixture::new(pool.clone()).await;
    let now = start();
    let weekly_reset = now + TimeDelta::days(2);
    reserve(&f, 0, "limits-off").await;
    observe(&f, 850, weekly_reset, now).await;
    assert!(!reserve_flag(&pool).await);
    assert!(!held(&f).await);

    // Резерв 20% поднимает порог выше текущего расхода: сессия удерживается без нового показания.
    reserve(&f, 20, "limits-hold").await;
    assert!(reserve_flag(&pool).await);
    assert!(held(&f).await);

    // Отключение резерва снимает удержание тем же путём, что и подтверждённый сброс окна.
    reserve(&f, 0, "limits-release").await;
    assert!(!reserve_flag(&pool).await);
    assert!(!held(&f).await);
}

/// Реальный SJ с первым недельным показанием отсутствующей пары берёт
/// per-pair advisory до очереди разговора: пока контроль держит advisory,
/// очередь этого разговора свободна, а после освобождения факт фиксируется.
#[tokio::test]
async fn weekly_sj_takes_pair_advisory_before_conversation_queue() {
    let pool = testkit::db().await;
    let mut run = Run::new(&pool).await;
    sqlx::query("delete from provider_limits where provider='claude' and account='owner'")
        .execute(&pool)
        .await
        .unwrap();
    let now = Utc::now();
    let now_ms = now.timestamp_millis() as u64;
    let observation = LimitObservation {
        provider: "claude".into(),
        window: LimitWindow::Weekly as i32,
        used_permille: 955,
        resets_at_ms: now_ms + 2 * 24 * 3600 * 1000,
        observed_machine_ms: now_ms,
        account: "owner".into(),
        ..Default::default()
    };
    let batch = run.batch(vec![Body::LimitObserved(observation)]);
    let expected_seq = run.seq;
    let registry = Registry::new(Default::default());
    let _lease = registry.connect_for_tests(run.seed.machine_id, &[]);
    registry.observe_clock(run.seed.machine_id, now_ms, now);
    let ingest = Ingest::new(pool.clone()).with_registry(registry);
    let machine = run.seed.machine_id;
    let credential = run.seed.credential_digest();
    let owner = run.seed.owner_id;
    let conversation = run.seed.conversation_id;
    let journal = run.journal;

    let mut holder = pool.begin().await.unwrap();
    sqlx::query(
        "select pg_advisory_xact_lock(hashtextextended(
            'canterlot:limit-pair:' || $1::text || ':' || $2 || ':' || $3, 0))",
    )
    .bind(owner)
    .bind("claude")
    .bind("owner")
    .execute(&mut *holder)
    .await
    .unwrap();
    let holder_pid = pid(&mut holder).await;
    let send = tokio::spawn(async move {
        ingest
            .apply_batch(machine, &credential, JournalKind::Sj, &batch)
            .await
    });
    waiting_behind(&pool, holder_pid, 1).await;
    // Пока SJ стоит на advisory пары, очередь его разговора ещё не взята.
    assert_free(
        &mut holder,
        "select conversation_id from queue_state where conversation_id=$1 for update nowait",
        conversation,
    )
    .await;
    holder.rollback().await.unwrap();
    let outcome = send.await.unwrap().unwrap();
    assert_eq!(
        outcome,
        IngestOutcome::Committed {
            up_to_seq: expected_seq
        }
    );
    let row: Option<(Option<i32>, bool)> = sqlx::query_as(
        "select weekly_used_permille,weekly_reserve_active from provider_limits
          where provider='claude' and account='owner'",
    )
    .fetch_optional(&pool)
    .await
    .unwrap();
    assert_eq!(
        row,
        Some((Some(955), true)),
        "the weekly fact is stored and the 5% reserve becomes active"
    );
    let cursor: i64 =
        sqlx::query_scalar("select committed_seq from journal_cursors where journal_id=$1")
            .bind(journal)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(cursor, expected_seq as i64);
    let false_status: i64 = sqlx::query_scalar(
        "select count(*) from events
          where kind in ('limit_observation_unmapped','limit_fact_unstamped_dropped')",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(false_status, 0);
    let rule_job: bool = sqlx::query_scalar(
        "select exists(select 1 from scheduled_jobs
          where kind='limit_rule' and state='pending'
            and payload->>'provider'='claude'
            and coalesce(payload->>'account','owner')='owner')",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert!(rule_job, "the enabled reserve schedules its rule job");
}
