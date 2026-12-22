//! Начальная синхронизация и полномочия живого отчёта о лимитах.

#[path = "g1_report_generation/binding.rs"]
mod binding;
#[cfg(feature = "fault-injection")]
#[path = "g1_report_generation/pressure.rs"]
mod pressure;
#[path = "g1_report_generation/snapshots.rs"]
mod snapshots;
#[path = "g1_restart_scope/wire.rs"]
pub mod wire;

use std::time::Duration;

use canterlot_hub::{
    crunch::{self, PollRequest},
    go_usage::GoUsageSchedulerConfig,
    machines,
    testkit::{self, TestHub, TestHubOptions},
};
use canterlot_proto::worker::v1::{self as pb, control_up::Msg as Up};
use chrono::{DateTime, TimeDelta, Utc};
use sqlx::{PgConnection, PgPool};
use tokio::sync::oneshot;
use uuid::Uuid;
use wire::{Peer, within};

const CLAUDE: &str = "claude";
const CODEX: &str = "codex";
const GO: &str = "opencode";
const OWNER: &str = "owner";
const FIRST: &str = "first";
const SECOND: &str = "second";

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

async fn connect(pool: &PgPool, hub: &TestHub, caps: &[&str]) -> Peer {
    let machine = machines::add(pool, hub.installation.owner_id, "synthetic-peer")
        .await
        .unwrap();
    Peer::connect(hub, &machine, caps).await
}

fn catalog(version: &str, scopes: &[(&str, &str)]) -> pb::MachineReport {
    pb::MachineReport {
        worker_version: version.into(),
        allowed_roots: vec!["/tmp".into()],
        harnesses: scopes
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

fn reading(provider: &str, account: &str, used: u32, at: DateTime<Utc>) -> pb::LimitObservation {
    pb::LimitObservation {
        provider: provider.into(),
        account: account.into(),
        window: pb::LimitWindow::Weekly as i32,
        used_permille: used,
        observed_machine_ms: millis(at),
        resets_at_ms: millis(at + TimeDelta::days(4)),
        data_confidence: pb::LimitDataConfidence::Exact as i32,
    }
}

async fn send_report(
    hub: &TestHub,
    peer: &Peer,
    report: pb::LimitsReport,
) -> oneshot::Receiver<Result<(), tonic::Code>> {
    let completion = hub.limits_report_completion(
        peer.connection,
        report.observations.first().map(|o| o.observed_machine_ms),
    );
    peer.send(Up::LimitsReport(report)).await;
    completion
}

async fn applied(completion: oneshot::Receiver<Result<(), tonic::Code>>) {
    within("volatile report completed", completion)
        .await
        .unwrap()
        .unwrap();
}

async fn backend(conn: &mut PgConnection) -> i32 {
    sqlx::query_scalar("select pg_backend_pid()")
        .fetch_one(conn)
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

async fn poll(pool: &PgPool, hub: &TestHub, provider: &str, account: &str) -> PollRequest {
    crunch::request_poll_outcome(
        pool,
        &hub.registry,
        provider,
        account,
        Duration::ZERO,
        true,
        db_now(pool).await,
    )
    .await
    .unwrap()
}
