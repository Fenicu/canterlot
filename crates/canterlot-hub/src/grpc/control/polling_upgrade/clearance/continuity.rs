use super::super::super::{command_meta_current, settle_command, take_quota_meta};
use super::*;

async fn refresh(hub: &HubGrpc, old: &mut Link, at: DateTime<Utc>, manual: bool) -> Result {
    let interval = hub.limits.poll_min_interval;
    if manual {
        assert_eq!(
            crunch::request_poll_outcome_for_owner_with_limits(
                &hub.pool,
                &hub.registry,
                &hub.limits,
                OwnerPollTarget {
                    owner_id: OWNER,
                    provider: "opencode",
                    account: "owner",
                    direct_poll_enabled: true,
                },
                interval,
                true,
                at,
            )
            .await?,
            PollRequest::Sent
        );
    } else {
        assert!(
            crunch::request_poll(&hub.pool, &hub.registry, "opencode", "owner", interval, at)
                .await?
        );
    }
    let frame = old.commands.try_recv()?;
    assert!(matches!(&frame.msg, Some(Msg::PollLimits(p))
        if p.account=="owner" && p.provider=="opencode" && p.owner_refresh==manual));
    let meta = take_quota_meta(hub, LEGACY, old.id, &frame);
    assert!(meta.is_some());
    assert!(matches!(
        limits::legacy_queued_delivery_state(&hub.pool, &hub.registry, LEGACY, old.id, &frame)
            .await,
        limits::LegacyQueuedState::Deliver
    ));
    assert!(command_meta_current(hub, LEGACY, old.id, &frame, meta));
    settle_command(hub, LEGACY, old.id, &frame, meta, true, false).await;
    assert!(old.commands.is_empty());
    println!("delivered owner PollLimits manual={manual} at={at}");
    Ok(())
}

async fn generations(pool: &PgPool) -> Result<std::collections::BTreeMap<String, Uuid>> {
    let value: sqlx::types::Json<_> =
        sqlx::query_scalar("select go_legacy_exposure_generations($1,$2)")
            .bind(OWNER)
            .bind(LEGACY)
            .fetch_one(pool)
            .await?;
    Ok(value.0)
}

async fn prepare(hub: &HubGrpc, at: DateTime<Utc>) -> Result<(Link, Link)> {
    let source = open_link(hub, SOURCE, Uuid::now_v7(), Some("main"), true).await?;
    let old = connect(hub, LEGACY, Some("owner"), true).await?;
    report(&hub.pool, source.id, at).await?;
    assert!(verify(hub, observation(hub, SOURCE).await?).await?);
    let req = drain(hub, &source, &mut LegacySuppressionSync::default())
        .await?
        .unwrap();
    assert!(ack(hub, &source, &req).await?);
    Ok((source, old))
}

// В стенде только этот процесс изолирован от обоих именованных профилей.
// Одно исходное наблюдение должно покрывать всю серию на том же канале.
async fn isolated_owner(hub: &HubGrpc, old: &Link) -> Result {
    let check = observation(hub, LEGACY).await?;
    assert!(check.generations.contains_key("owner"));
    assert!(old.lease.is_current());
    let proof = VerifiedRetirement::isolated_for_test(check, old.lease.key, "owner")
        .expect("continuous owner route and complete named pins");
    assert!(retirement::accept(&hub.pool, &hub.registry, proof).await?);
    Ok(())
}

async fn cycles(pool: PgPool, manual: bool) -> Result {
    let (hub, scheduler, at) = upgrade(&pool).await?;
    let (mut source, mut old) = prepare(&hub, at).await?;
    isolated_owner(&hub, &old).await?;
    polls(&hub, &scheduler, &mut source, at, &ACCOUNTS).await?;
    let before = generations(&pool).await?;
    let mut previous = before["owner"];
    for step in 1..=2 {
        let next = at + Duration::minutes(step * 10);
        publish(&hub, &old, &["owner"]).await;
        refresh(&hub, &mut old, next, manual).await?;
        let current = generations(&pool).await?;
        assert_eq!(current[""], before[""]);
        assert_ne!(current["owner"], previous);
        previous = current["owner"];
        let audit: (i64, bool) = sqlx::query_as(
            "select count(*),bool_and(generations=$2 and applied_generation=$3 and frame_delivered)
             from go_legacy_retirement where machine_id=$1",
        )
        .bind(LEGACY)
        .bind(sqlx::types::Json(&before))
        .bind(previous)
        .fetch_one(&pool)
        .await?;
        assert_eq!(audit, (1, true));
        polls(&hub, &scheduler, &mut source, next, &ACCOUNTS).await?;
        inspect(&hub, next).await?;
        assert!(old.commands.is_empty());
    }
    Ok(())
}

#[sqlx::test(migrations = false)]
async fn manual_owner_preserves_both_named_cycles(pool: PgPool) -> Result {
    cycles(pool, true).await
}

#[sqlx::test(migrations = false)]
async fn periodic_owner_preserves_both_named_cycles(pool: PgPool) -> Result {
    cycles(pool, false).await
}

#[sqlx::test(migrations = false)]
async fn pending_history_cannot_absorb_owner_reservation(pool: PgPool) -> Result {
    let (hub, scheduler, at) = upgrade(&pool).await?;
    let (mut source, mut old) = prepare(&hub, at).await?;
    let pending = observation(&hub, LEGACY).await?;
    let before = generations(&pool).await?;
    let mut blocked = db::begin(&pool).await?;
    legacy_drain::lock_owner_in_tx(&mut blocked, OWNER).await?;
    assert!(
        !crunch::request_poll(
            &pool,
            &hub.registry,
            "opencode",
            "owner",
            hub.limits.poll_min_interval,
            at,
        )
        .await?
    );
    assert!(old.commands.is_empty());
    blocked.rollback().await?;
    let mut tx = db::begin(&pool).await?;
    assert!(
        limits::legacy_queued_channel_allowed_in_tx(
            &mut tx,
            &hub.registry,
            &hub.registry.legacy_control_channel(LEGACY).unwrap(),
            "opencode",
            "owner",
            &mut None,
        )
        .await?
    );
    tx.rollback().await?;
    assert_eq!(generations(&pool).await?, before);
    refresh(&hub, &mut old, at, true).await?;
    assert_ne!(generations(&pool).await?, before);
    assert!(!verify(&hub, pending.clone()).await?);
    refresh(&hub, &mut old, at + Duration::minutes(10), false).await?;
    assert!(!verify(&hub, pending).await?);
    polls(&hub, &scheduler, &mut source, at, &["trial"]).await?;
    Ok(())
}

async fn publish(hub: &HubGrpc, link: &Link, accounts: &[&str]) {
    let registry = &hub.registry;
    let scopes: Vec<_> = accounts
        .iter()
        .map(|a| ("opencode".into(), (*a).into()))
        .collect();
    let generation = registry
        .set_report_scope(
            LEGACY,
            link.id,
            registry.begin_report_apply(LEGACY, link.id),
            scopes.clone(),
            session::ReportScopePublication {
                owner_id: OWNER,
                restore_generation: Some(RESTORE),
                native_catalog: None,
                effective_sources: vec![],
            },
        )
        .await
        .unwrap();
    assert!(matches!(
        registry
            .finish_report_scope_update_and_send(LEGACY, link.id, generation, &scopes, vec![])
            .await,
        session::SnapshotFinish::Sent(0)
    ));
}

#[sqlx::test(migrations = false)]
async fn owner_settlement_never_replaces_exact_drain(pool: PgPool) -> Result {
    let (hub, scheduler, at) = upgrade(&pool).await?;
    let (source, mut old) = prepare(&hub, at).await?;
    isolated_owner(&hub, &old).await?;
    let id = source.id;
    drop(source);
    let mut again = open_link(&hub, SOURCE, id, Some("main"), true).await?;
    report(&pool, id, at).await?;
    let request = drain(&hub, &again, &mut LegacySuppressionSync::default())
        .await?
        .unwrap();
    assert!(
        crunch::request_poll(
            &pool,
            &hub.registry,
            "opencode",
            "owner",
            hub.limits.poll_min_interval,
            at,
        )
        .await?
    );
    let frame = old.commands.try_recv()?;
    let meta = take_quota_meta(&hub, LEGACY, old.id, &frame);
    assert!(meta.is_some());
    // В очереди ещё нет результата выдачи. При смене отчёта кадр отменяется.
    polls(&hub, &scheduler, &mut again, at, &["trial"]).await?;
    publish(&hub, &old, &["owner"]).await;
    assert!(!command_meta_current(&hub, LEGACY, old.id, &frame, meta));
    settle_command(&hub, LEGACY, old.id, &frame, meta, false, false).await;
    polls(&hub, &scheduler, &mut again, at, &["secondary"]).await?;
    refresh(&hub, &mut old, at, true).await?;
    assert!(ack(&hub, &again, &request).await?);
    polls(&hub, &scheduler, &mut again, at, &["main"]).await?;
    for account in ["main", "secondary"] {
        let epoch = sqlx::query_scalar(
            "select activation_epoch from quota_pair_lifecycle where owner_id=$1 and account=$2",
        )
        .bind(OWNER)
        .bind(account)
        .fetch_one(&pool)
        .await?;
        assert!(
            !legacy_drain::cutover_matches_in_tx(
                &mut *pool.acquire().await?,
                OWNER,
                account,
                true,
                epoch,
            )
            .await?
        );
    }
    Ok(())
}

#[sqlx::test(migrations = false)]
async fn lost_or_ambiguous_route_cannot_recover_by_name(pool: PgPool) -> Result {
    let (hub, scheduler, at) = upgrade(&pool).await?;
    let (mut source, mut old) = prepare(&hub, at).await?;
    isolated_owner(&hub, &old).await?;
    refresh(&hub, &mut old, at, true).await?;
    publish(&hub, &old, &["owner", "main"]).await;
    polls(&hub, &scheduler, &mut source, at, &["trial"]).await?;
    for accounts in [&["owner", "other"][..], &[], &["other"]] {
        publish(&hub, &old, accounts).await;
        let check = observation(&hub, LEGACY).await?;
        assert!(VerifiedRetirement::isolated_for_test(check, old.lease.key, "owner").is_none());
    }
    publish(&hub, &old, &["owner"]).await;
    let captured = observation(&hub, LEGACY).await?;
    let proof =
        VerifiedRetirement::isolated_for_test(captured.clone(), old.lease.key, "owner").unwrap();
    assert!(
        VerifiedRetirement::isolated_for_test(captured.clone(), old.lease.key, "main").is_none()
    );
    assert!(VerifiedRetirement::isolated_for_test(captured, source.lease.key, "owner").is_none());
    publish(&hub, &old, &[]).await;
    publish(&hub, &old, &["owner"]).await;
    assert!(!retirement::accept(&pool, &hub.registry, proof).await?);
    isolated_owner(&hub, &old).await?;
    hub.registry.dispute_legacy_go_account(&old.lease).await;
    polls(&hub, &scheduler, &mut source, at, &[]).await?;
    let id = old.id;
    drop(old);
    let _replacement = open_link(&hub, LEGACY, id, Some("owner"), true).await?;
    polls(&hub, &scheduler, &mut source, at, &[]).await?;
    Ok(())
}

#[sqlx::test(migrations = false)]
async fn applied_poll_requires_continuous_authority_and_full_history(pool: PgPool) -> Result {
    let (hub, scheduler, at) = upgrade(&pool).await?;
    let (mut source, mut old) = prepare(&hub, at).await?;
    isolated_owner(&hub, &old).await?;
    let before = generations(&pool).await?;
    let mut tx = db::begin(&pool).await?;
    let channel = hub.registry.legacy_control_channel(LEGACY).unwrap();
    let mut token = None;
    assert!(
        limits::legacy_queued_channel_allowed_in_tx(
            &mut tx,
            &hub.registry,
            &channel,
            "opencode",
            "owner",
            &mut token,
        )
        .await?
    );
    assert!(token.is_some());
    tx.rollback().await?;
    assert_eq!(before, generations(&pool).await?);
    refresh(&hub, &mut old, at, false).await?;
    polls(&hub, &scheduler, &mut source, at, &ACCOUNTS).await?;
    let next = at + Duration::minutes(10);
    // Даже для того же адреса новый разрешающий статус открывает новую область.
    let mut sent = LegacySuppressionSync::default();
    let status =
        legacy_suppression_if_changed(&hub, OWNER, &old.lease, Some("owner"), &mut sent).await?;
    assert!(
        matches!(status.and_then(|m| m.msg), Some(Msg::GoLegacySuppression(s)) if !s.suppressed)
    );
    refresh(&hub, &mut old, next, true).await?;
    polls(&hub, &scheduler, &mut source, next, &["trial"]).await?;
    isolated_owner(&hub, &old).await?;
    let mut tx = db::begin(&pool).await?;
    legacy_drain::lock_owner_in_tx(&mut tx, OWNER).await?;
    legacy_drain::record_exposure_in_tx(&mut tx, OWNER, LEGACY, "", true).await?;
    tx.commit().await?;
    refresh(&hub, &mut old, next + Duration::minutes(10), false).await?;
    polls(&hub, &scheduler, &mut source, next, &[]).await?;
    isolated_owner(&hub, &old).await?;
    sqlx::query("delete from go_legacy_admission_closed where owner_id=$1")
        .bind(OWNER)
        .execute(&pool)
        .await?;
    sqlx::query("insert into go_legacy_admission_closed(owner_id) values($1)")
        .bind(OWNER)
        .execute(&pool)
        .await?;
    assert!(verify(&hub, observation(&hub, SOURCE).await?).await?);
    let req = drain(&hub, &source, &mut LegacySuppressionSync::default())
        .await?
        .unwrap();
    assert!(ack(&hub, &source, &req).await?);
    polls(&hub, &scheduler, &mut source, next, &[]).await?;
    Ok(())
}

#[sqlx::test(migrations = false)]
async fn changed_named_binding_or_restored_cursor_does_not_authorize(pool: PgPool) -> Result {
    let (hub, scheduler, at) = upgrade(&pool).await?;
    let (mut source, mut old) = prepare(&hub, at).await?;
    let challenge = observation(&hub, LEGACY).await?;
    let stale =
        VerifiedRetirement::isolated_for_test(challenge.clone(), old.lease.key, "owner").unwrap();
    let proof = VerifiedRetirement::isolated_for_test(challenge, old.lease.key, "owner").unwrap();
    assert!(retirement::accept(&pool, &hub.registry, proof).await?);
    refresh(&hub, &mut old, at, true).await?;
    polls(&hub, &scheduler, &mut source, at, &ACCOUNTS).await?;
    let dir = tempfile::tempdir()?;
    let archive = dir.path().join("controlled.dump");
    let restored = dump_if_enabled(&pool, &archive).await?;
    sqlx::query(
        "update quota_pair_lifecycle set confirmation_id=gen_random_uuid()
                 where owner_id=$1 and account='secondary'",
    )
    .bind(OWNER)
    .execute(&pool)
    .await?;
    let next = at + Duration::minutes(10);
    polls(&hub, &scheduler, &mut source, next, &["trial"]).await?;
    let id = old.id;
    drop((source, old, hub, scheduler));
    let copy = if restored {
        restore(&pool, &archive).await?
    } else {
        pool
    };
    let (hub, scheduler) = hub_and_scheduler(&copy).await?;
    assert!(!retirement::accept(&copy, &hub.registry, stale).await?);
    assert_eq!(scheduler.startup_invalidate(next).await?, 0);
    let mut source = open_link(&hub, SOURCE, Uuid::now_v7(), Some("main"), true).await?;
    let _peer = open_link(&hub, LEGACY, id, Some("owner"), true).await?;
    report(&copy, source.id, next).await?;
    assert!(verify(&hub, observation(&hub, SOURCE).await?).await?);
    let req = drain(&hub, &source, &mut LegacySuppressionSync::default())
        .await?
        .unwrap();
    assert!(ack(&hub, &source, &req).await?);
    polls(
        &hub,
        &scheduler,
        &mut source,
        next + Duration::minutes(10),
        &["trial"],
    )
    .await?;
    Ok(())
}

mod native;
