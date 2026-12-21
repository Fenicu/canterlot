//! Старые сообщения лимитов при перезапуске хаба, смене области и задержке записи.

#[cfg(feature = "fault-injection")]
#[path = "g1_restart_scope/send_races.rs"]
mod send_races;
#[path = "g1_restart_scope/wire.rs"]
mod wire;

use std::time::Duration;

use canterlot_hub::{
    config::HubTimers,
    crunch::{self, PollRequest},
    go_usage::GoUsageSchedulerConfig,
    limits, machines,
    testkit::{self, TestHub, TestHubOptions, tls::TestPki},
};
use canterlot_proto::worker::v1::{
    self as pb, control_down::Msg as Down, control_up::Msg as Up, record_body::Body,
};
use chrono::{DateTime, TimeDelta, Utc};
use sqlx::{PgPool, Postgres, Transaction};
use uuid::Uuid;
use wire::{Peer, within};

const GO: &str = "opencode";
const CLAUDE: &str = "claude";
const CODEX: &str = "codex";
const OWNER: &str = "owner";
const DELTA: &str = "delta";

async fn start(pool: &PgPool, pki: Option<TestPki>) -> TestHub {
    testkit::spawn_test_hub_with(
        pool.clone(),
        TestHubOptions {
            timers: HubTimers {
                unavailable_after: Duration::from_secs(90),
                command_stored_receipt: Duration::from_secs(60),
                ..Default::default()
            },
            go_usage_poll: Some(GoUsageSchedulerConfig {
                tick: Duration::from_secs(3600),
                startup_invalidate: false,
                ..Default::default()
            }),
            pki,
            ..Default::default()
        },
    )
    .await
}

async fn finish(hub: TestHub) {
    hub.shutdown.send(()).unwrap();
    within("hub shutdown", hub.join).await.unwrap().unwrap();
}

fn catalog(scopes: &[(&str, &str)]) -> pb::MachineReport {
    pb::MachineReport {
        worker_version: "1.78.1".into(),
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
                    id: match provider {
                        GO => "opencode-go/deepseek-v4.1-flash",
                        "pi" => "kimi-coding/k2p5",
                        _ => "synthetic",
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

async fn now(pool: &PgPool) -> DateTime<Utc> {
    sqlx::query_scalar("select clock_timestamp()")
        .fetch_one(pool)
        .await
        .unwrap()
}

fn millis(at: DateTime<Utc>) -> u64 {
    at.timestamp_millis().try_into().unwrap()
}

async fn anchor(pool: &PgPool, peer: &mut Peer) -> DateTime<Utc> {
    let now = now(pool).await;
    peer.pulse(millis(now)).await;
    now - TimeDelta::minutes(2)
}

fn observation(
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

fn weekly(provider: &str, account: &str, used: u32, at: DateTime<Utc>) -> pb::LimitObservation {
    observation(provider, account, pb::LimitWindow::Weekly, used, at)
}

async fn report(peer: &Peer, observations: Vec<pb::LimitObservation>) {
    peer.send(Up::LimitsReport(pb::LimitsReport {
        observations,
        ..Default::default()
    }))
    .await;
}

async fn seen(peer: &mut Peer, reading: pb::LimitObservation) {
    let (provider, account, used) = (
        reading.provider.clone(),
        reading.account.clone(),
        reading.used_permille,
    );
    report(peer, vec![reading]).await;
    peer.snapshot(&provider, &account, used).await;
}

async fn poll(pool: &PgPool, hub: &TestHub, provider: &str, account: &str) -> PollRequest {
    let outcome = crunch::request_poll_outcome(
        pool,
        &hub.registry,
        provider,
        account,
        Duration::ZERO,
        true,
        now(pool).await,
    )
    .await
    .unwrap();
    eprintln!("manual refresh {provider}/{account}: {outcome:?}");
    outcome
}

async fn publish(pool: &PgPool, hub: &TestHub, provider: &str, account: &str) {
    let queued = limits::push_limits_snapshot(pool, &hub.registry, provider, account)
        .await
        .unwrap();
    eprintln!("publish {provider}/{account}: {queued} queued");
}

fn quota_frames(frames: &[Down]) -> Vec<(&str, &str, &str)> {
    frames
        .iter()
        .filter_map(|frame| match frame {
            Down::LimitsSnapshot(s) => {
                assert!(
                    s.current
                        .iter()
                        .all(|w| w.provider == s.provider && w.account == s.account)
                );
                Some(("snapshot", s.provider.as_str(), s.account.as_str()))
            }
            Down::PollLimits(p) => Some(("poll", p.provider.as_str(), p.account.as_str())),
            _ => None,
        })
        .collect()
}

fn has_allowing_status(frames: &[Down]) -> bool {
    frames
        .iter()
        .any(|frame| matches!(frame, Down::GoLegacySuppression(s) if !s.suppressed))
}

type Reading = (String, String, String, i32, Option<Uuid>);

async fn readings(pool: &PgPool, machine: Uuid) -> Vec<Reading> {
    let rows = sqlx::query_as(
        "select provider, account, window_kind, used_permille, execution_id
           from limit_snapshots where machine_id=$1 order by id",
    )
    .bind(machine)
    .fetch_all(pool)
    .await
    .unwrap();
    eprintln!("history machine={machine}: {rows:?}");
    rows
}

async fn catalog_pairs(pool: &PgPool, machine: Uuid) -> Vec<(String, String)> {
    sqlx::query_as("select provider, account from machine_harnesses where machine_id=$1 order by provider, account")
        .bind(machine).fetch_all(pool).await.unwrap()
}

async fn assert_catalog(pool: &PgPool, peer: &Peer, expected: &[(&str, &str)]) {
    let actual = catalog_pairs(pool, peer.machine).await;
    let actual: Vec<_> = actual
        .iter()
        .map(|(p, a)| (p.as_str(), a.as_str()))
        .collect();
    assert_eq!(
        actual, expected,
        "fixture did not persist the expected catalog"
    );
}

async fn restart_path(pool: &PgPool, stale: (&str, &str), caps: &[&str], current: &[(&str, &str)]) {
    let hub = start(pool, None).await;
    let installed = hub.installation;
    let pki = hub.pki.clone();
    let machine = machines::add(pool, installed.owner_id, "restart-peer")
        .await
        .unwrap();
    let sibling = machines::add(pool, installed.owner_id, "publisher")
        .await
        .unwrap();
    let original_scopes = &[(CLAUDE, "before"), (GO, OWNER)];
    let mut first = Peer::connect(&hub, &machine, wire::GO).await;
    first.announce(OWNER).await;
    first.catalog(catalog(original_scopes)).await;
    assert_catalog(pool, &first, original_scopes).await;
    let at = anchor(pool, &mut first).await;
    seen(&mut first, weekly(stale.0, stale.1, 142, at)).await;
    assert_eq!(poll(pool, &hub, stale.0, stale.1).await, PollRequest::Sent);
    let initial = first.fence(&hub, "confirmed before restart").await;
    assert!(quota_frames(&initial).contains(&("poll", stale.0, stale.1)));
    let last_connection = first.connection;
    let journal = first.journal.clone();
    let persisted = catalog_pairs(pool, first.machine).await;
    drop(first);
    finish(hub).await;

    let hub = start(pool, Some(pki)).await;
    assert_eq!(hub.installation, installed);
    assert!(hub.registry.session_info(machine.machine_id).is_none());
    assert_eq!(catalog_pairs(pool, machine.machine_id).await, persisted);
    assert_eq!(readings(pool, machine.machine_id).await.len(), 1);
    let mut next = Peer::connect_with_journal(&hub, &machine, caps, journal).await;
    assert_ne!(next.connection, last_connection);
    if caps == wire::GO {
        // Старый Pi-only воркер может по умолчанию объявить owner.
        next.announce(OWNER).await;
        next.pulse(0).await;
    }
    let outcome = poll(pool, &hub, stale.0, stale.1).await;
    publish(pool, &hub, stale.0, stale.1).await;
    let manual = next.fence(&hub, "first Control before its report").await;

    let mut sibling = Peer::connect(&hub, &sibling, caps).await;
    if caps == wire::GO {
        sibling.announce(OWNER).await;
    }
    sibling.catalog(catalog(&[stale])).await;
    assert_catalog(pool, &sibling, &[stale]).await;
    anchor(pool, &mut sibling).await;
    seen(
        &mut sibling,
        weekly(stale.0, stale.1, 249, at + TimeDelta::seconds(1)),
    )
    .await;
    // Повторная рассылка ждёт полной постановки снимков, пока каталог первой машины
    // ещё сохранён от прежнего процесса.
    publish(pool, &hub, stale.0, stale.1).await;
    let broadcast = next
        .fence(&hub, "sibling publication before current catalog")
        .await;

    next.catalog(catalog(current)).await;
    assert_catalog(pool, &next, current).await;
    publish(pool, &hub, stale.0, stale.1).await;
    let fresh = if current == [("pi", OWNER)] {
        ("kimi", OWNER)
    } else {
        current[0]
    };
    assert_eq!(poll(pool, &hub, fresh.0, fresh.1).await, PollRequest::Sent);
    let confirmed = next.fence(&hub, "confirmed after restart").await;
    assert!(quota_frames(&confirmed).contains(&("poll", fresh.0, fresh.1)));
    assert!(quota_frames(&confirmed).contains(&("snapshot", fresh.0, fresh.1)));
    drop((next, sibling));
    finish(hub).await;

    assert!(
        outcome == PollRequest::NoMachine
            && quota_frames(&manual).is_empty()
            && quota_frames(&broadcast).is_empty()
            && quota_frames(&confirmed)
                .iter()
                .all(|&(_, p, a)| (p, a) != stale)
            && !has_allowing_status(&manual)
            && !has_allowing_status(&broadcast)
            && !has_allowing_status(&confirmed),
        "persisted catalog authorized a packet before current discovery: {outcome:?}, manual={:?}, sibling={:?}, confirmed={:?}",
        quota_frames(&manual),
        quota_frames(&broadcast),
        quota_frames(&confirmed),
    );
}

#[tokio::test]
async fn restarted_hub_cannot_target_the_old_claude_account_on_a_pilot_peer() {
    let pool = testkit::db().await;
    restart_path(&pool, (CLAUDE, "before"), wire::PILOT, &[(CLAUDE, "after")]).await;
}

#[tokio::test]
async fn restarted_hub_cannot_target_stale_open_code_when_pi_returns() {
    let pool = testkit::db().await;
    restart_path(&pool, (GO, OWNER), wire::GO, &[("pi", OWNER)]).await;
}

#[tokio::test]
async fn negotiated_go_report_waits_for_declaration_and_requires_the_exact_stamp() {
    let pool = testkit::db().await;
    let hub = start(&pool, None).await;
    let machine = machines::add(&pool, hub.installation.owner_id, "reporter")
        .await
        .unwrap();
    let mut peer = Peer::connect(&hub, &machine, wire::GO).await;
    let scopes = &[(CLAUDE, OWNER), (GO, DELTA)];
    peer.catalog(catalog(scopes)).await;
    assert_catalog(&pool, &peer, scopes).await;
    let at = anchor(&pool, &mut peer).await;
    report(
        &peer,
        vec![weekly(GO, DELTA, 632, at), weekly(CLAUDE, OWNER, 141, at)],
    )
    .await;
    peer.snapshot(CLAUDE, OWNER, 141).await;
    let before = readings(&pool, peer.machine).await;

    peer.announce(DELTA).await;
    peer.until("confirmed Go declaration", |d| {
        matches!(d, Down::GoLegacySuppression(s)
        if s.account == DELTA && !s.suppressed)
    })
    .await;
    let later = at + TimeDelta::seconds(1);
    report(
        &peer,
        vec![
            weekly(GO, "", 633, later),
            weekly(GO, "Invalid Stamp!", 634, later),
            weekly(GO, DELTA, 635, later),
        ],
    )
    .await;
    peer.snapshot(GO, DELTA, 635).await;
    peer.fence(&hub, "after exact non-owner stamp").await;

    let valid = readings(&pool, peer.machine).await;
    drop(peer);
    finish(hub).await;
    assert_eq!(
        before.iter().map(|r| r.3).collect::<Vec<_>>(),
        [141],
        "catalog membership alone authorized a negotiated Go reading"
    );
    assert_eq!(
        valid.into_iter().filter(|r| r.0 == GO).collect::<Vec<_>>(),
        [(GO.into(), DELTA.into(), "weekly".into(), 635, None)]
    );
}

async fn lock_pair(
    pool: &PgPool,
    provider: &str,
    account: &str,
) -> (Transaction<'static, Postgres>, i32) {
    let mut lock = pool.begin().await.unwrap();
    let pid: i32 = sqlx::query_scalar("select pg_backend_pid()")
        .fetch_one(&mut *lock)
        .await
        .unwrap();
    let locked: String = sqlx::query_scalar(
        "select provider from provider_limits where provider=$1 and account=$2 for update",
    )
    .bind(provider)
    .bind(account)
    .fetch_one(&mut *lock)
    .await
    .unwrap();
    assert_eq!(locked, provider);
    (lock, pid)
}

async fn wait_blocked(pool: &PgPool, pid: i32, query_part: &str) {
    within("worker SQL blocked on fixture lock", async {
        loop {
            let waiting: Option<String> = sqlx::query_scalar(
                "select query from pg_stat_activity where datname=current_database()
                  and $1=any(pg_blocking_pids(pid)) and query like $2 limit 1",
            )
            .bind(pid)
            .bind(format!("%{query_part}%"))
            .fetch_optional(pool)
            .await
            .unwrap();
            if let Some(waiting) = waiting {
                eprintln!("observed blocked SQL: {waiting}");
                return;
            }
        }
    })
    .await;
}

#[tokio::test]
async fn blocked_live_report_cannot_commit_disputed_go_but_keeps_claude() {
    let pool = testkit::db().await;
    let hub = start(&pool, None).await;
    let machine = machines::add(&pool, hub.installation.owner_id, "blocked-reporter")
        .await
        .unwrap();
    let mut peer = Peer::connect(&hub, &machine, wire::GO).await;
    peer.announce(OWNER).await;
    peer.catalog(catalog(&[(CLAUDE, OWNER), (GO, OWNER)])).await;
    let at = anchor(&pool, &mut peer).await;
    seen(&mut peer, weekly(GO, OWNER, 350, at)).await;
    seen(&mut peer, weekly(CLAUDE, OWNER, 230, at)).await;
    peer.fence(&hub, "healthy mixed reporter").await;
    let later = at + TimeDelta::seconds(1);
    let (lock, holder) = lock_pair(&pool, GO, OWNER).await;
    report(
        &peer,
        vec![
            weekly(GO, OWNER, 975, later),
            weekly(CLAUDE, OWNER, 421, later),
        ],
    )
    .await;
    wait_blocked(&pool, holder, "provider_limits").await;
    peer.announce(DELTA).await;
    peer.pulse(0).await;
    peer.fence(&hub, "command before releasing report lock")
        .await;
    assert_eq!(
        readings(&pool, peer.machine)
            .await
            .iter()
            .map(|r| r.3)
            .collect::<Vec<_>>(),
        [350, 230]
    );
    lock.rollback().await.unwrap();

    peer.snapshot(CLAUDE, OWNER, 421).await;
    let drained = peer.fence(&hub, "after mixed report resumed").await;
    let history = readings(&pool, peer.machine).await;
    let state: (i32, bool) = sqlx::query_as(
        "select weekly_used_permille, weekly_reserve_active from provider_limits where provider='opencode' and account='owner'",
    ).fetch_one(&pool).await.unwrap();
    drop(peer);
    finish(hub).await;
    assert!(
        quota_frames(&drained)
            .iter()
            .all(|&(_, provider, _)| provider != GO)
    );
    assert_eq!(
        (state, history.iter().map(|r| r.3).collect::<Vec<_>>()),
        ((350, false), vec![350, 230, 421]),
        "the report entered before the contradiction but committed after it"
    );
}

#[tokio::test]
async fn disputed_go_report_before_fresh_catalog_cannot_use_persisted_membership() {
    use canterlot_hub::grpc::Ingest as _;

    let pool = testkit::db().await;
    let hub = start(&pool, None).await;
    let machine = machines::add(&pool, hub.installation.owner_id, "disputed")
        .await
        .unwrap();
    let mut first = Peer::connect(&hub, &machine, wire::GO).await;
    first.announce(OWNER).await;
    first.catalog(catalog(&[(GO, OWNER)])).await;
    assert_catalog(&pool, &first, &[(GO, OWNER)]).await;
    let at = anchor(&pool, &mut first).await;
    seen(&mut first, weekly(GO, OWNER, 212, at)).await;
    let journal = first.journal.clone();
    drop(first);
    within("previous Control disconnected", async {
        while hub.registry.session_info(machine.machine_id).is_some() {
            tokio::task::yield_now().await;
        }
    })
    .await;
    let mut next = Peer::connect_with_journal(&hub, &machine, wire::GO, journal).await;
    assert_catalog(&pool, &next, &[(GO, OWNER)]).await;
    next.announce(OWNER).await;
    next.announce(DELTA).await;
    next.pulse(millis(now(&pool).await)).await;
    // У отклонённого отчёта нет квитанции. Вызываем тот же обработчик Control,
    // чтобы дождаться окончания именно этой записи без следующего отчёта машины.
    within(
        "live limits report completion",
        canterlot_hub::ingest::Ingest::new(pool.clone())
            .with_registry(hub.registry.clone())
            .limits_report_on_connection(
                next.machine,
                next.connection,
                pb::LimitsReport {
                    observations: vec![weekly(GO, OWNER, 811, at + TimeDelta::seconds(1))],
                    ..Default::default()
                },
            ),
    )
    .await
    .unwrap();
    next.fence(&hub, "disputed connection before a current report")
        .await;
    let result = readings(&pool, next.machine).await;
    drop(next);
    finish(hub).await;
    assert_eq!(
        result,
        [(GO.into(), OWNER.into(), "weekly".into(), 212, None)]
    );
}

fn record(seq: u64, body: Body) -> pb::JournalRecord {
    pb::JournalRecord {
        seq,
        body: Some(pb::RecordBody { body: Some(body) }),
    }
}

async fn historical_replay(pool: &PgPool, initial: &str, stamp: &str, named_beta: bool) {
    use canterlot_hub::executions;

    let hub = start(pool, None).await;
    let owner = hub.installation.owner_id;
    let machine = machines::add(pool, owner, "journal-reporter")
        .await
        .unwrap();
    let mut caps = wire::GO.to_vec();
    caps.push(canterlot_hub::session::CAPABILITY_INSTRUCTIONS_V1);
    let mut peer = Peer::connect(&hub, &machine, &caps).await;
    peer.announce(initial).await;
    peer.catalog(catalog(&[(GO, initial)])).await;
    assert_catalog(pool, &peer, &[(GO, initial)]).await;
    let at = anchor(pool, &mut peer).await;
    peer.send(Up::ReconcileReport(pb::ReconcileReport::default()))
        .await;
    peer.cj(vec![], 0).await;
    assert!(hub.registry.is_reconciled(peer.machine));
    let conversation = testkit::seed_conversation(pool, owner, peer.machine).await;
    sqlx::query("update conversations set harness='opencode', model=$2 where id=$1")
        .bind(conversation)
        .bind("opencode-go/deepseek-v4.1-flash")
        .execute(pool)
        .await
        .unwrap();
    let run = executions::start(pool, owner, conversation, Uuid::now_v7())
        .await
        .expect("fixture could not start ordinary execution");
    hub.dispatcher.trigger(conversation);
    let start_id = run.command_id.to_string();
    let delivered = tokio::time::timeout(Duration::from_secs(8),
        peer.receive_until("ordinary execution start packet", |d| matches!(d, Down::Command(c)
            if c.command_id == start_id && matches!(c.kind, Some(pb::command::Kind::StartExecution(_))))),
    ).await;
    if delivered.is_err() {
        let state: (String, String, Option<String>) =
            sqlx::query_as("select kind, delivery_state, last_status from commands where id=$1")
                .bind(run.command_id)
                .fetch_one(pool)
                .await
                .unwrap();
        panic!("fixture did not deliver the ordinary start packet: {state:?}");
    }
    let attempt = peer
        .frames
        .iter()
        .find_map(|frame| match frame {
            Down::Command(c) if c.command_id == start_id => Some(c.dispatch_attempt),
            _ => None,
        })
        .unwrap();
    peer.cj(
        vec![record(
            1,
            Body::CommandStored(pb::CommandStored {
                command_id: start_id,
                dispatch_attempt: attempt,
                machine_time_ms: millis(at),
            }),
        )],
        1,
    )
    .await;

    let journal = Uuid::now_v7().to_string();
    let opened = record(
        1,
        Body::JournalOpened(pb::JournalOpened {
            execution_id: run.execution_id.to_string(),
            generation: 1,
            supervisor_protocol_version: 1,
        }),
    );
    let baseline = record(2, Body::LimitObserved(weekly(GO, stamp, 322, at)));
    peer.data
        .as_mut()
        .unwrap()
        .sj(&journal, vec![opened.clone(), baseline], 2)
        .await;
    let expected = (
        GO.to_owned(),
        initial.to_owned(),
        "weekly".to_owned(),
        322,
        Some(run.execution_id),
    );
    assert_eq!(
        readings(pool, machine.machine_id).await,
        std::slice::from_ref(&expected),
        "fixture historical scope was never established"
    );

    peer.fence(&hub, "before changing the historical address")
        .await;

    if named_beta {
        // Состояние уже включённой пары задаётся отдельно от исторического исполнения.
        sqlx::query(
            "insert into quota_pair_lifecycle
             (owner_id,provider,account,mode,origin,converted_at,confirmation_id,polling_machine_id)
             values ($1,'opencode','beta','named','fresh',now(),$2,$3)",
        )
        .bind(owner)
        .bind(Uuid::now_v7())
        .bind(peer.machine)
        .execute(pool)
        .await
        .unwrap();
    }
    peer.send(Up::MachineReport(catalog(&[(GO, "beta")]))).await;
    peer.cj(vec![], 1).await;
    assert_catalog(pool, &peer, &[(GO, "beta")]).await;
    let late = record(
        3,
        Body::LimitObserved(weekly(GO, stamp, 456, at + TimeDelta::seconds(1))),
    );
    let data = peer.data.as_mut().unwrap();
    data.sj(&journal, vec![late.clone()], 3).await;
    data.sj(&journal, vec![late], 3).await;
    if !named_beta {
        let foreign = machines::add(pool, owner, "independent-journal-peer")
            .await
            .unwrap();
        let mut foreign_peer = Peer::connect(&hub, &foreign, wire::GO).await;
        let foreign_data = foreign_peer.data.as_mut().unwrap();
        let candidate = record(
            2,
            Body::LimitObserved(weekly(GO, stamp, 789, at + TimeDelta::seconds(2))),
        );
        let denied = foreign_data
            .submit(&Uuid::now_v7().to_string(), vec![opened, candidate])
            .await
            .expect_err("an execution owned by another machine must be rejected");
        eprintln!("foreign execution SJ rejected: {}", denied.code());
        assert_eq!(denied.code(), tonic::Code::PermissionDenied);
        assert!(readings(pool, foreign.machine_id).await.is_empty());
    }
    let after = readings(pool, peer.machine).await;
    let frames = peer.fence(&hub, "after historical SJ replay").await;
    drop(peer);
    finish(hub).await;
    assert!(
        quota_frames(&frames)
            .iter()
            .all(|&(_, p, a)| (p, a) != (GO, initial)),
        "history reauthorized the previous live address"
    );
    let mut expected_late = expected.clone();
    expected_late.3 = 456;
    assert_eq!(
        after,
        [expected, expected_late],
        "late ordinary SJ belongs to the original execution exactly once"
    );
}

#[tokio::test]
async fn historical_sj_keeps_the_stamped_execution_account_after_catalog_change() {
    let pool = testkit::db().await;
    historical_replay(&pool, DELTA, DELTA, false).await;
}

#[tokio::test]
async fn historical_sj_keeps_unambiguous_owner_after_named_beta_appears() {
    let pool = testkit::db().await;
    historical_replay(&pool, OWNER, "", true).await;
}

#[tokio::test]
async fn queued_mixed_reports_keep_disjoint_windows_for_the_same_provider_pairs() {
    use canterlot_hub::{db, events};
    use sqlx::postgres::PgListener;

    let pool = testkit::db().await;
    let hub = start(&pool, None).await;
    let machine = machines::add(&pool, hub.installation.owner_id, "window-reporter")
        .await
        .unwrap();
    let mut peer = Peer::connect(&hub, &machine, wire::PILOT).await;
    peer.catalog(catalog(&[(CLAUDE, OWNER), (CODEX, OWNER)]))
        .await;
    assert_catalog(&pool, &peer, &[(CLAUDE, OWNER), (CODEX, OWNER)]).await;
    let at = anchor(&pool, &mut peer).await;
    seen(&mut peer, weekly(CLAUDE, OWNER, 140, at)).await;
    seen(&mut peer, weekly(CODEX, OWNER, 240, at)).await;
    let mut listener = PgListener::connect_with(&db::listener_pool(&pool))
        .await
        .unwrap();
    listener.listen(events::CHANNEL).await.unwrap();

    let (lock, holder) = lock_pair(&pool, CLAUDE, OWNER).await;
    let windows = |window, used, offset| {
        [CLAUDE, CODEX]
            .into_iter()
            .enumerate()
            .map(|(index, provider)| {
                observation(
                    provider,
                    OWNER,
                    window,
                    used + index as u32 * 100,
                    at + TimeDelta::seconds(offset),
                )
            })
            .collect()
    };
    report(
        &peer,
        vec![weekly(CLAUDE, OWNER, 145, at + TimeDelta::seconds(1))],
    )
    .await;
    wait_blocked(&pool, holder, "provider_limits").await;
    report(&peer, windows(pb::LimitWindow::Weekly, 150, 2)).await;
    report(&peer, windows(pb::LimitWindow::FiveHour, 160, 3)).await;
    peer.pulse(0).await;
    peer.fence(&hub, "both window reports queued behind blocked write")
        .await;
    lock.rollback().await.unwrap();
    peer.snapshot(CODEX, OWNER, 260).await;

    // События фиксации будят проверку и при раздельной обработке окон.
    let all_windows = tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            let count: i64 = sqlx::query_scalar(
                "select count(*) from limit_snapshots where machine_id=$1 and used_permille in (150,160,250,260)",
            ).bind(peer.machine).fetch_one(&pool).await.unwrap();
            if count == 4 {
                break;
            }
            listener.recv().await.unwrap();
        }
    }).await;
    let result = readings(&pool, peer.machine).await;
    let projections: Vec<(String, i32, i32, bool)> = sqlx::query_as(
        "select provider, weekly_used_permille, five_hour_used_permille, five_hour_absent_at is not null
         from provider_limits where account='owner' and provider in ('claude','codex') order by provider",
    ).fetch_all(&pool).await.unwrap();
    drop(peer);
    finish(hub).await;
    assert_eq!(
        projections,
        [
            (CLAUDE.into(), 150, 160, false),
            (CODEX.into(), 250, 260, false)
        ],
        "five-hour-only samples discarded distinct weekly evidence: {all_windows:?}, history={result:?}"
    );
    assert!(all_windows.is_ok());
}
