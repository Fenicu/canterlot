use super::*;
use canterlot_proto::limits::{valid_go_usage_poll, valid_go_usage_poll_result};
use canterlot_proto::worker::v1::{
    GoUsagePollFailure, GoUsagePollFailureCode, GoUsagePollResult, GoUsagePollSuccess,
    GoUsagePollWindow, GoUsageWindowStatus,
};
use chrono::{DateTime, Duration, Utc};
use sqlx::PgPool;

const OWNER: Uuid = Uuid::from_u128(0x4444_0000_0000_7000_8000_0000_0000_0001);
const OWNER_B: Uuid = Uuid::from_u128(0x4444_0000_0000_7000_8000_0000_0000_0002);
const MACHINE_A: Uuid = Uuid::from_u128(0x4444_0000_0000_7000_8000_0000_0000_0010);
const MACHINE_B: Uuid = Uuid::from_u128(0x4444_0000_0000_7000_8000_0000_0000_0011);
const CONN_A: Uuid = Uuid::from_u128(0x4444_0000_0000_7000_8000_0000_0000_0020);
const CONN_B: Uuid = Uuid::from_u128(0x4444_0000_0000_7000_8000_0000_0000_0021);
const PROFILE_A: Uuid = Uuid::from_u128(0x4444_0000_0000_7000_8000_0000_0000_0030);
const PROFILE_B: Uuid = Uuid::from_u128(0x4444_0000_0000_7000_8000_0000_0000_0031);
const REVISION_A: Uuid = Uuid::from_u128(0x4444_0000_0000_7000_8000_0000_0000_0040);
const REVISION_B: Uuid = Uuid::from_u128(0x4444_0000_0000_7000_8000_0000_0000_0041);
const RESTORE: Uuid = Uuid::from_u128(0x4444_0000_0000_7000_8000_0000_0000_0050);

type TestResult = Result<(), Box<dyn std::error::Error + Send + Sync>>;

fn base() -> DateTime<Utc> {
    DateTime::parse_from_rfc3339("2026-12-17T12:00:00Z")
        .expect("fixed UTC start")
        .with_timezone(&Utc)
}

fn at(seconds: i64) -> DateTime<Utc> {
    base() + Duration::seconds(seconds)
}

fn source(machine: Uuid) -> PollSource {
    PollSource {
        machine_id: machine,
        profile_id: PROFILE_A,
        binding_revision: REVISION_A,
    }
}

fn connection(machine: Uuid, connection_id: Uuid) -> AuthenticatedConnection {
    AuthenticatedConnection {
        machine_id: machine,
        connection_id,
    }
}

fn start_request(
    owner: Uuid,
    account: &str,
    connection: AuthenticatedConnection,
    deadline: DateTime<Utc>,
) -> PollStartRequest {
    PollStartRequest {
        owner_id: owner,
        account: account.to_owned(),
        connection,
        restore_generation: RESTORE,
        reply_deadline: deadline,
    }
}

fn trust(
    owner: Uuid,
    connection: AuthenticatedConnection,
    received_at: DateTime<Utc>,
    next_due_at: DateTime<Utc>,
) -> PollReplyTrust {
    PollReplyTrust {
        owner_id: owner,
        connection,
        restore_generation: RESTORE,
        hub_received_at: received_at,
        next_due_at,
    }
}

fn wire_window(status: WindowStatus, percent: u32, reset: DateTime<Utc>) -> GoUsagePollWindow {
    GoUsagePollWindow {
        status: match status {
            WindowStatus::Ok => GoUsageWindowStatus::Ok as i32,
            WindowStatus::RateLimited => GoUsageWindowStatus::RateLimited as i32,
        },
        percent: Some(percent),
        resets_at_seconds: u64::try_from(reset.timestamp()).expect("positive reset second"),
        resets_at_nanos: reset.timestamp_subsec_nanos(),
    }
}

fn result_with(
    started: &StartedPoll,
    fetched_at: DateTime<Utc>,
    rolling: GoUsagePollWindow,
    weekly: GoUsagePollWindow,
    monthly: GoUsagePollWindow,
) -> GoUsagePollResult {
    let pin = &started.request;
    GoUsagePollResult {
        account: pin.account.clone(),
        profile_id: pin.profile_id.to_string(),
        binding_revision: pin.binding_revision.to_string(),
        attempt: pin.attempt,
        restore_generation: pin.restore_generation.to_string(),
        connection_id: pin.connection_id.to_string(),
        success: Some(GoUsagePollSuccess {
            fetched_at_ms: u64::try_from(fetched_at.timestamp_millis())
                .expect("positive fetched millisecond"),
            rolling: Some(rolling),
            weekly: Some(weekly),
            monthly: Some(monthly),
        }),
        failure: None,
    }
}

fn success_reply(started: &StartedPoll) -> GoUsagePollResult {
    let fetched = at(2);
    result_with(
        started,
        fetched,
        wire_window(WindowStatus::Ok, 30, fetched + Duration::hours(4)),
        wire_window(WindowStatus::RateLimited, 99, fetched + Duration::days(6)),
        wire_window(WindowStatus::Ok, 100, fetched + Duration::days(30)),
    )
}

fn failure_reply(
    started: &StartedPoll,
    code: GoUsagePollFailureCode,
    retry_after_seconds: Option<u32>,
) -> GoUsagePollResult {
    let pin = &started.request;
    GoUsagePollResult {
        account: pin.account.clone(),
        profile_id: pin.profile_id.to_string(),
        binding_revision: pin.binding_revision.to_string(),
        attempt: pin.attempt,
        restore_generation: pin.restore_generation.to_string(),
        connection_id: pin.connection_id.to_string(),
        success: None,
        failure: Some(GoUsagePollFailure {
            code: code as i32,
            retry_after_seconds,
        }),
    }
}

async fn seed(pool: &PgPool) -> TestResult {
    sqlx::query("insert into owners(id) values($1)")
        .bind(OWNER)
        .execute(pool)
        .await?;
    sqlx::query("insert into owners(id) values($1)")
        .bind(OWNER_B)
        .execute(pool)
        .await?;
    for (machine, name) in [(MACHINE_A, "machine-a"), (MACHINE_B, "machine-b")] {
        sqlx::query("insert into machines(id, owner_id, name) values($1,$2,$3)")
            .bind(machine)
            .bind(OWNER)
            .bind(name)
            .execute(pool)
            .await?;
    }
    Ok(())
}

async fn mark_named(pool: &PgPool, owner: Uuid, account: &str) -> TestResult {
    sqlx::query(
        "insert into quota_pair_lifecycle
           (owner_id, provider, account, mode, origin, converted_at, confirmation_id,
            polling_machine_id, updated_at)
         values($1,'opencode',$2,'named','fresh',$3,$4,$5,$3)
         on conflict (owner_id, provider, account) do update set
           mode='named', updated_at=excluded.updated_at",
    )
    .bind(owner)
    .bind(account)
    .bind(at(0))
    .bind(Uuid::now_v7())
    .bind(MACHINE_A)
    .execute(pool)
    .await?;
    Ok(())
}

async fn set_source(
    pool: &PgPool,
    owner: Uuid,
    account: &str,
    source: PollSource,
    now: DateTime<Utc>,
) -> Result<SourceUpdate, sqlx::Error> {
    let mut tx = crate::db::begin(pool).await?;
    let update = set_poll_source_in_tx(&mut tx, owner, account, source, now).await?;
    tx.commit().await?;
    Ok(update)
}

async fn request(
    pool: &PgPool,
    owner: Uuid,
    account: &str,
    now: DateTime<Utc>,
) -> Result<PollDemand, sqlx::Error> {
    let mut tx = crate::db::begin(pool).await?;
    let demand = request_poll_in_tx(&mut tx, owner, account, now).await?;
    tx.commit().await?;
    Ok(demand)
}

async fn start(
    pool: &PgPool,
    request: &PollStartRequest,
    now: DateTime<Utc>,
) -> Result<PollStart, sqlx::Error> {
    let mut tx = crate::db::begin(pool).await?;
    let outcome = start_poll_in_tx(&mut tx, request, now).await?;
    tx.commit().await?;
    Ok(outcome)
}

async fn record(
    pool: &PgPool,
    trust: PollReplyTrust,
    reply: &GoUsagePollResult,
) -> Result<RecordedPollReply, sqlx::Error> {
    let mut tx = crate::db::begin(pool).await?;
    let outcome = record_reply_in_tx(&mut tx, trust, reply).await?;
    tx.commit().await?;
    Ok(outcome)
}

async fn read_state(
    pool: &PgPool,
    owner: Uuid,
    account: &str,
) -> Result<Option<PollState>, sqlx::Error> {
    let mut conn = pool.acquire().await?;
    load_poll_state_in_tx(&mut conn, owner, account).await
}

async fn read_snapshot(
    pool: &PgPool,
    owner: Uuid,
    account: &str,
) -> Result<Option<PublishedSnapshot>, sqlx::Error> {
    let mut conn = pool.acquire().await?;
    load_latest_snapshot_in_tx(&mut conn, owner, account).await
}

async fn history_count(pool: &PgPool, account: &str) -> Result<i64, sqlx::Error> {
    sqlx::query_scalar(
        "select count(*) from limit_snapshots where provider='opencode' and account=$1",
    )
    .bind(account)
    .fetch_one(pool)
    .await
}

fn started(outcome: PollStart) -> StartedPoll {
    match outcome {
        PollStart::Started(started) => started,
        other => panic!("expected started poll, got {other:?}"),
    }
}

fn published(outcome: RecordedPollReply) -> Box<PublishedSnapshot> {
    match outcome {
        RecordedPollReply::Published { snapshot, .. } => snapshot,
        other => panic!("expected published snapshot, got {other:?}"),
    }
}

async fn backend_pid(conn: &mut PgConnection) -> i32 {
    sqlx::query_scalar("select pg_backend_pid()")
        .fetch_one(&mut *conn)
        .await
        .expect("backend pid")
}

async fn waiting_behind(pool: &PgPool, holder: i32, count: i64) {
    for _ in 0..200_000 {
        let waiting: i64 = sqlx::query_scalar(
            "with recursive chain(pid) as (
               select pid from pg_stat_activity
                where datname=current_database() and $1=any(pg_blocking_pids(pid))
               union
               select a.pid from pg_stat_activity a
                 join chain c on c.pid=any(pg_blocking_pids(a.pid))
             ) select count(*) from chain",
        )
        .bind(holder)
        .fetch_one(pool)
        .await
        .expect("blocking count");
        if waiting >= count {
            return;
        }
        tokio::task::yield_now().await;
    }
    panic!("{count} waiting backends never appeared");
}

async fn assert_poll_row_free_without_wait(
    conn: &mut PgConnection,
    owner: Uuid,
    account: &str,
) -> TestResult {
    sqlx::query("select owner_id from go_usage_poll_state where owner_id=$1 and account=$2 for update nowait")
        .bind(owner)
        .bind(account)
        .fetch_one(&mut *conn)
        .await?;
    Ok(())
}

#[tokio::test]
async fn lifecycle_publishes_atomic_snapshot_projection_history_and_forecast() -> TestResult {
    let pool = crate::testkit::db().await;
    seed(&pool).await?;
    mark_named(&pool, OWNER, "account-a").await?;
    let ctx = connection(MACHINE_A, CONN_A);
    set_source(&pool, OWNER, "account-a", source(MACHINE_A), at(0)).await?;
    let first_demand = request(&pool, OWNER, "account-a", at(0)).await?;
    assert!(first_demand.pending_refresh);
    let second_demand = request(&pool, OWNER, "account-a", at(1)).await?;
    assert!(second_demand.pending_refresh);
    let before_start = read_state(&pool, OWNER, "account-a").await?.expect("state");
    assert_eq!(before_start.latest_attempt, 0);
    assert!(before_start.outstanding.is_none());

    let candidates = {
        let mut conn = pool.acquire().await?;
        poll_candidates_in_tx(&mut conn, at(0), 10).await?
    };
    assert_eq!(
        candidates,
        vec![PollCandidate {
            owner_id: OWNER,
            account: "account-a".into(),
        }]
    );

    let first = started(
        start(
            &pool,
            &start_request(OWNER, "account-a", ctx, at(20)),
            at(0),
        )
        .await?,
    );
    assert_eq!(first.request.attempt, 1);
    assert_eq!(first.completion_boundary, 0);
    assert!(valid_go_usage_poll(&first.to_wire()));
    let active = read_state(&pool, OWNER, "account-a").await?.expect("state");
    assert_eq!(active.latest_attempt, 1);
    assert!(!active.pending_refresh);
    assert_eq!(
        active
            .outstanding
            .as_ref()
            .map(|attempt| attempt.request.clone()),
        Some(first.request.clone())
    );

    assert_eq!(
        start(
            &pool,
            &start_request(OWNER, "account-a", ctx, at(20)),
            at(1)
        )
        .await?,
        PollStart::Active { attempt: 1 }
    );
    request(&pool, OWNER, "account-a", at(2)).await?;
    let advanced = {
        let mut tx = crate::db::begin(&pool).await?;
        let outcome =
            advance_completion_and_request_poll_in_tx(&mut tx, OWNER, "account-a", at(3)).await?;
        tx.commit().await?;
        outcome
    };
    assert_eq!(
        advanced,
        CompletionAdvance {
            completion_seq: 1,
            pending_refresh: true,
            active_attempt: Some(1),
        }
    );
    let during_http = read_state(&pool, OWNER, "account-a").await?.expect("state");
    assert_eq!(during_http.completion_seq, 1);
    assert_eq!(during_http.covered_completion_seq, 0);
    assert!(during_http.pending_refresh);
    assert_eq!(
        during_http
            .outstanding
            .as_ref()
            .map(|attempt| attempt.request.clone()),
        Some(first.request.clone())
    );

    let reply = success_reply(&first);
    assert!(valid_go_usage_poll_result(&reply));
    let published_reply = record(&pool, trust(OWNER, ctx, at(5), at(300)), &reply).await?;
    let snapshot = published(published_reply);
    assert_eq!(snapshot.completion_boundary, 0);
    assert_eq!(snapshot.attempt, 1);
    assert_eq!(snapshot.pair, QuotaPair::new("opencode", "account-a")?);
    assert_eq!(snapshot.machine_id, MACHINE_A);
    assert_eq!(snapshot.profile_id, PROFILE_A);
    assert_eq!(snapshot.binding_revision, REVISION_A);
    assert_eq!(snapshot.hub_started_at, at(0));
    assert_eq!(snapshot.worker_fetched_at, at(2));
    assert_eq!(snapshot.hub_received_at, at(5));
    assert_eq!(snapshot.provider_as_of, None);
    assert_eq!(snapshot.rolling.status, WindowStatus::Ok);
    assert_eq!(snapshot.rolling.percent, 30);
    assert_eq!(snapshot.weekly.status, WindowStatus::RateLimited);
    assert_eq!(snapshot.weekly.percent, 99);
    assert_eq!(snapshot.monthly.percent, 100);

    let state = read_state(&pool, OWNER, "account-a").await?.expect("state");
    assert_eq!(state.outstanding, None);
    assert_eq!(state.completion_seq, 1);
    assert_eq!(state.covered_completion_seq, 0);
    assert!(state.pending_refresh);
    assert_eq!(state.last_success_attempt, Some(1));
    assert_eq!(state.last_success_fetched_at, Some(at(2)));
    assert_eq!(state.last_success_received_at, Some(at(5)));
    assert_eq!(state.next_due_at, Some(at(300)));
    assert!(state.last_failure.is_none());
    assert_eq!(
        read_snapshot(&pool, OWNER, "account-a").await?,
        Some(snapshot.as_ref().clone())
    );

    let mut conn = pool.acquire().await?;
    let projection: (Option<i32>, Option<i32>, Option<i32>, String) = sqlx::query_as(
        "select five_hour_used_permille, weekly_used_permille, monthly_used_permille,
                data_confidence
           from provider_limits where provider='opencode' and account='account-a'",
    )
    .fetch_one(&mut *conn)
    .await?;
    assert_eq!(
        projection,
        (Some(300), Some(990), Some(1000), "exact".into())
    );
    assert_eq!(history_count(&pool, "account-a").await?, 3);
    let forecast = crate::limits_forecast::load(
        &mut conn,
        "opencode",
        "account-a",
        crate::limits::Window::FiveHour,
        crate::limits_forecast::Reading {
            used_permille: 300,
            resets_at: Some(at(2) + Duration::hours(4)),
            observed_at: at(2),
        },
        at(2),
    )
    .await?;
    assert!(forecast.is_some(), "projection history must feed forecast");
    drop(conn);

    let not_due = {
        let mut conn = pool.acquire().await?;
        poll_candidates_in_tx(&mut conn, at(299), 10).await?
    };
    assert!(
        not_due.is_empty(),
        "backoff must keep pending demand queued"
    );
    let due = {
        let mut conn = pool.acquire().await?;
        poll_candidates_in_tx(&mut conn, at(300), 10).await?
    };
    assert_eq!(due.len(), 1);
    let second = started(
        start(
            &pool,
            &start_request(OWNER, "account-a", ctx, at(320)),
            at(300),
        )
        .await?,
    );
    assert_eq!(second.request.attempt, 2);
    assert_eq!(second.completion_boundary, 1);
    let consumed = read_state(&pool, OWNER, "account-a").await?.expect("state");
    assert!(!consumed.pending_refresh);
    Ok(())
}

#[tokio::test]
async fn ignored_replies_do_not_refresh_or_consume_attempt() -> TestResult {
    let pool = crate::testkit::db().await;
    seed(&pool).await?;
    let ctx = connection(MACHINE_A, CONN_A);
    set_source(&pool, OWNER, "account-a", source(MACHINE_A), at(0)).await?;
    request(&pool, OWNER, "account-a", at(0)).await?;
    let running = started(
        start(
            &pool,
            &start_request(OWNER, "account-a", ctx, at(20)),
            at(0),
        )
        .await?,
    );
    let reply = success_reply(&running);
    let before = read_state(&pool, OWNER, "account-a").await?.expect("state");

    let mut mismatched = reply.clone();
    mismatched.profile_id = Uuid::from_u128(0x4444_0000_0000_7000_8000_0000_0000_9999).to_string();
    assert_eq!(
        record(&pool, trust(OWNER, ctx, at(5), at(300)), &mismatched).await?,
        RecordedPollReply::Ignored(IgnoreReason::Mismatched)
    );
    let mut old = reply.clone();
    old.attempt = 0;
    assert_eq!(
        record(&pool, trust(OWNER, ctx, at(5), at(300)), &old).await?,
        RecordedPollReply::Ignored(IgnoreReason::OldAttempt)
    );
    let mut wrong_connection = reply.clone();
    wrong_connection.connection_id = CONN_B.to_string();
    assert_eq!(
        record(&pool, trust(OWNER, ctx, at(5), at(300)), &wrong_connection).await?,
        RecordedPollReply::Ignored(IgnoreReason::Mismatched)
    );
    assert_eq!(
        record(
            &pool,
            trust(OWNER, connection(MACHINE_B, CONN_B), at(5), at(300)),
            &reply,
        )
        .await?,
        RecordedPollReply::Ignored(IgnoreReason::WrongContext)
    );
    let unknown = success_reply(&StartedPoll {
        request: PinnedPollRequest {
            account: "account-b".into(),
            ..running.request.clone()
        },
        ..running.clone()
    });
    assert_eq!(
        record(&pool, trust(OWNER, ctx, at(5), at(300)), &unknown).await?,
        RecordedPollReply::Ignored(IgnoreReason::Absent)
    );
    let after = read_state(&pool, OWNER, "account-a").await?.expect("state");
    assert_eq!(after, before);
    assert_eq!(read_snapshot(&pool, OWNER, "account-a").await?, None);
    assert_eq!(history_count(&pool, "account-a").await?, 0);
    Ok(())
}

#[tokio::test]
async fn failures_preserve_last_success_and_coverage_and_respect_retry_after() -> TestResult {
    let pool = crate::testkit::db().await;
    seed(&pool).await?;
    mark_named(&pool, OWNER, "account-a").await?;
    let ctx = connection(MACHINE_A, CONN_A);
    set_source(&pool, OWNER, "account-a", source(MACHINE_A), at(0)).await?;
    request(&pool, OWNER, "account-a", at(0)).await?;
    let first = started(
        start(
            &pool,
            &start_request(OWNER, "account-a", ctx, at(20)),
            at(0),
        )
        .await?,
    );
    let first_snapshot = published(
        record(
            &pool,
            trust(OWNER, ctx, at(5), at(300)),
            &success_reply(&first),
        )
        .await?,
    );
    let first_state = read_state(&pool, OWNER, "account-a").await?.expect("state");
    assert_eq!(first_state.covered_completion_seq, 0);

    let advanced = {
        let mut tx = crate::db::begin(&pool).await?;
        let outcome =
            advance_completion_and_request_poll_in_tx(&mut tx, OWNER, "account-a", at(20)).await?;
        tx.commit().await?;
        outcome
    };
    assert_eq!(advanced.completion_seq, 1);
    assert!(advanced.pending_refresh);
    let second = started(
        start(
            &pool,
            &start_request(OWNER, "account-a", ctx, at(320)),
            at(300),
        )
        .await?,
    );
    assert_eq!(second.completion_boundary, 1);
    let during = {
        let mut tx = crate::db::begin(&pool).await?;
        let outcome =
            advance_completion_and_request_poll_in_tx(&mut tx, OWNER, "account-a", at(301)).await?;
        tx.commit().await?;
        outcome
    };
    assert_eq!(during.completion_seq, 2);
    assert_eq!(during.active_attempt, Some(2));

    let failed = record(
        &pool,
        trust(OWNER, ctx, at(305), at(310)),
        &failure_reply(&second, GoUsagePollFailureCode::RateLimited, Some(600)),
    )
    .await?;
    let next_due = match failed {
        RecordedPollReply::Failed {
            attempt,
            failure,
            next_due_at,
        } => {
            assert_eq!(attempt, 2);
            assert_eq!(
                failure,
                PollFailure::Wire {
                    code: GoUsagePollFailureCode::RateLimited,
                    retry_after_seconds: Some(600),
                }
            );
            next_due_at
        }
        other => panic!("expected typed failure, got {other:?}"),
    };
    assert_eq!(next_due, at(305) + Duration::seconds(600));
    let state = read_state(&pool, OWNER, "account-a").await?.expect("state");
    assert_eq!(state.last_success_attempt, Some(1));
    assert_eq!(state.last_success_received_at, Some(at(5)));
    assert_eq!(state.last_success_fetched_at, Some(at(2)));
    assert_eq!(state.covered_completion_seq, 0);
    assert_eq!(state.completion_seq, 2);
    assert!(state.pending_refresh);
    assert_eq!(state.outstanding, None);
    let failure = state.last_failure.expect("stored failure");
    assert_eq!(failure.attempt, 2);
    assert_eq!(failure.code, "wire_rate_limited");
    assert_eq!(failure.retry_after_seconds, Some(600));
    assert_eq!(
        read_snapshot(&pool, OWNER, "account-a").await?,
        Some(first_snapshot.as_ref().clone())
    );
    assert_eq!(history_count(&pool, "account-a").await?, 3);

    let due = {
        let mut conn = pool.acquire().await?;
        poll_candidates_in_tx(&mut conn, at(304) + Duration::seconds(600), 10).await?
    };
    assert!(due.is_empty(), "retry-after must delay pending demand");
    let due = {
        let mut conn = pool.acquire().await?;
        poll_candidates_in_tx(&mut conn, next_due, 10).await?
    };
    assert_eq!(due.len(), 1);

    let third = started(
        start(
            &pool,
            &start_request(OWNER, "account-a", ctx, next_due + Duration::seconds(20)),
            next_due,
        )
        .await?,
    );
    let fetched = third.hub_started_at + Duration::seconds(2);
    let invalid = result_with(
        &third,
        fetched,
        wire_window(
            WindowStatus::Ok,
            30,
            DateTime::from_timestamp(1, 0).expect("epoch reset"),
        ),
        wire_window(WindowStatus::Ok, 99, fetched + Duration::days(6)),
        wire_window(WindowStatus::Ok, 100, fetched + Duration::days(30)),
    );
    let invalid_outcome = record(
        &pool,
        trust(
            OWNER,
            ctx,
            fetched + Duration::seconds(1),
            fetched + Duration::seconds(300),
        ),
        &invalid,
    )
    .await?;
    assert!(matches!(
        invalid_outcome,
        RecordedPollReply::Failed {
            failure: PollFailure::ResetNotFuture,
            ..
        }
    ));
    let after_invalid = read_state(&pool, OWNER, "account-a").await?.expect("state");
    assert_eq!(after_invalid.last_success_attempt, Some(1));
    assert_eq!(after_invalid.covered_completion_seq, 0);
    assert_eq!(
        read_snapshot(&pool, OWNER, "account-a").await?,
        Some(first_snapshot.as_ref().clone())
    );
    assert_eq!(history_count(&pool, "account-a").await?, 3);
    Ok(())
}

#[tokio::test]
async fn expiry_rotation_and_reconnect_keep_success_and_monotonic_attempts() -> TestResult {
    let pool = crate::testkit::db().await;
    seed(&pool).await?;
    let ctx = connection(MACHINE_A, CONN_A);
    let conn_b = connection(MACHINE_A, CONN_B);
    set_source(&pool, OWNER, "account-a", source(MACHINE_A), at(0)).await?;
    request(&pool, OWNER, "account-a", at(0)).await?;
    let first = started(
        start(
            &pool,
            &start_request(OWNER, "account-a", ctx, at(20)),
            at(0),
        )
        .await?,
    );
    let success = published(
        record(
            &pool,
            trust(OWNER, ctx, at(5), at(30)),
            &success_reply(&first),
        )
        .await?,
    );

    request(&pool, OWNER, "account-a", at(30)).await?;
    let second = started(
        start(
            &pool,
            &start_request(OWNER, "account-a", ctx, at(50)),
            at(30),
        )
        .await?,
    );
    assert_eq!(second.request.attempt, 2);
    let expired_early = {
        let mut tx = crate::db::begin(&pool).await?;
        let outcome =
            expire_poll_attempt_in_tx(&mut tx, OWNER, "account-a", at(50), at(100)).await?;
        tx.commit().await?;
        outcome
    };
    assert!(expired_early.is_none());
    let expired = {
        let mut tx = crate::db::begin(&pool).await?;
        let outcome =
            expire_poll_attempt_in_tx(&mut tx, OWNER, "account-a", at(51), at(100)).await?;
        tx.commit().await?;
        outcome
    };
    assert_eq!(expired.map(|item| item.attempt), Some(2));
    let after_expiry = read_state(&pool, OWNER, "account-a").await?.expect("state");
    assert_eq!(after_expiry.last_success_attempt, Some(1));
    assert_eq!(after_expiry.covered_completion_seq, 0);
    assert_eq!(
        after_expiry
            .last_failure
            .as_ref()
            .map(|failure| failure.code.as_str()),
        Some("reply_timeout")
    );

    request(&pool, OWNER, "account-a", at(100)).await?;
    let third = started(
        start(
            &pool,
            &start_request(OWNER, "account-a", ctx, at(120)),
            at(100),
        )
        .await?,
    );
    assert_eq!(third.request.attempt, 3);
    let invalidated = {
        let mut tx = crate::db::begin(&pool).await?;
        let outcome =
            replace_connection_invalidate_in_tx(&mut tx, MACHINE_A, CONN_B, at(101)).await?;
        tx.commit().await?;
        outcome
    };
    assert_eq!(
        invalidated,
        vec![InvalidatedPoll {
            owner_id: OWNER,
            account: "account-a".into(),
            attempt: 3,
        }]
    );
    let replaced = read_state(&pool, OWNER, "account-a").await?.expect("state");
    assert_eq!(replaced.outstanding, None);
    assert_eq!(replaced.latest_attempt, 3);
    assert!(replaced.pending_refresh);
    assert_eq!(replaced.last_success_attempt, Some(1));
    assert_eq!(replaced.covered_completion_seq, 0);
    assert_eq!(
        replaced
            .last_failure
            .as_ref()
            .map(|failure| failure.code.as_str()),
        Some("connection_replaced")
    );

    let fourth = started(
        start(
            &pool,
            &start_request(OWNER, "account-a", conn_b, at(121)),
            at(101),
        )
        .await?,
    );
    assert_eq!(fourth.request.attempt, 4);
    assert_eq!(fourth.request.connection_id, CONN_B);
    let rotated = PollSource {
        machine_id: MACHINE_A,
        profile_id: PROFILE_B,
        binding_revision: REVISION_B,
    };
    let update = set_source(&pool, OWNER, "account-a", rotated, at(102)).await?;
    assert_eq!(
        update,
        SourceUpdate {
            changed: true,
            invalidated_attempt: Some(4),
        }
    );
    let old_reply = success_reply(&fourth);
    assert!(matches!(
        record(&pool, trust(OWNER, conn_b, at(105), at(300)), &old_reply,).await?,
        RecordedPollReply::Ignored(IgnoreReason::AlreadySettled)
    ));
    let after_rotation = read_state(&pool, OWNER, "account-a").await?.expect("state");
    assert_eq!(after_rotation.outstanding, None);
    assert_eq!(after_rotation.latest_attempt, 4);
    assert!(after_rotation.pending_refresh);
    assert_eq!(after_rotation.last_success_attempt, Some(1));
    assert_eq!(
        read_snapshot(&pool, OWNER, "account-a").await?,
        Some(success.as_ref().clone())
    );
    let fifth = started(
        start(
            &pool,
            &start_request(OWNER, "account-a", conn_b, at(122)),
            at(102),
        )
        .await?,
    );
    assert_eq!(fifth.request.attempt, 5);
    assert_eq!(fifth.request.profile_id, PROFILE_B);
    assert_eq!(fifth.request.binding_revision, REVISION_B);
    Ok(())
}

#[tokio::test]
async fn independent_pairs_and_wrong_machine_are_isolated() -> TestResult {
    let pool = crate::testkit::db().await;
    seed(&pool).await?;
    let conn_a = connection(MACHINE_A, CONN_A);
    let conn_b = connection(MACHINE_B, CONN_B);
    set_source(&pool, OWNER, "account-a", source(MACHINE_A), at(0)).await?;
    set_source(&pool, OWNER, "account-b", source(MACHINE_B), at(0)).await?;
    request(&pool, OWNER, "account-a", at(0)).await?;
    request(&pool, OWNER, "account-b", at(0)).await?;

    let wrong_start = start(
        &pool,
        &start_request(OWNER, "account-a", conn_b, at(20)),
        at(0),
    )
    .await;
    assert!(wrong_start.is_err());

    let poll_a = started(
        start(
            &pool,
            &start_request(OWNER, "account-a", conn_a, at(20)),
            at(0),
        )
        .await?,
    );
    let poll_b = started(
        start(
            &pool,
            &start_request(OWNER, "account-b", conn_b, at(20)),
            at(0),
        )
        .await?,
    );
    assert_eq!(poll_a.request.attempt, 1);
    assert_eq!(poll_b.request.attempt, 1);
    let failed_a = record(
        &pool,
        trust(OWNER, conn_a, at(5), at(300)),
        &failure_reply(&poll_a, GoUsagePollFailureCode::Unauthorized, None),
    )
    .await?;
    assert!(matches!(failed_a, RecordedPollReply::Failed { .. }));
    let reply_b = success_reply(&poll_b);
    let snapshot_b =
        published(record(&pool, trust(OWNER, conn_b, at(5), at(300)), &reply_b).await?);
    assert_eq!(snapshot_b.pair, QuotaPair::new("opencode", "account-b")?);
    assert_eq!(snapshot_b.machine_id, MACHINE_B);
    assert_eq!(
        read_snapshot(&pool, OWNER, "account-a").await?,
        None,
        "failure of A must not create a snapshot for B or replace it"
    );
    let state_a = read_state(&pool, OWNER, "account-a")
        .await?
        .expect("state a");
    let state_b = read_state(&pool, OWNER, "account-b")
        .await?
        .expect("state b");
    assert!(!state_a.pending_refresh);
    assert_eq!(
        state_a
            .last_failure
            .as_ref()
            .map(|failure| failure.code.as_str()),
        Some("wire_unauthorized")
    );
    assert_eq!(state_b.last_failure, None);
    assert_eq!(state_b.last_success_attempt, Some(1));
    Ok(())
}

#[tokio::test]
async fn candidate_read_and_pair_lock_order_use_blocking_pids_and_nowait() -> TestResult {
    let pool = crate::testkit::db().await;
    seed(&pool).await?;
    let ctx = connection(MACHINE_A, CONN_A);
    set_source(&pool, OWNER, "account-a", source(MACHINE_A), at(0)).await?;
    request(&pool, OWNER, "account-a", at(0)).await?;

    // Чтение кандидатов не ждёт строку опроса, запертую другой транзакцией.
    let mut locked_poll = crate::db::begin(&pool).await?;
    sqlx::query(
        "select owner_id from go_usage_poll_state
          where owner_id=$1 and account='account-a' for update",
    )
    .bind(OWNER)
    .fetch_one(&mut *locked_poll)
    .await?;
    let pool_read = pool.clone();
    let candidates = tokio::time::timeout(std::time::Duration::from_secs(2), async move {
        let mut conn = pool_read.acquire().await?;
        poll_candidates_in_tx(&mut conn, at(0), 10).await
    })
    .await
    .map_err(|_| sqlx::Error::Protocol("candidate read blocked on poll row".into()))??;
    assert_eq!(candidates.len(), 1);
    locked_poll.rollback().await?;

    // Замок пары берётся раньше строки опроса: пока start ждёт пару, строка опроса
    // свободна для NOWAIT, а сам start действительно стоит в pg_blocking_pids.
    let mut barrier = crate::db::begin(&pool).await?;
    sqlx::query(
        "select provider from provider_limits
          where provider='opencode' and account='account-a' for update",
    )
    .fetch_one(&mut *barrier)
    .await?;
    let holder = backend_pid(&mut barrier).await;
    let pool_start = pool.clone();
    let start_task = tokio::spawn(async move {
        let mut tx = crate::db::begin(&pool_start).await?;
        let outcome = start_poll_in_tx(
            &mut tx,
            &start_request(OWNER, "account-a", ctx, at(20)),
            at(0),
        )
        .await?;
        tx.commit().await?;
        Ok::<_, sqlx::Error>(outcome)
    });
    waiting_behind(&pool, holder, 1).await;
    assert_poll_row_free_without_wait(&mut barrier, OWNER, "account-a").await?;
    barrier.rollback().await?;
    let outcome = start_task.await??;
    assert!(matches!(outcome, PollStart::Started(_)));

    // Сверка порядка: смена источника и завершение одновременно не ломают
    // инварианты покрытия и сохраняют потребность.
    let active = read_state(&pool, OWNER, "account-a").await?.expect("state");
    assert_eq!(active.latest_attempt, 1);
    Ok(())
}

#[tokio::test]
async fn concurrent_completion_and_reply_settle_preserve_newer_demand() -> TestResult {
    let pool = crate::testkit::db().await;
    seed(&pool).await?;
    let ctx = connection(MACHINE_A, CONN_A);
    set_source(&pool, OWNER, "account-a", source(MACHINE_A), at(0)).await?;
    request(&pool, OWNER, "account-a", at(0)).await?;
    let running = started(
        start(
            &pool,
            &start_request(OWNER, "account-a", ctx, at(20)),
            at(0),
        )
        .await?,
    );
    let reply = success_reply(&running);
    let barrier = std::sync::Arc::new(tokio::sync::Barrier::new(2));
    let pool_a = pool.clone();
    let barrier_a = std::sync::Arc::clone(&barrier);
    let advance_task = tokio::spawn(async move {
        let mut tx = crate::db::begin(&pool_a).await?;
        barrier_a.wait().await;
        let outcome =
            advance_completion_and_request_poll_in_tx(&mut tx, OWNER, "account-a", at(1)).await?;
        tx.commit().await?;
        Ok::<_, sqlx::Error>(outcome)
    });
    let pool_b = pool.clone();
    let barrier_b = std::sync::Arc::clone(&barrier);
    let settle_task = tokio::spawn(async move {
        let mut tx = crate::db::begin(&pool_b).await?;
        barrier_b.wait().await;
        let outcome =
            record_reply_in_tx(&mut tx, trust(OWNER, ctx, at(5), at(300)), &reply).await?;
        tx.commit().await?;
        Ok::<_, sqlx::Error>(outcome)
    });
    let advanced = advance_task.await??;
    let settled = settle_task.await??;
    assert_eq!(advanced.completion_seq, 1);
    assert!(matches!(settled, RecordedPollReply::Published { .. }));
    let state = read_state(&pool, OWNER, "account-a").await?.expect("state");
    assert_eq!(state.completion_seq, 1);
    assert_eq!(state.covered_completion_seq, 0);
    assert!(state.pending_refresh);
    assert_eq!(state.latest_attempt, 1);
    assert_eq!(state.outstanding, None);
    let snapshot = read_snapshot(&pool, OWNER, "account-a")
        .await?
        .expect("snapshot");
    assert_eq!(snapshot.completion_boundary, 0);
    Ok(())
}

async fn stored_hard_code(
    pool: &PgPool,
    owner: Uuid,
    account: &str,
) -> Result<Option<String>, sqlx::Error> {
    sqlx::query_scalar(
        "select hard_failure_code from go_usage_poll_state
          where owner_id=$1 and provider='opencode' and account=$2",
    )
    .bind(owner)
    .bind(account)
    .fetch_one(pool)
    .await
}

#[tokio::test]
async fn hard_auth_failure_persists_timeout_source_invalidation_and_ignored_replies() -> TestResult
{
    let pool = crate::testkit::db().await;
    seed(&pool).await?;
    let conn_a = connection(MACHINE_A, CONN_A);
    set_source(&pool, OWNER, "account-a", source(MACHINE_A), at(0)).await?;
    request(&pool, OWNER, "account-a", at(0)).await?;
    let baseline = started(
        start(
            &pool,
            &start_request(OWNER, "account-a", conn_a, at(20)),
            at(0),
        )
        .await?,
    );
    published(
        record(
            &pool,
            trust(OWNER, conn_a, at(5), at(300)),
            &success_reply(&baseline),
        )
        .await?,
    );
    assert_eq!(stored_hard_code(&pool, OWNER, "account-a").await?, None);

    request(&pool, OWNER, "account-a", at(300)).await?;
    let denied = started(
        start(
            &pool,
            &start_request(OWNER, "account-a", conn_a, at(320)),
            at(300),
        )
        .await?,
    );
    record(
        &pool,
        trust(OWNER, conn_a, at(305), at(310)),
        &failure_reply(&denied, GoUsagePollFailureCode::Unauthorized, None),
    )
    .await?;
    assert_eq!(
        stored_hard_code(&pool, OWNER, "account-a").await?,
        Some("wire_unauthorized".into())
    );

    request(&pool, OWNER, "account-a", at(310)).await?;
    let timed_out = started(
        start(
            &pool,
            &start_request(OWNER, "account-a", conn_a, at(330)),
            at(310),
        )
        .await?,
    );
    record(
        &pool,
        trust(OWNER, conn_a, at(315), at(320)),
        &failure_reply(&timed_out, GoUsagePollFailureCode::Timeout, None),
    )
    .await?;
    let state = read_state(&pool, OWNER, "account-a").await?.expect("state");
    assert_eq!(
        state
            .last_failure
            .as_ref()
            .map(|failure| failure.code.as_str()),
        Some("wire_timeout"),
        "latest poll reporting stays accurate after timeout"
    );
    assert_eq!(
        stored_hard_code(&pool, OWNER, "account-a").await?,
        Some("wire_unauthorized".into()),
        "transient timeout must not clear the hard auth denial"
    );
    assert!(matches!(
        crate::go_accounts::hard_access_block_from_state(Some(&state)),
        Some(crate::session_tools::go_selection::HardAccessBlock::AuthUnavailable)
    ));

    request(&pool, OWNER, "account-a", at(320)).await?;
    let old_source_poll = started(
        start(
            &pool,
            &start_request(OWNER, "account-a", conn_a, at(340)),
            at(320),
        )
        .await?,
    );
    let rotated = PollSource {
        machine_id: MACHINE_A,
        profile_id: PROFILE_B,
        binding_revision: REVISION_B,
    };
    set_source(&pool, OWNER, "account-a", rotated, at(325)).await?;
    let stale_reply = record(
        &pool,
        trust(OWNER, conn_a, at(330), at(600)),
        &success_reply(&old_source_poll),
    )
    .await?;
    assert!(matches!(
        stale_reply,
        RecordedPollReply::Ignored(IgnoreReason::AlreadySettled)
    ));
    let state = read_state(&pool, OWNER, "account-a").await?.expect("state");
    assert_eq!(
        state
            .last_failure
            .as_ref()
            .map(|failure| failure.code.as_str()),
        Some("source_changed")
    );
    assert_eq!(
        stored_hard_code(&pool, OWNER, "account-a").await?,
        Some("wire_unauthorized".into()),
        "stale old-source reply and internal source_changed preserve hard denial"
    );

    request(&pool, OWNER, "account-a", at(326)).await?;
    let matching_poll = started(
        start(
            &pool,
            &start_request(OWNER, "account-a", conn_a, at(346)),
            at(326),
        )
        .await?,
    );
    let matching_fetched = matching_poll.hub_started_at + Duration::seconds(2);
    let matching_success = result_with(
        &matching_poll,
        matching_fetched,
        wire_window(WindowStatus::Ok, 30, matching_fetched + Duration::hours(4)),
        wire_window(
            WindowStatus::RateLimited,
            99,
            matching_fetched + Duration::days(6),
        ),
        wire_window(WindowStatus::Ok, 100, matching_fetched + Duration::days(30)),
    );
    let mut wrong_source = matching_success.clone();
    wrong_source.profile_id = PROFILE_A.to_string();
    let wrong_reply = record(&pool, trust(OWNER, conn_a, at(331), at(600)), &wrong_source).await?;
    assert!(matches!(
        wrong_reply,
        RecordedPollReply::Ignored(IgnoreReason::Mismatched)
    ));
    assert_eq!(
        stored_hard_code(&pool, OWNER, "account-a").await?,
        Some("wire_unauthorized".into()),
        "wrong-source reply must not clear the hard denial"
    );

    let recovered = record(
        &pool,
        trust(OWNER, conn_a, at(332), at(600)),
        &matching_success,
    )
    .await?;
    assert!(matches!(recovered, RecordedPollReply::Published { .. }));
    let state = read_state(&pool, OWNER, "account-a").await?.expect("state");
    assert!(state.last_failure.is_none());
    assert_eq!(stored_hard_code(&pool, OWNER, "account-a").await?, None);
    assert_eq!(
        crate::go_accounts::hard_access_block_from_state(Some(&state)),
        None
    );
    Ok(())
}

#[tokio::test]
async fn hard_failure_is_pair_isolated_and_timeout_alone_is_not_hard() -> TestResult {
    let pool = crate::testkit::db().await;
    seed(&pool).await?;
    let conn_a = connection(MACHINE_A, CONN_A);
    let conn_b = connection(MACHINE_B, CONN_B);
    set_source(&pool, OWNER, "account-a", source(MACHINE_A), at(0)).await?;
    set_source(&pool, OWNER, "account-b", source(MACHINE_B), at(0)).await?;
    request(&pool, OWNER, "account-a", at(0)).await?;
    request(&pool, OWNER, "account-b", at(0)).await?;
    let poll_a = started(
        start(
            &pool,
            &start_request(OWNER, "account-a", conn_a, at(20)),
            at(0),
        )
        .await?,
    );
    let poll_b = started(
        start(
            &pool,
            &start_request(OWNER, "account-b", conn_b, at(20)),
            at(0),
        )
        .await?,
    );
    record(
        &pool,
        trust(OWNER, conn_a, at(5), at(300)),
        &failure_reply(&poll_a, GoUsagePollFailureCode::Unauthorized, None),
    )
    .await?;
    record(
        &pool,
        trust(OWNER, conn_b, at(5), at(300)),
        &failure_reply(&poll_b, GoUsagePollFailureCode::Timeout, None),
    )
    .await?;
    let state_a = read_state(&pool, OWNER, "account-a")
        .await?
        .expect("state a");
    let state_b = read_state(&pool, OWNER, "account-b")
        .await?
        .expect("state b");
    assert!(matches!(
        crate::go_accounts::hard_access_block_from_state(Some(&state_a)),
        Some(crate::session_tools::go_selection::HardAccessBlock::AuthUnavailable)
    ));
    assert_eq!(
        crate::go_accounts::hard_access_block_from_state(Some(&state_b)),
        None,
        "timeout alone must not be hard access"
    );
    assert_eq!(stored_hard_code(&pool, OWNER, "account-b").await?, None);

    request(&pool, OWNER, "account-b", at(300)).await?;
    let recovered_b = started(
        start(
            &pool,
            &start_request(OWNER, "account-b", conn_b, at(320)),
            at(300),
        )
        .await?,
    );
    let published_b = published(
        record(
            &pool,
            trust(OWNER, conn_b, at(305), at(600)),
            &success_reply(&recovered_b),
        )
        .await?,
    );
    assert_eq!(published_b.pair, QuotaPair::new("opencode", "account-b")?);
    assert_eq!(
        stored_hard_code(&pool, OWNER, "account-a").await?,
        Some("wire_unauthorized".into()),
        "pair B success must not clear pair A hard denial"
    );

    request(&pool, OWNER, "account-b", at(600)).await?;
    let _outstanding_b = started(
        start(
            &pool,
            &start_request(OWNER, "account-b", conn_b, at(620)),
            at(600),
        )
        .await?,
    );
    let clean_rotation = PollSource {
        machine_id: MACHINE_B,
        profile_id: PROFILE_B,
        binding_revision: REVISION_B,
    };
    set_source(&pool, OWNER, "account-b", clean_rotation, at(605)).await?;
    let state_b = read_state(&pool, OWNER, "account-b")
        .await?
        .expect("state b");
    assert_eq!(
        state_b
            .last_failure
            .as_ref()
            .map(|failure| failure.code.as_str()),
        Some("source_changed")
    );
    assert_eq!(
        stored_hard_code(&pool, OWNER, "account-b").await?,
        None,
        "internal source_changed is not by itself an auth denial"
    );
    assert_eq!(
        crate::go_accounts::hard_access_block_from_state(Some(&state_b)),
        None
    );
    Ok(())
}

#[tokio::test]
async fn provenance_rechecks_named_polling_machine() -> TestResult {
    let pool = crate::testkit::db().await;
    seed(&pool).await?;
    let account = "provenance";
    mark_named(&pool, OWNER, account).await?;
    set_source(&pool, OWNER, account, source(MACHINE_A), at(0)).await?;
    request(&pool, OWNER, account, at(0)).await?;

    let poll = start_request(OWNER, account, connection(MACHINE_A, CONN_A), at(30));
    sqlx::query("update quota_pair_lifecycle set polling_machine_id=$1 where owner_id=$2")
        .bind(MACHINE_B)
        .bind(OWNER)
        .execute(&pool)
        .await?;
    assert!(matches!(
        start(&pool, &poll, at(0)).await?,
        PollStart::SourceMissing
    ));

    sqlx::query("update quota_pair_lifecycle set polling_machine_id=$1 where owner_id=$2")
        .bind(MACHINE_A)
        .bind(OWNER)
        .execute(&pool)
        .await?;
    assert!(matches!(
        start(&pool, &poll, at(0)).await?,
        PollStart::Started(_)
    ));
    Ok(())
}

async fn strict_provenance(
    pool: &PgPool,
    owner: Uuid,
    account: &str,
    attempt: u64,
) -> TestResultBool {
    let mut tx = crate::db::begin(pool).await?;
    lock_poll_pair_in_tx(&mut tx, owner, account).await?;
    let matches = has_current_named_provenance_in_tx(&mut tx, owner, account, attempt).await?;
    tx.rollback().await?;
    Ok(matches)
}

type TestResultBool = Result<bool, Box<dyn std::error::Error + Send + Sync>>;

#[tokio::test]
async fn provenance_trial_held_at_activation_then_named_success() -> TestResult {
    let pool = crate::testkit::db().await;
    seed(&pool).await?;
    let account = "provenance";
    let ctx = connection(MACHINE_A, CONN_A);
    sqlx::query(
        "insert into installation(installation_id, restore_generation, owner_id)
                 values(gen_random_uuid(), $1, $2)",
    )
    .bind(RESTORE)
    .bind(OWNER)
    .execute(&pool)
    .await?;
    sqlx::query("insert into go_account_revisions(machine_id, account, revision) values($1,$2,1)")
        .bind(MACHINE_A)
        .bind(account)
        .execute(&pool)
        .await?;
    sqlx::query(
        "insert into go_profile_sources
        (machine_id, account, profile_id, binding_revision, source_state,
         account_revision, connection_id, restore_generation)
        values($1,$2,$3,$4,'ready',1,$5,$6)",
    )
    .bind(MACHINE_A)
    .bind(account)
    .bind(PROFILE_A)
    .bind(REVISION_A)
    .bind(CONN_A)
    .bind(RESTORE)
    .execute(&pool)
    .await?;
    set_source(&pool, OWNER, account, source(MACHINE_A), at(0)).await?;
    request(&pool, OWNER, account, at(0)).await?;
    let candidate = {
        let mut conn = pool.acquire().await?;
        poll_scan_page_in_tx(&mut conn, at(0), None, 1)
            .await?
            .remove(0)
    };
    let trial = started(start(&pool, &start_request(OWNER, account, ctx, at(30)), at(0)).await?);
    mark_named(&pool, OWNER, account).await?;
    let (epoch, floor, activated_at, confirmation): (Uuid, i64, DateTime<Utc>, Uuid) =
        sqlx::query_as(
            "select activation_epoch, activation_attempt_floor, activation_established_at, confirmation_id
               from quota_pair_lifecycle where owner_id=$1 and account=$2",
        )
        .bind(OWNER)
        .bind(account)
        .fetch_one(&pool)
        .await?;
    assert_eq!(floor, 1);

    assert!(matches!(
        record(
            &pool,
            trust(OWNER, ctx, at(3), at(300)),
            &success_reply(&trial)
        )
        .await?,
        RecordedPollReply::Published { .. }
    ));
    assert!(!strict_provenance(&pool, OWNER, account, trial.request.attempt).await?);
    assert_eq!(
        read_snapshot(&pool, OWNER, account).await?.unwrap().attempt,
        1
    );

    let now = activated_at + Duration::seconds(301);
    let next = start_request(OWNER, account, ctx, now + Duration::seconds(30));
    let mut tx = crate::db::begin(&pool).await?;
    assert!(matches!(
        start_scheduled_poll_in_tx(&mut tx, &next, now, StdDuration::from_secs(300), &candidate)
            .await?,
        PollStart::NotDue
    ));
    tx.rollback().await?;

    let named = started(start(&pool, &next, now).await?);
    let fetched = now + Duration::seconds(2);
    let success = result_with(
        &named,
        fetched,
        wire_window(WindowStatus::Ok, 30, fetched + Duration::hours(4)),
        wire_window(WindowStatus::Ok, 30, fetched + Duration::days(6)),
        wire_window(WindowStatus::Ok, 30, fetched + Duration::days(29)),
    );
    let received = now + Duration::seconds(3);
    assert!(matches!(
        record(
            &pool,
            trust(OWNER, ctx, received, now + Duration::seconds(300)),
            &success
        )
        .await?,
        RecordedPollReply::Published { .. }
    ));
    assert!(strict_provenance(&pool, OWNER, account, 2).await?);
    assert!(!strict_provenance(&pool, OWNER_B, account, 2).await?);
    assert!(!strict_provenance(&pool, OWNER, "alias", 2).await?);

    let late = failure_reply(&trial, GoUsagePollFailureCode::ServerError, None);
    assert!(matches!(
        record(&pool, trust(OWNER, ctx, received, received), &late).await?,
        RecordedPollReply::Ignored(_)
    ));
    assert!(strict_provenance(&pool, OWNER, account, 2).await?);

    assert!(matches!(
        record(
            &pool,
            trust(OWNER, ctx, received, received),
            &success_reply(&trial)
        )
        .await?,
        RecordedPollReply::Ignored(_)
    ));

    let mut tx = crate::db::begin(&pool).await?;
    lock_poll_pair_in_tx(&mut tx, OWNER, account).await?;
    sqlx::query("update go_account_revisions set revision=2 where machine_id=$1")
        .bind(MACHINE_A)
        .execute(&mut *tx)
        .await?;
    assert!(!has_current_named_provenance_in_tx(&mut tx, OWNER, account, 2).await?);
    tx.rollback().await?;
    assert!(strict_provenance(&pool, OWNER, account, 2).await?);

    let mut tx = crate::db::begin(&pool).await?;
    lock_poll_pair_in_tx(&mut tx, OWNER, account).await?;
    sqlx::query("update installation set restore_generation=gen_random_uuid()")
        .execute(&mut *tx)
        .await?;
    assert!(!has_current_named_provenance_in_tx(&mut tx, OWNER, account, 2).await?);
    tx.rollback().await?;
    assert!(strict_provenance(&pool, OWNER, account, 2).await?);

    sqlx::query(
        "update quota_pair_lifecycle set confirmation_id=gen_random_uuid() where owner_id=$1",
    )
    .bind(OWNER)
    .execute(&pool)
    .await?;
    assert!(!strict_provenance(&pool, OWNER, account, 2).await?);

    sqlx::query(
        "update quota_pair_lifecycle
            set mode='legacy', converted_at=null, confirmation_id=null, polling_machine_id=null
          where owner_id=$1",
    )
    .bind(OWNER)
    .execute(&pool)
    .await?;
    sqlx::query(
        "update quota_pair_lifecycle
            set mode='named', converted_at=$2, confirmation_id=$3, polling_machine_id=$4
          where owner_id=$1",
    )
    .bind(OWNER)
    .bind(at(0))
    .bind(confirmation)
    .bind(MACHINE_A)
    .execute(&pool)
    .await?;
    let (new_epoch, new_floor): (Uuid, i64) = sqlx::query_as(
        "select activation_epoch, activation_attempt_floor from quota_pair_lifecycle where owner_id=$1",
    )
    .bind(OWNER)
    .fetch_one(&pool)
    .await?;
    assert_ne!(new_epoch, epoch);
    assert_eq!(new_floor, 2);
    assert!(!strict_provenance(&pool, OWNER, account, 2).await?);
    Ok(())
}

#[sqlx::test(migrations = false)]
async fn provenance_migration_seals_legacy_attempts_and_rejects_downgrade(
    pool: PgPool,
) -> TestResult {
    let through = |version| sqlx::migrate::Migrator {
        migrations: crate::db::MIGRATOR
            .iter()
            .filter(|migration| migration.version <= version)
            .cloned()
            .collect::<Vec<_>>()
            .into(),
        ..sqlx::migrate::Migrator::DEFAULT
    };
    let old = through(213);
    old.run(&pool).await?;
    seed(&pool).await?;
    let account = "upgrade";
    mark_named(&pool, OWNER, account).await?;
    sqlx::query(
        "insert into go_usage_poll_state(owner_id, provider, account, latest_attempt)
                 values($1,'opencode',$2,7)",
    )
    .bind(OWNER)
    .bind(account)
    .execute(&pool)
    .await?;
    through(214).run(&pool).await?;
    let previous = through(216);
    previous.run(&pool).await?;
    let reservation_schema = through(217);
    reservation_schema.run(&pool).await?;
    assert_eq!(
        crate::db::schema_newer_than(&pool, &previous).await?,
        Some(crate::db::SchemaNewer { from: 217, to: 216 })
    );
    assert!(matches!(
        previous.run(&pool).await,
        Err(sqlx::migrate::MigrateError::VersionMissing(217))
    ));
    let fixture = crate::testkit::seed(&pool).await;
    let execution = Uuid::now_v7();
    let anchor = Uuid::now_v7();
    sqlx::query(
        "with execution as (
           insert into executions(id,conversation_id,generation,state) values($1,$2,1,'created')
          returning id
         ), command as (
           insert into commands(id,conversation_id,execution_id,execution_generation,machine_id,
                                kind,payload,delivery_state,dispatch_attempt)
           select $3,$2,id,1,$4,'go_native_start','{}','native_reserved',1 from execution
           returning *
         )
         insert into go_native_reservations
           (command_id,owner_id,operation_id,conversation_id,execution_id,execution_generation,
            machine_id,harness,binding,activation_epoch,confirmation_id,provenance,start_anchor)
         select cmd.id,c.owner_id,gen_random_uuid(),c.id,cmd.execution_id,1,cmd.machine_id,
                c.harness,decode('00','hex'),gen_random_uuid(),gen_random_uuid(),'{}',true
         from command cmd join conversations c on c.id=cmd.conversation_id",
    )
    .bind(execution)
    .bind(fixture.conversation_id)
    .bind(anchor)
    .bind(fixture.machine_id)
    .execute(&pool)
    .await?;
    let mixed = Uuid::now_v7();
    sqlx::query(
        "insert into commands (id,machine_id,conversation_id,execution_id,execution_generation,
                               kind,payload,delivery_state)
         values($1,$2,$3,$4,1,'compact_session','{}','pending')",
    )
    .bind(mixed)
    .bind(fixture.machine_id)
    .bind(fixture.conversation_id)
    .bind(execution)
    .execute(&pool)
    .await?;
    let mut migration = crate::db::begin(&pool).await?;
    let denied = sqlx::raw_sql(include_str!(
        "../../../migrations/0218_go_native_execution_exclusion.sql"
    ))
    .execute(&mut *migration)
    .await;
    assert!(
        matches!(&denied, Err(sqlx::Error::Database(err))
            if err.is_check_violation() && err.constraint() == Some("go_native_mode_conflict")),
        "{denied:?}"
    );
    migration.rollback().await?;
    assert!(
        crate::db::schema_newer_than(&pool, &reservation_schema)
            .await?
            .is_none()
    );
    sqlx::query("delete from commands where id=$1")
        .bind(mixed)
        .execute(&pool)
        .await?;
    let exclusion_schema = through(218);
    exclusion_schema.run(&pool).await?;
    let preserved: Uuid =
        sqlx::query_scalar("select command_id from go_native_reservations where execution_id=$1")
            .bind(execution)
            .fetch_one(&pool)
            .await?;
    assert_eq!(preserved, anchor);
    assert_eq!(
        crate::db::schema_newer_than(&pool, &reservation_schema).await?,
        Some(crate::db::SchemaNewer { from: 218, to: 217 })
    );
    assert!(matches!(
        reservation_schema.run(&pool).await,
        Err(sqlx::migrate::MigrateError::VersionMissing(218))
    ));
    assert_eq!(
        crate::db::schema_newer_than(&pool, &old).await?,
        Some(crate::db::SchemaNewer { from: 218, to: 213 })
    );
    assert!(matches!(
        old.run(&pool).await,
        Err(sqlx::migrate::MigrateError::VersionMissing(_))
    ));
    through(219).run(&pool).await?;
    let (preserved, proven): (Uuid, bool) = sqlx::query_as(
        "select command_id, authority_actor is not null or authority_initiator is not null
                            or authority_origin is not null or authority_selection is not null
                            or authority_grant_id is not null
           from go_native_reservations where execution_id=$1",
    )
    .bind(execution)
    .fetch_one(&pool)
    .await?;
    assert_eq!((preserved, proven), (anchor, false));
    assert_eq!(
        crate::db::schema_newer_than(&pool, &exclusion_schema).await?,
        Some(crate::db::SchemaNewer { from: 219, to: 218 })
    );
    assert!(matches!(
        exclusion_schema.run(&pool).await,
        Err(sqlx::migrate::MigrateError::VersionMissing(219))
    ));
    let (floor, provenance_attempt): (i64, Option<i64>) = sqlx::query_as(
        "select l.activation_attempt_floor, p.attempt_provenance_attempt
           from quota_pair_lifecycle l join go_usage_poll_state p using(owner_id, provider, account)
          where l.owner_id=$1 and l.account=$2",
    )
    .bind(OWNER)
    .bind(account)
    .fetch_one(&pool)
    .await?;
    assert_eq!((floor, provenance_attempt), (7, None));
    mark_named(&pool, OWNER, "legacy-writer").await?;
    assert!(!strict_provenance(&pool, OWNER, account, 7).await?);
    let reservation_before: serde_json::Value =
        sqlx::query_scalar("select to_jsonb(r) from go_native_reservations r where command_id=$1")
            .bind(anchor)
            .fetch_one(&pool)
            .await?;
    through(220).run(&pool).await?;
    let (reservation_after, anonymous): (serde_json::Value, i64) = sqlx::query_as(
        "select to_jsonb(r), (select count(*) from go_purged_paid_workload)
           from go_native_reservations r where command_id=$1",
    )
    .bind(anchor)
    .fetch_one(&pool)
    .await?;
    assert_eq!(reservation_after, reservation_before);
    assert_eq!(anonymous, 0);
    let authority_schema = through(219);
    assert_eq!(
        crate::db::schema_newer_than(&pool, &authority_schema).await?,
        Some(crate::db::SchemaNewer { from: 220, to: 219 })
    );
    assert!(matches!(
        authority_schema.run(&pool).await,
        Err(sqlx::migrate::MigrateError::VersionMissing(220))
    ));

    let legacy_rows = async || {
        sqlx::query_as::<_, (serde_json::Value, bool)>(
            "select jsonb_build_object('reservation', to_jsonb(r), 'command', to_jsonb(c),
                                      'lifecycle', to_jsonb(l), 'poll_state', to_jsonb(p)),
                    c.delivery_state = 'native_reserved' and c.dispatch_claimed_at is null
                      and c.last_status is null and c.last_status_rank = 0 and c.stored_at is null
                      and c.machine_stored_at_ms is null and c.completed_at is null and c.result is null
               from go_native_reservations r join commands c on c.id=r.command_id
              cross join (quota_pair_lifecycle l join go_usage_poll_state p using(owner_id, provider, account))
              where r.command_id=$1 and l.owner_id=$2 and l.provider='opencode' and l.account=$3",
        )
        .bind(anchor)
        .bind(OWNER)
        .bind(account)
        .fetch_one(&pool)
        .await
    };
    let before_upgrade = legacy_rows().await?;
    assert_eq!(before_upgrade.0["reservation"], reservation_before);
    assert!(before_upgrade.1);

    let authority_and_pairs_empty = async || {
        sqlx::query_scalar::<_, bool>(
            "select not exists (select from go_native_owner_approvals)
                and not exists (select from go_confirmed_source_pins)
                and not exists (select from go_confirmed_source_edges)",
        )
        .fetch_one(&pool)
        .await
    };
    let pair_schema = through(224);
    pair_schema.run(&pool).await?;
    assert_eq!(legacy_rows().await?, before_upgrade);
    assert!(authority_and_pairs_empty().await?);
    assert_eq!(
        crate::db::schema_newer_than(&pool, &pair_schema).await?,
        None
    );

    let intents_empty = async || {
        sqlx::query_scalar::<_, bool>("select not exists (select from go_native_transfer_intents)")
            .fetch_one(&pool)
            .await
    };
    let intent_schema = through(225);
    intent_schema.run(&pool).await?;
    assert_eq!(legacy_rows().await?, before_upgrade);
    assert!(authority_and_pairs_empty().await?);
    assert!(intents_empty().await?);
    assert_eq!(
        crate::db::schema_newer_than(&pool, &pair_schema).await?,
        Some(crate::db::SchemaNewer { from: 225, to: 224 })
    );
    assert!(matches!(
        pair_schema.run(&pool).await,
        Err(sqlx::migrate::MigrateError::VersionMissing(225))
    ));
    assert_eq!(
        crate::db::schema_newer_than(&pool, &pair_schema).await?,
        Some(crate::db::SchemaNewer { from: 225, to: 224 })
    );
    assert_eq!(legacy_rows().await?, before_upgrade);
    assert!(authority_and_pairs_empty().await?);
    assert!(intents_empty().await?);
    Ok(())
}

#[sqlx::test(migrations = false)]
async fn provenance_upgrade_fences_former_legacy_scopes(pool: PgPool) -> TestResult {
    let old = sqlx::migrate::Migrator {
        migrations: crate::db::MIGRATOR
            .iter()
            .filter(|migration| migration.version <= 215)
            .cloned()
            .collect::<Vec<_>>()
            .into(),
        ..sqlx::migrate::Migrator::DEFAULT
    };
    old.run(&pool).await?;
    seed(&pool).await?;
    let clean = Uuid::now_v7();
    sqlx::query("insert into owners(id) values($1)")
        .bind(clean)
        .execute(&pool)
        .await?;
    sqlx::query(
        "update machines set cj_journal_id=gen_random_uuid(),
         owner_id=case when id=$2 then $1 else owner_id end",
    )
    .bind(OWNER_B)
    .bind(MACHINE_B)
    .execute(&pool)
    .await?;
    for (machine, harness, provider, account) in [
        (MACHINE_A, "opencode", "opencode", "new-account"),
        (MACHINE_B, "claude_code", "claude", "owner"),
    ] {
        sqlx::query(
            "insert into machine_harnesses(machine_id,harness,provider,title,account)
             values($1,$2,$3,'Synthetic',$4)",
        )
        .bind(machine)
        .bind(harness)
        .bind(provider)
        .bind(account)
        .execute(&pool)
        .await?;
    }
    for owner in [OWNER, OWNER_B, clean] {
        mark_named(&pool, owner, "former-account").await?;
    }
    sqlx::query(
        "insert into quota_pair_legacy_scopes(owner_id,provider,account,machine_id,harness)
         values($1,'opencode','former-account',$2,'opencode')",
    )
    .bind(OWNER)
    .bind(MACHINE_A)
    .execute(&pool)
    .await?;

    crate::db::MIGRATOR.run(&pool).await?;
    let mut tx = crate::db::begin(&pool).await?;
    let registry = crate::session::Registry::new(Default::default());
    let mut readiness = Vec::new();
    for owner in [clean, OWNER, OWNER_B] {
        lock_poll_pair_in_tx(&mut tx, owner, "former-account").await?;
        let epoch = sqlx::query_scalar(
            "select activation_epoch from quota_pair_lifecycle
             where owner_id=$1 and provider='opencode' and account='former-account'",
        )
        .bind(owner)
        .fetch_one(&mut *tx)
        .await?;
        let candidate = PollScanCandidate {
            owner_id: owner,
            account: "former-account".into(),
            source_machine_id: Some(MACHINE_A),
            activation_epoch: Some(epoch),
            named: true,
        };
        readiness.push(
            crate::go_usage::legacy_drain::cutover_ready_in_tx(&mut tx, &registry, &candidate)
                .await?,
        );
    }
    assert_eq!(
        readiness,
        [true, false, false],
        "clean, changed account, removed OpenCode"
    );
    let known: bool = sqlx::query_scalar(
        "select exists(select 1 from go_legacy_drain
          where owner_id=$1 and machine_id=$2 and account='former-account' and untracked and historical)",
    )
    .bind(OWNER)
    .bind(MACHINE_A)
    .fetch_one(&mut *tx)
    .await?;
    assert!(
        known,
        "preserve a specifically recorded old scope alongside the unknown scope"
    );
    Ok(())
}

#[sqlx::test(migrations = false)]
async fn provenance_upgrade_fences_token_reset_before_first_report(pool: PgPool) -> TestResult {
    let old = sqlx::migrate::Migrator {
        migrations: crate::db::MIGRATOR
            .iter()
            .filter(|migration| migration.version <= 215)
            .cloned()
            .collect::<Vec<_>>()
            .into(),
        ..sqlx::migrate::Migrator::DEFAULT
    };
    old.run(&pool).await?;
    seed(&pool).await?;
    let pending_owner = Uuid::now_v7();
    let fresh_owner = Uuid::now_v7();
    for owner in [pending_owner, fresh_owner] {
        sqlx::query("insert into owners(id) values($1)")
            .bind(owner)
            .execute(&pool)
            .await?;
    }
    let reset = crate::machines::add(&pool, OWNER_B, "synthetic-reset").await?;
    let pending = crate::machines::add(&pool, pending_owner, "synthetic-pending").await?;
    sqlx::query("update machines set pending_enrollment=true where id=$1 or id=$2")
        .bind(reset.machine_id)
        .bind(pending.machine_id)
        .execute(&pool)
        .await?;

    // Старое рукопожатие могло выдать разрешение до отчёта и первой записи CJ.
    sqlx::query("update machines set cj_journal_id=$2,pending_enrollment=false where id=$1")
        .bind(reset.machine_id)
        .bind(Uuid::now_v7())
        .execute(&pool)
        .await?;
    assert!(
        crate::machines::rotate_token(&pool, reset.machine_id, true, false)
            .await?
            .is_some()
    );
    let remaining: (Option<Uuid>, Option<DateTime<Utc>>, bool, bool) = sqlx::query_as(
        "select m.cj_journal_id,m.reported_at,m.pending_enrollment,
                exists(select 1 from journal_cursors c where c.machine_id=m.id)
           from machines m where m.id=$1",
    )
    .bind(reset.machine_id)
    .fetch_one(&pool)
    .await?;
    assert_eq!(remaining, (None, None, false, false));

    crate::db::MIGRATOR.run(&pool).await?;
    let fresh = crate::machines::add(&pool, fresh_owner, "synthetic-fresh").await?;
    let registry = crate::session::Registry::new(Default::default());
    let mut readiness = Vec::new();
    for (owner, machine) in [
        (pending_owner, pending.machine_id),
        (fresh_owner, fresh.machine_id),
        (OWNER_B, reset.machine_id),
    ] {
        mark_named(&pool, owner, "former-account").await?;
        let mut tx = crate::db::begin(&pool).await?;
        lock_poll_pair_in_tx(&mut tx, owner, "former-account").await?;
        let epoch = sqlx::query_scalar(
            "select activation_epoch from quota_pair_lifecycle
             where owner_id=$1 and provider='opencode' and account='former-account'",
        )
        .bind(owner)
        .fetch_one(&mut *tx)
        .await?;
        let candidate = PollScanCandidate {
            owner_id: owner,
            account: "former-account".into(),
            source_machine_id: Some(machine),
            activation_epoch: Some(epoch),
            named: true,
        };
        readiness.push(
            crate::go_usage::legacy_drain::cutover_ready_in_tx(&mut tx, &registry, &candidate)
                .await?,
        );
        tx.rollback().await?;
    }
    assert_eq!(
        readiness,
        [true, true, false],
        "untouched enrollment, fresh machine, reset after legacy admission"
    );
    Ok(())
}

#[sqlx::test(migrations = false)]
async fn last_selected_profile_upgrade_seeds_trusted_current_source_and_rejects_downgrade(
    pool: PgPool,
) -> TestResult {
    let through = |version| sqlx::migrate::Migrator {
        migrations: crate::db::MIGRATOR
            .iter()
            .filter(|migration| migration.version <= version)
            .cloned()
            .collect::<Vec<_>>()
            .into(),
        ..sqlx::migrate::Migrator::DEFAULT
    };
    let old = through(225);
    old.run(&pool).await?;
    seed(&pool).await?;
    sqlx::query(
        "insert into installation(installation_id, restore_generation, owner_id)
         values (gen_random_uuid(), $1, $2)",
    )
    .bind(RESTORE)
    .bind(OWNER)
    .execute(&pool)
    .await?;
    for (account, restore, conflict) in [
        ("trusted", RESTORE, false),
        ("foreign-restore", Uuid::now_v7(), false),
        ("stale-revision", RESTORE, false),
        ("conflict", RESTORE, true),
    ] {
        sqlx::query(
            "insert into go_usage_poll_state
                (owner_id, account, source_machine_id, source_profile_id, source_binding_revision)
             values ($1,$2,$3,$4,$5)",
        )
        .bind(OWNER)
        .bind(account)
        .bind(MACHINE_A)
        .bind(PROFILE_A)
        .bind(REVISION_A)
        .execute(&pool)
        .await?;
        for machine in [MACHINE_A, MACHINE_B]
            .into_iter()
            .take(if conflict { 2 } else { 1 })
        {
            sqlx::query(
                "insert into go_account_revisions(machine_id, account, revision) values ($1,$2,1)",
            )
            .bind(machine)
            .bind(account)
            .execute(&pool)
            .await?;
            sqlx::query(
                "insert into go_profile_sources
                    (machine_id, account, profile_id, binding_revision, source_state,
                     account_revision, connection_id, restore_generation)
                 values ($1,$2,gen_random_uuid(),gen_random_uuid(),'ready',1,$3,$4)",
            )
            .bind(machine)
            .bind(account)
            .bind(CONN_A)
            .bind(restore)
            .execute(&pool)
            .await?;
        }
    }
    sqlx::query(
        "update go_account_revisions set revision=revision+1 where account='stale-revision'",
    )
    .execute(&pool)
    .await?;
    sqlx::query(
        "update go_usage_poll_state p
            set (source_profile_id, source_binding_revision)=(s.profile_id,s.binding_revision)
           from go_profile_sources s
          where s.machine_id=p.source_machine_id and s.account=p.account",
    )
    .execute(&pool)
    .await?;
    sqlx::query("insert into go_usage_poll_state (owner_id, account) values ($1,'absent')")
        .bind(OWNER)
        .execute(&pool)
        .await?;
    sqlx::query(
        "insert into go_usage_poll_state
            (owner_id, account, source_machine_id, source_profile_id, source_binding_revision)
         select $1, account, source_machine_id, source_profile_id, source_binding_revision
           from go_usage_poll_state where owner_id=$2 and account='trusted'",
    )
    .bind(OWNER_B)
    .bind(OWNER)
    .execute(&pool)
    .await?;
    sqlx::query(
        "insert into go_account_permissions
            (owner_id, provider, account, auto_enabled, delegates_allowed)
         values ($1,'opencode','absent',true,true)",
    )
    .bind(OWNER)
    .execute(&pool)
    .await?;
    let before: serde_json::Value = sqlx::query_scalar(
        "select jsonb_agg(to_jsonb(p) order by owner_id, account) from go_usage_poll_state p",
    )
    .fetch_one(&pool)
    .await?;

    through(226).run(&pool).await?;
    let after: serde_json::Value = sqlx::query_scalar(
        "select jsonb_agg(to_jsonb(p) - 'last_selected_profile_id' order by owner_id, account)
           from go_usage_poll_state p",
    )
    .fetch_one(&pool)
    .await?;
    assert_eq!(before, after);
    let known: Vec<(Uuid, String, bool)> = sqlx::query_as(
        "select owner_id, account, last_selected_profile_id=source_profile_id
           from go_usage_poll_state where last_selected_profile_id is not null",
    )
    .fetch_all(&pool)
    .await?;
    assert_eq!(known, [(OWNER, "trusted".to_owned(), true)]);
    assert_eq!(
        crate::db::schema_newer_than(&pool, &old).await?,
        Some(crate::db::SchemaNewer { from: 226, to: 225 })
    );
    assert!(matches!(
        old.run(&pool).await,
        Err(sqlx::migrate::MigrateError::VersionMissing(226))
    ));
    Ok(())
}
