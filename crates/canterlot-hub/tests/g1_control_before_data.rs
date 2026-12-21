//! Адресация прежних лимитов между открытиями Control и Data.

#[allow(dead_code)]
#[path = "g1_restart_scope/wire.rs"]
mod full_wire;
#[path = "g1_control_before_data/wire.rs"]
mod wire;

use std::time::Duration;

use canterlot_hub::{
    config::HubTimers,
    crunch::{self, PollRequest},
    db,
    go_usage::GoUsageSchedulerConfig,
    limits,
    machines::{self, NewMachine},
    testkit::{self, TestHub, TestHubOptions, tls::TestPki},
};
use canterlot_proto::worker::v1::{self as pb, control_down::Msg as Down, control_up::Msg as Up};
use chrono::{DateTime, TimeDelta, Utc};
use full_wire::{Peer, within};
use serde_json::Value;
use sqlx::{PgPool, postgres::PgListener};
use wire::Control;

type Pair = (&'static str, &'static str);
const OLD_CLAUDE: Pair = ("claude", "before");
const CURRENT_CLAUDE: Pair = ("claude", "after");
const OWNER_GO: Pair = ("opencode", "owner");
const REPORT_RECEIPT: &str = "g1_limits_report_committed";

async fn start(pool: &PgPool, pki: Option<TestPki>, negotiate_go: bool) -> TestHub {
    testkit::spawn_test_hub_with(
        pool.clone(),
        TestHubOptions {
            timers: HubTimers {
                degraded_after: Duration::from_secs(90),
                unavailable_after: Duration::from_secs(180),
                ..Default::default()
            },
            pki,
            go_usage_poll: negotiate_go.then_some(GoUsageSchedulerConfig {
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

fn catalog(pairs: &[Pair]) -> pb::MachineReport {
    pb::MachineReport {
        worker_version: "1.78.1".into(),
        allowed_roots: vec!["/tmp".into()],
        harnesses: pairs
            .iter()
            .map(|&(provider, account)| pb::HarnessInfo {
                harness: provider.into(),
                provider: provider.into(),
                account: account.into(),
                title: "Synthetic harness".into(),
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

fn millis(at: DateTime<Utc>) -> u64 {
    at.timestamp_millis().try_into().unwrap()
}

fn weekly(pair: Pair, used: u32, at: DateTime<Utc>) -> pb::LimitObservation {
    pb::LimitObservation {
        provider: pair.0.into(),
        account: pair.1.into(),
        window: pb::LimitWindow::Weekly as i32,
        used_permille: used,
        observed_machine_ms: millis(at),
        resets_at_ms: millis(at + TimeDelta::days(4)),
        data_confidence: pb::LimitDataConfidence::Exact as i32,
    }
}

fn report(observations: Vec<pb::LimitObservation>) -> Up {
    Up::LimitsReport(pb::LimitsReport {
        observations,
        ..Default::default()
    })
}

fn is_snapshot(frame: &Down, pair: Pair, used: u32) -> bool {
    matches!(frame, Down::LimitsSnapshot(s) if (s.provider.as_str(), s.account.as_str()) == pair
        && s.current.iter().any(|w| w.window == pb::LimitWindow::Weekly as i32 && w.used_permille == used))
}

fn addresses(frames: &[Down]) -> Vec<(&str, &str, &str)> {
    frames
        .iter()
        .filter_map(|frame| match frame {
            Down::LimitsSnapshot(s) => {
                assert!(
                    s.current
                        .iter()
                        .all(|w| w.provider == s.provider && w.account == s.account),
                    "foreign window in snapshot {s:?}"
                );
                Some(("snapshot", s.provider.as_str(), s.account.as_str()))
            }
            Down::PollLimits(p) => Some(("poll", p.provider.as_str(), p.account.as_str())),
            _ => None,
        })
        .collect()
}

fn assert_addresses(frames: &[Down], allowed: &[Pair]) {
    assert!(
        addresses(frames)
            .iter()
            .all(|&(_, p, a)| allowed.contains(&(p, a))),
        "unexpected quota frames: {:?}",
        addresses(frames)
    );
}

fn allowing_status(frames: &[Down]) -> bool {
    frames
        .iter()
        .any(|m| matches!(m, Down::GoLegacySuppression(s) if !s.suppressed))
}

async fn refresh(pool: &PgPool, hub: &TestHub, pair: Pair, now: DateTime<Utc>) -> PollRequest {
    let result = crunch::request_poll_outcome(
        pool,
        &hub.registry,
        pair.0,
        pair.1,
        Duration::ZERO,
        true,
        now,
    )
    .await
    .unwrap();
    eprintln!("refresh {pair:?}: {result:?}");
    result
}

#[derive(Debug, PartialEq, Eq)]
struct Stored {
    projection: Option<Value>,
    history: Vec<Value>,
}

impl Stored {
    async fn read(pool: &PgPool, pair: Pair) -> Self {
        let projection = sqlx::query_scalar(
            "select to_jsonb(p) from provider_limits p where provider=$1 and account=$2",
        )
        .bind(pair.0)
        .bind(pair.1)
        .fetch_optional(pool)
        .await
        .unwrap();
        let history = sqlx::query_scalar(
            "select to_jsonb(s) from limit_snapshots s where provider=$1 and account=$2 order by id",
        )
        .bind(pair.0).bind(pair.1).fetch_all(pool).await.unwrap();
        Self {
            projection,
            history,
        }
    }

    fn used(&self) -> u64 {
        self.projection.as_ref().unwrap()["weekly_used_permille"]
            .as_u64()
            .unwrap()
    }
}

async fn receipt_listener(pool: &PgPool) -> PgListener {
    // Срок действия синтетический и привязан к машине, без метки пары. NOTIFY
    // подтверждает фиксацию той же транзакции, которая разобрала показание.
    sqlx::raw_sql(
        "create function g1_limits_report_receipt() returns trigger language plpgsql as $$
         begin
           perform pg_notify('g1_limits_report_committed', new.machine_id::text);
           return new;
         end $$;
         create trigger g1_limits_report_receipt after insert on provider_credentials
           for each row execute function g1_limits_report_receipt();",
    )
    .execute(pool)
    .await
    .unwrap();
    let mut listener = PgListener::connect_with(&db::listener_pool(pool))
        .await
        .unwrap();
    listener.listen(REPORT_RECEIPT).await.unwrap();
    listener
}

struct Fixture {
    hub: TestHub,
    machine: NewMachine,
    target: Control,
    publisher: Peer,
    now: DateTime<Utc>,
    stale: Pair,
}

impl Fixture {
    async fn restarted(pool: &PgPool, stale: Pair, caps: &[&str]) -> Self {
        let negotiate_go = stale == OWNER_GO;
        let hub = start(pool, None, negotiate_go).await;
        let installation = hub.installation;
        let pki = hub.pki.clone();
        let machine = machines::add(pool, installation.owner_id, "returning-worker")
            .await
            .unwrap();
        let sibling = machines::add(pool, installation.owner_id, "quota-publisher")
            .await
            .unwrap();
        let now: DateTime<Utc> = sqlx::query_scalar("select clock_timestamp()")
            .fetch_one(pool)
            .await
            .unwrap();
        let mut original = Peer::connect(&hub, &machine, caps).await;
        if negotiate_go {
            original.announce(stale.1).await;
        }
        original.catalog(catalog(&[stale])).await;
        original.pulse(millis(now)).await;
        original
            .send(report(vec![weekly(
                stale,
                142,
                now - TimeDelta::seconds(60),
            )]))
            .await;
        original.snapshot(stale.0, stale.1, 142).await;
        let previous = original.connection;
        let journal = original.journal.clone();
        drop(original);
        finish(hub).await;

        let hub = start(pool, Some(pki), negotiate_go).await;
        assert_eq!(hub.installation, installation);
        assert!(hub.registry.session_info(machine.machine_id).is_none());
        let persisted: Vec<(String, String)> =
            sqlx::query_as("select provider, account from machine_harnesses where machine_id=$1")
                .bind(machine.machine_id)
                .fetch_all(pool)
                .await
                .unwrap();
        assert_eq!(persisted, vec![(stale.0.to_owned(), stale.1.to_owned())]);
        assert_eq!(Stored::read(pool, stale).await.used(), 142);
        let mut target = Control::connect(&hub, &machine, caps, journal).await;
        assert_ne!(target.connection, previous);
        target.pulse(millis(now)).await;
        target.assert_data(&hub, false);
        assert_eq!(
            refresh(pool, &hub, stale, now).await,
            PollRequest::NoMachine
        );
        let mut publisher = Peer::connect(&hub, &sibling, caps).await;
        if negotiate_go {
            publisher.announce(stale.1).await;
        }
        publisher.catalog(catalog(&[stale])).await;
        publisher.pulse(millis(now)).await;
        Self {
            hub,
            machine,
            target,
            publisher,
            now,
            stale,
        }
    }

    async fn pre_report(&mut self, pool: &PgPool) -> Rejection {
        let Self {
            hub,
            machine,
            target,
            publisher,
            now,
            stale,
        } = self;
        let stale = *stale;
        let mut receipt = receipt_listener(pool).await;
        for (used, seconds) in [(240, 50), (241, 45)] {
            publisher
                .send(report(vec![weekly(
                    stale,
                    used,
                    *now - TimeDelta::seconds(seconds),
                )]))
                .await;
            publisher.snapshot(stale.0, stale.1, used).await;
        }
        // Второй отчёт того же публикатора ждёт окончания первой рассылки.
        // Снимаем трассу до открытия Data, включая пакеты, уже ушедшие из очереди.
        let fanout = target
            .fence(hub, "independent publication before target catalog")
            .await;
        target.assert_data(hub, false);
        let before = Stored::read(pool, stale).await;
        assert_eq!(before.used(), 241);
        target
            .send(Up::LimitsReport(pb::LimitsReport {
                observations: vec![weekly(stale, 392, *now - TimeDelta::seconds(39))],
                credentials: vec![pb::ProviderCredential {
                    provider: "claude".into(),
                    observed_machine_ms: millis(*now - TimeDelta::seconds(39)),
                    expires_at_ms: millis(*now + TimeDelta::days(2)),
                }],
                ..Default::default()
            }))
            .await;
        let committed = within("live limits report transaction", receipt.recv())
            .await
            .unwrap();
        assert_eq!(committed.payload(), machine.machine_id.to_string());
        let after = Stored::read(pool, stale).await;
        let incoming = target
            .fence(hub, "Control after observation before target catalog")
            .await;
        target.assert_data(hub, false);
        let packets = addresses(&fanout);
        let echoes = addresses(&incoming);
        for frame in &fanout {
            if let Down::LimitsSnapshot(s) = frame {
                eprintln!(
                    "independent snapshot before report: {}/{} weekly={:?}",
                    s.provider,
                    s.account,
                    s.current
                        .iter()
                        .map(|w| w.used_permille)
                        .collect::<Vec<_>>()
                );
            }
        }
        eprintln!(
            "pre-report {stale:?}: independent={packets:?}, after own report={echoes:?}, weekly {} -> {}, history {} -> {}",
            before.used(),
            after.used(),
            before.history.len(),
            after.history.len()
        );
        Rejection {
            no_quota_frames: packets.is_empty() && echoes.is_empty(),
            no_allowing_status: !allowing_status(&fanout) && !allowing_status(&incoming),
            unchanged: before == after,
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
struct Rejection {
    no_quota_frames: bool,
    no_allowing_status: bool,
    unchanged: bool,
}

const REJECTED: Rejection = Rejection {
    no_quota_frames: true,
    no_allowing_status: true,
    unchanged: true,
};

#[tokio::test]
async fn reconnecting_pilot_needs_current_claude_scope_before_data() {
    let pool = testkit::db().await;
    let mut f = Fixture::restarted(&pool, OLD_CLAUDE, full_wire::PILOT).await;
    let pre_report = f.pre_report(&pool).await;
    let Fixture {
        hub,
        machine,
        mut target,
        publisher,
        now,
        stale,
    } = f;
    target.catalog(catalog(&[CURRENT_CLAUDE])).await;
    target
        .send(report(vec![weekly(
            CURRENT_CLAUDE,
            514,
            now - TimeDelta::seconds(30),
        )]))
        .await;
    target
        .until("current Claude snapshot without Data", |m| {
            is_snapshot(m, CURRENT_CLAUDE, 514)
        })
        .await;
    assert_eq!(Stored::read(&pool, CURRENT_CLAUDE).await.used(), 514);
    let current = target.fence(&hub, "confirmed Claude before Data").await;
    target.assert_data(&hub, false);
    assert_addresses(&current, &[CURRENT_CLAUDE]);
    assert_eq!(
        refresh(&pool, &hub, CURRENT_CLAUDE, now).await,
        PollRequest::NoMachine
    );

    let data = target.attach(&machine).await;
    target.assert_data(&hub, true);
    assert_eq!(
        refresh(&pool, &hub, CURRENT_CLAUDE, now).await,
        PollRequest::Sent
    );
    let attached = target.fence(&hub, "poll with Data attached").await;
    assert_eq!(
        addresses(&attached),
        vec![("poll", CURRENT_CLAUDE.0, CURRENT_CLAUDE.1)]
    );

    target.detach(&hub, data).await;
    assert_eq!(
        refresh(&pool, &hub, CURRENT_CLAUDE, now).await,
        PollRequest::NoMachine
    );
    assert_eq!(
        limits::push_limits_snapshot(&pool, &hub.registry, CURRENT_CLAUDE.0, CURRENT_CLAUDE.1)
            .await
            .unwrap(),
        0
    );
    let detached = target.fence(&hub, "Control after Data detached").await;
    assert!(addresses(&detached).is_empty());
    target.assert_data(&hub, false);
    assert_eq!(
        limits::push_limits_snapshot(&pool, &hub.registry, stale.0, stale.1)
            .await
            .unwrap(),
        1
    );
    let detached = target.fence(&hub, "old label with Data detached").await;
    assert!(addresses(&detached).is_empty());
    eprintln!(
        "current Claude confirmed before Data; poll eligible only with Data; detached Control still live"
    );
    drop((target, publisher));
    finish(hub).await;
    assert_eq!(
        pre_report, REJECTED,
        "previous Claude catalog authorized quota traffic on the new Control before Data"
    );
}

async fn mixed_report(target: &mut Control, go: u32, claude: u32, at: DateTime<Utc>) {
    target
        .send(report(vec![
            weekly(OWNER_GO, go, at),
            weekly(CURRENT_CLAUDE, claude, at),
        ]))
        .await;
    target
        .until("independent Claude observation from mixed report", |m| {
            is_snapshot(m, CURRENT_CLAUDE, claude)
        })
        .await;
}

#[tokio::test]
async fn reconnecting_opencode_needs_catalog_and_uncontested_announcement_before_data() {
    let pool = testkit::db().await;
    let mut f = Fixture::restarted(&pool, OWNER_GO, full_wire::GO).await;
    let pre_report = f.pre_report(&pool).await;
    let Fixture {
        hub,
        machine: _,
        mut target,
        publisher,
        now,
        stale: _,
    } = f;

    target.catalog(catalog(&[CURRENT_CLAUDE, OWNER_GO])).await;
    let before = Stored::read(&pool, OWNER_GO).await;
    mixed_report(&mut target, 483, 418, now - TimeDelta::seconds(31)).await;
    let no_announcement = target
        .fence(&hub, "current catalog without OpenCode announcement")
        .await;
    assert_addresses(&no_announcement, &[CURRENT_CLAUDE]);
    assert!(!allowing_status(&no_announcement));
    assert_eq!(Stored::read(&pool, OWNER_GO).await, before);

    target.announce(OWNER_GO.1).await;
    target
        .send(report(vec![weekly(
            OWNER_GO,
            521,
            now - TimeDelta::seconds(24),
        )]))
        .await;
    target
        .until("confirmed OpenCode owner without Data", |m| {
            is_snapshot(m, OWNER_GO, 521)
        })
        .await;
    let confirmed = target.fence(&hub, "confirmed OpenCode owner").await;
    assert_addresses(&confirmed, &[CURRENT_CLAUDE, OWNER_GO]);
    assert_eq!(Stored::read(&pool, OWNER_GO).await.used(), 521);
    target.assert_data(&hub, false);

    target.announce("different").await;
    let before = Stored::read(&pool, OWNER_GO).await;
    mixed_report(&mut target, 625, 612, now - TimeDelta::seconds(18)).await;
    assert_eq!(
        limits::push_limits_snapshot(&pool, &hub.registry, OWNER_GO.0, OWNER_GO.1)
            .await
            .unwrap(),
        1
    );
    let disputed = target
        .fence(&hub, "disputed OpenCode with confirmed Claude")
        .await;
    assert_addresses(&disputed, &[CURRENT_CLAUDE]);
    assert!(!allowing_status(&disputed));
    assert_eq!(Stored::read(&pool, OWNER_GO).await, before);
    assert_eq!(Stored::read(&pool, CURRENT_CLAUDE).await.used(), 612);
    target.assert_data(&hub, false);
    eprintln!(
        "OpenCode missing and disputed announcements blocked; owner and independent Claude confirmed on the same Control"
    );
    drop((target, publisher));
    finish(hub).await;
    assert_eq!(
        pre_report, REJECTED,
        "previous OpenCode catalog authorized quota traffic on the new Control before Data"
    );
}
