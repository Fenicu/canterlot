//! Порядок приёма отчётов и выдачи квот при смене каталога.

#[path = "g1_intake_order/intake.rs"]
mod intake;
#[path = "g1_intake_order/publication.rs"]
mod publication;
#[path = "g1_restart_scope/wire.rs"]
pub mod wire;

use std::time::Duration;

use canterlot_hub::{
    crunch::{self, PollRequest},
    go_usage::GoUsageSchedulerConfig,
    limits, machines,
    testkit::{self, TestHub, TestHubOptions},
};
use canterlot_proto::worker::v1::{self as pb, control_down::Msg as Down, control_up::Msg as Up};
use chrono::{DateTime, TimeDelta, Utc};
use sqlx::{PgPool, Postgres, Transaction};
use tokio::sync::oneshot;
use wire::{Peer, within};

const CLAUDE: &str = "claude";
const CODEX: &str = "codex";
const GO: &str = "opencode";
const OWNER: &str = "owner";
const FIRST: &str = "first";
const SECOND: &str = "second";

type Pair<'a> = (&'a str, &'a str);
type Completion = oneshot::Receiver<Result<(), tonic::Code>>;

async fn start(pool: &PgPool) -> TestHub {
    testkit::spawn_test_hub_with(
        pool.clone(),
        TestHubOptions {
            go_usage_poll: Some(GoUsageSchedulerConfig {
                tick: Duration::from_secs(3600),
                startup_invalidate: false,
                ..Default::default()
            }),
            ..Default::default()
        },
    )
    .await
}

async fn finish(hub: TestHub, peer: Peer) {
    drop(peer);
    hub.shutdown.send(()).unwrap();
    within("hub shutdown", hub.join).await.unwrap().unwrap();
}

async fn connect(pool: &PgPool, hub: &TestHub, name: &str, caps: &[&str]) -> Peer {
    let machine = machines::add(pool, hub.installation.owner_id, name)
        .await
        .unwrap();
    Peer::connect(hub, &machine, caps).await
}

fn catalog(version: &str, pairs: &[Pair<'_>]) -> pb::MachineReport {
    pb::MachineReport {
        worker_version: version.into(),
        allowed_roots: vec!["/tmp".into()],
        harnesses: pairs
            .iter()
            .map(|&(provider, account)| pb::HarnessInfo {
                harness: provider.into(),
                provider: provider.into(),
                account: account.into(),
                title: provider.into(),
                permission_modes: vec!["bypass".into()],
                models: vec![pb::ModelInfo {
                    id: if provider == GO {
                        "opencode-go/deepseek-v4.1-flash"
                    } else {
                        "synthetic"
                    }
                    .into(),
                    title: "Synthetic model".into(),
                    ..Default::default()
                }],
                ..Default::default()
            })
            .collect(),
        ..Default::default()
    }
}

async fn commit_catalog(pool: &PgPool, peer: &mut Peer, version: &str, pairs: &[Pair<'_>]) {
    peer.catalog(catalog(version, pairs)).await;
    let actual_version: String =
        sqlx::query_scalar("select worker_version from machines where id=$1")
            .bind(peer.machine)
            .fetch_one(pool)
            .await
            .unwrap();
    let mut actual_pairs: Vec<(String, String)> =
        sqlx::query_as("select provider, account from machine_harnesses where machine_id=$1")
            .bind(peer.machine)
            .fetch_all(pool)
            .await
            .unwrap();
    actual_pairs.sort();
    let mut expected: Vec<(String, String)> =
        pairs.iter().map(|&(p, a)| (p.into(), a.into())).collect();
    expected.sort();
    assert_eq!(actual_version, version);
    assert_eq!(actual_pairs, expected);
    eprintln!("committed {version} {actual_pairs:?}");
}

async fn observe(peer: &mut Peer, label: &str, matches: impl Fn(&Down) -> bool) {
    if !peer.frames.iter().any(&matches) {
        peer.until(label, matches).await;
    }
}

fn snapshot(frame: &Down, (provider, account): Pair<'_>) -> bool {
    matches!(frame, Down::LimitsSnapshot(s) if (s.provider.as_str(), s.account.as_str()) == (provider, account))
}

fn poll_for(frame: &Down, (provider, account): Pair<'_>, owner_refresh: bool) -> bool {
    matches!(frame, Down::PollLimits(p) if (p.provider.as_str(), p.account.as_str(), p.owner_refresh) == (provider, account, owner_refresh))
}

async fn db_now(pool: &PgPool) -> DateTime<Utc> {
    sqlx::query_scalar("select date_trunc('milliseconds',clock_timestamp())")
        .fetch_one(pool)
        .await
        .unwrap()
}

fn millis(at: DateTime<Utc>) -> u64 {
    at.timestamp_millis().try_into().unwrap()
}

async fn clock(pool: &PgPool, peer: &mut Peer) -> DateTime<Utc> {
    let now = db_now(pool).await;
    peer.pulse(millis(now)).await;
    now - TimeDelta::minutes(2)
}

fn reading((provider, account): Pair<'_>, value: u32, at: DateTime<Utc>) -> pb::LimitObservation {
    pb::LimitObservation {
        provider: provider.into(),
        account: account.into(),
        window: pb::LimitWindow::Weekly as i32,
        used_permille: value,
        observed_machine_ms: millis(at),
        resets_at_ms: millis(at + TimeDelta::days(4)),
        data_confidence: pb::LimitDataConfidence::Exact as i32,
    }
}

async fn send_report(hub: &TestHub, peer: &Peer, report: pb::LimitsReport) -> Completion {
    let completion = hub.limits_report_completion(
        peer.connection,
        report.observations.first().map(|o| o.observed_machine_ms),
    );
    peer.send(Up::LimitsReport(report)).await;
    completion
}

async fn applied(completion: Completion) {
    within("volatile report completed", completion)
        .await
        .unwrap()
        .unwrap();
}

async fn send_reading(
    hub: &TestHub,
    peer: &Peer,
    pair: Pair<'_>,
    value: u32,
    at: DateTime<Utc>,
) -> Completion {
    send_report(
        hub,
        peer,
        pb::LimitsReport {
            observations: vec![reading(pair, value, at)],
            ..Default::default()
        },
    )
    .await
}

async fn backend(tx: &mut Transaction<'_, Postgres>) -> i32 {
    sqlx::query_scalar("select pg_backend_pid()")
        .fetch_one(&mut **tx)
        .await
        .unwrap()
}

async fn blocked(pool: &PgPool, holder: i32, statement: &str) -> i32 {
    within(statement, async {
        let mut observer = pool.acquire().await.unwrap();
        loop {
            let waiter = sqlx::query_scalar(
                "select pid from pg_stat_activity where datname=current_database()
                    and wait_event_type='Lock' and $1=any(pg_blocking_pids(pid))
                    and query like $2 limit 1",
            )
            .bind(holder)
            .bind(statement)
            .fetch_optional(&mut *observer)
            .await
            .unwrap();
            if let Some(pid) = waiter {
                eprintln!("database lock holder={holder} waiter={pid} operation={statement}");
                return pid;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
}

async fn poll(pool: &PgPool, hub: &TestHub, pair: Pair<'_>, owner_refresh: bool) -> PollRequest {
    crunch::request_poll_outcome(
        pool,
        &hub.registry,
        pair.0,
        pair.1,
        Duration::ZERO,
        owner_refresh,
        db_now(pool).await,
    )
    .await
    .unwrap()
}

async fn weekly(pool: &PgPool, pair: Pair<'_>) -> Option<i32> {
    sqlx::query_scalar(
        "select weekly_used_permille from provider_limits where provider=$1 and account=$2",
    )
    .bind(pair.0)
    .bind(pair.1)
    .fetch_optional(pool)
    .await
    .unwrap()
    .flatten()
}

async fn history(pool: &PgPool, pair: Pair<'_>) -> Vec<i32> {
    sqlx::query_scalar(
        "select used_permille from limit_snapshots where provider=$1 and account=$2 order by observed_at, id",
    )
    .bind(pair.0)
    .bind(pair.1)
    .fetch_all(pool)
    .await
    .unwrap()
}
