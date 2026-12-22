//! Живая область лимитов строится из допустимых меток текущего отчёта машины,
//! а не из сохранённых для показа меток, и публикуется только после фиксации.

#[path = "g1_machine_report_authority/wire.rs"]
mod wire;

use std::time::Duration;

use canterlot_hub::{
    config::HubTimers,
    crunch::{self, PollRequest},
    go_usage::GoUsageSchedulerConfig,
    grpc::Ingest as _,
    ingest::Ingest,
    limits, machines,
    testkit::{self, TestHub, TestHubOptions},
};
use canterlot_proto::worker::v1::{
    HarnessInfo, LimitDataConfidence, LimitObservation, LimitWindow, LimitsReport, MachineReport,
    ModelInfo,
};
use chrono::{DateTime, TimeDelta, Utc};
use sqlx::PgPool;
use tonic::Status;
use uuid::Uuid;
use wire::{PILOT, Peer, WITH_SUPPRESSION, within};

const CLAUDE: &str = "claude";
const CODEX: &str = "codex";
const GO: &str = "opencode";
const PI: &str = "pi";
const KIMI: &str = "kimi";
const OWNER: &str = "owner";
const DELTA: &str = "delta";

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
    within("hub shutdown", hub.join).await.unwrap().unwrap();
}

async fn add_machine(pool: &PgPool, hub: &TestHub) -> machines::NewMachine {
    machines::add(pool, hub.installation.owner_id, "report-authority")
        .await
        .unwrap()
}

fn harness(name: &str, provider: &str, account: &str) -> HarnessInfo {
    let model = match provider {
        GO => "opencode-go/deepseek-v4.1-flash",
        PI => "kimi-coding/k2p5",
        _ => "synthetic",
    };
    HarnessInfo {
        harness: name.into(),
        provider: provider.into(),
        title: provider.into(),
        account: account.into(),
        permission_modes: vec!["bypass".into()],
        models: vec![ModelInfo {
            id: model.into(),
            title: "Synthetic model".into(),
            ..Default::default()
        }],
        ..Default::default()
    }
}

fn machine_report(version: &str, harnesses: Vec<HarnessInfo>) -> MachineReport {
    MachineReport {
        worker_version: version.into(),
        allowed_roots: vec!["/tmp".into()],
        harnesses,
        ..Default::default()
    }
}

async fn apply_version(
    pool: &PgPool,
    hub: &TestHub,
    peer: &Peer,
    version: &str,
    harnesses: Vec<HarnessInfo>,
) -> Result<(), Status> {
    Ingest::new(pool.clone())
        .with_registry(hub.registry.clone())
        .machine_report(
            peer.machine,
            peer.connection,
            machine_report(version, harnesses),
        )
        .await
}

async fn apply(pool: &PgPool, hub: &TestHub, peer: &Peer, harnesses: Vec<HarnessInfo>) {
    apply_version(pool, hub, peer, "1.78.1", harnesses)
        .await
        .expect("fixture machine report");
}

async fn db_now(pool: &PgPool) -> DateTime<Utc> {
    sqlx::query_scalar("select clock_timestamp()")
        .fetch_one(pool)
        .await
        .unwrap()
}

fn millis(at: DateTime<Utc>) -> u64 {
    at.timestamp_millis().try_into().unwrap()
}

async fn pulse_now(pool: &PgPool, peer: &mut Peer) -> DateTime<Utc> {
    let at = db_now(pool).await;
    peer.pulse(millis(at)).await;
    at
}

fn reading(
    provider: &str,
    account: &str,
    window: LimitWindow,
    used: u32,
    at: DateTime<Utc>,
) -> LimitObservation {
    LimitObservation {
        provider: provider.into(),
        account: account.into(),
        window: window as i32,
        used_permille: used,
        observed_machine_ms: millis(at),
        resets_at_ms: millis(at + TimeDelta::days(4)),
        data_confidence: LimitDataConfidence::Exact as i32,
    }
}

fn weekly(provider: &str, account: &str, used: u32, at: DateTime<Utc>) -> LimitObservation {
    reading(provider, account, LimitWindow::Weekly, used, at)
}

fn monthly(provider: &str, account: &str, used: u32, at: DateTime<Utc>) -> LimitObservation {
    reading(provider, account, LimitWindow::Monthly, used, at)
}

async fn limits_report(
    pool: &PgPool,
    hub: &TestHub,
    peer: &Peer,
    observations: Vec<LimitObservation>,
) {
    Ingest::new(pool.clone())
        .with_registry(hub.registry.clone())
        .limits_report_on_connection(
            peer.machine,
            peer.connection,
            LimitsReport {
                observations,
                ..Default::default()
            },
        )
        .await
        .expect("fixture limits report");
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

async fn push_snapshot(pool: &PgPool, hub: &TestHub, provider: &str, account: &str) -> usize {
    limits::push_limits_snapshot(pool, &hub.registry, provider, account)
        .await
        .unwrap()
}

async fn catalog_account(pool: &PgPool, machine: Uuid, name: &str) -> Option<String> {
    sqlx::query_scalar("select account from machine_harnesses where machine_id=$1 and harness=$2")
        .bind(machine)
        .bind(name)
        .fetch_optional(pool)
        .await
        .unwrap()
}

async fn snapshots_of(pool: &PgPool, provider: &str, account: &str) -> (i64, Option<i32>) {
    let count: i64 =
        sqlx::query_scalar("select count(*) from limit_snapshots where provider=$1 and account=$2")
            .bind(provider)
            .bind(account)
            .fetch_one(pool)
            .await
            .unwrap();
    let latest: Option<i32> = sqlx::query_scalar(
        "select used_permille from limit_snapshots
          where provider=$1 and account=$2 order by id desc limit 1",
    )
    .bind(provider)
    .bind(account)
    .fetch_optional(pool)
    .await
    .unwrap();
    (count, latest)
}

async fn assert_poll_rejected(
    pool: &PgPool,
    hub: &TestHub,
    peer: &mut Peer,
    provider: &str,
    account: &str,
    phase: &str,
) {
    let outcome = poll(pool, hub, provider, account).await;
    let snapshots = push_snapshot(pool, hub, provider, account).await;
    let frames = peer.fence(hub, phase).await;
    assert_ne!(
        outcome,
        PollRequest::Sent,
        "unproven poll sent for {provider}/{account}: {outcome:?}"
    );
    assert_eq!(
        snapshots, 0,
        "unproven snapshot queued for {provider}/{account}"
    );
    assert_eq!(
        frames.counts(provider, account),
        (0, 0),
        "unproven frames for {provider}/{account}"
    );
}

async fn assert_poll_sent(
    pool: &PgPool,
    hub: &TestHub,
    peer: &mut Peer,
    provider: &str,
    account: &str,
    phase: &str,
) {
    let outcome = poll(pool, hub, provider, account).await;
    let snapshots = push_snapshot(pool, hub, provider, account).await;
    let frames = peer.fence(hub, phase).await;
    assert_eq!(
        outcome,
        PollRequest::Sent,
        "confirmed poll missing for {provider}/{account}"
    );
    assert_eq!(
        snapshots, 1,
        "confirmed snapshot missing for {provider}/{account}"
    );
    assert_eq!(
        frames.counts(provider, account),
        (1, 1),
        "confirmed frames missing for {provider}/{account}"
    );
}

#[tokio::test]
async fn blank_report_after_non_owner_drops_inherited_live_authority() {
    let pool = testkit::db().await;
    let hub = start(&pool).await;
    let machine = add_machine(&pool, &hub).await;
    let mut peer = Peer::connect(&hub, &machine, PILOT).await;
    let at = pulse_now(&pool, &mut peer).await;

    apply(
        &pool,
        &hub,
        &peer,
        vec![harness(CLAUDE, CLAUDE, DELTA), harness(CODEX, CODEX, OWNER)],
    )
    .await;
    let initial = peer.fence(&hub, "initial non-owner report").await;
    assert!(
        initial.counts(CLAUDE, DELTA).0 >= 1,
        "fixture exact current snapshot"
    );
    assert!(
        initial.counts(CODEX, OWNER).0 >= 1,
        "fixture independent snapshot"
    );
    assert_poll_sent(
        &pool,
        &hub,
        &mut peer,
        CLAUDE,
        DELTA,
        "current delta positive",
    )
    .await;
    limits_report(&pool, &hub, &peer, vec![weekly(CLAUDE, DELTA, 621, at)]).await;
    assert_eq!(snapshots_of(&pool, CLAUDE, DELTA).await, (1, Some(621)));
    peer.fence(&hub, "current delta live positive").await;

    // Пустая метка старого воркера сохраняет прежнюю метку для показа и истории,
    // но это не доказательство адреса для живого лимитного обмена.
    apply(
        &pool,
        &hub,
        &peer,
        vec![harness(CLAUDE, CLAUDE, ""), harness(CODEX, CODEX, OWNER)],
    )
    .await;
    assert_eq!(
        catalog_account(&pool, peer.machine, CLAUDE)
            .await
            .as_deref(),
        Some(DELTA)
    );
    let blank = peer.fence(&hub, "blank after non-owner report").await;
    assert_eq!(
        blank.counts(CLAUDE, DELTA),
        (0, 0),
        "inherited address got initial frames"
    );
    assert_poll_rejected(
        &pool,
        &hub,
        &mut peer,
        CLAUDE,
        DELTA,
        "blank inherited poll/snapshot",
    )
    .await;
    limits_report(
        &pool,
        &hub,
        &peer,
        vec![weekly(CLAUDE, DELTA, 733, at + TimeDelta::seconds(1))],
    )
    .await;
    assert_eq!(
        snapshots_of(&pool, CLAUDE, DELTA).await,
        (1, Some(621)),
        "inherited explicit stamp mutated live state"
    );
    peer.fence(&hub, "blank inherited live rejection").await;

    assert_poll_sent(
        &pool,
        &hub,
        &mut peer,
        CODEX,
        OWNER,
        "independent provider during blank",
    )
    .await;
    limits_report(&pool, &hub, &peer, vec![weekly(CODEX, OWNER, 512, at)]).await;
    assert_eq!(snapshots_of(&pool, CODEX, OWNER).await, (1, Some(512)));
    peer.fence(&hub, "independent live after blank").await;

    apply(
        &pool,
        &hub,
        &peer,
        vec![harness(CLAUDE, CLAUDE, DELTA), harness(CODEX, CODEX, OWNER)],
    )
    .await;
    let recovered = peer.fence(&hub, "explicit recovery report").await;
    assert!(
        recovered.counts(CLAUDE, DELTA).0 >= 1,
        "explicit recovery did not restore snapshot"
    );
    assert_poll_sent(
        &pool,
        &hub,
        &mut peer,
        CLAUDE,
        DELTA,
        "recovered delta poll/snapshot",
    )
    .await;
    limits_report(
        &pool,
        &hub,
        &peer,
        vec![weekly(CLAUDE, DELTA, 744, at + TimeDelta::seconds(2))],
    )
    .await;
    assert_eq!(snapshots_of(&pool, CLAUDE, DELTA).await, (2, Some(744)));
    peer.fence(&hub, "recovered delta live").await;
    peer.close(&hub).await;
    finish(hub).await;
}

#[tokio::test]
async fn malformed_report_label_does_not_authorize_defaulted_owner() {
    let pool = testkit::db().await;
    let hub = start(&pool).await;
    let machine = add_machine(&pool, &hub).await;
    let mut peer = Peer::connect(&hub, &machine, WITH_SUPPRESSION).await;
    peer.announce(OWNER).await;
    let at = pulse_now(&pool, &mut peer).await;

    apply(&pool, &hub, &peer, vec![harness(CLAUDE, CLAUDE, OWNER)]).await;
    peer.fence(&hub, "initial independent report").await;

    // Негодная метка по-прежнему читается как owner для показа, но не для живого адреса.
    apply(
        &pool,
        &hub,
        &peer,
        vec![
            harness(GO, GO, "Invalid Stamp!"),
            harness(CLAUDE, CLAUDE, OWNER),
        ],
    )
    .await;
    assert_eq!(
        catalog_account(&pool, peer.machine, GO).await.as_deref(),
        Some(OWNER)
    );
    let malformed = peer.fence(&hub, "malformed report").await;
    assert_eq!(
        malformed.counts(GO, OWNER),
        (0, 0),
        "defaulted owner got initial frames"
    );
    assert!(
        !malformed.has_allowing_status(OWNER),
        "malformed label got allowing status"
    );
    peer.announce(OWNER).await;
    let announced = peer.fence(&hub, "announcement after malformed").await;
    assert!(
        !announced.has_allowing_status(OWNER),
        "announcement authorized malformed default"
    );
    assert_eq!(announced.counts(GO, OWNER), (0, 0));
    assert_poll_rejected(
        &pool,
        &hub,
        &mut peer,
        GO,
        OWNER,
        "malformed defaulted poll/snapshot",
    )
    .await;
    limits_report(&pool, &hub, &peer, vec![weekly(GO, OWNER, 811, at)]).await;
    assert_eq!(
        snapshots_of(&pool, GO, OWNER).await,
        (0, None),
        "malformed explicit owner mutated live state"
    );
    peer.fence(&hub, "malformed live rejection").await;

    assert_poll_sent(
        &pool,
        &hub,
        &mut peer,
        CLAUDE,
        OWNER,
        "independent provider during malformed",
    )
    .await;
    limits_report(&pool, &hub, &peer, vec![weekly(CLAUDE, OWNER, 421, at)]).await;
    assert_eq!(snapshots_of(&pool, CLAUDE, OWNER).await, (1, Some(421)));
    peer.fence(&hub, "independent live after malformed").await;

    apply(
        &pool,
        &hub,
        &peer,
        vec![harness(GO, GO, OWNER), harness(CLAUDE, CLAUDE, OWNER)],
    )
    .await;
    peer.announce(OWNER).await;
    let recovered = peer.fence(&hub, "explicit owner recovery report").await;
    assert!(
        recovered.counts(GO, OWNER).0 >= 1,
        "explicit recovery did not restore snapshot"
    );
    assert!(
        recovered.has_allowing_status(OWNER),
        "explicit owner recovery did not allow legacy control"
    );
    assert_poll_sent(
        &pool,
        &hub,
        &mut peer,
        GO,
        OWNER,
        "recovered owner poll/snapshot",
    )
    .await;
    limits_report(
        &pool,
        &hub,
        &peer,
        vec![weekly(GO, OWNER, 733, at + TimeDelta::seconds(1))],
    )
    .await;
    assert_eq!(snapshots_of(&pool, GO, OWNER).await, (1, Some(733)));
    peer.close(&hub).await;
    finish(hub).await;
}

#[tokio::test]
async fn blank_report_after_non_owner_drops_subscription_authority() {
    let pool = testkit::db().await;
    let hub = start(&pool).await;
    let machine = add_machine(&pool, &hub).await;
    let mut peer = Peer::connect(&hub, &machine, PILOT).await;
    let at = pulse_now(&pool, &mut peer).await;

    apply(
        &pool,
        &hub,
        &peer,
        vec![harness(PI, PI, DELTA), harness(CODEX, CODEX, OWNER)],
    )
    .await;
    let initial = peer.fence(&hub, "initial subscription report").await;
    assert!(
        initial.counts(KIMI, DELTA).0 >= 1,
        "subscription snapshot missing for explicit report"
    );
    assert_poll_sent(
        &pool,
        &hub,
        &mut peer,
        KIMI,
        DELTA,
        "current subscription positive",
    )
    .await;
    limits_report(&pool, &hub, &peer, vec![monthly(KIMI, DELTA, 621, at)]).await;
    assert_eq!(snapshots_of(&pool, KIMI, DELTA).await, (1, Some(621)));
    peer.fence(&hub, "subscription live positive").await;

    apply(
        &pool,
        &hub,
        &peer,
        vec![harness(PI, PI, ""), harness(CODEX, CODEX, OWNER)],
    )
    .await;
    assert_eq!(
        catalog_account(&pool, peer.machine, PI).await.as_deref(),
        Some(DELTA)
    );
    let blank = peer.fence(&hub, "blank subscription report").await;
    assert_eq!(
        blank.counts(KIMI, DELTA),
        (0, 0),
        "inherited subscription got initial frames"
    );
    assert_eq!(
        blank.counts(PI, DELTA),
        (0, 0),
        "inherited harness got initial frames"
    );
    assert_poll_rejected(
        &pool,
        &hub,
        &mut peer,
        KIMI,
        DELTA,
        "blank subscription poll/snapshot",
    )
    .await;
    limits_report(
        &pool,
        &hub,
        &peer,
        vec![monthly(KIMI, DELTA, 733, at + TimeDelta::seconds(1))],
    )
    .await;
    assert_eq!(
        snapshots_of(&pool, KIMI, DELTA).await,
        (1, Some(621)),
        "inherited subscription stamp mutated live state"
    );
    peer.fence(&hub, "blank subscription live rejection").await;

    assert_poll_sent(
        &pool,
        &hub,
        &mut peer,
        CODEX,
        OWNER,
        "independent provider during subscription blank",
    )
    .await;
    limits_report(&pool, &hub, &peer, vec![weekly(CODEX, OWNER, 512, at)]).await;
    assert_eq!(snapshots_of(&pool, CODEX, OWNER).await, (1, Some(512)));
    peer.fence(&hub, "independent live after subscription blank")
        .await;

    apply(
        &pool,
        &hub,
        &peer,
        vec![harness(PI, PI, DELTA), harness(CODEX, CODEX, OWNER)],
    )
    .await;
    let recovered = peer.fence(&hub, "explicit subscription recovery").await;
    assert!(
        recovered.counts(KIMI, DELTA).0 >= 1,
        "explicit recovery did not restore subscription snapshot"
    );
    assert_poll_sent(
        &pool,
        &hub,
        &mut peer,
        KIMI,
        DELTA,
        "recovered subscription poll/snapshot",
    )
    .await;
    limits_report(
        &pool,
        &hub,
        &peer,
        vec![monthly(KIMI, DELTA, 744, at + TimeDelta::seconds(2))],
    )
    .await;
    assert_eq!(snapshots_of(&pool, KIMI, DELTA).await, (2, Some(744)));
    peer.fence(&hub, "recovered subscription live").await;
    peer.close(&hub).await;
    finish(hub).await;
}

#[tokio::test]
async fn honest_legacy_blank_report_keeps_unambiguous_owner_authority() {
    let pool = testkit::db().await;
    let hub = start(&pool).await;
    let machine = add_machine(&pool, &hub).await;
    let mut peer = Peer::connect(&hub, &machine, PILOT).await;
    let at = pulse_now(&pool, &mut peer).await;

    apply(
        &pool,
        &hub,
        &peer,
        vec![harness(CLAUDE, CLAUDE, ""), harness(PI, PI, "")],
    )
    .await;
    let initial = peer.fence(&hub, "legacy blank report").await;
    assert!(
        initial.counts(CLAUDE, OWNER).0 >= 1,
        "honest old client lost owner snapshot"
    );
    assert!(
        initial.counts(KIMI, OWNER).0 >= 1,
        "honest old client lost subscription snapshot"
    );
    assert_poll_sent(
        &pool,
        &hub,
        &mut peer,
        CLAUDE,
        OWNER,
        "honest legacy owner poll/snapshot",
    )
    .await;
    limits_report(&pool, &hub, &peer, vec![weekly(CLAUDE, "", 321, at)]).await;
    assert_eq!(snapshots_of(&pool, CLAUDE, OWNER).await, (1, Some(321)));
    peer.fence(&hub, "honest legacy empty stamp live").await;

    apply(
        &pool,
        &hub,
        &peer,
        vec![harness(CLAUDE, CLAUDE, OWNER), harness(PI, PI, OWNER)],
    )
    .await;
    peer.fence(&hub, "explicit owner report").await;
    assert_poll_sent(
        &pool,
        &hub,
        &mut peer,
        CLAUDE,
        OWNER,
        "explicit owner positive",
    )
    .await;

    apply(
        &pool,
        &hub,
        &peer,
        vec![harness(CLAUDE, CLAUDE, ""), harness(PI, PI, "")],
    )
    .await;
    assert_eq!(
        catalog_account(&pool, peer.machine, CLAUDE)
            .await
            .as_deref(),
        Some(OWNER)
    );
    peer.fence(&hub, "blank after owner report").await;
    assert_poll_sent(
        &pool,
        &hub,
        &mut peer,
        CLAUDE,
        OWNER,
        "owner after owner-to-blank poll/snapshot",
    )
    .await;
    limits_report(
        &pool,
        &hub,
        &peer,
        vec![weekly(CLAUDE, OWNER, 432, at + TimeDelta::seconds(1))],
    )
    .await;
    assert_eq!(snapshots_of(&pool, CLAUDE, OWNER).await, (2, Some(432)));
    peer.fence(&hub, "owner after owner-to-blank live").await;
    peer.close(&hub).await;
    finish(hub).await;
}

#[tokio::test]
async fn failed_report_commit_does_not_publish_uncommitted_scope() {
    let pool = testkit::db().await;
    let hub = start(&pool).await;
    let machine = add_machine(&pool, &hub).await;
    let mut peer = Peer::connect(&hub, &machine, PILOT).await;
    let at = pulse_now(&pool, &mut peer).await;

    sqlx::query(
        "create function g1_fail_machine_report_commit() returns trigger
         language plpgsql as $$
         begin
           if new.worker_version = 'fail-commit-8b' then
             raise exception 'g1_machine_report_commit_failed';
           end if;
           return new;
         end
         $$",
    )
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        "create constraint trigger g1_fail_machine_report_commit_trigger
         after insert or update on machines
         deferrable initially deferred
         for each row execute function g1_fail_machine_report_commit()",
    )
    .execute(&pool)
    .await
    .unwrap();

    apply(&pool, &hub, &peer, vec![harness(CODEX, CODEX, OWNER)]).await;
    peer.fence(&hub, "initial committed report").await;
    let failed = apply_version(
        &pool,
        &hub,
        &peer,
        "fail-commit-8b",
        vec![harness(CLAUDE, CLAUDE, OWNER)],
    )
    .await;
    assert!(
        failed.is_err(),
        "fixture report commit unexpectedly succeeded"
    );
    let version: String = sqlx::query_scalar("select worker_version from machines where id=$1")
        .bind(peer.machine)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(version, "1.78.1");
    assert_eq!(catalog_account(&pool, peer.machine, CLAUDE).await, None);
    assert_eq!(
        catalog_account(&pool, peer.machine, CODEX).await.as_deref(),
        Some(OWNER)
    );

    sqlx::query("drop trigger g1_fail_machine_report_commit_trigger on machines")
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("drop function g1_fail_machine_report_commit()")
        .execute(&pool)
        .await
        .unwrap();

    peer.fence(&hub, "after failed commit").await;
    assert_poll_rejected(
        &pool,
        &hub,
        &mut peer,
        CLAUDE,
        OWNER,
        "uncommitted claude poll/snapshot",
    )
    .await;
    limits_report(&pool, &hub, &peer, vec![weekly(CLAUDE, OWNER, 777, at)]).await;
    assert_eq!(
        snapshots_of(&pool, CLAUDE, OWNER).await,
        (0, None),
        "uncommitted explicit stamp mutated live state"
    );
    peer.fence(&hub, "uncommitted live rejection").await;

    assert_poll_sent(
        &pool,
        &hub,
        &mut peer,
        CODEX,
        OWNER,
        "committed old scope after rollback",
    )
    .await;
    limits_report(&pool, &hub, &peer, vec![weekly(CODEX, OWNER, 612, at)]).await;
    assert_eq!(snapshots_of(&pool, CODEX, OWNER).await, (1, Some(612)));
    peer.fence(&hub, "old scope live after rollback").await;

    apply_version(
        &pool,
        &hub,
        &peer,
        "recovered-1.78.2",
        vec![harness(CLAUDE, CLAUDE, OWNER)],
    )
    .await
    .unwrap();
    let recovered = peer.fence(&hub, "committed new report").await;
    assert!(
        recovered.counts(CLAUDE, OWNER).0 >= 1,
        "new committed scope did not publish snapshot"
    );
    assert_poll_sent(
        &pool,
        &hub,
        &mut peer,
        CLAUDE,
        OWNER,
        "committed new poll/snapshot",
    )
    .await;
    limits_report(
        &pool,
        &hub,
        &peer,
        vec![weekly(CLAUDE, OWNER, 733, at + TimeDelta::seconds(1))],
    )
    .await;
    assert_eq!(snapshots_of(&pool, CLAUDE, OWNER).await, (1, Some(733)));
    peer.fence(&hub, "committed new live").await;
    peer.close(&hub).await;
    finish(hub).await;
}

#[tokio::test]
async fn pending_report_sync_scope_waits_for_initial_snapshot_load() {
    let pool = testkit::db().await;
    let hub = start(&pool).await;
    let machine = add_machine(&pool, &hub).await;
    let mut peer = Peer::connect(&hub, &machine, PILOT).await;
    let at = pulse_now(&pool, &mut peer).await;

    // Исходный каталог уже подтверждён; следующий отчёт меняет только живую
    // область, поэтому его фиксация не читает таблицу статусов и не упирается
    // в замок, удерживающий начальную загрузку снимка.
    apply(
        &pool,
        &hub,
        &peer,
        vec![harness(CLAUDE, CLAUDE, DELTA), harness(CODEX, CODEX, OWNER)],
    )
    .await;
    peer.fence(&hub, "initial report before pending sync").await;

    let mut lock = pool.begin().await.unwrap();
    sqlx::query("lock table provider_status in access exclusive mode")
        .execute(&mut *lock)
        .await
        .unwrap();
    let holder: i32 = sqlx::query_scalar("select pg_backend_pid()")
        .fetch_one(&mut *lock)
        .await
        .unwrap();
    let baseline: i64 = sqlx::query_scalar(
        "select count(*) from pg_stat_activity
         where datname=current_database() and $1=any(pg_blocking_pids(pid))
           and query like '%from provider_status%'",
    )
    .bind(holder)
    .fetch_one(&pool)
    .await
    .unwrap();

    let machine_id = peer.machine;
    let connection_id = peer.connection;
    let reporter = tokio::spawn({
        let pool = pool.clone();
        let registry = hub.registry.clone();
        async move {
            Ingest::new(pool)
                .with_registry(registry)
                .machine_report(
                    machine_id,
                    connection_id,
                    machine_report(
                        "pending-1.78.1",
                        vec![harness(CLAUDE, CLAUDE, ""), harness(CODEX, CODEX, OWNER)],
                    ),
                )
                .await
        }
    });
    within("pending report snapshot barrier", async {
        loop {
            let committed: bool = sqlx::query_scalar(
                "select exists(select 1 from machines
                 where id=$1 and worker_version='pending-1.78.1')",
            )
            .bind(machine_id)
            .fetch_one(&pool)
            .await
            .unwrap();
            let blocked: i64 = sqlx::query_scalar(
                "select count(*) from pg_stat_activity
                 where datname=current_database() and $1=any(pg_blocking_pids(pid))
                   and query like '%from provider_status%'",
            )
            .bind(holder)
            .fetch_one(&pool)
            .await
            .unwrap();
            if committed && blocked > baseline {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await;

    let outcome = poll(&pool, &hub, CODEX, OWNER).await;
    assert_ne!(
        outcome,
        PollRequest::Sent,
        "pending report scope authorized poll: {outcome:?}"
    );
    let frames = peer.fence(&hub, "during pending report sync").await;
    assert_eq!(
        frames.counts(CODEX, OWNER),
        (0, 0),
        "pending report scope sent legacy frames"
    );
    limits_report(&pool, &hub, &peer, vec![weekly(CODEX, OWNER, 612, at)]).await;
    assert_eq!(
        snapshots_of(&pool, CODEX, OWNER).await,
        (0, None),
        "pending report scope accepted live mutation"
    );
    peer.fence(&hub, "pending live rejection").await;

    lock.rollback().await.unwrap();
    within("pending report completion", reporter)
        .await
        .unwrap()
        .expect("report after releasing snapshot lock");
    let initial = peer.fence(&hub, "report sync completed").await;
    assert!(
        initial.counts(CODEX, OWNER).0 >= 1,
        "completed report sync did not send initial snapshot"
    );
    assert_poll_sent(
        &pool,
        &hub,
        &mut peer,
        CODEX,
        OWNER,
        "completed report poll/snapshot",
    )
    .await;
    limits_report(
        &pool,
        &hub,
        &peer,
        vec![weekly(CODEX, OWNER, 733, at + TimeDelta::seconds(1))],
    )
    .await;
    assert_eq!(snapshots_of(&pool, CODEX, OWNER).await, (1, Some(733)));
    peer.fence(&hub, "completed report live").await;
    peer.close(&hub).await;
    finish(hub).await;
}
