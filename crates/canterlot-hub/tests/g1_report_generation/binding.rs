use super::*;
use canterlot_hub::session::CAPABILITY_PROVIDER_CREDITS_V1;
use canterlot_proto::worker::v1::control_down::Msg as Down;
use sqlx::{Postgres, Transaction};

async fn weekly(pool: &PgPool, provider: &str, account: &str) -> Option<i32> {
    sqlx::query_scalar(
        "select weekly_used_permille from provider_limits where provider=$1 and account=$2",
    )
    .bind(provider)
    .bind(account)
    .fetch_optional(pool)
    .await
    .unwrap()
    .flatten()
}

async fn legacy_pair(
    pool: &PgPool,
    hub: &TestHub,
    peer: &Peer,
    provider: &str,
    account: &str,
    at: DateTime<Utc>,
) {
    applied(
        send_report(
            hub,
            peer,
            pb::LimitsReport {
                observations: vec![reading(provider, account, 319, at)],
                ..Default::default()
            },
        )
        .await,
    )
    .await;
    assert_eq!(weekly(pool, provider, account).await, Some(319));
}

async fn lock_claude(pool: &PgPool) -> (Transaction<'static, Postgres>, i32) {
    let mut tx = pool.begin().await.unwrap();
    let holder = backend(&mut tx).await;
    sqlx::query("select provider from provider_limits where provider=$1 and account=$2 for update")
        .bind(CLAUDE)
        .bind(OWNER)
        .fetch_one(&mut *tx)
        .await
        .unwrap();
    (tx, holder)
}

const PAIR_WRITE: &str =
    "%select provider from provider_limits where provider=$1 and account=$2 for update%";

#[tokio::test]
async fn parked_mixed_report_cannot_gain_an_announcement() {
    let pool = testkit::db().await;
    let hub = start(&pool).await;
    let mut peer = connect(&pool, &hub, wire::GO).await;
    peer.catalog(catalog(
        "test-report-first",
        &[(CLAUDE, OWNER), (GO, FIRST)],
    ))
    .await;
    peer.until(
        "Claude startup",
        |m| matches!(m, Down::LimitsSnapshot(s) if s.provider == CLAUDE),
    )
    .await;
    let at = clock(&pool, &mut peer).await;
    legacy_pair(&pool, &hub, &peer, CLAUDE, OWNER, at).await;
    assert_eq!(poll(&pool, &hub, GO, FIRST).await, PollRequest::NoMachine);
    let (lock, holder) = lock_claude(&pool).await;
    let next = at + TimeDelta::seconds(3);
    let completion = send_report(
        &hub,
        &peer,
        pb::LimitsReport {
            observations: vec![
                reading(CLAUDE, OWNER, 437, next),
                reading(GO, FIRST, 714, next),
            ],
            ..Default::default()
        },
    )
    .await;
    let waiter = blocked(&pool, holder, PAIR_WRITE).await;
    peer.announce(FIRST).await;
    peer.until(
        "allowing Go status",
        |m| matches!(m, Down::GoLegacySuppression(s) if s.account == FIRST && !s.suppressed),
    )
    .await;
    peer.pulse(millis(at + TimeDelta::minutes(2))).await;
    assert_eq!(blocked(&pool, holder, PAIR_WRITE).await, waiter);
    lock.rollback().await.unwrap();
    applied(completion).await;

    let after = (
        weekly(&pool, CLAUDE, OWNER).await,
        weekly(&pool, GO, FIRST).await,
    );
    let go_history: Vec<i32> = sqlx::query_scalar(
        "select used_permille from limit_snapshots where provider=$1 and account=$2 order by id",
    )
    .bind(GO)
    .bind(FIRST)
    .fetch_all(&pool)
    .await
    .unwrap();
    eprintln!("after the parked report: Claude/Go={after:?}; Go history={go_history:?}");
    legacy_pair(&pool, &hub, &peer, GO, FIRST, next + TimeDelta::seconds(3)).await;
    peer.fence(&hub, "same Control accepted newly sampled Go")
        .await;
    finish(hub, peer).await;

    assert_eq!(
        after,
        (Some(437), None),
        "parked report acquired Go authority"
    );
    assert!(go_history.is_empty(), "parked report changed Go history");
}

fn credits(count: u32, at: DateTime<Utc>) -> pb::ProviderCredits {
    pb::ProviderCredits {
        provider: CODEX.into(),
        observed_machine_ms: millis(at),
        reset_count: count,
        resets_known: true,
        ..Default::default()
    }
}

async fn projected_credits(pool: &PgPool, hub: &TestHub, account: &str) -> Option<u32> {
    canterlot_hub::limits::credits(
        &mut pool.acquire().await.unwrap(),
        hub.installation.owner_id,
        CODEX,
        account,
    )
    .await
    .unwrap()
    .and_then(|c| c.reset_count)
}

#[tokio::test]
async fn parked_provider_metadata_cannot_follow_a_catalog_relabel() {
    let pool = testkit::db().await;
    let hub = start(&pool).await;
    let mut peer = connect(
        &pool,
        &hub,
        &["exec_v1", "pilot_v1", CAPABILITY_PROVIDER_CREDITS_V1],
    )
    .await;
    peer.catalog(catalog("test-old", &[(CLAUDE, OWNER), (CODEX, FIRST)]))
        .await;
    peer.until(
        "old catalog delivered",
        |m| matches!(m, Down::LimitsSnapshot(s) if s.provider == CODEX && s.account == FIRST),
    )
    .await;
    let at = clock(&pool, &mut peer).await;
    applied(
        send_report(
            &hub,
            &peer,
            pb::LimitsReport {
                observations: vec![reading(CLAUDE, OWNER, 319, at)],
                provider_credits: vec![credits(2, at)],
                ..Default::default()
            },
        )
        .await,
    )
    .await;
    assert_eq!(projected_credits(&pool, &hub, FIRST).await, Some(2));

    let (lock, holder) = lock_claude(&pool).await;
    let next = at + TimeDelta::seconds(3);
    let completion = send_report(
        &hub,
        &peer,
        pb::LimitsReport {
            observations: vec![reading(CLAUDE, OWNER, 613, next)],
            provider_credits: vec![credits(7, next)],
            ..Default::default()
        },
    )
    .await;
    let waiter = blocked(&pool, holder, PAIR_WRITE).await;
    peer.catalog(catalog("test-new", &[(CLAUDE, OWNER), (CODEX, SECOND)]))
        .await;
    peer.until(
        "relabeled catalog delivered",
        |m| matches!(m, Down::LimitsSnapshot(s) if s.provider == CODEX && s.account == SECOND),
    )
    .await;
    let before = projected_credits(&pool, &hub, SECOND).await;
    assert_eq!(blocked(&pool, holder, PAIR_WRITE).await, waiter);
    lock.rollback().await.unwrap();
    applied(completion).await;

    let after = projected_credits(&pool, &hub, SECOND).await;
    assert_eq!(weekly(&pool, CLAUDE, OWNER).await, Some(613));
    eprintln!("Codex projection for the new label before={before:?} after={after:?}");
    applied(
        send_report(
            &hub,
            &peer,
            pb::LimitsReport {
                provider_credits: vec![credits(11, next + TimeDelta::seconds(3))],
                ..Default::default()
            },
        )
        .await,
    )
    .await;
    assert_eq!(projected_credits(&pool, &hub, SECOND).await, Some(11));
    finish(hub, peer).await;
    assert_eq!(
        after, before,
        "parked metadata was reattributed to the new label"
    );
}

fn plan(name: &str, at: DateTime<Utc>) -> pb::ProviderPlan {
    pb::ProviderPlan {
        provider: GO.into(),
        account: FIRST.into(),
        plan: name.into(),
        observed_machine_ms: millis(at),
    }
}

async fn stored_plan(pool: &PgPool) -> String {
    sqlx::query_scalar("select plan from provider_plans where provider=$1 and account=$2")
        .bind(GO)
        .bind(FIRST)
        .fetch_one(pool)
        .await
        .unwrap()
}

#[tokio::test]
async fn named_mode_excludes_legacy_plan_and_windows_but_keeps_independent_pair() {
    let pool = testkit::db().await;
    let hub = start(&pool).await;
    let mut peer = connect(&pool, &hub, wire::PILOT).await;
    peer.catalog(catalog("test-legacy-peer", &[(CLAUDE, OWNER), (GO, FIRST)]))
        .await;
    peer.until(
        "legacy catalog delivered",
        |m| matches!(m, Down::LimitsSnapshot(s) if s.provider == GO && s.account == FIRST),
    )
    .await;
    let at = clock(&pool, &mut peer).await;
    applied(
        send_report(
            &hub,
            &peer,
            pb::LimitsReport {
                observations: vec![reading(GO, FIRST, 281, at), reading(CLAUDE, OWNER, 326, at)],
                plans: vec![plan("Synthetic Legacy", at)],
                ..Default::default()
            },
        )
        .await,
    )
    .await;
    let before = stored_plan(&pool).await;
    assert_eq!(before, "Synthetic Legacy");
    assert_eq!(weekly(&pool, GO, FIRST).await, Some(281));

    // Клиент без согласования подавления ещё может прислать старый замер.
    sqlx::query(
        "insert into quota_pair_lifecycle
         (owner_id,provider,account,mode,origin,converted_at,confirmation_id,polling_machine_id)
         values ($1,$2,$3,'named','fresh',now(),$4,$5)",
    )
    .bind(hub.installation.owner_id)
    .bind(GO)
    .bind(FIRST)
    .bind(Uuid::now_v7())
    .bind(peer.machine)
    .execute(&pool)
    .await
    .unwrap();

    let next = at + TimeDelta::seconds(3);
    applied(
        send_report(
            &hub,
            &peer,
            pb::LimitsReport {
                observations: vec![
                    reading(GO, FIRST, 862, next),
                    reading(CLAUDE, OWNER, 462, next),
                ],
                plans: vec![plan("Synthetic Late", next)],
                ..Default::default()
            },
        )
        .await,
    )
    .await;
    let after = (stored_plan(&pool).await, weekly(&pool, GO, FIRST).await);
    assert_eq!(weekly(&pool, CLAUDE, OWNER).await, Some(462));
    peer.fence(&hub, "same Control after named exclusion").await;
    finish(hub, peer).await;
    assert_eq!(after, (before, Some(281)));
}

#[tokio::test]
async fn final_write_wait_does_not_stall_contradiction_or_heartbeat() {
    let pool = testkit::db().await;
    let hub = start(&pool).await;
    let mut peer = connect(&pool, &hub, wire::GO).await;
    peer.announce(FIRST).await;
    peer.catalog(catalog("test-final-write", &[(CLAUDE, OWNER), (GO, FIRST)]))
        .await;
    peer.until(
        "healthy initial Go",
        |m| matches!(m, Down::LimitsSnapshot(s) if s.provider == GO && s.account == FIRST),
    )
    .await;
    let at = clock(&pool, &mut peer).await;
    legacy_pair(&pool, &hub, &peer, CLAUDE, OWNER, at).await;
    legacy_pair(&pool, &hub, &peer, GO, FIRST, at).await;
    peer.announce(FIRST).await;
    peer.pulse(millis(at + TimeDelta::minutes(2))).await;

    let mut lock = pool.begin().await.unwrap();
    sqlx::query("lock table provider_status in access exclusive mode")
        .execute(&mut *lock)
        .await
        .unwrap();
    let holder = backend(&mut lock).await;
    let completion = send_report(
        &hub,
        &peer,
        pb::LimitsReport {
            observations: vec![reading(CLAUDE, OWNER, 545, at + TimeDelta::seconds(3))],
            ..Default::default()
        },
    )
    .await;
    let waiter = blocked(&pool, holder, "%from provider_status order by provider%").await;
    let held = sqlx::query(
        "select provider from provider_limits where provider=$1 and account=$2 for update nowait",
    )
    .bind(CLAUDE)
    .bind(OWNER)
    .fetch_one(&pool)
    .await
    .expect_err("fixture final writer should already hold the independent pair");
    assert_eq!(
        held.as_database_error().and_then(|e| e.code()).as_deref(),
        Some("55P03")
    );

    peer.announce("contradiction").await;
    let seq = peer
        .send_heartbeat(millis(at + TimeDelta::minutes(2)))
        .await;
    let heartbeat = |m: &Down| matches!(m, Down::HeartbeatAck(a) if a.seq == seq);
    let timely = tokio::time::timeout(
        Duration::from_millis(500),
        peer.receive_until(
            "heartbeat after contradiction while final write waits",
            heartbeat,
        ),
    )
    .await
    .is_ok();
    assert_eq!(
        blocked(&pool, holder, "%from provider_status order by provider%").await,
        waiter
    );
    eprintln!("heartbeat before final write lock release={timely}; writer still blocked");
    lock.rollback().await.unwrap();
    if !timely {
        peer.until("heartbeat after releasing final write", heartbeat)
            .await;
    }
    applied(completion).await;
    assert_eq!(weekly(&pool, CLAUDE, OWNER).await, Some(545));
    assert_eq!(poll(&pool, &hub, GO, FIRST).await, PollRequest::NoMachine);
    peer.fence(&hub, "same Control after final write").await;
    finish(hub, peer).await;
    assert!(
        timely,
        "the final database wait held up unrelated Control progress"
    );
}

#[tokio::test]
async fn disconnected_writer_retires_before_a_fresh_connection_accepts_samples() {
    let pool = testkit::db().await;
    let hub = start(&pool).await;
    let machine = machines::add(&pool, hub.installation.owner_id, "synthetic-reconnect")
        .await
        .unwrap();
    let mut old = Peer::connect(&hub, &machine, wire::PILOT).await;
    old.catalog(catalog("test-before-replacement", &[(CLAUDE, OWNER)]))
        .await;
    old.until(
        "old catalog delivered",
        |m| matches!(m, Down::LimitsSnapshot(s) if s.provider == CLAUDE),
    )
    .await;
    let at = clock(&pool, &mut old).await;
    legacy_pair(&pool, &hub, &old, CLAUDE, OWNER, at).await;
    old.snapshot(CLAUDE, OWNER, 319).await;

    let mut lock = pool.begin().await.unwrap();
    sqlx::query("lock table provider_status in access exclusive mode")
        .execute(&mut *lock)
        .await
        .unwrap();
    let holder = backend(&mut lock).await;
    let completion = send_report(
        &hub,
        &old,
        pb::LimitsReport {
            observations: vec![reading(CLAUDE, OWNER, 694, at + TimeDelta::seconds(3))],
            ..Default::default()
        },
    )
    .await;
    blocked(&pool, holder, "%from provider_status order by provider%").await;
    let outgoing = hub.registry.command_sender(old.machine).unwrap();
    let old_connection = old.connection;
    let journal = old.journal.clone();
    // Новый Hello разрешён после ухода прежнего получателя.
    drop(old);
    within("disconnected Control receiver retired", outgoing.closed()).await;
    let cancelled = within("disconnected report task retired", completion).await;
    assert!(
        cancelled.is_err(),
        "old report completed while the lock was still held: {cancelled:?}"
    );
    let mut replacement = Peer::connect_with_journal(&hub, &machine, wire::PILOT, journal).await;
    assert_ne!(replacement.connection, old_connection);
    assert_eq!(
        hub.registry.connection_id(machine.machine_id),
        Some(replacement.connection)
    );
    lock.rollback().await.unwrap();

    replacement
        .catalog(catalog("test-replacement", &[(CLAUDE, OWNER)]))
        .await;
    replacement.snapshot(CLAUDE, OWNER, 319).await;
    assert_eq!(weekly(&pool, CLAUDE, OWNER).await, Some(319));
    let now = clock(&pool, &mut replacement).await;
    applied(
        send_report(
            &hub,
            &replacement,
            pb::LimitsReport {
                observations: vec![reading(CLAUDE, OWNER, 488, now + TimeDelta::seconds(4))],
                ..Default::default()
            },
        )
        .await,
    )
    .await;
    replacement.snapshot(CLAUDE, OWNER, 488).await;
    finish(hub, replacement).await;
    assert_eq!(weekly(&pool, CLAUDE, OWNER).await, Some(488));
}
