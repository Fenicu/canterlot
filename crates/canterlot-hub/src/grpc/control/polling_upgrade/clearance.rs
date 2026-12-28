use super::*;
use canterlot_proto::worker::v1::GoLegacyDrain;

use legacy_drain::retirement::{self, RetirementCheck, VerifiedRetirement};

async fn observation(hub: &HubGrpc, machine: Uuid) -> Result<RetirementCheck> {
    let check = retirement::begin(&hub.pool, &hub.registry, hub.installation, machine)
        .await?
        .expect("historical exposure needs a check");
    assert!(check.generations.contains_key(""));
    Ok(check)
}

async fn verify(hub: &HubGrpc, check: RetirementCheck) -> Result<bool> {
    Ok(retirement::accept(
        &hub.pool,
        &hub.registry,
        VerifiedRetirement::for_test(check),
    )
    .await?)
}

async fn hub_and_scheduler(pool: &PgPool) -> Result<(HubGrpc, GoUsageScheduler)> {
    let installation: Installation =
        sqlx::query_as("select installation_id,restore_generation,owner_id from installation")
            .fetch_one(pool)
            .await?;
    let config = GoUsageSchedulerConfig::default();
    let hub = HubGrpc::new(
        pool.clone(),
        session::Registry::new(Default::default()),
        installation,
        Default::default(),
    )
    .with_go_usage_poll(Some(config.clone()));
    let scheduler = GoUsageScheduler::new(
        pool.clone(),
        hub.registry.clone(),
        hub.limits.clone(),
        RESTORE,
        config,
    );
    Ok((hub, scheduler))
}

async fn upgrade(pool: &PgPool) -> Result<(HubGrpc, GoUsageScheduler, DateTime<Utc>)> {
    old_schema().run(pool).await?;
    seed(pool, true).await?;
    db::MIGRATOR.run(pool).await?;
    let (hub, scheduler) = hub_and_scheduler(pool).await?;
    let startup: DateTime<Utc> = sqlx::query_scalar("select clock_timestamp()")
        .fetch_one(pool)
        .await?;
    assert_eq!(scheduler.startup_invalidate(startup).await?, 1);
    // Инвалидация прежней попытки main начинает обычный минимальный интервал.
    Ok((hub, scheduler, startup + Duration::minutes(10)))
}

async fn drain(
    hub: &HubGrpc,
    link: &Link,
    sent: &mut LegacySuppressionSync,
) -> Result<Option<GoLegacyDrain>> {
    let down = legacy_suppression_if_changed(hub, OWNER, &link.lease, Some("main"), sent).await?;
    match down.and_then(|m| m.msg) {
        Some(Msg::GoLegacyDrain(req)) => {
            assert!(valid_go_legacy_drain(&req));
            assert_eq!(req.account, "main");
            assert_eq!(req.connection_id, link.id.to_string());
            Ok(Some(req))
        }
        None => Ok(None),
        other => panic!("unexpected suppression message: {other:?}"),
    }
}

async fn ack(hub: &HubGrpc, link: &Link, request: &GoLegacyDrain) -> Result<bool> {
    Ok(acknowledge_legacy_suppression(hub, OWNER, &link.lease, request).await?)
}

async fn polls(
    hub: &HubGrpc,
    scheduler: &GoUsageScheduler,
    link: &mut Link,
    at: DateTime<Utc>,
    expected: &[&str],
) -> Result {
    let pass = scheduler.run_once(at).await?;
    let mut received = BTreeSet::new();
    while let Ok(message) = link.commands.try_recv() {
        let Some(Msg::GoUsagePoll(poll)) = message.msg else {
            panic!("unexpected Control command: {message:?}");
        };
        assert!(valid_go_usage_poll(&poll));
        assert!(received.insert(poll.account.clone()));
        let index = ACCOUNTS.iter().position(|a| *a == poll.account).unwrap();
        let declaration = &declarations().sources[index];
        assert_eq!(poll.profile_id, declaration.profile_id);
        assert_eq!(poll.binding_revision, declaration.binding_revision);
        assert_eq!(poll.connection_id, link.id.to_string());
        assert_eq!(poll.restore_generation, RESTORE.to_string());
        go_usage::record_transport_reply(
            &hub.pool,
            &hub.registry,
            &hub.limits,
            RESTORE,
            hub.go_usage_poll.as_ref().unwrap(),
            SOURCE,
            link.id,
            at,
            &reply(&poll, at, 25 + index as u32 * 10),
        )
        .await?;
    }
    assert_eq!(
        received.iter().map(String::as_str).collect::<Vec<_>>(),
        expected,
        "named scheduler must use retirement evidence and an independent fresh exact ACK",
    );
    assert_eq!(pass.dispatched, expected.len());
    assert_eq!(scheduler.run_once(at).await?.dispatched, 0);
    assert!(link.commands.is_empty());
    Ok(())
}

#[sqlx::test(migrations = false)]
async fn verified_retirement_requires_post_proof_ack_only_for_live_route(pool: PgPool) -> Result {
    let (hub, scheduler, at) = upgrade(&pool).await?;
    let mut source = open_link(&hub, SOURCE, Uuid::now_v7(), Some("main"), true).await?;
    let mut old = connect(&hub, LEGACY, Some("owner"), true).await?;
    report(&pool, source.id, at).await?;
    let mut sent = LegacySuppressionSync::default();
    let prior = drain(&hub, &source, &mut sent).await?.unwrap();
    assert!(ack(&hub, &source, &prior).await?);
    polls(&hub, &scheduler, &mut source, at, &["trial"]).await?;

    assert!(verify(&hub, observation(&hub, SOURCE).await?).await?);
    let later = at + Duration::minutes(10);
    polls(&hub, &scheduler, &mut source, later, &["trial"]).await?;
    assert!(verify(&hub, observation(&hub, LEGACY).await?).await?);

    // На secondary нет текущего прежнего адреса. На main был ACK до проверки.
    polls(&hub, &scheduler, &mut source, later, &["secondary"]).await?;
    let fresh = drain(&hub, &source, &mut sent)
        .await?
        .expect("post-proof drain");
    assert_ne!(fresh.request_id, prior.request_id);
    assert!(!ack(&hub, &source, &prior).await?);
    assert!(ack(&hub, &source, &fresh).await?);
    polls(&hub, &scheduler, &mut source, later, &["main"]).await?;
    let shown = limits::shown_with_readings(
        &mut *pool.acquire().await?,
        OWNER,
        Some("opencode"),
        None,
        later,
        &hub.limits,
    )
    .await?;
    for (account, used) in [("main", 25), ("secondary", 35)] {
        let s = shown
            .iter()
            .find(|r| r.account == account)
            .unwrap()
            .subscription
            .as_ref()
            .unwrap();
        assert_eq!(
            [&s.five_hour, &s.weekly, &s.monthly].map(|w| w.as_ref().unwrap().remaining_percent),
            [100 - used, 99 - used, 98 - used],
        );
    }
    for account in ["owner", "main", "secondary"] {
        assert_eq!(
            crunch::request_poll_outcome_for_owner_with_limits(
                &pool,
                &hub.registry,
                &hub.limits,
                OwnerPollTarget {
                    owner_id: OWNER,
                    provider: "opencode",
                    account,
                    direct_poll_enabled: true,
                },
                hub.limits.poll_min_interval,
                true,
                later,
            )
            .await?,
            PollRequest::Sent,
        );
    }
    assert!(matches!(
        old.commands.try_recv()?.msg,
        Some(Msg::PollLimits(poll)) if poll.account == "owner"
    ));
    assert!(old.commands.is_empty());
    assert_eq!(scheduler.run_once(later).await?.dispatched, 0);
    assert!(source.commands.is_empty());
    let reused_id = source.id;
    drop(source);
    let mut again = open_link(&hub, SOURCE, reused_id, Some("main"), true).await?;
    report(&pool, again.id, later).await?;
    assert!(!ack(&hub, &again, &fresh).await?);
    let next = later + Duration::minutes(10);
    // Резерв запроса owner изменил прежнюю область второй машины.
    polls(&hub, &scheduler, &mut again, next, &["trial"]).await?;
    assert!(verify(&hub, observation(&hub, LEGACY).await?).await?);
    polls(&hub, &scheduler, &mut again, next, &["secondary"]).await?;
    let request = drain(&hub, &again, &mut LegacySuppressionSync::default())
        .await?
        .expect("replacement incarnation needs a new exact drain");
    assert_ne!(request.request_id, fresh.request_id);
    assert!(ack(&hub, &again, &request).await?);
    polls(&hub, &scheduler, &mut again, next, &["main"]).await?;
    Ok(())
}

#[sqlx::test(migrations = false)]
async fn restore_with_accepted_retirement_requires_fresh_observation(pool: PgPool) -> Result {
    let (hub, scheduler, at) = upgrade(&pool).await?;
    let mut source = open_link(&hub, SOURCE, Uuid::now_v7(), Some("main"), true).await?;
    let old = connect(&hub, LEGACY, Some("owner"), true).await?;
    report(&pool, source.id, at).await?;
    let source_scope = observation(&hub, SOURCE).await?;
    assert!(verify(&hub, source_scope.clone()).await?);
    assert!(verify(&hub, observation(&hub, LEGACY).await?).await?);
    let request = drain(&hub, &source, &mut LegacySuppressionSync::default())
        .await?
        .unwrap();
    assert!(ack(&hub, &source, &request).await?);
    polls(&hub, &scheduler, &mut source, at, &ACCOUNTS).await?;

    let pending = observation(&hub, LEGACY).await?;
    let dir = tempfile::tempdir()?;
    let archive = dir.path().join("cleared.dump");
    let restored = dump_if_enabled(&pool, &archive).await?;
    let id = source.id;
    drop((hub, scheduler, old, source));
    let copy = if restored {
        restore(&pool, &archive).await?
    } else {
        pool
    };
    let (hub, scheduler) = hub_and_scheduler(&copy).await?;
    assert_eq!(hub.installation, pending.installation);
    assert!(!verify(&hub, pending).await?);
    assert!(!verify(&hub, source_scope).await?);
    let at = at + Duration::minutes(10);
    assert_eq!(scheduler.startup_invalidate(at).await?, 0);
    // На восстановленном хабе даже повтор UUID и новый обычный ACK недостаточны.
    let mut source = open_link(&hub, SOURCE, id, Some("main"), true).await?;
    report(&copy, source.id, at).await?;
    let mut sent = LegacySuppressionSync::default();
    let ordinary = drain(&hub, &source, &mut sent).await?.unwrap();
    assert!(!ack(&hub, &source, &request).await?);
    assert!(ack(&hub, &source, &ordinary).await?);
    polls(&hub, &scheduler, &mut source, at, &["trial"]).await?;

    assert!(verify(&hub, observation(&hub, SOURCE).await?).await?);
    assert!(verify(&hub, observation(&hub, LEGACY).await?).await?);
    let fresh = drain(&hub, &source, &mut sent).await?.unwrap();
    assert!(!ack(&hub, &source, &ordinary).await?);
    assert!(ack(&hub, &source, &fresh).await?);
    polls(&hub, &scheduler, &mut source, at, &["main", "secondary"]).await?;
    Ok(())
}

#[sqlx::test(migrations = false)]
async fn retirement_rejects_partial_foreign_replaced_and_reexposed_scope(pool: PgPool) -> Result {
    let (hub, scheduler, at) = upgrade(&pool).await?;
    let mut source = open_link(&hub, SOURCE, Uuid::now_v7(), Some("main"), true).await?;
    let old = connect(&hub, LEGACY, Some("owner"), true).await?;
    report(&pool, source.id, at).await?;
    let superseded = observation(&hub, SOURCE).await?;
    let check = observation(&hub, SOURCE).await?;
    assert!(!verify(&hub, superseded).await?);
    for account in ["", "main"] {
        let mut partial = check.clone();
        assert!(partial.generations.remove(account).is_some());
        assert!(!verify(&hub, partial).await?);
    }
    let mut foreign = check.clone();
    foreign.machine = LEGACY;
    assert!(!verify(&hub, foreign).await?);
    let mut foreign = check.clone();
    foreign.installation.owner_id = Uuid::now_v7();
    assert!(!verify(&hub, foreign).await?);
    let mut foreign = check.clone();
    foreign.installation.restore_generation = Uuid::now_v7();
    assert!(!verify(&hub, foreign).await?);

    // Новое известное воздействие меняет полный снимок, даже если его адрес иной.
    let mut tx = db::begin(&pool).await?;
    sqlx::query("select id from machines where id=$1 for no key update")
        .bind(SOURCE)
        .fetch_one(&mut *tx)
        .await?;
    assert!(!legacy_drain::admit_unsuppressible_in_tx(&mut tx, OWNER, SOURCE).await?);
    go_usage::lock_poll_pair_in_tx(&mut tx, OWNER, "alternate").await?;
    legacy_drain::record_exposure_in_tx(&mut tx, OWNER, SOURCE, "alternate", false).await?;
    tx.commit().await?;
    assert!(!verify(&hub, check).await?);

    let checked = observation(&hub, SOURCE).await?;
    assert_eq!(checked.generations.len(), 3);
    assert!(verify(&hub, checked).await?);
    let stale = observation(&hub, LEGACY).await?;
    assert!(verify(&hub, stale.clone()).await?);
    assert!(!verify(&hub, stale.clone()).await?);
    let request = drain(&hub, &source, &mut LegacySuppressionSync::default())
        .await?
        .unwrap();
    assert!(ack(&hub, &source, &request).await?);
    polls(&hub, &scheduler, &mut source, at, &ACCOUNTS).await?;

    drop(old);
    // Обычному адресу разрешён новый старый опрос. Старый снимок уже неполон.
    let _old = connect(&hub, LEGACY, Some("owner"), true).await?;
    let later = at + Duration::minutes(10);
    polls(&hub, &scheduler, &mut source, later, &["trial"]).await?;
    assert!(!verify(&hub, stale).await?);
    assert!(verify(&hub, observation(&hub, LEGACY).await?).await?);
    polls(&hub, &scheduler, &mut source, later, &["main", "secondary"]).await?;

    let preserved: Vec<(bool, bool, i64)> = sqlx::query_as(
        "select historical,untracked,count(*) from go_legacy_drain
          where owner_id=$1 group by historical,untracked order by historical,untracked",
    )
    .bind(OWNER)
    .fetch_all(&pool)
    .await?;
    assert_eq!(preserved, [(false, false, 1), (true, true, 4)]);
    Ok(())
}

mod continuity;
