//! Восстановление выдачи опроса и снимка после гонки или сбоя чтения.

#![cfg(feature = "fault-injection")]

#[allow(
    dead_code,
    reason = "общий транспорт содержит операции для других сценариев"
)]
#[path = "g1_restart_scope/wire_common.rs"]
mod wire;

#[path = "g1_poll_recovery/poll.rs"]
mod poll;
#[path = "g1_poll_recovery/snapshot.rs"]
mod snapshot;

use std::time::Duration;

use canterlot_hub::{
    go_usage::GoUsageSchedulerConfig,
    machines,
    testkit::{self, TestHub, TestHubOptions},
};
use canterlot_proto::worker::v1::{self as pb, control_down::Msg as Down, control_up::Msg as Up};
use chrono::{DateTime, TimeDelta, Utc};
use sqlx::{PgPool, Postgres, Transaction};
use tokio::sync::oneshot;
use wire::{Peer, within};

type Pair = (&'static str, &'static str);
const A: Pair = ("claude", "first");
const B: Pair = ("codex", "second");
const WEEKLY: i32 = pb::LimitWindow::Weekly as i32;

async fn start(pool: &PgPool) -> TestHub {
    testkit::spawn_test_hub_with(
        pool.clone(),
        TestHubOptions {
            http: Some(testkit::test_http_config()),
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

async fn connect(pool: &PgPool, hub: &TestHub, name: &str) -> Peer {
    let machine = machines::add(pool, hub.installation.owner_id, name)
        .await
        .unwrap();
    // Раунды не зависят от отдельного согласования подавления Go.
    Peer::connect(hub, &machine, &["exec_v1", "pilot_v1"]).await
}

async fn finish(hub: TestHub) {
    hub.shutdown.send(()).unwrap();
    within("hub shutdown", hub.join).await.unwrap().unwrap();
}

fn catalog(version: &str, pairs: &[Pair]) -> pb::MachineReport {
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
                    id: "synthetic".into(),
                    title: "Synthetic model".into(),
                    ..Default::default()
                }],
                ..Default::default()
            })
            .collect(),
        ..Default::default()
    }
}

async fn version(pool: &PgPool, peer: &Peer) -> String {
    sqlx::query_scalar("select worker_version from machines where id=$1")
        .bind(peer.machine)
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn commit_catalog(pool: &PgPool, peer: &mut Peer, label: &str, pairs: &[Pair]) {
    peer.catalog(catalog(label, pairs)).await;
    assert_eq!(version(pool, peer).await, label, "fixture catalog commit");
    let stored: Vec<(String, String)> = sqlx::query_as(
        "select provider, account from machine_harnesses where machine_id=$1 order by provider, account",
    )
    .bind(peer.machine)
    .fetch_all(pool)
    .await
    .unwrap();
    let expected: Vec<_> = pairs.iter().map(|&(p, a)| (p.into(), a.into())).collect();
    assert_eq!(stored, expected, "fixture catalog scope");
}

fn is_snapshot(frame: &Down, pair: Pair) -> bool {
    matches!(frame, Down::LimitsSnapshot(s) if (s.provider.as_str(), s.account.as_str()) == pair)
}

fn weekly_value(frame: &Down, pair: Pair) -> Option<u32> {
    match frame {
        Down::LimitsSnapshot(s) if is_snapshot(frame, pair) => s
            .current
            .iter()
            .find(|window| window.window == WEEKLY)
            .map(|window| window.used_permille),
        _ => None,
    }
}

async fn snapshot(peer: &mut Peer, pair: Pair, expected: Option<u32>) {
    let matches = |frame: &Down| is_snapshot(frame, pair) && weekly_value(frame, pair) == expected;
    if !peer.frames.iter().any(matches) {
        peer.until("expected snapshot", matches).await;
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

async fn pulse(peer: &mut Peer, at: DateTime<Utc>) {
    let seq = peer.send_heartbeat(millis(at)).await;
    peer.until(
        "heartbeat receipt",
        |f| matches!(f, Down::HeartbeatAck(a) if a.seq == seq),
    )
    .await;
}

async fn receipts(peer: &mut Peer, at: DateTime<Utc>) {
    pulse(peer, at).await;
    peer.cj(vec![], 0).await;
    peer.data
        .as_mut()
        .unwrap()
        .sj(&peer.journal, vec![], 0)
        .await;
}

fn observation(pair: Pair, value: u32, at: DateTime<Utc>) -> pb::LimitObservation {
    pb::LimitObservation {
        provider: pair.0.into(),
        account: pair.1.into(),
        window: WEEKLY,
        used_permille: value,
        observed_machine_ms: millis(at),
        resets_at_ms: millis(at + TimeDelta::days(4)),
        data_confidence: pb::LimitDataConfidence::Exact as i32,
    }
}

type Completion = oneshot::Receiver<Result<(), tonic::Code>>;

async fn submit(hub: &TestHub, peer: &Peer, observations: Vec<pb::LimitObservation>) -> Completion {
    let completion =
        hub.limits_report_completion(peer.connection, Some(observations[0].observed_machine_ms));
    peer.send(Up::LimitsReport(pb::LimitsReport {
        observations,
        ..Default::default()
    }))
    .await;
    completion
}

async fn record(hub: &TestHub, peer: &Peer, pair: Pair, value: u32, at: DateTime<Utc>) {
    let completion = submit(hub, peer, vec![observation(pair, value, at)]).await;
    within("limits report completion", completion)
        .await
        .unwrap()
        .unwrap();
}

async fn history(pool: &PgPool, pair: Pair) -> Vec<i32> {
    sqlx::query_scalar(
        "select used_permille from limit_snapshots where provider=$1 and account=$2 order by observed_at, id",
    )
    .bind(pair.0)
    .bind(pair.1)
    .fetch_all(pool)
    .await
    .unwrap()
}

async fn backend(tx: &mut Transaction<'_, Postgres>) -> i32 {
    sqlx::query_scalar("select pg_backend_pid()")
        .fetch_one(&mut **tx)
        .await
        .unwrap()
}

async fn blocked(pool: &PgPool, holder: i32, statement: &str) -> i32 {
    within("fixture query blocked on its own lock", async {
        let mut observer = pool.acquire().await.unwrap();
        loop {
            let waiter = sqlx::query_scalar(
                "select pid from pg_stat_activity where datname=current_database()
                    and usename=current_user and wait_event_type='Lock'
                    and $1=any(pg_blocking_pids(pid)) and query like $2 limit 1",
            )
            .bind(holder)
            .bind(statement)
            .fetch_optional(&mut *observer)
            .await
            .unwrap();
            if let Some(pid) = waiter {
                eprintln!("database lock holder={holder} waiter={pid} statement={statement}");
                return pid;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
}

async fn cancel_waiter(pool: &PgPool, holder: i32, waiter: i32, statement: &str) {
    let cancelled: bool = sqlx::query_scalar(
        "select pg_cancel_backend(pid) from pg_stat_activity
           where pid=$1 and datname=current_database() and usename=current_user
             and wait_event_type='Lock' and $2=any(pg_blocking_pids(pid)) and query like $3",
    )
    .bind(waiter)
    .bind(holder)
    .bind(statement)
    .fetch_one(pool)
    .await
    .expect("fixture query stopped waiting before cancellation");
    assert!(cancelled, "fixture waiter cancellation");
    eprintln!("cancelled only the observed waiter pid={waiter}");
}
