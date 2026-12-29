//! Перезапускаем только хаб. У воркеров прежние Hello, профили и отметки.
//! У второго воркера нет каталога OpenCode, но его история обязательна.
use super::*;

async fn peer(hub: &HubGrpc, id: Uuid) -> Result<Link> {
    let link = open_link(hub, LEGACY, id, None, true).await?;
    hub.registry.set_legacy_go_account(&link.lease, "").await;
    Ok(link)
}

// Восстанавливаем объявление без обычного каталога. Прежнее чтение
// другого адреса требуется учесть до публикации доступного маршрута.
async fn restart_peer(hub: &HubGrpc, id: Uuid, account: &str) -> Result<Link> {
    if account.is_empty() {
        return peer(hub, id).await;
    }
    let link = open_link(hub, LEGACY, id, None, true).await?;
    crate::go_usage::legacy_drain::shutdown::record_interruption(
        &hub.pool,
        OWNER,
        &link.lease,
        "archive",
    )
    .await?;
    hub.registry
        .announce_legacy_go(&link.lease, account, Some("archive"))
        .await;
    Ok(link)
}

pub(super) async fn retire(
    hub: &HubGrpc,
    owner: &TestClient,
    link: &Link,
    account: &str,
    marker: Uuid,
) -> Result<(Value, GoLegacyDrain)> {
    let machine = link.lease.machine_id;
    replay(owner, &decision(owner, machine, "begin").await).await;
    let pending = drain_machine(hub, link, account, marker).await?;
    assert!(pending.inspected_fence.is_empty());
    let confirmation = decision(owner, machine, "confirm_extinction").await;
    replay(owner, &confirmation).await;
    let request = drain_machine(hub, link, account, marker).await?;
    assert_eq!(request.inspected_fence, marker.to_string());
    assert_eq!(status(owner, machine).await, "confirmed");
    Ok((confirmation, request))
}

async fn now(pool: &PgPool) -> Result<DateTime<Utc>> {
    Ok(sqlx::query_scalar("select clock_timestamp()")
        .fetch_one(pool)
        .await?)
}

async fn audit(pool: &PgPool) -> Result<Value> {
    Ok(sqlx::query_scalar(
        "select jsonb_agg(to_jsonb(r) order by sequence) from go_legacy_retirement r",
    )
    .fetch_one(pool)
    .await?)
}

#[sqlx::test(migrations = false)]
async fn ordinary_restart_resumes_both_named_polls_only_after_both_fresh_acks(
    pool: PgPool,
) -> Result {
    restart_with_peer(pool, "").await
}

#[sqlx::test(migrations = false)]
async fn inspected_interruption_survives_hub_restart_only_with_both_fresh_acks(
    pool: PgPool,
) -> Result {
    restart_with_peer(pool, "owner").await
}

async fn restart_with_peer(pool: PgPool, account: &str) -> Result {
    old_schema().run(&pool).await?;
    seed(&pool, false).await?;
    db::MIGRATOR.run(&pool).await?;
    let release = ReleaseGates::tests_with_native_and_direct_poll();
    let (hub, scheduler, owner, dir) = setup_with_release(&pool, release).await;
    let hub = hub.with_test_go_native_execution(true);
    assert_eq!(
        scheduler
            .startup_invalidate(now(&pool).await? - Duration::minutes(10))
            .await?,
        1
    );
    let [source_id, peer_id, marker, other] = std::array::from_fn(|_| Uuid::now_v7());
    let pins = PAIRS.map(|_| (Uuid::now_v7(), Uuid::now_v7()));
    let mut link = source_connection(&hub, true, source_id, pins, true).await?;
    let idle = restart_peer(&hub, peer_id, account).await?;
    scan(&hub, &scheduler, &mut link, &ACCOUNTS).await?;
    for label in PAIRS {
        register_http(&owner, label).await;
    }
    let (_, old_source) = retire(&hub, &owner, &link, "other", marker).await?;
    let (consumed, old_peer) = if account.is_empty() {
        let retired = retire(&hub, &owner, &idle, account, other).await?;
        age_round(&pool).await?;
        retired
    } else {
        age_round(&pool).await?;
        assert_eq!(status(&owner, LEGACY).await, "interrupted");
        replay(&owner, &decision(&owner, LEGACY, "begin").await).await;
        let pending = drain_machine(&hub, &idle, account, other).await?;
        assert!(pending.inspected_fence.is_empty());
        assert_eq!(status(&owner, LEGACY).await, "check_interrupted");
        scan(&hub, &scheduler, &mut link, &[]).await?;
        let confirm = decision(&owner, LEGACY, "confirm_extinction").await;
        replay(&owner, &confirm).await;
        scan(&hub, &scheduler, &mut link, &[]).await?;
        let inspected = drain_machine(&hub, &idle, account, other).await?;
        assert_eq!(inspected.inspected_fence, other.to_string());
        assert_eq!(status(&owner, LEGACY).await, "confirmed");
        (confirm, inspected)
    };
    scan(&hub, &scheduler, &mut link, &PAIRS).await?;
    let ready = inventory(&owner).await;
    let pairs = ready["native_pairs"].as_array().unwrap();
    assert_eq!(pairs.len(), 2);
    for pair in pairs {
        let response = owner
            .send(
                Method::PUT,
                "/api/v1/go-accounts/native-pair",
                Some(&Uuid::now_v7().to_string()),
                Some(json!({"action":"confirm","revision":pair["live_revision"]})),
            )
            .await;
        assert_eq!(response.status.as_u16(), 204);
    }
    paid(&pool, &hub, &link, false).await?;
    age_round(&pool).await?;
    scan(&hub, &scheduler, &mut link, &PAIRS).await?;
    paid(&pool, &hub, &link, true).await?;
    let before = audit(&pool).await?;
    assert_eq!(before.as_array().unwrap().len(), 2);
    let previous = hub.registry.legacy_retirement_instance();
    let old_key = idle.lease.key;
    drop((hub, scheduler, owner, link, idle, dir));

    let (hub, scheduler, owner, _dir) = setup_with_release(&pool, release).await;
    let hub = hub.with_test_go_native_execution(true);
    assert_ne!(previous, hub.registry.legacy_retirement_instance());
    assert_eq!(scheduler.startup_invalidate(now(&pool).await?).await?, 0);
    let mut link = source_connection(&hub, true, source_id, pins, false).await?;
    assert_eq!(status(&owner, LEGACY).await, "offline");
    assert_eq!(status(&owner, SOURCE).await, "awaiting_ack");
    assert!(!acknowledge_shutdown(&hub, &link, &old_source, marker).await?);
    paid(&pool, &hub, &link, false).await?;
    age_round(&pool).await?;
    scan(&hub, &scheduler, &mut link, &[]).await?;
    let current = drain_machine(&hub, &link, "other", marker).await?;
    assert_eq!(current.inspected_fence, marker.to_string());
    scan(&hub, &scheduler, &mut link, &[]).await?;
    let idle = restart_peer(&hub, peer_id, account).await?;
    assert_ne!(idle.lease.key, old_key);
    assert_eq!(status(&owner, SOURCE).await, "confirmed");
    assert_eq!(status(&owner, LEGACY).await, "awaiting_ack");
    assert!(!acknowledge_shutdown(&hub, &idle, &old_peer, other).await?);
    assert_eq!(put(&owner, &consumed).await, 409);
    scan(&hub, &scheduler, &mut link, &[]).await?;
    let mut sent = LegacySuppressionSync::default();
    let message = legacy_suppression_if_changed(&hub, OWNER, &idle.lease, Some(account), &mut sent)
        .await?
        .unwrap();
    let Some(Msg::GoLegacyDrain(late)) = message.msg else {
        panic!("expected shutdown")
    };
    assert_eq!(late.inspected_fence, other.to_string());
    drop(idle);
    let idle = restart_peer(&hub, peer_id, account).await?;
    assert!(!acknowledge_shutdown(&hub, &idle, &late, other).await?);
    let fresh = drain_machine(&hub, &idle, account, other).await?;
    assert_ne!(old_peer.request_id, fresh.request_id);
    assert_eq!(fresh.inspected_fence, other.to_string());
    assert!(!acknowledge_shutdown(&hub, &idle, &fresh, other).await?);
    println!("unchanged suppression acknowledged on both replacement streams");
    polls(&hub, &scheduler, &mut link, now(&pool).await?, &PAIRS).await?;
    for machine in [SOURCE, LEGACY] {
        assert_eq!(status(&owner, machine).await, "confirmed");
    }
    for account in PAIRS {
        assert!(
            go_usage::has_current_named_provenance_in_tx(
                &mut *pool.acquire().await?,
                OWNER,
                account,
                12
            )
            .await?
        );
    }
    assert_eq!(audit(&pool).await?, before);
    choices(&inventory(&owner).await, true);
    paid(&pool, &hub, &link, true).await?;
    drop(idle);
    paid(&pool, &hub, &link, false).await?;
    let idle = restart_peer(&hub, peer_id, account).await?;
    assert_eq!(status(&owner, LEGACY).await, "awaiting_ack");
    paid(&pool, &hub, &link, false).await?;
    drain_machine(&hub, &idle, account, other).await?;
    paid(&pool, &hub, &link, true).await?;
    if !account.is_empty() {
        // После смены отметки старое решение не возвращается даже с
        // прежним файлом. Новая квитанция не заменяет проверку владельцем.
        drop(idle);
        let idle = restart_peer(&hub, peer_id, account).await?;
        let changed = drain_machine(&hub, &idle, account, Uuid::now_v7()).await?;
        assert_eq!(changed.inspected_fence, other.to_string());
        assert_eq!(status(&owner, LEGACY).await, "interrupted");
        assert_eq!(put(&owner, &consumed).await, 409);
        paid(&pool, &hub, &link, false).await?;
        age_round(&pool).await?;
        scan(&hub, &scheduler, &mut link, &[]).await?;
        let missing = drain_machine(&hub, &idle, account, other).await?;
        assert!(missing.inspected_fence.is_empty());
        assert_eq!(status(&owner, LEGACY).await, "interrupted");
        scan(&hub, &scheduler, &mut link, &[]).await?;
        assert_eq!(audit(&pool).await?, before);
    }
    Ok(())
}

#[sqlx::test(migrations = false)]
async fn restored_shutdown_and_postmaster_change_require_inspection(pool: PgPool) -> Result {
    let (hub, owner, dir) = owner_upgrade(&pool).await?;
    let id = Uuid::now_v7();
    let marker = Uuid::now_v7();
    let idle = peer(&hub, id).await?;
    let (consumed, _) = retire(&hub, &owner, &idle, "", marker).await?;
    let archive = dir.path().join("shutdown.dump");
    drop((hub, owner, idle));
    let mut databases = Vec::new();
    if dump_if_enabled(&pool, &archive).await? {
        databases.push(restore(&pool, &archive).await?);
    }
    // Не перезапускаем общий тестовый сервер. Моделируем запись до его старта.
    sqlx::query(
        "update go_legacy_retirement set postmaster_start=postmaster_start-interval '1 second'",
    )
    .execute(&pool)
    .await?;
    databases.push(pool);
    for database in databases {
        let (hub, _, owner, _dir) = setup_with_release(&database, ReleaseGates::RELEASE).await;
        let idle = peer(&hub, id).await?;
        drain_machine(&hub, &idle, "", marker).await?;
        assert_eq!(status(&owner, LEGACY).await, "recheck");
        assert_eq!(put(&owner, &consumed).await, 409);
        retire(&hub, &owner, &idle, "", marker).await?;
    }
    Ok(())
}

#[sqlx::test(migrations = false)]
async fn restart_never_falls_back_past_pending_or_synthetic_check(pool: PgPool) -> Result {
    let (hub, owner, dir) = owner_upgrade(&pool).await?;
    let id = Uuid::now_v7();
    let marker = Uuid::now_v7();
    let idle = peer(&hub, id).await?;
    retire(&hub, &owner, &idle, "", marker).await?;
    // Тот же журнал и запрет, но проверка другого адреса осталась незаконченной.
    drop(idle);
    let changed = open_link(&hub, LEGACY, id, Some("owner"), true).await?;
    assert_eq!(status(&owner, LEGACY).await, "recheck");
    replay(&owner, &decision(&owner, LEGACY, "begin").await).await;
    drain_machine(&hub, &changed, "owner", marker).await?;
    let pending = decision(&owner, LEGACY, "confirm_extinction").await;
    drop((hub, owner, dir, changed));
    let (hub, _, owner, dir) = setup_with_release(&pool, ReleaseGates::RELEASE).await;
    let idle = peer(&hub, id).await?;
    let stale = drain_machine(&hub, &idle, "", marker).await?;
    assert!(stale.inspected_fence.is_empty());
    assert_eq!(status(&owner, LEGACY).await, "recheck");
    assert_eq!(put(&owner, &pending).await, 409);
    retire(&hub, &owner, &idle, "", marker).await?;
    assert!(verify(&hub, observation(&hub, LEGACY).await?).await?);
    drop((hub, owner, dir, idle));
    let (hub, _, owner, _dir) = setup_with_release(&pool, ReleaseGates::RELEASE).await;
    let idle = peer(&hub, id).await?;
    let stale = drain_machine(&hub, &idle, "", marker).await?;
    assert!(stale.inspected_fence.is_empty());
    assert_eq!(status(&owner, LEGACY).await, "recheck");
    Ok(())
}

#[sqlx::test(migrations = false)]
async fn changed_evidence_or_lost_marker_cannot_be_repaired_by_ack(pool: PgPool) -> Result {
    let (mut hub, mut owner, mut dir) = owner_upgrade(&pool).await?;
    let id = Uuid::now_v7();
    let marker = Uuid::now_v7();
    let mut idle = peer(&hub, id).await?;
    for change in [
        "update go_legacy_drain set exposure_generation=gen_random_uuid() where account='owner'",
        "update machines set cj_journal_id=gen_random_uuid() where name='machine-b'",
        "update go_legacy_admission_closed set fence=gen_random_uuid()",
        "update go_legacy_shutdown set shutdown_id=gen_random_uuid()",
        "update go_legacy_shutdown set worker_fence=null",
        "update go_legacy_shutdown set obligations=obligations-'owner'",
        "update go_legacy_retirement set restore_generation=gen_random_uuid()
         where sequence=(select max(sequence) from go_legacy_retirement)",
        "update go_legacy_retirement set installation_id=gen_random_uuid()
         where sequence=(select max(sequence) from go_legacy_retirement)",
    ] {
        retire(&hub, &owner, &idle, "", marker).await?;
        drop((hub, owner, idle, dir));
        assert_eq!(sqlx::query(change).execute(&pool).await?.rows_affected(), 1);
        (hub, _, owner, dir) = setup_with_release(&pool, ReleaseGates::RELEASE).await;
        idle = peer(&hub, id).await?;
        drain_machine(&hub, &idle, "", marker).await?;
        assert_eq!(status(&owner, LEGACY).await, "recheck", "{change}");
        drop(idle);
        idle = peer(&hub, id).await?;
        drain_machine(&hub, &idle, "", marker).await?;
        assert_eq!(status(&owner, LEGACY).await, "recheck", "{change}");
    }
    retire(&hub, &owner, &idle, "", marker).await?;
    drop((hub, owner, idle, dir));
    let (hub, _, owner, _dir) = setup_with_release(&pool, ReleaseGates::RELEASE).await;
    let idle = peer(&hub, id).await?;
    drain_machine(&hub, &idle, "", Uuid::now_v7()).await?;
    assert_eq!(status(&owner, LEGACY).await, "recheck");
    drop(idle);
    let idle = peer(&hub, id).await?;
    let stale = drain_machine(&hub, &idle, "", marker).await?;
    assert!(stale.inspected_fence.is_empty());
    assert_eq!(status(&owner, LEGACY).await, "recheck");
    Ok(())
}
