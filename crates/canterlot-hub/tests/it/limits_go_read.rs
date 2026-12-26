//! Чтение прямых опросов OpenCode Go: одна строка на пару без прежнего входа,
//! явные статусы окон, возраст и сбой опроса, опросчик и потребители, история и
//! прогноз по своей паре. Прежний режим без профилей остаётся без новых полей.

use canterlot_hub::{
    config::LimitsConfig,
    go_usage::{
        self, AuthenticatedConnection, PollReplyTrust, PollSource, PollStart, PollStartRequest,
        RecordedPollReply, WindowStatus,
    },
    limits::{self, DataConfidence, Observation, ObservationSource, Window},
    testkit,
};
use canterlot_proto::worker::v1::{
    GoUsagePollFailure, GoUsagePollFailureCode, GoUsagePollResult, GoUsagePollSuccess,
    GoUsagePollWindow, GoUsageWindowStatus,
};
use chrono::{DateTime, Duration, Utc};
use serde_json::Value;
use sqlx::PgPool;
use uuid::Uuid;

use crate::support::task7::Fixture;

type TestResult = Result<(), Box<dyn std::error::Error + Send + Sync>>;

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

#[derive(Clone, Copy)]
struct Declared {
    account: &'static str,
    machine: Uuid,
    profile: Uuid,
    revision: Uuid,
    connection: Uuid,
    restore: Uuid,
}

async fn add_machine(pool: &PgPool, owner: Uuid, name: &str) -> Result<Uuid, sqlx::Error> {
    let id = Uuid::now_v7();
    sqlx::query("insert into machines(id,owner_id,name) values($1,$2,$3)")
        .bind(id)
        .bind(owner)
        .bind(name)
        .execute(pool)
        .await?;
    Ok(id)
}

async fn declare_pair(f: &Fixture, machine: Uuid, account: &str, harnesses: &[&str]) -> TestResult {
    let profile = Uuid::now_v7();
    let revision = Uuid::now_v7();
    let connection = Uuid::now_v7();
    let restore: Uuid = sqlx::query_scalar("select restore_generation from installation")
        .fetch_one(&f.pool)
        .await?;
    sqlx::query("insert into go_account_revisions(machine_id,account,revision) values($1,$2,1)")
        .bind(machine)
        .bind(account)
        .execute(&f.pool)
        .await?;
    sqlx::query(
        "insert into go_profile_sources
           (machine_id,account,profile_id,binding_revision,source_state,account_revision,
            connection_id,restore_generation)
         values($1,$2,$3,$4,'ready',1,$5,$6)",
    )
    .bind(machine)
    .bind(account)
    .bind(profile)
    .bind(revision)
    .bind(connection)
    .bind(restore)
    .execute(&f.pool)
    .await?;
    sqlx::query(
        "insert into quota_pair_lifecycle
           (owner_id,provider,account,mode,origin,converted_at,confirmation_id,
            polling_machine_id,updated_at)
         values($1,'opencode',$2,'named','fresh',now(),$3,$4,now())",
    )
    .bind(f.seed.owner_id)
    .bind(account)
    .bind(Uuid::now_v7())
    .bind(machine)
    .execute(&f.pool)
    .await?;
    sqlx::query(
        "update quota_pair_lifecycle set activation_established_at=converted_at-interval '1 day'
         where owner_id=$1 and provider='opencode' and account=$2",
    )
    .bind(f.seed.owner_id)
    .bind(account)
    .execute(&f.pool)
    .await?;
    for harness in harnesses {
        sqlx::query(
            "insert into go_launch_declarations
               (machine_id,harness,account,profile_id,binding_revision,catalog_state,
                catalog_generation,connection_id,restore_generation)
             values($1,$2,$3,$4,$5,'ready',1,$6,$7)",
        )
        .bind(machine)
        .bind(*harness)
        .bind(account)
        .bind(profile)
        .bind(revision)
        .bind(connection)
        .bind(restore)
        .execute(&f.pool)
        .await?;
    }
    Ok(())
}

async fn declared(f: &Fixture, account: &'static str) -> Result<Declared, sqlx::Error> {
    let (machine, profile, revision, connection, restore): (Uuid, Uuid, Uuid, Uuid, Uuid) =
        sqlx::query_as(
            "select s.machine_id,s.profile_id,s.binding_revision,s.connection_id,
                    s.restore_generation
               from go_profile_sources s
               join machines m on m.id=s.machine_id
              where m.owner_id=$1 and s.account=$2",
        )
        .bind(f.seed.owner_id)
        .bind(account)
        .fetch_one(&f.pool)
        .await?;
    Ok(Declared {
        account,
        machine,
        profile,
        revision,
        connection,
        restore,
    })
}

type WindowSpec = (WindowStatus, u32, DateTime<Utc>);

struct PollTimes {
    started: DateTime<Utc>,
    fetched: DateTime<Utc>,
    received: DateTime<Utc>,
}

impl PollTimes {
    fn new(started: DateTime<Utc>, fetched: DateTime<Utc>, received: DateTime<Utc>) -> Self {
        Self {
            started,
            fetched,
            received,
        }
    }
}

struct PublishedWindows {
    rolling: WindowSpec,
    weekly: WindowSpec,
    monthly: WindowSpec,
}

impl PublishedWindows {
    fn new(rolling: WindowSpec, weekly: WindowSpec, monthly: WindowSpec) -> Self {
        Self {
            rolling,
            weekly,
            monthly,
        }
    }
}

async fn start_poll(
    f: &Fixture,
    pair: Declared,
    started: DateTime<Utc>,
    reply_deadline: DateTime<Utc>,
) -> Result<u64, sqlx::Error> {
    let connection = AuthenticatedConnection {
        machine_id: pair.machine,
        connection_id: pair.connection,
    };
    let mut tx = canterlot_hub::db::begin(&f.pool).await?;
    go_usage::set_poll_source_in_tx(
        &mut tx,
        f.seed.owner_id,
        pair.account,
        PollSource {
            machine_id: pair.machine,
            profile_id: pair.profile,
            binding_revision: pair.revision,
        },
        started,
    )
    .await?;
    go_usage::request_poll_in_tx(&mut tx, f.seed.owner_id, pair.account, started).await?;
    sqlx::query(
        "update go_usage_poll_state set next_due_at=null
          where owner_id=$1 and provider='opencode' and account=$2",
    )
    .bind(f.seed.owner_id)
    .bind(pair.account)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    let started_poll = {
        let mut tx = canterlot_hub::db::begin(&f.pool).await?;
        let started_poll = match go_usage::start_poll_in_tx(
            &mut tx,
            &PollStartRequest {
                owner_id: f.seed.owner_id,
                account: pair.account.to_owned(),
                connection,
                restore_generation: pair.restore,
                reply_deadline,
            },
            started,
        )
        .await?
        {
            PollStart::Started(started_poll) => started_poll,
            other => panic!("expected started poll, got {other:?}"),
        };
        tx.commit().await?;
        started_poll
    };
    Ok(started_poll.request.attempt)
}

async fn publish_success(
    f: &Fixture,
    pair: Declared,
    times: PollTimes,
    windows: PublishedWindows,
) -> TestResult {
    let PollTimes {
        started,
        fetched,
        received,
    } = times;
    let PublishedWindows {
        rolling,
        weekly,
        monthly,
    } = windows;
    let connection = AuthenticatedConnection {
        machine_id: pair.machine,
        connection_id: pair.connection,
    };
    let attempt = start_poll(f, pair, started, received + Duration::seconds(60)).await?;
    let reply = GoUsagePollResult {
        account: pair.account.to_owned(),
        profile_id: pair.profile.to_string(),
        binding_revision: pair.revision.to_string(),
        attempt,
        restore_generation: pair.restore.to_string(),
        connection_id: pair.connection.to_string(),
        success: Some(GoUsagePollSuccess {
            fetched_at_ms: u64::try_from(fetched.timestamp_millis())?,
            rolling: Some(wire_window(rolling.0, rolling.1, rolling.2)),
            weekly: Some(wire_window(weekly.0, weekly.1, weekly.2)),
            monthly: Some(wire_window(monthly.0, monthly.1, monthly.2)),
        }),
        failure: None,
    };
    let mut tx = canterlot_hub::db::begin(&f.pool).await?;
    let outcome = go_usage::record_reply_in_tx(
        &mut tx,
        PollReplyTrust {
            owner_id: f.seed.owner_id,
            connection,
            restore_generation: pair.restore,
            hub_received_at: received,
            next_due_at: received + Duration::minutes(4),
        },
        &reply,
    )
    .await?;
    assert!(
        matches!(outcome, RecordedPollReply::Published { .. }),
        "expected published snapshot, got {outcome:?}"
    );
    tx.commit().await?;
    Ok(())
}

async fn publish_failure(
    f: &Fixture,
    pair: Declared,
    started: DateTime<Utc>,
    received: DateTime<Utc>,
    code: GoUsagePollFailureCode,
    retry_after_seconds: Option<u32>,
) -> TestResult {
    let connection = AuthenticatedConnection {
        machine_id: pair.machine,
        connection_id: pair.connection,
    };
    let attempt = start_poll(f, pair, started, received + Duration::seconds(60)).await?;
    let reply = GoUsagePollResult {
        account: pair.account.to_owned(),
        profile_id: pair.profile.to_string(),
        binding_revision: pair.revision.to_string(),
        attempt,
        restore_generation: pair.restore.to_string(),
        connection_id: pair.connection.to_string(),
        success: None,
        failure: Some(GoUsagePollFailure {
            code: code as i32,
            retry_after_seconds,
        }),
    };
    let mut tx = canterlot_hub::db::begin(&f.pool).await?;
    let outcome = go_usage::record_reply_in_tx(
        &mut tx,
        PollReplyTrust {
            owner_id: f.seed.owner_id,
            connection,
            restore_generation: pair.restore,
            hub_received_at: received,
            next_due_at: received + Duration::seconds(i64::from(retry_after_seconds.unwrap_or(0))),
        },
        &reply,
    )
    .await?;
    assert!(
        matches!(outcome, RecordedPollReply::Failed { .. }),
        "expected failed poll, got {outcome:?}"
    );
    tx.commit().await?;
    Ok(())
}

fn opencode_rows(list: &Value) -> Vec<&Value> {
    list.as_array()
        .expect("limits list")
        .iter()
        .filter(|row| row["provider"] == "opencode")
        .collect()
}

fn row_of<'a>(rows: &'a [&Value], account: &str) -> &'a Value {
    rows.iter()
        .find(|row| row["account"] == account)
        .unwrap_or_else(|| panic!("missing opencode row {account}: {rows:?}"))
}

#[tokio::test]
async fn two_named_go_pairs_are_one_card_each_without_legacy_login() -> TestResult {
    let pool = testkit::db().await;
    let f = Fixture::new(pool).await;
    let owner = f.seed.owner_id;
    sqlx::query("update machines set name='machine-a' where id=$1")
        .bind(f.seed.machine_id)
        .execute(&f.pool)
        .await?;
    let machine_b = add_machine(&f.pool, owner, "machine-b").await?;
    declare_pair(&f, f.seed.machine_id, "go-primary", &["opencode", "pi"]).await?;
    declare_pair(&f, machine_b, "go-secondary", &["pi"]).await?;
    let pair_a = declared(&f, "go-primary").await?;
    // Прежняя запись владельца существует, но не предлагается машинами и не смешивается с парами.
    let now = Utc::now();
    sqlx::query(
        "insert into provider_limits(provider,account,five_hour_used_permille,
           five_hour_resets_at,five_hour_observed_at)
         values('opencode','owner',110,$1,$2)",
    )
    .bind(now + Duration::hours(2))
    .bind(now - Duration::minutes(5))
    .execute(&f.pool)
    .await?;
    let started = now - Duration::minutes(3);
    let fetched = now - Duration::minutes(2);
    let received = now - Duration::minutes(1);
    let reset_rolling = now + Duration::hours(4);
    let reset_weekly = now + Duration::days(6);
    let reset_monthly = now + Duration::days(20);
    publish_success(
        &f,
        pair_a,
        PollTimes::new(started, fetched, received),
        PublishedWindows::new(
            (WindowStatus::Ok, 20, reset_rolling),
            (WindowStatus::RateLimited, 99, reset_weekly),
            (WindowStatus::Ok, 40, reset_monthly),
        ),
    )
    .await?;
    let list = f.get("/api/v1/limits").await;
    let rows = opencode_rows(&list);
    assert_eq!(rows.len(), 2, "one row per pair, no owner row: {list}");
    let a = row_of(&rows, "go-primary");
    let b = row_of(&rows, "go-secondary");
    assert_eq!(a["weekly"]["used_permille"], 990);
    assert_eq!(
        a["weekly"]["status"], "rate_limited",
        "99% rate-limited must be an explicit status: {a}"
    );
    assert_eq!(a["five_hour"]["status"], "ok");
    assert_eq!(a["monthly"]["status"], "ok");
    assert_eq!(a["direct"]["poller_machine_name"], "machine-a");
    let a_consumers: Vec<&str> = a["direct"]["consumers"]
        .as_array()
        .expect("consumers")
        .iter()
        .map(|item| item["harness"].as_str().unwrap())
        .collect();
    assert_eq!(a_consumers, ["opencode", "pi"]);
    assert_eq!(a["direct"]["fetched_at"], testkit_time(fetched));
    assert_eq!(a["direct"]["received_at"], testkit_time(received));
    assert_eq!(a["direct"]["in_flight"], false);
    assert!(a["direct"]["last_failure"].is_null());

    assert!(b["five_hour"].is_null(), "no data is not zero: {b}");
    assert!(b["weekly"].is_null(), "no data is not zero: {b}");
    assert!(b["monthly"].is_null(), "no data is not zero: {b}");
    assert_eq!(b["account"], "go-secondary");
    assert_eq!(b["direct"]["poller_machine_name"], "machine-b");
    let b_consumers = b["direct"]["consumers"].as_array().expect("consumers");
    assert_eq!(b_consumers.len(), 1);
    assert_eq!(b_consumers[0]["harness"], "pi");
    assert!(b["direct"]["fetched_at"].is_null());

    let history = f.get("/api/v1/limits/history?provider=opencode").await;
    let series = history["series"].as_array().expect("series");
    let accounts: Vec<&str> = series
        .iter()
        .map(|item| item["account"].as_str().unwrap())
        .collect();
    assert_eq!(accounts, ["go-primary", "go-secondary"], "{history}");
    let series_a = series
        .iter()
        .find(|item| item["account"] == "go-primary")
        .unwrap();
    let series_b = series
        .iter()
        .find(|item| item["account"] == "go-secondary")
        .unwrap();
    assert_eq!(series_a["monthly"].as_array().unwrap().len(), 1);
    assert_eq!(series_a["monthly"][0]["used_permille"], 400);
    assert_eq!(series_b["monthly"].as_array().unwrap().len(), 0);
    Ok(())
}

fn testkit_time(at: DateTime<Utc>) -> String {
    at.to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

#[tokio::test]
async fn failed_and_stale_polls_keep_the_last_whole_success_but_not_healthy() -> TestResult {
    let pool = testkit::db().await;
    let f = Fixture::new(pool).await;
    let owner = f.seed.owner_id;
    sqlx::query("update machines set name='machine-a' where id=$1")
        .bind(f.seed.machine_id)
        .execute(&f.pool)
        .await?;
    let machine_b = add_machine(&f.pool, owner, "machine-b").await?;
    declare_pair(&f, f.seed.machine_id, "go-primary", &["opencode"]).await?;
    declare_pair(&f, machine_b, "go-secondary", &["pi"]).await?;
    let pair_a = declared(&f, "go-primary").await?;
    let pair_b = declared(&f, "go-secondary").await?;
    let now = Utc::now();

    // A: последний успех старше порога свежести, данные целиком сохраняются.
    publish_success(
        &f,
        pair_a,
        PollTimes::new(
            now - Duration::minutes(52),
            now - Duration::minutes(50),
            now - Duration::minutes(49),
        ),
        PublishedWindows::new(
            (WindowStatus::Ok, 10, now + Duration::hours(3)),
            (WindowStatus::Ok, 30, now + Duration::days(6)),
            (WindowStatus::Ok, 50, now + Duration::days(20)),
        ),
    )
    .await?;

    // B: успешный снимок с 99% rate-limited, затем отдельный сбой опроса.
    let fetched_b = now - Duration::minutes(5);
    let received_b = now - Duration::minutes(4);
    publish_success(
        &f,
        pair_b,
        PollTimes::new(now - Duration::minutes(6), fetched_b, received_b),
        PublishedWindows::new(
            (WindowStatus::Ok, 25, now + Duration::hours(4)),
            (WindowStatus::RateLimited, 99, now + Duration::days(6)),
            (WindowStatus::Ok, 60, now + Duration::days(20)),
        ),
    )
    .await?;
    publish_failure(
        &f,
        pair_b,
        now - Duration::minutes(2),
        now - Duration::minutes(1),
        GoUsagePollFailureCode::RateLimited,
        Some(600),
    )
    .await?;

    let list = f.get("/api/v1/limits").await;
    let rows = opencode_rows(&list);
    let a = row_of(&rows, "go-primary");
    let b = row_of(&rows, "go-secondary");
    assert_eq!(
        a["weekly"]["used_permille"], 300,
        "stale success stays whole"
    );
    assert_eq!(a["five_hour"]["status"], "ok");
    assert_eq!(
        a["direct"]["fetched_at"],
        testkit_time(now - Duration::minutes(50))
    );
    assert!(a["direct"]["last_failure"].is_null());
    assert_eq!(
        b["weekly"]["used_permille"], 990,
        "error retains last whole success"
    );
    assert_eq!(b["weekly"]["status"], "rate_limited");
    assert_eq!(b["monthly"]["used_permille"], 600);
    assert_eq!(b["direct"]["last_failure"], "rate_limited");
    assert_eq!(b["direct"]["retry_after_seconds"], 600);
    assert_eq!(b["direct"]["fetched_at"], testkit_time(fetched_b));
    assert_eq!(b["direct"]["received_at"], testkit_time(received_b));
    assert_eq!(
        b["direct"]["last_failure_at"],
        testkit_time(now - Duration::minutes(1))
    );
    assert_eq!(b["direct"]["in_flight"], false);
    Ok(())
}

#[tokio::test]
async fn forecast_and_history_stay_with_their_own_pair() -> TestResult {
    let pool = testkit::db().await;
    let f = Fixture::new(pool).await;
    let owner = f.seed.owner_id;
    sqlx::query("update machines set name='machine-a' where id=$1")
        .bind(f.seed.machine_id)
        .execute(&f.pool)
        .await?;
    let machine_b = add_machine(&f.pool, owner, "machine-b").await?;
    declare_pair(&f, f.seed.machine_id, "go-primary", &["opencode"]).await?;
    declare_pair(&f, machine_b, "go-secondary", &["pi"]).await?;
    let pair_a = declared(&f, "go-primary").await?;
    let pair_b = declared(&f, "go-secondary").await?;
    let now = Utc::now();
    let reset_rolling = now + Duration::hours(4);
    let reset_weekly = now + Duration::days(6);
    let reset_monthly = now + Duration::days(20);
    publish_success(
        &f,
        pair_a,
        PollTimes::new(
            now - Duration::minutes(42),
            now - Duration::minutes(40),
            now - Duration::minutes(39),
        ),
        PublishedWindows::new(
            (WindowStatus::Ok, 20, reset_rolling),
            (WindowStatus::Ok, 30, reset_weekly),
            (WindowStatus::Ok, 40, reset_monthly),
        ),
    )
    .await?;
    publish_success(
        &f,
        pair_a,
        PollTimes::new(
            now - Duration::minutes(22),
            now - Duration::minutes(20),
            now - Duration::minutes(19),
        ),
        PublishedWindows::new(
            (WindowStatus::Ok, 40, reset_rolling),
            (WindowStatus::Ok, 60, reset_weekly),
            (WindowStatus::Ok, 80, reset_monthly),
        ),
    )
    .await?;
    publish_success(
        &f,
        pair_b,
        PollTimes::new(
            now - Duration::minutes(15),
            now - Duration::minutes(13),
            now - Duration::minutes(12),
        ),
        PublishedWindows::new(
            (WindowStatus::Ok, 10, reset_rolling),
            (WindowStatus::Ok, 15, reset_weekly),
            (WindowStatus::Ok, 20, reset_monthly),
        ),
    )
    .await?;

    let list = f.get("/api/v1/limits").await;
    let rows = opencode_rows(&list);
    let a = row_of(&rows, "go-primary");
    let b = row_of(&rows, "go-secondary");
    assert_eq!(
        a["five_hour"]["forecast"]["rate_permille_per_hour"], 600,
        "A forecast comes from A snapshots: {a}"
    );
    assert_eq!(
        a["weekly"]["forecast"]["rate_permille_per_hour"], 900,
        "A weekly forecast comes from A snapshots: {a}"
    );
    let b_rate = b["five_hour"]["forecast"]["rate_permille_per_hour"]
        .as_i64()
        .expect("B single-snapshot forecast");
    assert!(
        (100..=200).contains(&b_rate) && b_rate != 600,
        "B forecast is built from B alone: {b}"
    );

    let history = f.get("/api/v1/limits/history?provider=opencode").await;
    let series = history["series"].as_array().expect("series");
    let series_a = series
        .iter()
        .find(|item| item["account"] == "go-primary")
        .unwrap();
    let series_b = series
        .iter()
        .find(|item| item["account"] == "go-secondary")
        .unwrap();
    assert_eq!(series_a["five_hour"].as_array().unwrap().len(), 2);
    assert_eq!(series_a["weekly"].as_array().unwrap().len(), 2);
    assert_eq!(series_a["monthly"].as_array().unwrap().len(), 2);
    assert_eq!(series_b["five_hour"].as_array().unwrap().len(), 1);
    assert_eq!(series_b["weekly"].as_array().unwrap().len(), 1);
    assert_eq!(series_b["monthly"].as_array().unwrap().len(), 1);
    Ok(())
}

async fn seed_source(f: &Fixture, pair: Declared, now: DateTime<Utc>) -> TestResult {
    let mut tx = canterlot_hub::db::begin(&f.pool).await?;
    go_usage::set_poll_source_in_tx(
        &mut tx,
        f.seed.owner_id,
        pair.account,
        PollSource {
            machine_id: pair.machine,
            profile_id: pair.profile,
            binding_revision: pair.revision,
        },
        now,
    )
    .await?;
    tx.commit().await?;
    Ok(())
}

async fn invalidation_events(f: &Fixture, account: &str) -> Result<Vec<Value>, sqlx::Error> {
    sqlx::query_scalar(
        "select payload from events
          where kind='limits_pair_invalidated' and payload->>'account'=$1
          order by scope_seq",
    )
    .bind(account)
    .fetch_all(&f.pool)
    .await
}

#[tokio::test]
async fn direct_poll_outcomes_emit_pair_invalidations_for_status_failure_and_recovery() -> TestResult
{
    let pool = testkit::db().await;
    let f = Fixture::new(pool).await;
    let owner = f.seed.owner_id;
    sqlx::query("update machines set name='machine-a' where id=$1")
        .bind(f.seed.machine_id)
        .execute(&f.pool)
        .await?;
    let machine_b = add_machine(&f.pool, owner, "machine-b").await?;
    declare_pair(&f, f.seed.machine_id, "go-primary", &["opencode", "pi"]).await?;
    declare_pair(&f, machine_b, "go-secondary", &["pi"]).await?;
    let pair_a = declared(&f, "go-primary").await?;
    let pair_b = declared(&f, "go-secondary").await?;
    let now = Utc::now();
    seed_source(&f, pair_a, now).await?;
    seed_source(&f, pair_b, now).await?;
    let base_a = invalidation_events(&f, "go-primary").await?.len();
    let base_b = invalidation_events(&f, "go-secondary").await?.len();
    assert_eq!(base_a, 1);
    assert_eq!(base_b, 1);
    let reset_rolling = now + Duration::hours(4);
    let reset_weekly = now + Duration::days(6);
    let reset_monthly = now + Duration::days(20);
    publish_success(
        &f,
        pair_a,
        PollTimes::new(
            now - Duration::seconds(300),
            now - Duration::seconds(240),
            now - Duration::seconds(180),
        ),
        PublishedWindows::new(
            (WindowStatus::Ok, 20, reset_rolling),
            (WindowStatus::Ok, 99, reset_weekly),
            (WindowStatus::Ok, 40, reset_monthly),
        ),
    )
    .await?;
    let first_events = invalidation_events(&f, "go-primary").await?;
    assert_eq!(first_events.len(), base_a + 1, "{first_events:?}");
    assert_eq!(first_events.last().unwrap()["provider"], "opencode");
    assert_eq!(first_events.last().unwrap()["account"], "go-primary");
    // Тот же расход и сброс, но статус окна стал rate_limited: новое событие
    // инвалидации пары должно уйти и обновить статус без перезагрузки.
    publish_success(
        &f,
        pair_a,
        PollTimes::new(
            now - Duration::seconds(150),
            now - Duration::seconds(140),
            now - Duration::seconds(130),
        ),
        PublishedWindows::new(
            (WindowStatus::Ok, 20, reset_rolling),
            (WindowStatus::RateLimited, 99, reset_weekly),
            (WindowStatus::Ok, 40, reset_monthly),
        ),
    )
    .await?;
    assert_eq!(
        invalidation_events(&f, "go-primary").await?.len(),
        base_a + 2
    );

    // Первый же опрос без успеха: данных нет, но сбой и пара видны.
    publish_failure(
        &f,
        pair_b,
        now - Duration::seconds(120),
        now - Duration::seconds(110),
        GoUsagePollFailureCode::ServerError,
        None,
    )
    .await?;
    let failures = invalidation_events(&f, "go-secondary").await?;
    assert_eq!(failures.len(), base_b + 1, "{failures:?}");
    assert_eq!(failures.last().unwrap()["account"], "go-secondary");
    let list = f
        .get("/api/v1/limits?provider=opencode&account=go-secondary")
        .await;
    let rows = opencode_rows(&list);
    assert_eq!(
        rows.len(),
        1,
        "pair filter returns only the requested pair: {list}"
    );
    let b = rows[0];
    assert_eq!(b["account"], "go-secondary");
    assert!(b["weekly"].is_null(), "no success is not zero: {b}");
    assert_eq!(b["direct"]["last_failure"], "unavailable");

    // Успех после сбоя снимает ошибку и снова отдаёт окна.
    publish_success(
        &f,
        pair_b,
        PollTimes::new(
            now - Duration::seconds(90),
            now - Duration::seconds(80),
            now - Duration::seconds(70),
        ),
        PublishedWindows::new(
            (WindowStatus::Ok, 10, reset_rolling),
            (WindowStatus::Ok, 15, reset_weekly),
            (WindowStatus::Ok, 20, reset_monthly),
        ),
    )
    .await?;
    assert_eq!(
        invalidation_events(&f, "go-secondary").await?.len(),
        base_b + 2
    );
    let recovered = f
        .get("/api/v1/limits?provider=opencode&account=go-secondary")
        .await;
    let recovered_rows = opencode_rows(&recovered);
    assert_eq!(recovered_rows.len(), 1);
    assert!(recovered_rows[0]["direct"]["last_failure"].is_null());
    assert_eq!(recovered_rows[0]["weekly"]["used_permille"], 150);
    // Legacy-события и старый клиент не ломаются: прежний вид событий остаётся в схеме.
    let legacy = f.get("/api/v1/limits").await;
    assert_eq!(opencode_rows(&legacy).len(), 2);
    Ok(())
}

#[tokio::test]
async fn source_switch_uses_current_declaration_and_hides_old_snapshot_windows() -> TestResult {
    let pool = testkit::db().await;
    let f = Fixture::new(pool).await;
    let owner = f.seed.owner_id;
    sqlx::query("update machines set name='machine-a' where id=$1")
        .bind(f.seed.machine_id)
        .execute(&f.pool)
        .await?;
    let machine_b = add_machine(&f.pool, owner, "machine-b").await?;
    declare_pair(&f, f.seed.machine_id, "go-primary", &["opencode", "pi"]).await?;
    let pair_a = declared(&f, "go-primary").await?;
    let now = Utc::now();
    let reset_rolling = now + Duration::hours(4);
    let reset_weekly = now + Duration::days(6);
    let reset_monthly = now + Duration::days(20);
    publish_success(
        &f,
        pair_a,
        PollTimes::new(
            now - Duration::minutes(3),
            now - Duration::minutes(2),
            now - Duration::minutes(1),
        ),
        PublishedWindows::new(
            (WindowStatus::Ok, 20, reset_rolling),
            (WindowStatus::RateLimited, 99, reset_weekly),
            (WindowStatus::Ok, 40, reset_monthly),
        ),
    )
    .await?;
    let before = f.get("/api/v1/limits").await;
    let before_rows = opencode_rows(&before);
    let before_a = row_of(&before_rows, "go-primary");
    assert_eq!(before_a["direct"]["poller_machine_name"], "machine-a");
    assert_eq!(before_a["weekly"]["used_permille"], 990);

    // Источник переехал на machine-b с новой ревизией; старый снимок и проекция остаются в базе.
    sqlx::query(
        "insert into go_account_revisions(machine_id,account,revision) values($1,'go-primary',2)",
    )
    .bind(machine_b)
    .execute(&f.pool)
    .await?;
    let profile_b = Uuid::now_v7();
    let revision_b = Uuid::now_v7();
    let connection_b = Uuid::now_v7();
    let restore_b: Uuid = sqlx::query_scalar("select restore_generation from installation")
        .fetch_one(&f.pool)
        .await?;
    sqlx::query("delete from go_profile_sources where account='go-primary'")
        .execute(&f.pool)
        .await?;
    sqlx::query("delete from go_launch_declarations where account='go-primary'")
        .execute(&f.pool)
        .await?;
    sqlx::query(
        "insert into go_profile_sources
           (machine_id,account,profile_id,binding_revision,source_state,account_revision,
            connection_id,restore_generation)
         values($1,'go-primary',$2,$3,'ready',2,$4,$5)",
    )
    .bind(machine_b)
    .bind(profile_b)
    .bind(revision_b)
    .bind(connection_b)
    .bind(restore_b)
    .execute(&f.pool)
    .await?;
    sqlx::query(
        "insert into go_launch_declarations
           (machine_id,harness,account,profile_id,binding_revision,catalog_state,
            catalog_generation,connection_id,restore_generation)
         values($1,'pi','go-primary',$2,$3,'ready',2,$4,$5)",
    )
    .bind(machine_b)
    .bind(profile_b)
    .bind(revision_b)
    .bind(connection_b)
    .bind(restore_b)
    .execute(&f.pool)
    .await?;
    sqlx::query(
        "update quota_pair_lifecycle set polling_machine_id=$2
          where owner_id=$1 and provider='opencode' and account='go-primary'",
    )
    .bind(owner)
    .bind(machine_b)
    .execute(&f.pool)
    .await?;
    sqlx::query(
        "update quota_pair_lifecycle set activation_established_at=$2
         where owner_id=$1 and provider='opencode' and account='go-primary'",
    )
    .bind(owner)
    .bind(now - Duration::seconds(50))
    .execute(&f.pool)
    .await?;
    let mut tx = canterlot_hub::db::begin(&f.pool).await?;
    go_usage::set_poll_source_in_tx(
        &mut tx,
        owner,
        "go-primary",
        PollSource {
            machine_id: machine_b,
            profile_id: profile_b,
            binding_revision: revision_b,
        },
        now,
    )
    .await?;
    tx.commit().await?;

    let switched = f.get("/api/v1/limits").await;
    let switched_rows = opencode_rows(&switched);
    let switched_a = row_of(&switched_rows, "go-primary");
    assert_eq!(
        switched_a["direct"]["poller_machine_name"], "machine-b",
        "current authoritative poller is machine-b"
    );
    let consumers = switched_a["direct"]["consumers"].as_array().unwrap();
    assert_eq!(consumers.len(), 1);
    assert_eq!(consumers[0]["machine_name"], "machine-b");
    assert_eq!(consumers[0]["harness"], "pi");
    assert!(
        switched_a["five_hour"].is_null()
            && switched_a["weekly"].is_null()
            && switched_a["monthly"].is_null(),
        "old snapshot and provider_limits windows must not show for new source: {switched_a}"
    );
    assert!(switched_a["direct"]["started_at"].is_null());
    assert!(switched_a["direct"]["fetched_at"].is_null());

    let pair_b = Declared {
        account: "go-primary",
        machine: machine_b,
        profile: profile_b,
        revision: revision_b,
        connection: connection_b,
        restore: restore_b,
    };
    publish_success(
        &f,
        pair_b,
        PollTimes::new(
            now - Duration::seconds(40),
            now - Duration::seconds(30),
            now - Duration::seconds(20),
        ),
        PublishedWindows::new(
            (WindowStatus::Ok, 30, reset_rolling),
            (WindowStatus::Ok, 50, reset_weekly),
            (WindowStatus::Ok, 60, reset_monthly),
        ),
    )
    .await?;
    let after = f.get("/api/v1/limits").await;
    let after_rows = opencode_rows(&after);
    let after_a = row_of(&after_rows, "go-primary");
    assert_eq!(after_a["direct"]["poller_machine_name"], "machine-b");
    assert_eq!(after_a["weekly"]["used_permille"], 500);
    assert_eq!(after_a["weekly"]["status"], "ok");
    Ok(())
}

#[tokio::test]
async fn source_conflict_and_late_stale_state_do_not_show_stale_poller_or_windows() -> TestResult {
    let pool = testkit::db().await;
    let f = Fixture::new(pool).await;
    let owner = f.seed.owner_id;
    sqlx::query("update machines set name='machine-a' where id=$1")
        .bind(f.seed.machine_id)
        .execute(&f.pool)
        .await?;
    let machine_b = add_machine(&f.pool, owner, "machine-b").await?;
    declare_pair(&f, f.seed.machine_id, "go-primary", &["opencode"]).await?;
    let pair_a = declared(&f, "go-primary").await?;
    let now = Utc::now();
    let reset_rolling = now + Duration::hours(4);
    let reset_weekly = now + Duration::days(6);
    let reset_monthly = now + Duration::days(20);
    publish_success(
        &f,
        pair_a,
        PollTimes::new(
            now - Duration::minutes(3),
            now - Duration::minutes(2),
            now - Duration::minutes(1),
        ),
        PublishedWindows::new(
            (WindowStatus::Ok, 20, reset_rolling),
            (WindowStatus::Ok, 99, reset_weekly),
            (WindowStatus::Ok, 40, reset_monthly),
        ),
    )
    .await?;

    // Второй источник того же аккаунта — конфликт: ни старый опросчик, ни его окна не выдаются.
    let second_profile = Uuid::now_v7();
    let second_revision = Uuid::now_v7();
    sqlx::query(
        "insert into go_profile_sources
           (machine_id,account,profile_id,binding_revision,source_state,account_revision,
            connection_id,restore_generation)
         values($1,'go-primary',$2,$3,'ready',1,$4,$5)",
    )
    .bind(machine_b)
    .bind(second_profile)
    .bind(second_revision)
    .bind(Uuid::now_v7())
    .bind(pair_a.restore)
    .execute(&f.pool)
    .await?;
    let conflict = f.get("/api/v1/limits").await;
    let conflict_rows = opencode_rows(&conflict);
    let conflict_a = row_of(&conflict_rows, "go-primary");
    assert!(
        conflict_a["direct"]["poller_machine_name"].is_null(),
        "conflict must not show stale machine-a poller: {conflict_a}"
    );
    assert!(conflict_a["five_hour"].is_null() && conflict_a["weekly"].is_null());

    // Убираем конфликт, но объявление ревизии уже обновилось, а состояние опроса отстало.
    sqlx::query("delete from go_profile_sources where machine_id=$1 and account='go-primary'")
        .bind(machine_b)
        .execute(&f.pool)
        .await?;
    let new_profile = Uuid::now_v7();
    let new_revision = Uuid::now_v7();
    sqlx::query(
        "update go_profile_sources
            set profile_id=$3,binding_revision=$4,account_revision=2
          where machine_id=$1 and account=$2",
    )
    .bind(f.seed.machine_id)
    .bind("go-primary")
    .bind(new_profile)
    .bind(new_revision)
    .execute(&f.pool)
    .await?;
    let stale = f.get("/api/v1/limits").await;
    let stale_rows = opencode_rows(&stale);
    let stale_a = row_of(&stale_rows, "go-primary");
    assert!(
        stale_a["direct"]["poller_machine_name"].is_null(),
        "late stale state must not be shown as current poller: {stale_a}"
    );
    assert!(
        stale_a["five_hour"].is_null()
            && stale_a["weekly"].is_null()
            && stale_a["monthly"].is_null(),
        "stale snapshot of old revision must not show windows: {stale_a}"
    );
    Ok(())
}

#[tokio::test]
async fn legacy_transition_does_not_let_historical_direct_data_override_legacy() -> TestResult {
    let pool = testkit::db().await;
    let f = Fixture::new(pool).await;
    let owner = f.seed.owner_id;
    sqlx::query("update machines set name='machine-a' where id=$1")
        .bind(f.seed.machine_id)
        .execute(&f.pool)
        .await?;
    declare_pair(&f, f.seed.machine_id, "go-primary", &["opencode"]).await?;
    let pair_a = declared(&f, "go-primary").await?;
    let now = Utc::now();
    publish_success(
        &f,
        pair_a,
        PollTimes::new(
            now - Duration::minutes(3),
            now - Duration::minutes(2),
            now - Duration::minutes(1),
        ),
        PublishedWindows::new(
            (WindowStatus::Ok, 20, now + Duration::hours(4)),
            (WindowStatus::RateLimited, 99, now + Duration::days(6)),
            (WindowStatus::Ok, 40, now + Duration::days(20)),
        ),
    )
    .await?;
    // Возврат пары в прежний канал: исторические state/snapshot остаются, но режим уже legacy.
    sqlx::query(
        "update quota_pair_lifecycle
            set mode='legacy', converted_at=null, confirmation_id=null, polling_machine_id=null
          where owner_id=$1 and provider='opencode' and account='go-primary'",
    )
    .bind(owner)
    .execute(&f.pool)
    .await?;
    sqlx::query(
        "insert into machine_harnesses(machine_id,harness,provider,title,account)
         values($1,'opencode','opencode','opencode','go-primary')
         on conflict (machine_id,harness) do update set account=excluded.account",
    )
    .bind(f.seed.machine_id)
    .execute(&f.pool)
    .await?;
    let observed = now - Duration::seconds(30);
    for (window, used) in [
        (Window::FiveHour, 111),
        (Window::Weekly, 222),
        (Window::Monthly, 333),
    ] {
        let mut tx = f.pool.begin().await?;
        limits::record_observation_in_tx(
            &mut tx,
            owner,
            &Observation {
                provider: "opencode".into(),
                account: "go-primary".into(),
                window,
                used_permille: used,
                resets_at: Some(now + Duration::hours(3)),
                observed_at: observed,
                source: ObservationSource::Poll,
                data_confidence: DataConfidence::Exact,
                machine_id: f.seed.machine_id,
                execution_id: None,
            },
            now,
            &LimitsConfig::default(),
            Uuid::now_v7(),
        )
        .await?;
        tx.commit().await?;
    }
    let list = f.get("/api/v1/limits").await;
    let rows = opencode_rows(&list);
    let row = row_of(&rows, "go-primary");
    assert!(
        row.get("direct").is_none(),
        "legacy mode must not expose historical direct data: {row}"
    );
    assert!(row["five_hour"].get("status").is_none());
    assert!(row["weekly"].get("status").is_none());
    assert_eq!(row["five_hour"]["used_permille"], 111);
    assert_eq!(row["weekly"]["used_permille"], 222);
    assert_eq!(row["monthly"]["used_permille"], 333);
    Ok(())
}

#[tokio::test]
async fn legacy_single_profile_row_keeps_the_old_read_shape() -> TestResult {
    let pool = testkit::db().await;
    let f = Fixture::new(pool).await;
    testkit::offer_provider(&f.pool, f.seed.machine_id, "opencode").await;
    let now = Utc::now();
    let observed = now - Duration::minutes(2);
    for (window, used) in [
        (Window::FiveHour, 120),
        (Window::Weekly, 340),
        (Window::Monthly, 560),
    ] {
        let mut tx = f.pool.begin().await?;
        limits::record_observation_in_tx(
            &mut tx,
            f.seed.owner_id,
            &Observation {
                provider: "opencode".into(),
                account: "owner".into(),
                window,
                used_permille: used,
                resets_at: Some(now + Duration::hours(3)),
                observed_at: observed,
                source: ObservationSource::Poll,
                data_confidence: DataConfidence::Exact,
                machine_id: f.seed.machine_id,
                execution_id: None,
            },
            now,
            &LimitsConfig::default(),
            Uuid::now_v7(),
        )
        .await?;
        tx.commit().await?;
    }
    let list = f.get("/api/v1/limits").await;
    let rows = opencode_rows(&list);
    assert_eq!(rows.len(), 1);
    let row = rows[0];
    assert_eq!(row["account"], "owner");
    assert!(
        row.get("direct").is_none(),
        "legacy row must not invent direct poll data: {row}"
    );
    assert!(row["five_hour"].get("status").is_none());
    assert!(row["weekly"].get("status").is_none());
    assert!(row["monthly"].get("status").is_none());
    assert_eq!(row["five_hour"]["used_permille"], 120);
    assert_eq!(row["weekly"]["used_permille"], 340);
    assert_eq!(row["monthly"]["used_permille"], 560);
    Ok(())
}

async fn named_row(f: &Fixture) -> Value {
    let list = f
        .get("/api/v1/limits?provider=opencode&account=go-primary")
        .await;
    let rows = opencode_rows(&list);
    assert_eq!(rows.len(), 1, "{list}");
    row_of(&rows, "go-primary").clone()
}

async fn reactivate(f: &Fixture, established_at: DateTime<Utc>) -> TestResult {
    sqlx::query(
        "update quota_pair_lifecycle set confirmation_id=$2
         where owner_id=$1 and provider='opencode' and account='go-primary'",
    )
    .bind(f.seed.owner_id)
    .bind(Uuid::now_v7())
    .execute(&f.pool)
    .await?;
    sqlx::query(
        "update quota_pair_lifecycle set activation_established_at=$2
         where owner_id=$1 and provider='opencode' and account='go-primary'",
    )
    .bind(f.seed.owner_id)
    .bind(established_at)
    .execute(&f.pool)
    .await?;
    Ok(())
}

async fn named_sample(
    f: &Fixture,
    started: DateTime<Utc>,
    reset_base: DateTime<Utc>,
    used: u32,
) -> TestResult {
    publish_success(
        f,
        declared(f, "go-primary").await?,
        PollTimes::new(
            started,
            started + Duration::seconds(1),
            started + Duration::seconds(2),
        ),
        PublishedWindows::new(
            (WindowStatus::Ok, used, reset_base + Duration::hours(3)),
            (
                WindowStatus::RateLimited,
                used,
                reset_base + Duration::days(5),
            ),
            (WindowStatus::Ok, used, reset_base + Duration::days(20)),
        ),
    )
    .await
}

fn assert_no_named_sample(row: &Value) {
    for window in ["five_hour", "weekly", "monthly"] {
        assert!(row[window].is_null(), "unexpected {window} in {row}");
    }
    for field in ["started_at", "fetched_at", "received_at"] {
        assert!(
            row["direct"][field].is_null(),
            "unexpected {field} in {row}"
        );
    }
}

#[tokio::test]
async fn named_current_hides_previous_activation_success_and_failure() -> TestResult {
    let pool = testkit::db().await;
    let f = Fixture::new(pool).await;
    declare_pair(&f, f.seed.machine_id, "go-primary", &["pi"]).await?;
    let now = Utc::now();
    named_sample(&f, now - Duration::minutes(20), now, 20).await?;
    publish_failure(
        &f,
        declared(&f, "go-primary").await?,
        now - Duration::minutes(10),
        now - Duration::minutes(9),
        GoUsagePollFailureCode::RateLimited,
        Some(600),
    )
    .await?;
    let before = named_row(&f).await;
    assert_eq!(before["five_hour"]["used_permille"], 200);
    assert_eq!(before["weekly"]["status"], "rate_limited");
    assert_eq!(before["monthly"]["used_permille"], 200);
    assert_eq!(before["direct"]["last_failure"], "rate_limited");
    reactivate(&f, now - Duration::minutes(8)).await?;
    let after = named_row(&f).await;
    assert_no_named_sample(&after);
    for field in ["last_failure", "last_failure_at", "retry_after_seconds"] {
        assert!(
            after["direct"][field].is_null(),
            "unexpected {field} in {after}"
        );
    }
    Ok(())
}

#[tokio::test]
async fn named_current_retains_last_good_during_retry() -> TestResult {
    let pool = testkit::db().await;
    let f = Fixture::new(pool).await;
    declare_pair(&f, f.seed.machine_id, "go-primary", &["pi"]).await?;
    let now = Utc::now();
    let pair = declared(&f, "go-primary").await?;
    named_sample(&f, now - Duration::minutes(20), now, 20).await?;
    publish_failure(
        &f,
        pair,
        now - Duration::minutes(10),
        now - Duration::minutes(9),
        GoUsagePollFailureCode::RateLimited,
        Some(600),
    )
    .await?;
    let before = named_row(&f).await;
    let retry_at = now - Duration::minutes(8);
    start_poll(&f, declared(&f, "go-primary").await?, retry_at, now).await?;
    let retry = named_row(&f).await;
    assert_eq!(retry["five_hour"], before["five_hour"]);
    assert_eq!(retry["weekly"], before["weekly"]);
    assert_eq!(retry["monthly"], before["monthly"]);
    assert_eq!(
        retry["direct"]["started_at"],
        before["direct"]["started_at"]
    );
    assert_eq!(
        retry["direct"]["last_failure_at"],
        before["direct"]["last_failure_at"]
    );
    assert_eq!(retry["direct"]["last_failure"], "unavailable");
    assert!(retry["direct"]["retry_after_seconds"].is_null());
    assert_eq!(retry["direct"]["in_flight"], true);
    Ok(())
}

#[tokio::test]
async fn named_current_hides_mismatched_success_provenance() -> TestResult {
    let pool = testkit::db().await;
    let f = Fixture::new(pool).await;
    declare_pair(&f, f.seed.machine_id, "go-primary", &["pi"]).await?;
    let now = Utc::now();
    named_sample(&f, now - Duration::minutes(20), now, 20).await?;
    assert_eq!(named_row(&f).await["five_hour"]["used_permille"], 200);
    let mut rejected = Vec::new();
    for (kind, revision, generation) in [
        ("trial", 1, None),
        ("named", 2, None),
        ("named", 1, Some(Uuid::from_u128(1))),
        ("named", 1, None),
    ] {
        sqlx::query(
            "update go_usage_snapshots
                set poll_kind=$2, source_revision=$3,
                    restore_generation=coalesce($4,(select restore_generation from installation))
              where owner_id=$1 and account='go-primary'",
        )
        .bind(f.seed.owner_id)
        .bind(kind)
        .bind(revision)
        .bind(generation)
        .execute(&f.pool)
        .await?;
        let row = named_row(&f).await;
        if kind == "named" && revision == 1 && generation.is_none() {
            assert_eq!(row["five_hour"]["used_permille"], 200);
        } else {
            rejected.push(row);
        }
    }
    for row in rejected {
        assert_no_named_sample(&row);
    }
    Ok(())
}

#[tokio::test]
async fn named_current_forecast_uses_only_stamped_current_history() -> TestResult {
    let pool = testkit::db().await;
    let f = Fixture::new(pool).await;
    declare_pair(&f, f.seed.machine_id, "go-primary", &["pi"]).await?;
    let now = Utc::now();
    named_sample(&f, now - Duration::minutes(48), now, 10).await?;
    reactivate(&f, now - Duration::minutes(42)).await?;
    sqlx::query(
        "insert into limit_snapshots(provider,account,window_kind,used_permille,resets_at,observed_at,source)
         values ('opencode','go-primary','five_hour',200,$1,$2,'poll')",
    )
    .bind(now + Duration::hours(3))
    .bind(now - Duration::minutes(37))
    .execute(&f.pool)
    .await?;
    named_sample(&f, now - Duration::minutes(28), now, 40).await?;
    named_sample(&f, now - Duration::minutes(8), now, 50).await?;
    let row = named_row(&f).await;
    for window in ["five_hour", "weekly", "monthly"] {
        assert_eq!(
            row[window]["forecast"]["rate_permille_per_hour"], 300,
            "{window}: {row}"
        );
    }
    sqlx::query(
        "update go_usage_snapshots
            set weekly_resets_at=hub_received_at, monthly_resets_at=$2
          where owner_id=$1 and account='go-primary' and hub_started_at=$3",
    )
    .bind(f.seed.owner_id)
    .bind(now - Duration::minutes(1))
    .bind(now - Duration::minutes(8))
    .execute(&f.pool)
    .await?;
    let row = named_row(&f).await;
    assert_eq!(row["five_hour"]["forecast"]["rate_permille_per_hour"], 300);
    assert!(row["weekly"].is_null());
    assert_eq!(row["monthly"]["used_permille"], 500);
    assert!(row["monthly"]["forecast"].is_null());
    Ok(())
}
