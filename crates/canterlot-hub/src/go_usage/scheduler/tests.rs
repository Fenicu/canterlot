use std::sync::Arc;
use std::time::Duration as StdDuration;

use canterlot_proto::limits::valid_go_usage_poll;
use canterlot_proto::worker::v1::{
    ControlDown, GoUsagePoll, GoUsagePollFailure, GoUsagePollFailureCode, GoUsagePollResult,
    GoUsagePollSuccess, GoUsagePollWindow, GoUsageWindowStatus, control_down,
};
use chrono::{DateTime, Duration, Utc};
use sqlx::PgPool;
use uuid::Uuid;

use super::*;
use crate::config::LimitsConfig;
use crate::go_usage::state::{
    PollDemand, PollSource, advance_completion_and_request_poll_with_interval_in_tx,
    load_latest_snapshot_in_tx, load_poll_state_in_tx, request_poll_in_tx,
    request_poll_with_interval_in_tx, set_poll_source_in_tx,
};
use crate::session::{CAPABILITY_GO_USAGE_POLL_V1, Registry, TestLease};
use crate::testkit;

const PROFILE_A: Uuid = Uuid::from_u128(0x4480_0000_0000_7000_8000_0000_0000_0101);
const REVISION_A: Uuid = Uuid::from_u128(0x4480_0000_0000_7000_8000_0000_0000_0102);
const PROFILE_B: Uuid = Uuid::from_u128(0x4480_0000_0000_7000_8000_0000_0000_0103);
const REVISION_B: Uuid = Uuid::from_u128(0x4480_0000_0000_7000_8000_0000_0000_0104);
const RESTORE: Uuid = Uuid::from_u128(0x4480_0000_0000_7000_8000_0000_0000_0105);

type TestResult = Result<(), Box<dyn std::error::Error + Send + Sync>>;

fn base() -> DateTime<Utc> {
    DateTime::parse_from_rfc3339("2026-12-17T12:00:00Z")
        .expect("fixed start")
        .with_timezone(&Utc)
}

fn at(seconds: i64) -> DateTime<Utc> {
    base() + Duration::seconds(seconds)
}

fn config() -> GoUsageSchedulerConfig {
    GoUsageSchedulerConfig {
        tick: StdDuration::from_secs(5),
        periodic_target: GO_USAGE_AUTO_TARGET,
        reply_timeout: StdDuration::from_secs(20),
        candidate_limit: 32,
        startup_invalidate: true,
        failure_jitter: StdDuration::ZERO,
    }
}

fn short_limits() -> LimitsConfig {
    limits_with_floor(StdDuration::from_secs(1))
}

fn limits_with_floor(floor: StdDuration) -> LimitsConfig {
    let mut limits = LimitsConfig {
        poll_min_interval: floor,
        ..LimitsConfig::default()
    };
    limits.poll_floor.insert("opencode".into(), floor);
    limits
}

fn scheduler(
    pool: &PgPool,
    registry: &Registry,
    limits: Arc<LimitsConfig>,
    config: GoUsageSchedulerConfig,
) -> GoUsageScheduler {
    GoUsageScheduler::new(pool.clone(), registry.clone(), limits, RESTORE, config)
}

fn source(machine: Uuid, profile: Uuid, revision: Uuid) -> PollSource {
    PollSource {
        machine_id: machine,
        profile_id: profile,
        binding_revision: revision,
    }
}

async fn designate(
    pool: &PgPool,
    owner: Uuid,
    account: &str,
    source: PollSource,
    now: DateTime<Utc>,
) -> TestResult {
    let mut tx = crate::db::begin(pool).await?;
    set_poll_source_in_tx(&mut tx, owner, account, source, now).await?;
    tx.commit().await?;
    let mut tx = crate::db::begin(pool).await?;
    request_poll_in_tx(&mut tx, owner, account, now).await?;
    tx.commit().await?;
    Ok(())
}

async fn request_with_interval(
    pool: &PgPool,
    owner: Uuid,
    account: &str,
    floor: StdDuration,
    now: DateTime<Utc>,
) -> Result<PollDemand, sqlx::Error> {
    let mut tx = crate::db::begin(pool).await?;
    let demand = request_poll_with_interval_in_tx(&mut tx, owner, account, floor, now).await?;
    tx.commit().await?;
    Ok(demand)
}

async fn request(pool: &PgPool, owner: Uuid, account: &str, now: DateTime<Utc>) -> TestResult {
    let mut tx = crate::db::begin(pool).await?;
    request_poll_in_tx(&mut tx, owner, account, now).await?;
    tx.commit().await?;
    Ok(())
}

async fn advance(pool: &PgPool, owner: Uuid, account: &str, now: DateTime<Utc>) -> TestResult {
    let mut tx = crate::db::begin(pool).await?;
    crate::go_usage::state::advance_completion_and_request_poll_in_tx(&mut tx, owner, account, now)
        .await?;
    tx.commit().await?;
    Ok(())
}

async fn state(
    pool: &PgPool,
    owner: Uuid,
    account: &str,
) -> Result<Option<crate::go_usage::PollState>, sqlx::Error> {
    let mut conn = pool.acquire().await?;
    load_poll_state_in_tx(&mut conn, owner, account).await
}

async fn snapshot_exists(pool: &PgPool, owner: Uuid, account: &str) -> Result<bool, sqlx::Error> {
    let mut conn = pool.acquire().await?;
    Ok(load_latest_snapshot_in_tx(&mut conn, owner, account)
        .await?
        .is_some())
}

fn take_polls(lease: &mut TestLease) -> Vec<GoUsagePoll> {
    let mut polls = Vec::new();
    while let Ok(message) = lease.commands().try_recv() {
        if let ControlDown {
            msg: Some(control_down::Msg::GoUsagePoll(poll)),
        } = message
        {
            assert!(valid_go_usage_poll(&poll));
            polls.push(poll);
        }
    }
    polls
}

fn wire_window(
    status: GoUsageWindowStatus,
    percent: u32,
    reset: DateTime<Utc>,
) -> GoUsagePollWindow {
    GoUsagePollWindow {
        status: status as i32,
        percent: Some(percent),
        resets_at_seconds: u64::try_from(reset.timestamp()).expect("positive reset second"),
        resets_at_nanos: reset.timestamp_subsec_nanos(),
    }
}

fn success_result(poll: &GoUsagePoll, fetched_at: DateTime<Utc>) -> GoUsagePollResult {
    GoUsagePollResult {
        account: poll.account.clone(),
        profile_id: poll.profile_id.clone(),
        binding_revision: poll.binding_revision.clone(),
        attempt: poll.attempt,
        restore_generation: poll.restore_generation.clone(),
        connection_id: poll.connection_id.clone(),
        success: Some(GoUsagePollSuccess {
            fetched_at_ms: u64::try_from(fetched_at.timestamp_millis())
                .expect("positive fetched millisecond"),
            rolling: Some(wire_window(
                GoUsageWindowStatus::Ok,
                30,
                fetched_at + Duration::hours(4),
            )),
            weekly: Some(wire_window(
                GoUsageWindowStatus::Ok,
                40,
                fetched_at + Duration::days(6),
            )),
            monthly: Some(wire_window(
                GoUsageWindowStatus::Ok,
                50,
                fetched_at + Duration::days(30),
            )),
        }),
        failure: None,
    }
}

fn failure_result(
    poll: &GoUsagePoll,
    code: GoUsagePollFailureCode,
    retry_after_seconds: Option<u32>,
) -> GoUsagePollResult {
    GoUsagePollResult {
        account: poll.account.clone(),
        profile_id: poll.profile_id.clone(),
        binding_revision: poll.binding_revision.clone(),
        attempt: poll.attempt,
        restore_generation: poll.restore_generation.clone(),
        connection_id: poll.connection_id.clone(),
        success: None,
        failure: Some(GoUsagePollFailure {
            code: code as i32,
            retry_after_seconds,
        }),
    }
}

#[allow(clippy::too_many_arguments)]
async fn reply_raw(
    pool: &PgPool,
    registry: &Registry,
    limits: &LimitsConfig,
    config: &GoUsageSchedulerConfig,
    machine: Uuid,
    connection: Uuid,
    received_at: DateTime<Utc>,
    result: &GoUsagePollResult,
) -> TestResult {
    record_transport_reply(
        pool,
        registry,
        limits,
        RESTORE,
        config,
        machine,
        connection,
        received_at,
        result,
    )
    .await?;
    Ok(())
}

async fn reply(
    fixture: &Fixture,
    machine: Uuid,
    connection: Uuid,
    received_at: DateTime<Utc>,
    result: &GoUsagePollResult,
) -> TestResult {
    reply_raw(
        &fixture.pool,
        &fixture.registry,
        &fixture.limits,
        &fixture.scheduler.config,
        machine,
        connection,
        received_at,
        result,
    )
    .await
}

struct Fixture {
    pool: PgPool,
    registry: Registry,
    limits: Arc<LimitsConfig>,
    scheduler: GoUsageScheduler,
    owner: Uuid,
    machine: Uuid,
    connection: Uuid,
    lease: TestLease,
}

async fn fixture_with_limits(
    pool: PgPool,
    config: GoUsageSchedulerConfig,
    limits: LimitsConfig,
) -> Fixture {
    let seed = testkit::seed(&pool).await;
    let registry = Registry::new(Default::default());
    let lease =
        registry.connect_for_tests(seed.machine_id, &[CAPABILITY_GO_USAGE_POLL_V1.to_owned()]);
    let connection = registry
        .connection_id(seed.machine_id)
        .expect("test connection");
    let limits = Arc::new(limits);
    let scheduler = scheduler(&pool, &registry, limits.clone(), config);
    Fixture {
        pool,
        registry,
        limits,
        scheduler,
        owner: seed.owner_id,
        machine: seed.machine_id,
        connection,
        lease,
    }
}

async fn fixture() -> Fixture {
    let pool = testkit::db().await;
    fixture_with_limits(pool, config(), short_limits()).await
}

#[tokio::test]
async fn periodic_target_manual_and_postturn_demand_dispatch_after_commit() -> TestResult {
    let mut f = fixture().await;
    designate(
        &f.pool,
        f.owner,
        "account-a",
        source(f.machine, PROFILE_A, REVISION_A),
        at(0),
    )
    .await?;
    let report = f.scheduler.run_once(at(0)).await?;
    assert_eq!(report.dispatched, 1);
    let polls = take_polls(&mut f.lease);
    assert_eq!(polls.len(), 1);
    assert_eq!(polls[0].attempt, 1);
    assert_eq!(polls[0].connection_id, f.connection.to_string());
    let first = polls[0].clone();

    let active = state(&f.pool, f.owner, "account-a").await?.unwrap();
    assert_eq!(
        active.outstanding.as_ref().map(|a| a.request.attempt),
        Some(1)
    );
    assert!(!active.pending_refresh);
    assert_eq!(f.scheduler.run_once(at(1)).await?.dispatched, 0);
    assert!(take_polls(&mut f.lease).is_empty());

    reply(
        &f,
        f.machine,
        f.connection,
        at(3),
        &success_result(&first, at(2)),
    )
    .await?;
    let after_success = state(&f.pool, f.owner, "account-a").await?.unwrap();
    assert_eq!(after_success.outstanding, None);
    assert_eq!(after_success.last_success_attempt, Some(1));
    assert_eq!(after_success.next_due_at, Some(at(3 + 240)));
    assert!(snapshot_exists(&f.pool, f.owner, "account-a").await?);
    assert_eq!(f.scheduler.run_once(at(3 + 239)).await?.dispatched, 0);
    assert_eq!(f.scheduler.run_once(at(3 + 240)).await?.dispatched, 1);
    let second = take_polls(&mut f.lease);
    assert_eq!(second.len(), 1);
    assert_eq!(second[0].attempt, 2);

    // Ручная и послетуровая потребность поднимают обычный срок, не дожидаясь 4 минут.
    reply(
        &f,
        f.machine,
        f.connection,
        at(250),
        &success_result(&second[0], at(249)),
    )
    .await?;
    assert_eq!(f.scheduler.run_once(at(251)).await?.dispatched, 0);
    request(&f.pool, f.owner, "account-a", at(252)).await?;
    assert_eq!(f.scheduler.run_once(at(252)).await?.dispatched, 1);
    let third = take_polls(&mut f.lease);
    assert_eq!(third[0].attempt, 3);
    reply(
        &f,
        f.machine,
        f.connection,
        at(255),
        &success_result(&third[0], at(254)),
    )
    .await?;
    advance(&f.pool, f.owner, "account-a", at(256)).await?;
    assert_eq!(f.scheduler.run_once(at(256)).await?.dispatched, 1);
    let fourth = take_polls(&mut f.lease);
    assert_eq!(fourth[0].attempt, 4);
    Ok(())
}

#[tokio::test]
async fn retry_backoff_retry_after_and_notification_loss() -> TestResult {
    let mut f = fixture().await;
    designate(
        &f.pool,
        f.owner,
        "account-a",
        source(f.machine, PROFILE_A, REVISION_A),
        at(0),
    )
    .await?;
    f.scheduler.run_once(at(0)).await?;
    let first = take_polls(&mut f.lease).remove(0);
    reply(
        &f,
        f.machine,
        f.connection,
        at(2),
        &failure_result(&first, GoUsagePollFailureCode::RateLimited, Some(120)),
    )
    .await?;
    let failed = state(&f.pool, f.owner, "account-a").await?.unwrap();
    assert_eq!(failed.last_success_attempt, None);
    assert_eq!(failed.next_due_at, Some(at(2) + Duration::seconds(120)));
    assert_eq!(f.scheduler.run_once(at(121)).await?.dispatched, 0);
    assert_eq!(f.scheduler.run_once(at(122)).await?.dispatched, 1);
    let second = take_polls(&mut f.lease);
    assert_eq!(second[0].attempt, 2);

    // Без Retry-After действует ступень backoff, а не четырёхминутный срок.
    reply(
        &f,
        f.machine,
        f.connection,
        at(123),
        &failure_result(&second[0], GoUsagePollFailureCode::ServerError, None),
    )
    .await?;
    let backoff = state(&f.pool, f.owner, "account-a").await?.unwrap();
    let due = backoff.next_due_at.expect("retry deadline");
    assert!(due > at(123));
    assert!(due <= at(123) + Duration::seconds(300));
    assert_eq!(f.scheduler.run_once(at(123)).await?.dispatched, 0);
    assert_eq!(f.scheduler.run_once(due).await?.dispatched, 1);
    let third = take_polls(&mut f.lease);
    assert_eq!(third[0].attempt, 3);
    reply(
        &f,
        f.machine,
        f.connection,
        due + Duration::seconds(1),
        &success_result(&third[0], due),
    )
    .await?;

    // Потеря уведомления не теряет сохранённую потребность: плановый проход её видит.
    request(&f.pool, f.owner, "account-a", due + Duration::seconds(2)).await?;
    assert_eq!(
        f.scheduler
            .run_once(due + Duration::seconds(2))
            .await?
            .dispatched,
        1
    );
    assert_eq!(take_polls(&mut f.lease)[0].attempt, 4);
    Ok(())
}

#[tokio::test]
async fn notify_wakes_loop_without_tick_and_caps_reservations() -> TestResult {
    let pool = testkit::db().await;
    let seed = testkit::seed(&pool).await;
    let registry = Registry::new(Default::default());
    let mut lease =
        registry.connect_for_tests(seed.machine_id, &[CAPABILITY_GO_USAGE_POLL_V1.to_owned()]);
    let limits = Arc::new(LimitsConfig::default());
    let mut cfg = config();
    cfg.tick = StdDuration::from_secs(3600);
    let scheduler = scheduler(&pool, &registry, limits, cfg);
    for account in ["a-1", "a-2", "a-3", "a-4", "a-5"] {
        designate(
            &pool,
            seed.owner_id,
            account,
            source(seed.machine_id, PROFILE_A, REVISION_A),
            at(0),
        )
        .await?;
    }
    let (stop, stopped) = tokio::sync::watch::channel(false);
    let runner = tokio::spawn(scheduler.run(stopped));
    notify_poll_demand();
    let mut polls = Vec::new();
    while polls.len() < 4 {
        let message = tokio::time::timeout(StdDuration::from_secs(2), lease.commands().recv())
            .await
            .expect("poll command in time")
            .expect("control channel open");
        if let ControlDown {
            msg: Some(control_down::Msg::GoUsagePoll(poll)),
        } = message
        {
            assert!(valid_go_usage_poll(&poll));
            polls.push(poll);
        }
    }
    assert_eq!(polls.len(), 4, "one connection reserves at most four polls");
    assert!(lease.commands().try_recv().is_err());
    let mut accounts: Vec<_> = polls.iter().map(|poll| poll.account.clone()).collect();
    accounts.sort();
    assert_eq!(accounts, ["a-1", "a-2", "a-3", "a-4"]);
    let fifth = state(&pool, seed.owner_id, "a-5").await?.unwrap();
    assert_eq!(fifth.latest_attempt, 0);
    assert!(fifth.outstanding.is_none());
    assert!(fifth.pending_refresh);
    stop.send(true).unwrap();
    runner.await?;
    Ok(())
}

#[tokio::test]
async fn service_failures_engage_global_pace_but_auth_failures_do_not() -> TestResult {
    let mut f = fixture().await;
    designate(
        &f.pool,
        f.owner,
        "account-a",
        source(f.machine, PROFILE_A, REVISION_A),
        at(0),
    )
    .await?;
    f.scheduler.run_once(at(0)).await?;
    let a = take_polls(&mut f.lease).remove(0);
    reply(
        &f,
        f.machine,
        f.connection,
        at(2),
        &failure_result(&a, GoUsagePollFailureCode::RateLimited, Some(60)),
    )
    .await?;
    designate(
        &f.pool,
        f.owner,
        "account-b",
        source(f.machine, PROFILE_B, REVISION_B),
        at(3),
    )
    .await?;
    let report = f.scheduler.run_once(at(3)).await?;
    assert_eq!(
        report.dispatched, 0,
        "mass service failure paces other pairs"
    );
    assert!(take_polls(&mut f.lease).is_empty());
    assert_eq!(f.scheduler.run_once(at(32)).await?.dispatched, 1);
    let b = take_polls(&mut f.lease).remove(0);
    assert_eq!(b.account, "account-b");
    reply(
        &f,
        f.machine,
        f.connection,
        at(33),
        &success_result(&b, at(32)),
    )
    .await?;

    // 401/403 не включают общую задержку и не увеличивают срок других пар.
    designate(
        &f.pool,
        f.owner,
        "account-c",
        source(f.machine, PROFILE_A, REVISION_A),
        at(40),
    )
    .await?;
    f.scheduler.run_once(at(40)).await?;
    let c = take_polls(&mut f.lease).remove(0);
    reply(
        &f,
        f.machine,
        f.connection,
        at(42),
        &failure_result(&c, GoUsagePollFailureCode::Unauthorized, None),
    )
    .await?;
    designate(
        &f.pool,
        f.owner,
        "account-d",
        source(f.machine, PROFILE_B, REVISION_B),
        at(43),
    )
    .await?;
    assert_eq!(f.scheduler.run_once(at(43)).await?.dispatched, 1);
    let d = take_polls(&mut f.lease).remove(0);
    assert_eq!(d.account, "account-d");
    Ok(())
}

#[tokio::test]
async fn candidate_scan_is_fair_with_missing_source_offline_peer_and_small_limit() -> TestResult {
    let pool = testkit::db().await;
    let seed = testkit::seed(&pool).await;
    let registry = Registry::new(Default::default());
    let mut lease =
        registry.connect_for_tests(seed.machine_id, &[CAPABILITY_GO_USAGE_POLL_V1.to_owned()]);
    // Первая по порядку пара без источника: потребность сохранена, но опрашивать некого.
    let mut tx = crate::db::begin(&pool).await?;
    request_poll_in_tx(&mut tx, seed.owner_id, "account-a", at(0)).await?;
    tx.commit().await?;
    // Вторая пара назначена на офлайн-машину без живого соединения.
    let offline = Uuid::now_v7();
    sqlx::query("insert into machines(id,owner_id,name) values($1,$2,'offline')")
        .bind(offline)
        .bind(seed.owner_id)
        .execute(&pool)
        .await?;
    designate(
        &pool,
        seed.owner_id,
        "account-b",
        source(offline, PROFILE_A, REVISION_A),
        at(0),
    )
    .await?;
    // Третья пара доступна и должна быть выдана при limit=1.
    designate(
        &pool,
        seed.owner_id,
        "account-c",
        source(seed.machine_id, PROFILE_B, REVISION_B),
        at(0),
    )
    .await?;
    let limits = Arc::new(LimitsConfig::default());
    let mut cfg = config();
    cfg.candidate_limit = 1;
    let scheduler = scheduler(&pool, &registry, limits, cfg);
    let report = scheduler.run_once(at(0)).await?;
    assert_eq!(report.dispatched, 1);
    let polls = take_polls(&mut lease);
    assert_eq!(polls.len(), 1);
    assert_eq!(polls[0].account, "account-c");
    Ok(())
}

#[tokio::test]
async fn expiry_and_restart_invalidate_active_attempt_and_keep_last_success() -> TestResult {
    let mut f = fixture().await;
    designate(
        &f.pool,
        f.owner,
        "account-a",
        source(f.machine, PROFILE_A, REVISION_A),
        at(0),
    )
    .await?;
    f.scheduler.run_once(at(0)).await?;
    let first = take_polls(&mut f.lease).remove(0);
    reply(
        &f,
        f.machine,
        f.connection,
        at(2),
        &success_result(&first, at(1)),
    )
    .await?;
    let first_snapshot = {
        let mut conn = f.pool.acquire().await?;
        load_latest_snapshot_in_tx(&mut conn, f.owner, "account-a").await?
    };
    request(&f.pool, f.owner, "account-a", at(3)).await?;
    f.scheduler.run_once(at(3)).await?;
    let second = take_polls(&mut f.lease).remove(0);
    assert_eq!(second.attempt, 2);
    assert_eq!(f.scheduler.run_once(at(22)).await?.expired, 0);
    assert_eq!(f.scheduler.run_once(at(23)).await?.expired, 0);
    assert_eq!(f.scheduler.run_once(at(24)).await?.expired, 1);
    let expired = state(&f.pool, f.owner, "account-a").await?.unwrap();
    assert_eq!(expired.outstanding, None);
    assert_eq!(expired.last_success_attempt, Some(1));
    assert_eq!(
        expired.last_failure.as_ref().map(|f| f.code.as_str()),
        Some("reply_timeout")
    );
    let after_expiry = {
        let mut conn = f.pool.acquire().await?;
        load_latest_snapshot_in_tx(&mut conn, f.owner, "account-a").await?
    };
    assert_eq!(after_expiry, first_snapshot);
    let due = expired.next_due_at.expect("retry due");
    assert_eq!(f.scheduler.run_once(due).await?.dispatched, 1);
    let third = take_polls(&mut f.lease).remove(0);
    assert_eq!(third.attempt, 3);

    // Перезапуск хаба инвалидирует активную попытку до нового допуска соединения.
    let invalidated = f
        .scheduler
        .startup_invalidate(due + Duration::seconds(1))
        .await?;
    assert_eq!(invalidated, 1);
    let restarted = state(&f.pool, f.owner, "account-a").await?.unwrap();
    assert_eq!(restarted.outstanding, None);
    assert_eq!(restarted.last_success_attempt, Some(1));
    assert_eq!(
        restarted
            .last_failure
            .as_ref()
            .map(|failure| failure.code.as_str()),
        Some("connection_replaced")
    );
    assert!(restarted.pending_refresh);
    assert_eq!(
        f.scheduler
            .run_once(due + Duration::seconds(1))
            .await?
            .dispatched,
        0
    );
    assert_eq!(
        f.scheduler
            .run_once(due + Duration::seconds(2))
            .await?
            .dispatched,
        1
    );
    let fourth = take_polls(&mut f.lease).remove(0);
    assert_eq!(fourth.attempt, 4);
    Ok(())
}

#[tokio::test]
async fn disconnect_invalidates_old_connection_and_reconnect_gets_next_attempt() -> TestResult {
    let mut f = fixture().await;
    designate(
        &f.pool,
        f.owner,
        "account-a",
        source(f.machine, PROFILE_A, REVISION_A),
        at(0),
    )
    .await?;
    f.scheduler.run_once(at(0)).await?;
    let first = take_polls(&mut f.lease).remove(0);
    let old_connection = f.connection;
    drop(f.lease);
    let invalidated = f
        .scheduler
        .disconnect_connection(f.machine, old_connection, at(2))
        .await?;
    assert_eq!(invalidated.len(), 1);
    assert_eq!(invalidated[0].attempt, 1);
    let disconnected = state(&f.pool, f.owner, "account-a").await?.unwrap();
    assert_eq!(disconnected.outstanding, None);
    assert_eq!(
        disconnected
            .last_failure
            .as_ref()
            .map(|failure| failure.code.as_str()),
        Some("connection_replaced")
    );
    let lease = f
        .registry
        .connect_for_tests(f.machine, &[CAPABILITY_GO_USAGE_POLL_V1.to_owned()]);
    f.lease = lease;
    f.connection = f.registry.connection_id(f.machine).expect("reconnected");
    assert_ne!(f.connection, old_connection);
    // Поздний ответ старого соединения не принимается даже при совпадающей попытке.
    let late = success_result(&first, at(2));
    reply(&f, f.machine, old_connection, at(3), &late).await?;
    assert_eq!(
        state(&f.pool, f.owner, "account-a")
            .await?
            .unwrap()
            .last_success_attempt,
        None
    );
    assert_eq!(f.scheduler.run_once(at(3)).await?.dispatched, 1);
    let second = take_polls(&mut f.lease).remove(0);
    assert_eq!(second.attempt, 2);
    assert_eq!(second.connection_id, f.connection.to_string());
    Ok(())
}

#[tokio::test]
async fn receipt_checks_current_connection_and_source_rotation_ignores_late_reply() -> TestResult {
    let pool = testkit::db().await;
    let seed = testkit::seed(&pool).await;
    let machine = seed.machine_id;
    let owner = seed.owner_id;
    let registry = Registry::new(Default::default());
    let mut lease = registry.connect_for_tests(machine, &[CAPABILITY_GO_USAGE_POLL_V1.to_owned()]);
    let old_connection = registry.connection_id(machine).expect("old connection");
    let limits = Arc::new(LimitsConfig::default());
    let cfg = config();
    let scheduler = scheduler(&pool, &registry, limits.clone(), cfg.clone());
    designate(
        &pool,
        owner,
        "account-a",
        source(machine, PROFILE_A, REVISION_A),
        at(0),
    )
    .await?;
    scheduler.run_once(at(0)).await?;
    let first = take_polls(&mut lease).remove(0);
    drop(lease);
    // Соединение заменено в реестре без инвалидации: ответ старого соединения отброшен.
    let replacement =
        registry.connect_for_tests(machine, &[CAPABILITY_GO_USAGE_POLL_V1.to_owned()]);
    let new_connection = registry.connection_id(machine).expect("new connection");
    reply_raw(
        &pool,
        &registry,
        &limits,
        &cfg,
        machine,
        old_connection,
        at(2),
        &success_result(&first, at(1)),
    )
    .await?;
    let unchanged = state(&pool, owner, "account-a").await?.unwrap();
    assert_eq!(
        unchanged.outstanding.as_ref().map(|a| a.request.attempt),
        Some(1)
    );
    assert_eq!(unchanged.last_success_attempt, None);
    drop(replacement);
    // Ротация источника инвалидирует активную попытку до приёма позднего ответа.
    let mut tx = crate::db::begin(&pool).await?;
    set_poll_source_in_tx(
        &mut tx,
        owner,
        "account-a",
        source(machine, PROFILE_B, REVISION_B),
        at(3),
    )
    .await?;
    tx.commit().await?;
    reply_raw(
        &pool,
        &registry,
        &limits,
        &cfg,
        machine,
        old_connection,
        at(4),
        &success_result(&first, at(3)),
    )
    .await?;
    let rotated = state(&pool, owner, "account-a").await?.unwrap();
    assert_eq!(rotated.outstanding, None);
    assert!(rotated.pending_refresh);
    assert_eq!(rotated.latest_attempt, 1);
    assert_ne!(new_connection, old_connection);
    Ok(())
}

#[tokio::test]
async fn dispatch_is_sent_only_after_commit() -> TestResult {
    // Сначала коммит до отправки: триггер держит COMMIT, сообщение в поток ещё не ушло.
    let f = fixture().await;
    designate(
        &f.pool,
        f.owner,
        "account-a",
        source(f.machine, PROFILE_A, REVISION_A),
        at(0),
    )
    .await?;
    sqlx::query(
        "create function block_go_poll_commit() returns trigger language plpgsql as $$ begin perform pg_advisory_xact_lock(741448); return new; end $$",
    )
    .execute(&f.pool)
    .await?;
    sqlx::query(
        "create constraint trigger block_go_poll_commit after insert or update on go_usage_poll_state deferrable initially deferred for each row execute function block_go_poll_commit()",
    )
    .execute(&f.pool)
    .await?;
    let mut commit_blocker = crate::db::begin(&f.pool).await?;
    sqlx::query("select pg_advisory_xact_lock(741448)")
        .execute(&mut *commit_blocker)
        .await?;
    let pool = f.pool.clone();
    let registry = f.registry.clone();
    let limits = f.limits.clone();
    let config = f.scheduler.config.clone();
    let dispatch = tokio::spawn(async move {
        GoUsageScheduler::new(pool, registry, limits, RESTORE, config)
            .run_once(at(0))
            .await
    });
    tokio::time::timeout(StdDuration::from_secs(5), async {
        loop {
            let committing: bool = sqlx::query_scalar(
                "select exists(select 1 from pg_stat_activity
                  where datname=current_database() and query='COMMIT' and wait_event='advisory')",
            )
            .fetch_one(&f.pool)
            .await
            .unwrap_or(false);
            if committing {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await?;
    let mut lease = f.lease;
    assert!(
        lease.commands().try_recv().is_err(),
        "poll command must not be dispatched before COMMIT"
    );
    commit_blocker.commit().await?;
    let report = dispatch.await??;
    assert_eq!(report.dispatched, 1);
    let first = tokio::time::timeout(StdDuration::from_secs(2), lease.commands().recv())
        .await
        .expect("poll after commit")
        .expect("channel open");
    assert!(matches!(
        first,
        ControlDown {
            msg: Some(control_down::Msg::GoUsagePoll(_)),
        }
    ));
    Ok(())
}

#[tokio::test]
async fn disconnect_while_issuing_waits_pair_then_rolls_back_without_attempt() -> TestResult {
    let f = fixture().await;
    designate(
        &f.pool,
        f.owner,
        "account-a",
        source(f.machine, PROFILE_A, REVISION_A),
        at(0),
    )
    .await?;
    let mut blocker = crate::db::begin(&f.pool).await?;
    crate::limits::lock_provider(&mut blocker, "opencode", "account-a").await?;
    let holder_pid: i32 = sqlx::query_scalar("select pg_backend_pid()")
        .fetch_one(&mut *blocker)
        .await?;
    let scheduler = GoUsageScheduler::new(
        f.pool.clone(),
        f.registry.clone(),
        f.limits.clone(),
        RESTORE,
        f.scheduler.config.clone(),
    );
    let dispatch = tokio::spawn(async move { scheduler.run_once(at(0)).await });
    tokio::time::timeout(StdDuration::from_secs(5), async {
        loop {
            let waiting: i64 = sqlx::query_scalar(
                "select count(*) from pg_stat_activity
                  where datname=current_database() and $1=any(pg_blocking_pids(pid))",
            )
            .bind(holder_pid)
            .fetch_one(&f.pool)
            .await
            .unwrap_or(0);
            if waiting >= 1 {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await?;
    // Соединение исчезает, пока выдача ждёт строку пары: открытый COMMIT не должен
    // оставить активную попытку старого соединения.
    drop(f.lease);
    blocker.rollback().await?;
    let report = dispatch.await??;
    assert_eq!(report.dispatched, 0);
    let state = state(&f.pool, f.owner, "account-a").await?.expect("state");
    assert_eq!(state.latest_attempt, 0);
    assert!(state.outstanding.is_none());
    assert!(state.pending_refresh);
    Ok(())
}

#[tokio::test]
async fn multi_pair_reconnect_invalidation_uses_rust_order_without_reverse_wait() -> TestResult {
    let pool = testkit::db().await;
    let seed = testkit::seed(&pool).await;
    let machine = seed.machine_id;
    let registry = Registry::new(Default::default());
    let _lease = registry.connect_for_tests(machine, &[CAPABILITY_GO_USAGE_POLL_V1.to_owned()]);
    let limits = Arc::new(LimitsConfig::default());
    let scheduler = scheduler(&pool, &registry, limits, config());
    for account in ["a-0", "a0"] {
        designate(
            &pool,
            seed.owner_id,
            account,
            source(machine, PROFILE_A, REVISION_A),
            at(0),
        )
        .await?;
    }
    scheduler.run_once(at(410)).await?;
    // Оба публикации уже выданы; реконнект должен инвалидировать пары в одинаковом
    // байтовом порядке Rust и не конфликтовать с встречным захватом тех же пар.
    let mut first_lock = {
        let mut tx = crate::db::begin(&pool).await?;
        crate::limits::lock_provider(&mut tx, "opencode", "a-0").await?;
        tx
    };
    let holder_pid: i32 = sqlx::query_scalar("select pg_backend_pid()")
        .fetch_one(&mut *first_lock)
        .await?;
    let replacement = Uuid::now_v7();
    let pool_inv = pool.clone();
    let owner = seed.owner_id;
    let invalidation = tokio::spawn(async move {
        let mut tx = crate::db::begin(&pool_inv).await?;
        let result = crate::go_usage::state::replace_connection_invalidate_in_tx(
            &mut tx,
            machine,
            replacement,
            at(412),
        )
        .await?;
        tx.commit().await?;
        Ok::<_, sqlx::Error>(result)
    });
    tokio::time::timeout(StdDuration::from_secs(5), async {
        loop {
            let waiting: i64 = sqlx::query_scalar(
                "select count(*) from pg_stat_activity
                  where datname=current_database() and $1=any(pg_blocking_pids(pid))",
            )
            .bind(holder_pid)
            .fetch_one(&pool)
            .await
            .unwrap_or(0);
            if waiting >= 1 {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await?;
    // Встречный короткий захват второй пары не ждёт инвалидацию и не образует цикл.
    let mut second_tx = crate::db::begin(&pool).await?;
    crate::limits::lock_provider(&mut second_tx, "opencode", "a0").await?;
    second_tx.rollback().await?;
    // Пока первая пара заперта, строка опроса второй ещё не удерживается проверкой NOWAIT.
    sqlx::query("select owner_id from go_usage_poll_state where owner_id=$1 and account='a0' for update nowait")
        .bind(owner)
        .fetch_one(&mut *first_lock)
        .await?;
    first_lock.rollback().await?;
    let invalidated = invalidation.await??;
    assert_eq!(invalidated.len(), 2);
    assert_eq!(
        invalidated
            .iter()
            .map(|item| item.account.as_str())
            .collect::<Vec<_>>(),
        ["a-0", "a0"]
    );
    Ok(())
}

#[tokio::test]
async fn default_floor_blocks_manual_burst_and_keeps_default_config() -> TestResult {
    let pool = testkit::db().await;
    let mut f = fixture_with_limits(pool, config(), LimitsConfig::default()).await;
    let floor = configured_floor(&f.limits);
    assert_eq!(floor, StdDuration::from_secs(300));
    assert_eq!(periodic_interval(&f.scheduler.config, &f.limits), floor);
    designate(
        &f.pool,
        f.owner,
        "account-a",
        source(f.machine, PROFILE_A, REVISION_A),
        at(0),
    )
    .await?;
    f.scheduler.run_once(at(0)).await?;
    let first = take_polls(&mut f.lease).remove(0);
    reply(
        &f,
        f.machine,
        f.connection,
        at(1),
        &success_result(&first, at(0)),
    )
    .await?;
    let after = state(&f.pool, f.owner, "account-a").await?.unwrap();
    assert_eq!(after.next_due_at, Some(at(301)));
    let demand = request_with_interval(
        &f.pool,
        f.owner,
        "account-a",
        StdDuration::from_secs(300),
        at(2),
    )
    .await?;
    assert_eq!(demand.next_due_at, Some(at(301)));
    assert_eq!(f.scheduler.run_once(at(2)).await?.dispatched, 0);
    let pending = state(&f.pool, f.owner, "account-a").await?.unwrap();
    assert!(pending.pending_refresh);
    assert_eq!(f.scheduler.run_once(at(300)).await?.dispatched, 0);
    assert_eq!(f.scheduler.run_once(at(301)).await?.dispatched, 1);
    assert_eq!(take_polls(&mut f.lease)[0].attempt, 2);
    Ok(())
}

#[tokio::test]
async fn four_minute_target_only_when_floor_allows_and_demand_respects_floor() -> TestResult {
    let pool = testkit::db().await;
    let limits = limits_with_floor(StdDuration::from_secs(10));
    let mut f = fixture_with_limits(pool, config(), limits).await;
    assert_eq!(
        periodic_interval(&f.scheduler.config, &f.limits),
        StdDuration::from_secs(240)
    );
    designate(
        &f.pool,
        f.owner,
        "account-a",
        source(f.machine, PROFILE_A, REVISION_A),
        at(0),
    )
    .await?;
    f.scheduler.run_once(at(0)).await?;
    let first = take_polls(&mut f.lease).remove(0);
    reply(
        &f,
        f.machine,
        f.connection,
        at(1),
        &success_result(&first, at(0)),
    )
    .await?;
    let after = state(&f.pool, f.owner, "account-a").await?.unwrap();
    assert_eq!(after.next_due_at, Some(at(241)));
    let demand = request_with_interval(
        &f.pool,
        f.owner,
        "account-a",
        StdDuration::from_secs(10),
        at(5),
    )
    .await?;
    assert_eq!(demand.next_due_at, Some(at(11)));
    assert_eq!(f.scheduler.run_once(at(5)).await?.dispatched, 0);
    assert_eq!(f.scheduler.run_once(at(10)).await?.dispatched, 0);
    assert_eq!(f.scheduler.run_once(at(11)).await?.dispatched, 1);
    let second = take_polls(&mut f.lease);
    assert_eq!(second[0].attempt, 2);
    reply(
        &f,
        f.machine,
        f.connection,
        at(12),
        &success_result(&second[0], at(11)),
    )
    .await?;
    let (_, due) = {
        let mut tx = crate::db::begin(&f.pool).await?;
        let outcome = advance_completion_and_request_poll_with_interval_in_tx(
            &mut tx,
            f.owner,
            "account-a",
            StdDuration::from_secs(10),
            at(13),
        )
        .await?;
        tx.commit().await?;
        outcome
    };
    assert_eq!(due, Some(at(22)));
    assert_eq!(f.scheduler.run_once(at(21)).await?.dispatched, 0);
    assert_eq!(f.scheduler.run_once(at(22)).await?.dispatched, 1);
    assert_eq!(take_polls(&mut f.lease)[0].attempt, 3);
    Ok(())
}

#[tokio::test]
async fn inflight_demand_survives_and_floor_still_limits_dispatch() -> TestResult {
    let pool = testkit::db().await;
    let limits = limits_with_floor(StdDuration::from_secs(10));
    let mut f = fixture_with_limits(pool, config(), limits).await;
    designate(
        &f.pool,
        f.owner,
        "account-a",
        source(f.machine, PROFILE_A, REVISION_A),
        at(0),
    )
    .await?;
    f.scheduler.run_once(at(0)).await?;
    let first = take_polls(&mut f.lease).remove(0);
    let active = request_with_interval(
        &f.pool,
        f.owner,
        "account-a",
        StdDuration::from_secs(10),
        at(5),
    )
    .await?;
    assert_eq!(active.active_attempt, Some(1));
    assert_eq!(f.scheduler.run_once(at(6)).await?.dispatched, 0);
    reply(
        &f,
        f.machine,
        f.connection,
        at(7),
        &success_result(&first, at(6)),
    )
    .await?;
    let after = state(&f.pool, f.owner, "account-a").await?.unwrap();
    assert!(after.pending_refresh);
    assert_eq!(after.next_due_at, Some(at(247)));
    assert_eq!(f.scheduler.run_once(at(16)).await?.dispatched, 0);
    assert_eq!(f.scheduler.run_once(at(17)).await?.dispatched, 1);
    assert_eq!(take_polls(&mut f.lease)[0].attempt, 2);
    Ok(())
}

#[tokio::test]
async fn reconnect_and_restart_enforce_floor_after_success() -> TestResult {
    let pool = testkit::db().await;
    let limits = limits_with_floor(StdDuration::from_secs(10));
    let mut f = fixture_with_limits(pool, config(), limits).await;
    designate(
        &f.pool,
        f.owner,
        "account-a",
        source(f.machine, PROFILE_A, REVISION_A),
        at(0),
    )
    .await?;
    f.scheduler.run_once(at(0)).await?;
    let first = take_polls(&mut f.lease).remove(0);
    reply(
        &f,
        f.machine,
        f.connection,
        at(1),
        &success_result(&first, at(0)),
    )
    .await?;
    request(&f.pool, f.owner, "account-a", at(2)).await?;
    assert_eq!(f.scheduler.run_once(at(11)).await?.dispatched, 1);
    let second = take_polls(&mut f.lease).remove(0);
    assert_eq!(second.attempt, 2);
    let connection = f.connection;
    drop(f.lease);
    let invalidated = f
        .scheduler
        .disconnect_connection(f.machine, connection, at(12))
        .await?;
    assert_eq!(invalidated.len(), 1);
    let lease = f
        .registry
        .connect_for_tests(f.machine, &[CAPABILITY_GO_USAGE_POLL_V1.to_owned()]);
    f.lease = lease;
    assert_eq!(f.scheduler.run_once(at(21)).await?.dispatched, 0);
    assert_eq!(f.scheduler.run_once(at(22)).await?.dispatched, 1);
    let third = take_polls(&mut f.lease).remove(0);
    assert_eq!(third.attempt, 3);
    let invalidated = f.scheduler.startup_invalidate(at(23)).await?;
    assert_eq!(invalidated, 1);
    assert_eq!(f.scheduler.run_once(at(32)).await?.dispatched, 0);
    assert_eq!(f.scheduler.run_once(at(33)).await?.dispatched, 1);
    let fourth = take_polls(&mut f.lease).remove(0);
    assert_eq!(fourth.attempt, 4);
    Ok(())
}

#[tokio::test]
async fn service_failure_jitter_is_bounded_and_auth_failures_are_not_jittered() -> TestResult {
    let pool = testkit::db().await;
    let mut cfg = config();
    cfg.failure_jitter = StdDuration::from_secs(7);
    let mut f = fixture_with_limits(pool, cfg, short_limits()).await;
    designate(
        &f.pool,
        f.owner,
        "account-a",
        source(f.machine, PROFILE_A, REVISION_A),
        at(0),
    )
    .await?;
    f.scheduler.run_once(at(0)).await?;
    let a = take_polls(&mut f.lease).remove(0);
    reply(
        &f,
        f.machine,
        f.connection,
        at(2),
        &failure_result(&a, GoUsagePollFailureCode::RateLimited, Some(120)),
    )
    .await?;
    let state_a = state(&f.pool, f.owner, "account-a").await?.unwrap();
    let due = state_a.next_due_at.expect("jittered retry due");
    assert!(due >= at(122));
    assert!(due <= at(129));
    designate(
        &f.pool,
        f.owner,
        "account-b",
        source(f.machine, PROFILE_B, REVISION_B),
        at(3),
    )
    .await?;
    assert_eq!(f.scheduler.run_once(at(31)).await?.dispatched, 0);
    assert_eq!(f.scheduler.run_once(at(39)).await?.dispatched, 1);
    let b = take_polls(&mut f.lease).remove(0);
    assert_eq!(b.account, "account-b");
    designate(
        &f.pool,
        f.owner,
        "account-c",
        source(f.machine, PROFILE_A, REVISION_A),
        at(40),
    )
    .await?;
    assert_eq!(f.scheduler.run_once(at(40)).await?.dispatched, 1);
    let c = take_polls(&mut f.lease).remove(0);
    reply(
        &f,
        f.machine,
        f.connection,
        at(41),
        &failure_result(&c, GoUsagePollFailureCode::Unauthorized, None),
    )
    .await?;
    let state_c = state(&f.pool, f.owner, "account-c").await?.unwrap();
    assert_eq!(state_c.next_due_at, Some(at(71)));
    designate(
        &f.pool,
        f.owner,
        "account-d",
        source(f.machine, PROFILE_B, REVISION_B),
        at(42),
    )
    .await?;
    assert_eq!(f.scheduler.run_once(at(42)).await?.dispatched, 1);
    let d = take_polls(&mut f.lease).remove(0);
    assert_eq!(d.account, "account-d");
    Ok(())
}

async fn wait_pair_blocked(pool: &PgPool, holder_pid: i32) -> TestResult {
    tokio::time::timeout(StdDuration::from_secs(5), async {
        loop {
            let waiting: i64 = sqlx::query_scalar(
                "select count(*) from pg_stat_activity
                  where datname=current_database() and $1=any(pg_blocking_pids(pid))",
            )
            .bind(holder_pid)
            .fetch_one(pool)
            .await
            .unwrap_or(0);
            if waiting >= 1 {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await?;
    Ok(())
}

async fn blocked_reply_case(change: impl FnOnce(&Registry, Uuid, Uuid)) -> TestResult {
    let pool = testkit::db().await;
    let mut f = fixture_with_limits(pool, config(), short_limits()).await;
    designate(
        &f.pool,
        f.owner,
        "account-a",
        source(f.machine, PROFILE_A, REVISION_A),
        at(0),
    )
    .await?;
    f.scheduler.run_once(at(0)).await?;
    let first = take_polls(&mut f.lease).remove(0);
    let mut blocker = crate::db::begin(&f.pool).await?;
    crate::limits::lock_provider(&mut blocker, "opencode", "account-a").await?;
    let holder_pid: i32 = sqlx::query_scalar("select pg_backend_pid()")
        .fetch_one(&mut *blocker)
        .await?;
    let pool_task = f.pool.clone();
    let registry_task = f.registry.clone();
    let limits_task = f.limits.clone();
    let config_task = f.scheduler.config.clone();
    let machine = f.machine;
    let connection = f.connection;
    let result = success_result(&first, at(1));
    let task = tokio::spawn(async move {
        reply_raw(
            &pool_task,
            &registry_task,
            &limits_task,
            &config_task,
            machine,
            connection,
            at(2),
            &result,
        )
        .await
    });
    wait_pair_blocked(&f.pool, holder_pid).await?;
    change(&f.registry, machine, connection);
    blocker.rollback().await?;
    let joined = tokio::time::timeout(StdDuration::from_secs(5), task).await?;
    joined??;
    let unchanged = state(&f.pool, f.owner, "account-a").await?.unwrap();
    assert_eq!(
        unchanged.outstanding.as_ref().map(|a| a.request.attempt),
        Some(1)
    );
    assert_eq!(unchanged.last_success_attempt, None);
    assert!(!snapshot_exists(&f.pool, f.owner, "account-a").await?);
    Ok(())
}

#[tokio::test]
async fn reply_blocked_connection_absent_does_not_publish_or_consume() -> TestResult {
    let pool = testkit::db().await;
    let mut f = fixture_with_limits(pool, config(), short_limits()).await;
    designate(
        &f.pool,
        f.owner,
        "account-a",
        source(f.machine, PROFILE_A, REVISION_A),
        at(0),
    )
    .await?;
    f.scheduler.run_once(at(0)).await?;
    let first = take_polls(&mut f.lease).remove(0);
    let mut blocker = crate::db::begin(&f.pool).await?;
    crate::limits::lock_provider(&mut blocker, "opencode", "account-a").await?;
    let holder_pid: i32 = sqlx::query_scalar("select pg_backend_pid()")
        .fetch_one(&mut *blocker)
        .await?;
    let pool_task = f.pool.clone();
    let registry_task = f.registry.clone();
    let limits_task = f.limits.clone();
    let config_task = f.scheduler.config.clone();
    let result = success_result(&first, at(1));
    let machine = f.machine;
    let connection = f.connection;
    let task = tokio::spawn(async move {
        reply_raw(
            &pool_task,
            &registry_task,
            &limits_task,
            &config_task,
            machine,
            connection,
            at(2),
            &result,
        )
        .await
    });
    wait_pair_blocked(&f.pool, holder_pid).await?;
    drop(f.lease);
    blocker.rollback().await?;
    let joined = tokio::time::timeout(StdDuration::from_secs(5), task).await?;
    joined??;
    let unchanged = state(&f.pool, f.owner, "account-a").await?.unwrap();
    assert_eq!(
        unchanged.outstanding.as_ref().map(|a| a.request.attempt),
        Some(1)
    );
    assert_eq!(unchanged.last_success_attempt, None);
    assert!(!snapshot_exists(&f.pool, f.owner, "account-a").await?);
    Ok(())
}

#[tokio::test]
async fn reply_blocked_connection_revoked_does_not_publish_or_consume() -> TestResult {
    blocked_reply_case(|registry, machine, connection| {
        registry.revoke(machine, connection);
    })
    .await
}

#[tokio::test]
async fn reply_blocked_connection_disconnected_does_not_publish_or_consume() -> TestResult {
    blocked_reply_case(|registry, machine, connection| {
        assert!(registry.disconnect_control(machine, connection));
    })
    .await
}

#[tokio::test]
async fn run_exits_on_initial_stop_closed_sender_and_remote_stop() -> TestResult {
    let pool = testkit::db().await;
    let make = || {
        GoUsageScheduler::new(
            pool.clone(),
            Registry::new(Default::default()),
            Arc::new(LimitsConfig::default()),
            RESTORE,
            config(),
        )
    };
    let (_, stopped) = tokio::sync::watch::channel(true);
    let task = tokio::spawn(make().run(stopped));
    tokio::time::timeout(StdDuration::from_secs(1), task).await??;

    let (sender, stopped) = tokio::sync::watch::channel(false);
    let task = tokio::spawn(make().run(stopped));
    drop(sender);
    tokio::time::timeout(StdDuration::from_secs(1), task).await??;

    let (sender, stopped) = tokio::sync::watch::channel(false);
    let task = tokio::spawn(make().run(stopped));
    sender.send(true).unwrap();
    tokio::time::timeout(StdDuration::from_secs(1), task).await??;
    Ok(())
}

#[tokio::test]
async fn poll_pass_panic_preserves_outstanding_attempt_and_demand() -> TestResult {
    use crate::background::tests::{arm, reached};

    let pool = testkit::db().await;
    let seed = testkit::seed(&pool).await;
    let registry = Registry::new(Default::default());
    let mut lease =
        registry.connect_for_tests(seed.machine_id, &[CAPABILITY_GO_USAGE_POLL_V1.to_owned()]);
    let mut cfg = config();
    cfg.tick = StdDuration::from_secs(3600);
    let runner = scheduler(&pool, &registry, Arc::new(short_limits()), cfg);
    let src = || source(seed.machine_id, PROFILE_A, REVISION_A);
    designate(&pool, seed.owner_id, "a-1", src(), at(0)).await?;
    let mut passes = arm("poll_pass", 1);
    let (stop, stopped) = tokio::sync::watch::channel(false);
    let task = tokio::spawn(runner.run(stopped));
    reached(&mut passes, 1).await;
    let first = take_polls(&mut lease);
    assert_eq!(first.len(), 1);
    assert_eq!(first[0].account, "a-1");
    designate(&pool, seed.owner_id, "a-2", src(), at(0)).await?;
    reached(&mut passes, 2).await;
    let next = take_polls(&mut lease);
    assert_eq!(next.len(), 1);
    assert_eq!(next[0].account, "a-2");
    let outstanding = state(&pool, seed.owner_id, "a-1").await?.unwrap();
    assert_eq!(outstanding.outstanding.unwrap().request.attempt, 1);
    stop.send(true).unwrap();
    task.await?;
    Ok(())
}
