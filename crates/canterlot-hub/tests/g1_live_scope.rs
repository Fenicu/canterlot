//! Текущая область старого обмена лимитами и независимый управляющий поток.
//! Синтетический клиент gRPC воспроизводит только договор, доступный в 1.78.1.

#[cfg(feature = "fault-injection")]
#[path = "g1_live_scope/pressure.rs"]
mod pressure;
#[path = "g1_live_scope/wire.rs"]
mod wire;

use std::time::Duration;

use canterlot_hub::{
    config::HubTimers,
    crunch::{self, PollRequest},
    go_usage::GoUsageSchedulerConfig,
    grpc::Ingest as _,
    ingest::Ingest,
    limits,
    machines::{self, NewMachine},
    testkit::{self, TestHub, TestHubOptions},
};
use canterlot_proto::worker::v1::{
    HarnessInfo, MachineReport, ModelInfo, control_down::Msg as Down,
};
use chrono::{DateTime, Utc};
use sqlx::PgPool;
use tokio::time::timeout;
use uuid::Uuid;
use wire::{PILOT, Peer, WAIT, WITH_SUPPRESSION};

const GO: &str = "opencode";
const CLAUDE: &str = "claude";
const OWNER: &str = "owner";

async fn start(pool: &PgPool) -> TestHub {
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
            ..Default::default()
        },
    )
    .await
}

async fn finish(hub: TestHub) {
    hub.shutdown.send(()).unwrap();
    timeout(WAIT, hub.join)
        .await
        .expect("fixture hub shutdown timed out")
        .unwrap()
        .unwrap();
}

async fn machine(pool: &PgPool, hub: &TestHub) -> NewMachine {
    machines::add(pool, hub.installation.owner_id, "synthetic")
        .await
        .unwrap()
}

fn report(scopes: &[(&str, &str)]) -> MachineReport {
    MachineReport {
        worker_version: "1.78.1".into(),
        allowed_roots: vec!["/tmp".into()],
        harnesses: scopes
            .iter()
            .map(|&(provider, account)| HarnessInfo {
                harness: provider.into(),
                provider: provider.into(),
                title: provider.into(),
                account: account.into(),
                permission_modes: vec!["bypass".into()],
                models: vec![ModelInfo {
                    id: match provider {
                        GO => "opencode-go/deepseek-v4.1-flash",
                        "pi" => "kimi-coding/k2p5",
                        _ => "synthetic-small",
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

async fn apply(pool: &PgPool, hub: &TestHub, peer: &Peer, scopes: &[(&str, &str)]) {
    // Возврат из обработчика отчёта служит барьером фиксации и постановки снимков.
    // В гонке с остановленной выдачей сам цикл Control не читает новый отчёт.
    timeout(
        WAIT,
        Ingest::new(pool.clone())
            .with_registry(hub.registry.clone())
            .machine_report(peer.machine, peer.connection, report(scopes)),
    )
    .await
    .expect("fixture report did not commit")
    .expect("fixture report rejected");
    let discovered: Vec<(String, String)> = sqlx::query_as(
        "select provider, account from machine_harnesses where machine_id = $1 order by provider, account",
    ).bind(peer.machine).fetch_all(pool).await.unwrap();
    let mut expected = scopes
        .iter()
        .map(|&(p, a)| (p.to_owned(), a.to_owned()))
        .collect::<Vec<_>>();
    expected.sort();
    eprintln!(
        "report connection={} harnesses={discovered:?}",
        peer.connection
    );
    assert_eq!(
        discovered, expected,
        "fixture did not install the requested report"
    );
}

async fn now(pool: &PgPool) -> DateTime<Utc> {
    sqlx::query_scalar("select clock_timestamp()")
        .fetch_one(pool)
        .await
        .unwrap()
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
    eprintln!("refresh {provider}/{account} outcome={outcome:?}");
    outcome
}

async fn snapshot(pool: &PgPool, hub: &TestHub, provider: &str, account: &str) -> usize {
    let queued = limits::push_limits_snapshot(pool, &hub.registry, provider, account)
        .await
        .unwrap();
    eprintln!("refresh {provider}/{account} queued_snapshots={queued}");
    queued
}

async fn legacy_ready(pool: &PgPool, hub: &TestHub, peer: &mut Peer, scopes: &[(&str, &str)]) {
    peer.announce(OWNER).await;
    apply(pool, hub, peer, scopes).await;
    assert_eq!(
        poll(pool, hub, GO, OWNER).await,
        PollRequest::Sent,
        "fixture legacy poll"
    );
    if !peer
        .frames
        .statuses
        .iter()
        .any(|(a, blocked)| a == OWNER && !blocked)
    {
        peer.until(
            "fixture confirmed legacy status",
            |m| matches!(m, Down::GoLegacySuppression(s) if s.account == OWNER && !s.suppressed),
        )
        .await;
    }
    let frames = peer.fence(hub, "confirmed legacy control").await;
    frames.assert_addresses(scopes);
    assert_eq!(
        frames.counts(GO, OWNER),
        (1, 1),
        "fixture confirmed legacy delivery"
    );
    assert_eq!(frames.statuses, [(OWNER.to_owned(), false)]);
}

#[cfg(feature = "fault-injection")]
async fn queued_before_report_withdrawal(is_poll: bool) {
    use canterlot_hub::fault_injection::Point;

    let pool = testkit::db().await;
    let hub = start(&pool).await;
    let machine = machine(&pool, &hub).await;
    let mut peer = Peer::connect(&hub, &machine, Uuid::now_v7(), WITH_SUPPRESSION).await;
    legacy_ready(&pool, &hub, &mut peer, &[(GO, OWNER), (CLAUDE, OWNER)]).await;
    let paused = hub.faults.pause_next(Point::BeforeCommandSend);
    if is_poll {
        assert_eq!(poll(&pool, &hub, GO, OWNER).await, PollRequest::Sent);
    } else {
        assert_eq!(snapshot(&pool, &hub, GO, OWNER).await, 1);
    }
    let release = timeout(WAIT, paused)
        .await
        .expect("fixture did not dequeue legacy packet")
        .unwrap();

    apply(&pool, &hub, &peer, &[(CLAUDE, OWNER)]).await;
    assert_eq!(poll(&pool, &hub, CLAUDE, OWNER).await, PollRequest::Sent);
    release.send(()).unwrap();
    let frames = peer.fence(&hub, "withdrawn on the same connection").await;
    assert_eq!(
        frames.counts(CLAUDE, OWNER),
        (1, 1),
        "unaffected Claude control"
    );
    peer.close(&hub).await;
    finish(hub).await;
    assert_eq!(
        frames.counts(GO, OWNER),
        (0, 0),
        "withdrawn Go packet still reached this connection"
    );
    frames.assert_addresses(&[(CLAUDE, OWNER)]);
}

#[cfg(feature = "fault-injection")]
#[tokio::test]
async fn withdrawn_scope_drops_queued_snapshot_on_the_same_stream() {
    queued_before_report_withdrawal(false).await;
}

#[cfg(feature = "fault-injection")]
#[tokio::test]
async fn withdrawn_scope_drops_queued_poll_on_the_same_stream() {
    queued_before_report_withdrawal(true).await;
}

#[tokio::test]
async fn pilot_only_reconnect_does_not_inherit_the_previous_claude_account() {
    let pool = testkit::db().await;
    let hub = start(&pool).await;
    let machine = machine(&pool, &hub).await;
    let journal = Uuid::now_v7();
    let mut first = Peer::connect(&hub, &machine, journal, PILOT).await;
    apply(&pool, &hub, &first, &[(CLAUDE, "before")]).await;
    assert_eq!(poll(&pool, &hub, CLAUDE, "before").await, PollRequest::Sent);
    let healthy = first.fence(&hub, "old pilot control").await;
    assert_eq!(healthy.counts(CLAUDE, "before"), (1, 1));
    healthy.assert_addresses(&[(CLAUDE, "before")]);
    let first_id = first.connection;
    first.close(&hub).await;

    let mut next = Peer::connect(&hub, &machine, journal, PILOT).await;
    assert_ne!(next.connection, first_id);
    snapshot(&pool, &hub, CLAUDE, "before").await;
    poll(&pool, &hub, CLAUDE, "before").await;
    let unconfirmed = next.fence(&hub, "new pilot before report").await;
    apply(&pool, &hub, &next, &[(CLAUDE, "after")]).await;
    assert_eq!(poll(&pool, &hub, CLAUDE, "after").await, PollRequest::Sent);
    snapshot(&pool, &hub, CLAUDE, "before").await;
    poll(&pool, &hub, CLAUDE, "before").await;
    let confirmed = next.fence(&hub, "new pilot after report").await;
    assert_eq!(confirmed.counts(CLAUDE, "after"), (1, 1));
    confirmed.assert_addresses(&[(CLAUDE, "after")]);
    next.close(&hub).await;
    finish(hub).await;
    assert_eq!(
        unconfirmed.counts(CLAUDE, "before"),
        (0, 0),
        "previous Claude address was licensed by a previous stream"
    );
    unconfirmed.assert_addresses(&[]);
}

#[tokio::test]
async fn pi_only_reconnect_does_not_inherit_open_code_from_the_previous_stream() {
    let pool = testkit::db().await;
    let hub = start(&pool).await;
    let machine = machine(&pool, &hub).await;
    let journal = Uuid::now_v7();
    let mut first = Peer::connect(&hub, &machine, journal, WITH_SUPPRESSION).await;
    legacy_ready(&pool, &hub, &mut first, &[(GO, OWNER), (CLAUDE, OWNER)]).await;
    let first_id = first.connection;
    first.close(&hub).await;

    let mut next = Peer::connect(&hub, &machine, journal, WITH_SUPPRESSION).await;
    assert_ne!(next.connection, first_id);
    next.announce(OWNER).await;
    snapshot(&pool, &hub, GO, OWNER).await;
    poll(&pool, &hub, GO, OWNER).await;
    let unconfirmed = next
        .fence(&hub, "default announcement before fresh report")
        .await;
    apply(&pool, &hub, &next, &[("pi", OWNER), (CLAUDE, OWNER)]).await;
    snapshot(&pool, &hub, GO, OWNER).await;
    poll(&pool, &hub, GO, OWNER).await;
    assert_eq!(poll(&pool, &hub, CLAUDE, OWNER).await, PollRequest::Sent);
    let confirmed = next.fence(&hub, "Pi plus independent Claude").await;
    assert_eq!(confirmed.counts(CLAUDE, OWNER), (1, 1));
    confirmed.assert_addresses(&[(CLAUDE, OWNER), ("pi", OWNER), ("kimi", OWNER)]);
    next.close(&hub).await;
    finish(hub).await;

    assert!(
        unconfirmed.snapshots.is_empty()
            && unconfirmed.polls.is_empty()
            && unconfirmed.statuses.is_empty()
            && confirmed.statuses.is_empty(),
        "default owner revived stale authorization: before-report packets={:?}, before-report statuses={:?}, Pi-report statuses={:?}",
        unconfirmed.counts(GO, OWNER),
        unconfirmed.statuses,
        confirmed.statuses
    );
}

#[tokio::test]
async fn conflicting_announcement_closes_the_disputed_scope_without_closing_control() {
    let pool = testkit::db().await;
    let hub = start(&pool).await;
    let machine = machine(&pool, &hub).await;
    let mut peer = Peer::connect(&hub, &machine, Uuid::now_v7(), WITH_SUPPRESSION).await;
    legacy_ready(&pool, &hub, &mut peer, &[(GO, OWNER), (CLAUDE, OWNER)]).await;

    peer.announce(OWNER).await;
    assert_eq!(snapshot(&pool, &hub, GO, OWNER).await, 1);
    assert_eq!(poll(&pool, &hub, GO, OWNER).await, PollRequest::Sent);
    let repeat = peer.fence(&hub, "unchanged repeated announcement").await;
    assert_eq!(repeat.counts(GO, OWNER), (1, 1));
    repeat.assert_addresses(&[(GO, OWNER)]);
    assert!(
        repeat.statuses.is_empty(),
        "repeating the same declaration changed status"
    );

    peer.announce("other").await;
    for account in [OWNER, "other"] {
        snapshot(&pool, &hub, GO, account).await;
        poll(&pool, &hub, GO, account).await;
    }
    assert_eq!(snapshot(&pool, &hub, CLAUDE, OWNER).await, 1);
    assert_eq!(poll(&pool, &hub, CLAUDE, OWNER).await, PollRequest::Sent);
    let disputed = peer.fence(&hub, "contradictory announcement").await;
    assert_eq!(disputed.counts(CLAUDE, OWNER), (1, 1));
    peer.close(&hub).await;
    finish(hub).await;
    assert_eq!(
        disputed.counts(GO, OWNER),
        (0, 0),
        "first address remained authorized after a contradiction"
    );
    assert_eq!(
        disputed.counts(GO, "other"),
        (0, 0),
        "second address was authorized by announcement alone"
    );
    disputed.assert_addresses(&[(CLAUDE, OWNER)]);
    assert!(
        disputed.statuses.iter().all(|(_, blocked)| *blocked),
        "dispute yielded an allowing status"
    );
}

#[tokio::test]
async fn a_matching_report_before_declaration_resyncs_current_state_on_confirmation() {
    let pool = testkit::db().await;
    let hub = start(&pool).await;
    let machine = machine(&pool, &hub).await;
    let mut peer = Peer::connect(&hub, &machine, Uuid::now_v7(), WITH_SUPPRESSION).await;
    apply(&pool, &hub, &peer, &[(GO, OWNER), (CLAUDE, OWNER)]).await;
    let before = peer.fence(&hub, "matching report before declaration").await;
    assert_eq!(
        before.counts(CLAUDE, OWNER),
        (1, 0),
        "fixture independent snapshot"
    );
    let at = now(&pool).await;
    let mut tx = pool.begin().await.unwrap();
    let reading = limits::Observation {
        provider: GO.into(),
        account: OWNER.into(),
        window: limits::Window::Weekly,
        used_permille: 267,
        resets_at: Some(at + chrono::Duration::days(4)),
        observed_at: at,
        source: limits::ObservationSource::Poll,
        data_confidence: limits::DataConfidence::Exact,
        machine_id: peer.machine,
        execution_id: None,
    };
    assert!(
        limits::record_observation_in_tx(
            &mut tx,
            hub.installation.owner_id,
            &reading,
            at,
            &Default::default(),
            Uuid::now_v7()
        )
        .await
        .unwrap()
        .snapshot_stored,
        "fixture current reading"
    );
    tx.commit().await.unwrap();

    peer.announce(OWNER).await;
    assert_eq!(poll(&pool, &hub, GO, OWNER).await, PollRequest::Sent);
    let after = peer
        .fence(&hub, "declaration confirms existing report")
        .await;
    peer.close(&hub).await;
    finish(hub).await;

    before.assert_addresses(&[(CLAUDE, OWNER)]);
    assert!(before.statuses.is_empty());
    assert_eq!(after.statuses, [(OWNER.to_owned(), false)]);
    assert_eq!(
        after.counts(GO, OWNER),
        (1, 1),
        "report-first path lost initial Go resync"
    );
    after.assert_addresses(&[(GO, OWNER), (CLAUDE, OWNER)]);
    let snapshot = after.snapshots.iter().find(|s| s.provider == GO).unwrap();
    assert_eq!(
        snapshot
            .current
            .iter()
            .map(|w| w.used_permille)
            .collect::<Vec<_>>(),
        [267]
    );
}

#[tokio::test]
async fn allowing_status_waits_for_matching_legacy_discovery() {
    let pool = testkit::db().await;
    let hub = start(&pool).await;
    let machine = machine(&pool, &hub).await;
    let mut peer = Peer::connect(&hub, &machine, Uuid::now_v7(), WITH_SUPPRESSION).await;
    apply(&pool, &hub, &peer, &[(CLAUDE, OWNER)]).await;
    assert_eq!(poll(&pool, &hub, CLAUDE, OWNER).await, PollRequest::Sent);
    let healthy = peer
        .fence(&hub, "independent control before discovery")
        .await;
    assert_eq!(healthy.counts(CLAUDE, OWNER), (1, 1));
    healthy.assert_addresses(&[(CLAUDE, OWNER)]);

    peer.announce(OWNER).await;
    let failed = peer
        .fence(&hub, "configured address with no discovered CLI")
        .await;
    apply(&pool, &hub, &peer, &[(GO, OWNER), (CLAUDE, OWNER)]).await;
    assert_eq!(poll(&pool, &hub, GO, OWNER).await, PollRequest::Sent);
    if failed.statuses.is_empty() {
        peer.until(
            "allowing status after matching report",
            |m| matches!(m, Down::GoLegacySuppression(s) if s.account == OWNER && !s.suppressed),
        )
        .await;
    }
    let confirmed = peer.fence(&hub, "matching legacy discovery").await;
    peer.close(&hub).await;
    finish(hub).await;
    assert_eq!(confirmed.counts(GO, OWNER), (1, 1));
    confirmed.assert_addresses(&[(GO, OWNER), (CLAUDE, OWNER)]);
    failed.assert_addresses(&[]);
    assert_eq!(
        failed.statuses,
        [],
        "hub allowed a configured address before discovery"
    );
    assert_eq!(confirmed.statuses, [(OWNER.to_owned(), false)]);
}

#[tokio::test]
async fn a_pi_only_report_does_not_allow_the_default_legacy_address() {
    let pool = testkit::db().await;
    let hub = start(&pool).await;
    let machine = machine(&pool, &hub).await;
    let mut peer = Peer::connect(&hub, &machine, Uuid::now_v7(), WITH_SUPPRESSION).await;
    apply(&pool, &hub, &peer, &[(CLAUDE, OWNER)]).await;
    assert_eq!(poll(&pool, &hub, CLAUDE, OWNER).await, PollRequest::Sent);
    let healthy = peer.fence(&hub, "unrelated legacy provider").await;
    assert_eq!(healthy.counts(CLAUDE, OWNER), (1, 1));

    apply(&pool, &hub, &peer, &[("pi", OWNER)]).await;
    peer.announce(OWNER).await;
    snapshot(&pool, &hub, GO, OWNER).await;
    poll(&pool, &hub, GO, OWNER).await;
    let after = peer.fence(&hub, "Pi-only default address").await;
    peer.close(&hub).await;
    finish(hub).await;
    assert_eq!(
        after.statuses,
        [],
        "Pi-only report authorized undeclared OpenCode scope"
    );
    assert_eq!(after.counts(GO, OWNER), (0, 0));
}

#[tokio::test]
async fn confirmed_true_is_sticky_on_the_same_connection() {
    let pool = testkit::db().await;
    let hub = start(&pool).await;
    let machine = machine(&pool, &hub).await;
    let mut peer = Peer::connect(&hub, &machine, Uuid::now_v7(), WITH_SUPPRESSION).await;
    legacy_ready(&pool, &hub, &mut peer, &[(GO, OWNER), (CLAUDE, OWNER)]).await;
    sqlx::query(
        "insert into quota_pair_lifecycle
         (owner_id, provider, account, mode, origin, converted_at, confirmation_id, polling_machine_id)
         values ($1, 'opencode', 'owner', 'named', 'converted', now(), $2, $3)",
    ).bind(hub.installation.owner_id).bind(Uuid::now_v7()).bind(peer.machine).execute(&pool).await.unwrap();
    peer.until(
        "confirmed suppression",
        |m| matches!(m, Down::GoLegacySuppression(s) if s.account == OWNER && s.suppressed),
    )
    .await;
    let suppressed = peer.fence(&hub, "named conversion committed").await;
    assert_eq!(suppressed.statuses, [(OWNER.to_owned(), true)]);

    // Устаревший результат сверки больше не видит именованного режима.
    sqlx::query("delete from quota_pair_lifecycle where owner_id=$1 and provider='opencode' and account='owner'")
        .bind(hub.installation.owner_id).execute(&pool).await.unwrap();
    peer.announce(OWNER).await;
    apply(&pool, &hub, &peer, &[(GO, OWNER), (CLAUDE, OWNER)]).await;
    snapshot(&pool, &hub, GO, OWNER).await;
    poll(&pool, &hub, GO, OWNER).await;
    assert_eq!(poll(&pool, &hub, CLAUDE, OWNER).await, PollRequest::Sent);
    let sticky = peer
        .fence(&hub, "same stream after stale legacy view")
        .await;
    peer.close(&hub).await;
    finish(hub).await;
    assert_eq!(sticky.counts(CLAUDE, OWNER), (1, 1));
    sticky.assert_addresses(&[(CLAUDE, OWNER)]);
    assert!(
        sticky
            .statuses
            .iter()
            .all(|(a, blocked)| a == OWNER && *blocked)
    );
}
