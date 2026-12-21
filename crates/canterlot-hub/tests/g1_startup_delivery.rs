//! Начальная доставка лимитов и независимость квитанций на живом соединении.

#[path = "g1_startup_delivery/authority.rs"]
mod authority;
#[cfg(feature = "fault-injection")]
#[path = "g1_startup_delivery/delivery.rs"]
mod delivery;
#[path = "g1_restart_scope/wire.rs"]
#[allow(dead_code)]
mod wire;

use std::{cell::Cell, time::Duration};

use canterlot_hub::{
    config::HubTimers,
    go_usage::GoUsageSchedulerConfig,
    limits, machines,
    testkit::{self, TestHub, TestHubOptions},
};
use canterlot_proto::worker::v1::{self as pb, control_down::Msg as Down, control_up::Msg as Up};
use chrono::{DateTime, TimeDelta, Utc};
use sqlx::PgPool;
use uuid::Uuid;
use wire::{Peer, within};

const GO: &str = "opencode";
const CLAUDE: &str = "claude";
const CODEX: &str = "codex";
const OWNER: &str = "owner";
const ADDRESS: &str = "startup";
const SEEDED: u32 = 317;
const INITIAL: Duration = Duration::from_secs(12);

async fn start(pool: &PgPool) -> TestHub {
    testkit::spawn_test_hub_with(
        pool.clone(),
        TestHubOptions {
            timers: HubTimers {
                degraded_after: Duration::from_secs(60),
                unavailable_after: Duration::from_secs(90),
                command_stored_receipt: Duration::from_secs(60),
                ..Default::default()
            },
            // Конфигурация нужна для согласования подавления даже без объявленных
            // источников прямого опроса.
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

async fn finish(hub: TestHub) {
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
                title: provider.into(),
                account: account.into(),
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

async fn align_clock(pool: &PgPool, peer: &mut Peer) -> DateTime<Utc> {
    let now = db_now(pool).await;
    peer.pulse(millis(now)).await;
    now - TimeDelta::minutes(2)
}

fn reading(
    provider: &str,
    account: &str,
    window: pb::LimitWindow,
    used: u32,
    at: DateTime<Utc>,
) -> pb::LimitObservation {
    pb::LimitObservation {
        provider: provider.into(),
        account: account.into(),
        window: window as i32,
        used_permille: used,
        observed_machine_ms: millis(at),
        resets_at_ms: millis(at + TimeDelta::days(4)),
        data_confidence: pb::LimitDataConfidence::Exact as i32,
    }
}

async fn seed_window(pool: &PgPool, hub: &TestHub, machine: Uuid, now: DateTime<Utc>) {
    let mut tx = pool.begin().await.unwrap();
    let result = limits::record_observation_in_tx(
        &mut tx,
        hub.installation.owner_id,
        &limits::Observation {
            provider: GO.into(),
            account: ADDRESS.into(),
            window: limits::Window::Weekly,
            used_permille: SEEDED.try_into().unwrap(),
            resets_at: Some(now + TimeDelta::days(4)),
            observed_at: now - TimeDelta::minutes(2),
            source: limits::ObservationSource::Poll,
            data_confidence: limits::DataConfidence::Exact,
            machine_id: machine,
            execution_id: None,
        },
        now,
        &Default::default(),
        Uuid::now_v7(),
    )
    .await
    .unwrap();
    assert!(result.snapshot_stored && result.provider_changed);
    tx.commit().await.unwrap();
}

fn seeded_window(frame: &Down) -> bool {
    matches!(frame, Down::LimitsSnapshot(s) if s.provider == GO
        && s.account == ADDRESS
        && s.current.iter().any(|w| w.window == pb::LimitWindow::Weekly as i32
            && w.used_permille == SEEDED && w.resets_at_ms != 0
            && w.data_confidence == pb::LimitDataConfidence::Exact as i32))
}

fn allowed(frame: &Down) -> bool {
    matches!(frame, Down::GoLegacySuppression(s) if s.account == ADDRESS && !s.suppressed)
}

async fn startup(pool: &PgPool, hub: &TestHub) -> (Peer, u64) {
    let machine = machines::add(pool, hub.installation.owner_id, "startup-peer")
        .await
        .unwrap();
    let now = db_now(pool).await;
    seed_window(pool, hub, machine.machine_id, now).await;
    let mut peer = Peer::connect(hub, &machine, wire::GO).await;
    peer.pulse(millis(now)).await;
    (peer, millis(now))
}

async fn announce_then_report(peer: &Peer) {
    peer.announce(ADDRESS).await;
    peer.send(Up::MachineReport(catalog("1.78.1", &[(GO, ADDRESS)])))
        .await;
}

async fn initial(peer: &mut Peer) -> bool {
    let status = Cell::new(peer.frames.iter().any(allowed));
    let snapshot = Cell::new(peer.frames.iter().any(seeded_window));
    (status.get() && snapshot.get())
        || tokio::time::timeout(
            INITIAL,
            peer.receive_until("initial exact Go snapshot and allowing status", |frame| {
                status.set(status.get() || allowed(frame));
                snapshot.set(snapshot.get() || seeded_window(frame));
                status.get() && snapshot.get()
            }),
        )
        .await
        .is_ok()
}

fn assert_ordered_startup(frames: &[Down]) {
    let mut permitted = false;
    let mut usable = false;
    for frame in frames {
        match frame {
            Down::GoLegacySuppression(s) => {
                assert_eq!((s.account.as_str(), s.suppressed), (ADDRESS, false));
                permitted = true;
            }
            Down::LimitsSnapshot(s) if s.provider == GO => {
                assert_eq!(s.account, ADDRESS);
                assert!(
                    s.current
                        .iter()
                        .all(|w| w.provider == GO && w.account == ADDRESS)
                );
                if !s.current.is_empty() {
                    assert!(
                        permitted,
                        "usable Go snapshot arrived before allowing status"
                    );
                }
                usable |= seeded_window(frame);
            }
            Down::PollLimits(p) if p.provider == GO => {
                assert_eq!(p.account, ADDRESS);
                assert!(permitted, "Go poll arrived before allowing status");
            }
            _ => {}
        }
    }
    assert!(
        permitted && usable,
        "startup did not deliver the seeded Go window"
    );
}

#[tokio::test]
async fn announcement_first_delivers_allow_before_usable_initial_snapshot() {
    let pool = testkit::db().await;
    let hub = start(&pool).await;
    let (mut peer, at) = startup(&pool, &hub).await;

    announce_then_report(&peer).await;
    let delivered = initial(&mut peer).await;
    peer.cj(vec![], 0).await;
    peer.pulse(at).await;
    let frames = peer.fence(&hub, "live Control after startup").await;
    assert!(
        !frames.iter().any(|d| matches!(d, Down::PollLimits(_))),
        "startup unexpectedly requested an extra poll"
    );
    drop(peer);
    finish(hub).await;

    assert!(delivered, "initial sync needed another refresh");
    assert_ordered_startup(&frames);
}
