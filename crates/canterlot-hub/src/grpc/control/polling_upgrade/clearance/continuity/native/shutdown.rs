//! Обе подписки регистрируются со стороны владельца, без тестового проверяющего.
use super::*;

mod delivery;
mod recovery;
mod restart;

async fn denied_before_approval(pool: &PgPool, owner: &TestClient) -> Result {
    for (label, harness) in [("main", "opencode"), ("secondary", "pi")] {
        let response = owner
            .send(
                Method::POST,
                "/api/v1/conversations/go-native",
                Some(&Uuid::now_v7().to_string()),
                Some(json!({
                    "machine_id":SOURCE,"label":label,"revision":"Z".repeat(43),
                    "harness":harness,"model":MODEL,"effort":"low",
                    "workdir":"/tmp/synthetic","permission_mode":"bypass"
                })),
            )
            .await;
        assert_eq!(response.status.as_u16(), 409);
        assert_eq!(
            response.json::<Value>()["error"]["code"],
            "go_accounts_conflict"
        );
    }
    let untouched: bool = sqlx::query_scalar(
        "select not exists(select from go_native_owner_approvals)
        and not exists(select from go_native_reservations)
        and not exists(select from quota_turn_assignments)
        and not exists(select from conversations)",
    )
    .fetch_one(pool)
    .await?;
    assert!(untouched);
    Ok(())
}

#[sqlx::test(migrations = false)]
async fn release_without_profiles_keeps_named_and_legacy_accounts_out_of_native_setup(
    pool: PgPool,
) -> Result {
    db::MIGRATOR.run(&pool).await?;
    seed(&pool, true).await?;
    let (_hub, _, owner, _dir) = setup_with_release(&pool, ReleaseGates::default()).await;
    let view = inventory(&owner).await;
    assert_eq!(view["native_pairs"], json!([]));
    assert_eq!(view["native_choices"], json!([]));
    denied_before_approval(&pool, &owner).await
}

async fn register_http(owner: &TestClient, account: &str) {
    let response = owner
        .send(
            Method::POST,
            "/api/v1/go-accounts/conversion/preview",
            None,
            Some(json!({"kind":"fresh","account":account,"polling_machine_id":SOURCE})),
        )
        .await;
    assert_eq!(response.status.as_u16(), 200);
    let view = response.json::<Value>();
    assert_eq!(view["blockers"], json!([]));
    assert_eq!(view["expected"]["snapshot_attempt"], 9);
    let response = owner.send(Method::POST, "/api/v1/go-accounts/conversion/confirm",
        Some(&Uuid::now_v7().to_string()), Some(json!({"kind":"fresh","account":account,
        "preview_id":view["preview_id"],"confirmation_id":view["confirmation_id"],"expected":view["expected"]}))).await;
    assert_eq!(response.status.as_u16(), 200, "register {account}");
}

#[sqlx::test(migrations = false)]
async fn owner_can_retire_legacy_polling_after_two_trial_upgrade(pool: PgPool) -> Result {
    owner_upgrade_and_input(pool, false).await
}

#[sqlx::test(migrations = false)]
async fn both_readers_and_inputs_recover_after_occupied_restart(pool: PgPool) -> Result {
    owner_upgrade_and_input(pool, true).await
}

async fn owner_upgrade_and_input(pool: PgPool, restart: bool) -> Result {
    old_schema().run(&pool).await?;
    seed(&pool, false).await?;
    let runner = if restart {
        Some(add_runner(&pool, "jobs").await?)
    } else {
        None
    };
    db::MIGRATOR.run(&pool).await?;
    let (hub, scheduler, owner, _dir) = setup_with_release(&pool, ReleaseGates::RELEASE).await;
    let at: DateTime<Utc> = sqlx::query_scalar("select clock_timestamp()")
        .fetch_one(&pool)
        .await?;
    assert_eq!(
        scheduler
            .startup_invalidate(at - Duration::minutes(10))
            .await?,
        1
    );
    let mut link = source(&hub, true).await?;
    let mut old = connect(&hub, LEGACY, Some("owner"), true).await?;
    scan(&hub, &scheduler, &mut link, &ACCOUNTS).await?;
    // Имена профилей совпадают с источниками. Даже после пробного опроса
    // и согласования протокола ни одного решения владельца ещё нет.
    let trial = inventory(&owner).await;
    assert_eq!(trial["native_start_available"], true);
    choices(&trial, false);
    assert_eq!(trial["native_pairs"].as_array().unwrap().len(), 2);
    assert!(
        trial["native_pairs"]
            .as_array()
            .unwrap()
            .iter()
            .all(|pair| pair["approved"] == false && pair["live_revision"].is_null())
    );
    denied_before_approval(&pool, &owner).await?;
    for label in PAIRS {
        register_http(&owner, label).await;
    }
    scan(&hub, &scheduler, &mut link, &[]).await?;
    polls(
        &hub,
        &scheduler,
        &mut link,
        at + Duration::minutes(10),
        &["trial"],
    )
    .await?;
    assert!(old.commands.is_empty());
    let view = inventory(&owner).await;
    choices(&view, false);
    assert!(
        view["native_pairs"]
            .as_array()
            .unwrap()
            .iter()
            .all(|pair| pair["live_revision"].is_null())
    );
    println!("both registrations succeeded, only trial continued beyond the poll floor");
    let machines = view["legacy_polling"]["machines"]
        .as_array()
        .expect("owner needs a supported retirement path for both historical machines");
    assert_eq!(machines.len(), 2 + usize::from(runner.is_some()));
    let unchanged: bool = sqlx::query_scalar(
        "select not exists(select from go_legacy_shutdown)
        and not exists(select from go_legacy_retirement)",
    )
    .fetch_one(&pool)
    .await?;
    assert!(unchanged);
    assert_eq!(go_usage::configured_floor(&hub.limits).as_secs(), 300);
    age_round(&pool).await?;
    let begin = decision(&owner, SOURCE, "begin").await;
    assert_eq!(
        put(&owner.clone().without_header("Cookie"), &begin).await,
        401
    );
    let mut foreign = begin.clone();
    foreign["machine_id"] = json!(LEGACY);
    assert_eq!(put(&owner, &foreign).await, 409);
    replay(&owner, &begin).await;
    let journal = sqlx::query_scalar("select cj_journal_id from machines where id=$1")
        .bind(SOURCE)
        .fetch_one(&pool)
        .await?;
    let denied = hub
        .admit_control(SOURCE, Uuid::now_v7(), journal, vec![1u8; 32], false, false)
        .await?
        .err()
        .expect("an older worker with per-account suppression was admitted");
    assert_eq!(denied.reason, pb::RejectReason::ProtocolIncompatible as i32);
    let marker = Uuid::now_v7();
    drain_machine(&hub, &link, "other", marker).await?;
    let confirm = decision(&owner, SOURCE, "confirm_extinction").await;
    replay(&owner, &confirm).await;
    drain_machine(&hub, &link, "other", marker).await?;
    scan(&hub, &scheduler, &mut link, &[]).await?;

    assert!(
        crunch::request_poll(
            &pool,
            &hub.registry,
            "opencode",
            "owner",
            hub.limits.poll_min_interval,
            at
        )
        .await?
    );
    let frame = old.commands.try_recv()?;
    let meta = take_quota_meta(&hub, LEGACY, old.id, &frame);
    assert!(meta.is_some());
    replay(&owner, &decision(&owner, LEGACY, "begin").await).await;
    assert!(matches!(
        limits::legacy_queued_delivery_state(&pool, &hub.registry, LEGACY, old.id, &frame).await,
        limits::LegacyQueuedState::Drop
    ));
    settle_command(&hub, LEGACY, old.id, &frame, meta, false, false).await;
    assert!(
        !crunch::request_poll(
            &pool,
            &hub.registry,
            "opencode",
            "owner",
            hub.limits.poll_min_interval,
            at + Duration::minutes(10)
        )
        .await?
    );
    let old_marker = Uuid::now_v7();
    drain_machine(&hub, &old, "owner", old_marker).await?;
    let confirm = decision(&owner, LEGACY, "confirm_extinction").await;
    replay(&owner, &confirm).await;
    scan(&hub, &scheduler, &mut link, &[]).await?;
    let first = drain_machine(&hub, &old, "owner", old_marker).await?;
    let id = old.id;
    drop(old);
    let old = open_link(&hub, LEGACY, id, Some("owner"), true).await?;
    assert!(!acknowledge_shutdown(&hub, &old, &first, old_marker).await?);
    scan(&hub, &scheduler, &mut link, &[]).await?;
    assert_ne!(
        drain_machine(&hub, &old, "owner", old_marker)
            .await?
            .request_id,
        first.request_id
    );
    assert!(old.commands.is_empty());
    if let Some(id) = runner {
        replay(&owner, &decision(&owner, id, "begin").await).await;
        scan(&hub, &scheduler, &mut link, &[]).await?;
        replay(&owner, &decision(&owner, id, "confirm_extinction").await).await;
    }
    scan(&hub, &scheduler, &mut link, &PAIRS).await?;
    let ready = inventory(&owner).await;
    choices(&ready, false);
    denied_before_approval(&pool, &owner).await?;
    let pairs = ready["native_pairs"].as_array().unwrap();
    assert_eq!(pairs.len(), 2);
    for pair in pairs {
        assert!(pair["live_revision"].is_string());
        assert_eq!(pair["approved"], false);
        assert_eq!(pair["delegates_allowed"], false);
        assert_eq!(pair["owner_auto_allowed"], false);
        assert_eq!(pair["delegate_auto_allowed"], false);
        let res = owner
            .send(
                Method::PUT,
                "/api/v1/go-accounts/native-pair",
                Some(&Uuid::now_v7().to_string()),
                Some(json!({"action":"confirm","revision":pair["live_revision"]})),
            )
            .await;
        assert_eq!(res.status.as_u16(), 204);
    }
    paid(&pool, &hub, &link, false).await?;
    scan(&hub, &scheduler, &mut link, &[]).await?;
    age_round(&pool).await?;
    let approvals = || {
        sqlx::query_as::<_, (Uuid, Uuid, i64)>(
            "select request_id,native_profile_id,pair_generation from go_native_owner_approvals
         where state='active' order by profile_name",
        )
        .fetch_all(&pool)
    };
    let pins = approvals().await?;
    assert_eq!(pins.len(), 2);
    let mut restored = None;
    if restart {
        let catalog = hub
            .registry
            .native_catalog_snapshot(OWNER, SOURCE, link.id, RESTORE)
            .unwrap()
            .catalog;
        let caps = hub
            .registry
            .legacy_control_channel(SOURCE)
            .unwrap()
            .capabilities;
        drop(link);
        let id = Uuid::now_v7();
        let digest = vec![1u8; 32];
        let (lease, commands) = hub.registry.register(SOURCE, id, digest.clone()).unwrap();
        hub.registry.accept_control(&lease, &caps).unwrap();
        let data = hub.registry.attach_data(SOURCE, id, &digest).unwrap();
        link = Link {
            id,
            lease,
            _data: data,
            commands,
        };
        hub.registry
            .set_legacy_go_account(&link.lease, "other")
            .await;
        let mut report = pb::MachineReport {
            worker_version: "fixture".into(),
            allowed_roots: vec!["/tmp/synthetic".into()],
            harnesses: vec![pb::HarnessInfo {
                harness: "pi".into(),
                title: "Synthetic".into(),
                permission_modes: vec!["bypass".into()],
                ..Default::default()
            }],
            go_native_catalog: Some(catalog),
            go_declarations: Some(declarations()),
            ..Default::default()
        };
        publish_source(&hub, &link, report.clone()).await?;
        assert_eq!(status(&owner, SOURCE).await, "awaiting_ack");
        scan(&hub, &scheduler, &mut link, &[]).await?;
        drain_machine(&hub, &link, "other", marker).await?;
        assert_eq!(status(&owner, SOURCE).await, "confirmed");
        assert!(hub.registry.legacy_poll_route(SOURCE).is_none());
        report.harnesses.push(pb::HarnessInfo {
            harness: "opencode".into(),
            provider: "opencode".into(),
            title: "Synthetic".into(),
            account: "other".into(),
            permission_modes: vec!["bypass".into()],
            ..Default::default()
        });
        restored = Some(report);
    }
    let now = sqlx::query_scalar("select clock_timestamp()")
        .fetch_one(&pool)
        .await?;
    polls(&hub, &scheduler, &mut link, now, &PAIRS).await?;
    if let Some(report) = restored {
        let mut busy = report.clone();
        let entry = &mut busy.go_native_catalog.as_mut().unwrap().entries[0];
        assert_eq!(entry.profile_name, "main");
        entry.catalog_state = pb::GoCatalogState::Uncertain as i32;
        entry.models.clear();
        publish_source(&hub, &link, busy).await?;
        assert_eq!(approvals().await?, pins);
        let view = inventory(&owner).await;
        assert!(
            !view["native_choices"]
                .as_array()
                .unwrap()
                .iter()
                .any(|row| row["label"] == "main" && row["revision"].is_string())
        );
        publish_source(&hub, &link, report).await?;
        assert_eq!(approvals().await?, pins);
    }
    let measured = inventory(&owner).await;
    choices(&measured, true);
    for pair in measured["native_pairs"].as_array().unwrap() {
        assert_eq!(pair["approved"], true);
        assert_eq!(pair["delegates_allowed"], false);
        assert_eq!(pair["owner_auto_allowed"], false);
        assert_eq!(pair["delegate_auto_allowed"], false);
    }
    paid(&pool, &hub, &link, true).await?;
    let audit:(i64,i64,i64,i64)=sqlx::query_as("select
        (select count(*) from go_legacy_retirement where verified_at is not null and poll_route is null),
        (select count(*) from go_usage_snapshots where poll_kind='named' and attempt in (10,11)),
        (select count(*) from limit_polls where provider='opencode'),
        (select count(*) from quota_pair_lifecycle where account='owner')").fetch_one(&pool).await?;
    assert_eq!(audit, (2, 4, 0, 0));
    let dir = tempfile::tempdir()?;
    let archive = dir.path().join("retired.dump");
    if dump_if_enabled(&pool, &archive).await? {
        let copy = restore(&pool, &archive).await?;
        paid(&copy, &hub, &link, false).await?;
    }
    let (restart, _, _, _restart_dir) = setup_with_release(&pool, ReleaseGates::RELEASE).await;
    let valid: bool =
        sqlx::query_scalar("select exists(select from go_legacy_shutdown_check($1,$2,$3))")
            .bind(OWNER)
            .bind(LEGACY)
            .bind(restart.registry.legacy_retirement_instance())
            .fetch_one(&pool)
            .await?;
    assert!(!valid);
    Box::pin(delivery::selected(
        &hub,
        &owner,
        link,
        &[("main", "opencode"), ("secondary", "pi")],
    ))
    .await?;
    assert!(old.commands.is_empty());
    Ok(())
}

const PATH: &str = "/api/v1/go-accounts/legacy-polling";

async fn decision(owner: &TestClient, machine: Uuid, action: &str) -> Value {
    let v = inventory(owner).await;
    let m = v["legacy_polling"]["machines"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["machine_id"] == json!(machine))
        .unwrap();
    let revision = if action == "begin" {
        &m["preview"]
    } else {
        &m["challenge"]
    };
    assert!(revision.is_string(), "{m}");
    json!({"machine_id":machine,"action":action,"revision":revision})
}

async fn put(owner: &TestClient, body: &Value) -> u16 {
    owner
        .send(
            Method::PUT,
            PATH,
            Some(&Uuid::now_v7().to_string()),
            Some(body.clone()),
        )
        .await
        .status
        .as_u16()
}

async fn replay(owner: &TestClient, body: &Value) {
    let key = Uuid::now_v7().to_string();
    for _ in 0..2 {
        let response = owner
            .send(Method::PUT, PATH, Some(&key), Some(body.clone()))
            .await;
        assert_eq!(
            response.status.as_u16(),
            204,
            "{}",
            response.json::<Value>()
        );
    }
}

async fn acknowledge_shutdown(
    hub: &HubGrpc,
    link: &Link,
    request: &GoLegacyDrain,
    marker: Uuid,
) -> Result<bool> {
    Ok(super::super::super::super::super::acknowledge_shutdown(
        hub,
        OWNER,
        &link.lease,
        request,
        &marker.to_string(),
    )
    .await?)
}

async fn drain_machine(
    hub: &HubGrpc,
    link: &Link,
    account: &str,
    marker: Uuid,
) -> Result<GoLegacyDrain> {
    let down = legacy_suppression_if_changed(
        hub,
        OWNER,
        &link.lease,
        Some(account),
        &mut LegacySuppressionSync::default(),
    )
    .await?
    .expect("shutdown request");
    let Some(Msg::GoLegacyDrain(request)) = down.msg else {
        panic!("expected machine shutdown")
    };
    assert!(request.machine_shutdown && valid_go_legacy_drain(&request));
    assert_eq!(request.account, account);
    assert!(acknowledge_shutdown(hub, link, &request, marker).await?);
    Ok(request)
}

// Сдвигаем только часы завершённого раунда стенда. До сдвига ручной
// запрос остался в очереди. Срок и номер следующей попытки назначает хаб.
async fn age_round(pool: &PgPool) -> Result {
    let result = sqlx::query(
        "update go_usage_poll_state set
        last_success_received_at=last_success_received_at-interval '301 seconds',
        last_success_fetched_at=last_success_fetched_at-interval '301 seconds',
        next_due_at=next_due_at-interval '301 seconds'
        where account in ('main','secondary') and outstanding_attempt is null
          and next_due_at>=last_success_received_at+interval '300 seconds'",
    )
    .execute(pool)
    .await?;
    assert_eq!(result.rows_affected(), 2);
    sqlx::query(
        "update go_usage_snapshots s set
        hub_started_at=hub_started_at-interval '301 seconds',
        hub_received_at=hub_received_at-interval '301 seconds',
        worker_fetched_at=worker_fetched_at-interval '301 seconds'
        from go_usage_poll_state p where s.account=p.account and s.account in ('main','secondary')
           and s.attempt=p.last_success_attempt",
    )
    .execute(pool)
    .await?;
    Ok(())
}

async fn owner_upgrade(pool: &PgPool) -> Result<(HubGrpc, TestClient, tempfile::TempDir)> {
    old_schema().run(pool).await?;
    seed(pool, true).await?;
    db::MIGRATOR.run(pool).await?;
    let (hub, _, owner, dir) = setup_with_release(pool, ReleaseGates::RELEASE).await;
    Ok((hub, owner, dir))
}

async fn status(owner: &TestClient, machine: Uuid) -> String {
    let view = inventory(owner).await;
    view["legacy_polling"]["machines"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["machine_id"] == json!(machine))
        .unwrap()["status"]
        .as_str()
        .unwrap()
        .to_owned()
}

#[sqlx::test(migrations = false)]
async fn stale_challenges_and_lost_worker_marker_require_new_checks(pool: PgPool) -> Result {
    let (hub, owner, _dir) = owner_upgrade(&pool).await?;
    assert_eq!(status(&owner, LEGACY).await, "offline");
    let unsupported = open_link(&hub, LEGACY, Uuid::now_v7(), Some("owner"), false).await?;
    assert_eq!(status(&owner, LEGACY).await, "unsupported");
    drop(unsupported);
    let id = Uuid::now_v7();
    let link = open_link(&hub, LEGACY, id, None, true).await?;
    assert_eq!(status(&owner, LEGACY).await, "uncertain");
    hub.registry.set_legacy_go_account(&link.lease, "").await;
    let marker = Uuid::now_v7();
    replay(&owner, &decision(&owner, LEGACY, "begin").await).await;
    drain_machine(&hub, &link, "", marker).await?;
    let expired = decision(&owner, LEGACY, "confirm_extinction").await;
    sqlx::query("update go_legacy_retirement set expires_at=clock_timestamp()-interval '1 second'")
        .execute(&pool)
        .await?;
    assert_eq!(put(&owner, &expired).await, 409);
    replay(&owner, &decision(&owner, LEGACY, "begin").await).await;
    drain_machine(&hub, &link, "", marker).await?;
    let stale = decision(&owner, LEGACY, "confirm_extinction").await;
    sqlx::query(
        "update go_legacy_drain set exposure_generation=gen_random_uuid()
        where machine_id=$1 and account='owner'",
    )
    .bind(LEGACY)
    .execute(&pool)
    .await?;
    assert_eq!(put(&owner, &stale).await, 409);
    replay(&owner, &decision(&owner, LEGACY, "begin").await).await;
    drain_machine(&hub, &link, "", marker).await?;
    let current = decision(&owner, LEGACY, "confirm_extinction").await;
    assert_eq!(put(&owner, &stale).await, 409);
    assert_eq!(put(&owner, &expired).await, 409);
    replay(&owner, &current).await;
    drain_machine(&hub, &link, "", marker).await?;
    assert_eq!(status(&owner, LEGACY).await, "confirmed");
    drop(link);
    let again = open_link(&hub, LEGACY, id, None, true).await?;
    hub.registry.set_legacy_go_account(&again.lease, "").await;
    assert_eq!(status(&owner, LEGACY).await, "awaiting_ack");
    drain_machine(&hub, &again, "", Uuid::now_v7()).await?;
    assert_eq!(status(&owner, LEGACY).await, "recheck");
    assert_eq!(put(&owner, &current).await, 409);
    sqlx::query("delete from go_legacy_drain where account='' and machine_id=$1")
        .bind(LEGACY)
        .execute(&pool)
        .await?;
    assert_eq!(status(&owner, LEGACY).await, "uncertain");
    let deleted = Uuid::now_v7();
    sqlx::query("insert into go_legacy_drain(owner_id,machine_id,account,untracked,historical) values($1,$2,'',true,true)")
        .bind(OWNER).bind(deleted).execute(&pool).await?;
    assert_eq!(status(&owner, deleted).await, "deleted");
    Ok(())
}

#[sqlx::test(migrations = false)]
async fn lost_admission_fence_never_reopens_old_admissions(pool: PgPool) -> Result {
    let (hub, owner, _dir) = owner_upgrade(&pool).await?;
    let link = connect(&hub, LEGACY, Some("owner"), true).await?;
    replay(&owner, &decision(&owner, LEGACY, "begin").await).await;
    let marker = Uuid::now_v7();
    drain_machine(&hub, &link, "owner", marker).await?;
    replay(
        &owner,
        &decision(&owner, LEGACY, "confirm_extinction").await,
    )
    .await;
    drain_machine(&hub, &link, "owner", marker).await?;
    assert_eq!(status(&owner, LEGACY).await, "confirmed");
    sqlx::query("delete from go_legacy_admission_closed")
        .execute(&pool)
        .await?;
    assert_eq!(status(&owner, LEGACY).await, "recheck");
    let mut tx = db::begin(&pool).await?;
    assert!(
        !legacy_drain::admit_unsuppressible_in_tx(&mut tx, OWNER, SOURCE).await?,
        "losing the owner fence reopened incompatible admission"
    );
    tx.rollback().await?;
    Ok(())
}

#[sqlx::test(migrations = false)]
async fn shutdown_refuses_late_legacy_readings_before_ack(pool: PgPool) -> Result {
    let (hub, owner, _dir) = owner_upgrade(&pool).await?;
    let old = connect(&hub, LEGACY, Some("owner"), true).await?;
    let at: DateTime<Utc> = sqlx::query_scalar("select clock_timestamp()")
        .fetch_one(&pool)
        .await?;
    hub.registry
        .observe_clock(LEGACY, at.timestamp_millis() as u64, at);
    let report = |used_permille, at: DateTime<Utc>| pb::LimitsReport {
        observations: vec![pb::LimitObservation {
            provider: "opencode".into(),
            account: "owner".into(),
            window: pb::LimitWindow::FiveHour as i32,
            used_permille,
            resets_at_ms: (at + Duration::hours(2)).timestamp_millis() as u64,
            observed_machine_ms: at.timestamp_millis() as u64,
            data_confidence: pb::LimitDataConfidence::Exact as i32,
        }],
        ..Default::default()
    };
    let used = || {
        sqlx::query_scalar::<_,i32>("select five_hour_used_permille::integer from provider_limits where provider='opencode' and account='owner'").fetch_one(&pool)
    };
    hub.ingest
        .limits_report_on_connection(LEGACY, old.id, report(801, at - Duration::seconds(2)))
        .await?;
    assert_eq!(used().await?, 801);
    replay(&owner, &decision(&owner, LEGACY, "begin").await).await;
    hub.ingest
        .limits_report_on_connection(LEGACY, old.id, report(851, at))
        .await?;
    assert_eq!(
        used().await?,
        801,
        "late legacy reading replaced the retained value"
    );
    Ok(())
}

#[sqlx::test(migrations = false)]
async fn lost_shutdown_record_cannot_reopen_legacy_address(pool: PgPool) -> Result {
    let (hub, owner, _dir) = owner_upgrade(&pool).await?;
    let _old = connect(&hub, LEGACY, Some("owner"), true).await?;
    let channel = hub.registry.legacy_control_channel(LEGACY).unwrap();
    let mut conn = pool.acquire().await?;
    assert!(
        limits::legacy_limits_address_allowed(&mut conn, LEGACY, "opencode", "owner", &channel)
            .await?
    );
    replay(&owner, &decision(&owner, LEGACY, "begin").await).await;
    sqlx::query("delete from go_legacy_shutdown where machine_id=$1")
        .bind(LEGACY)
        .execute(&mut *conn)
        .await?;
    assert!(
        !limits::legacy_limits_address_allowed(&mut conn, LEGACY, "opencode", "owner", &channel)
            .await?,
        "losing the shutdown row reopened legacy polling"
    );
    assert_eq!(status(&owner, LEGACY).await, "uncertain");
    Ok(())
}

#[sqlx::test(migrations = false)]
async fn fresh_shutdown_ack_without_an_ordinary_catalog(pool: PgPool) -> Result {
    let (hub, owner, _dir) = owner_upgrade(&pool).await?;
    let id = Uuid::now_v7();
    let first = open_link(&hub, LEGACY, id, Some("owner"), true).await?;
    let marker = Uuid::now_v7();
    replay(&owner, &decision(&owner, LEGACY, "begin").await).await;
    drain_machine(&hub, &first, "owner", marker).await?;
    let inspected = decision(&owner, LEGACY, "confirm_extinction").await;
    replay(&owner, &inspected).await;
    let previous = drain_machine(&hub, &first, "owner", marker).await?;
    assert_eq!(status(&owner, LEGACY).await, "confirmed");
    drop(first);

    let conflict = open_link(&hub, LEGACY, id, Some("other"), true).await?;
    hub.registry
        .set_legacy_go_account(&conflict.lease, "owner")
        .await;
    assert_eq!(status(&owner, LEGACY).await, "uncertain");
    drop(conflict);

    let restarted = open_link(&hub, LEGACY, id, None, true).await?;
    assert_eq!(status(&owner, LEGACY).await, "uncertain");
    hub.registry
        .set_legacy_go_account(&restarted.lease, "owner")
        .await;
    assert!(!acknowledge_shutdown(&hub, &restarted, &previous, marker).await?);
    assert_eq!(
        status(&owner, LEGACY).await,
        "awaiting_ack",
        "configured account lost without ordinary discovery"
    );
    assert!(hub.registry.legacy_poll_route(LEGACY).is_none());
    drain_machine(&hub, &restarted, "owner", marker).await?;
    assert_eq!(status(&owner, LEGACY).await, "confirmed");
    assert_eq!(put(&owner, &inspected).await, 409);
    Ok(())
}

#[sqlx::test(migrations = false)]
async fn interrupted_reader_needs_an_exact_current_owner_inspection(pool: PgPool) -> Result {
    use crate::go_usage::legacy_drain::shutdown::record_interruption;
    let (hub, owner, _dir) = owner_upgrade(&pool).await?;
    let link = open_link(&hub, LEGACY, Uuid::now_v7(), None, true).await?;
    record_interruption(&pool, OWNER, &link.lease, "archive").await?;
    hub.registry
        .announce_legacy_go(&link.lease, "owner", Some("archive"))
        .await;
    assert_eq!(status(&owner, LEGACY).await, "interrupted");
    let begin = decision(&owner, LEGACY, "begin").await;
    replay(&owner, &begin).await;
    let marker = Uuid::now_v7();
    assert_eq!(status(&owner, LEGACY).await, "awaiting_ack");
    let first = drain_machine(&hub, &link, "owner", marker).await?;
    assert!(first.inspected_fence.is_empty());
    assert_eq!(status(&owner, LEGACY).await, "check_interrupted");
    let confirm = decision(&owner, LEGACY, "confirm_extinction").await;
    replay(&owner, &confirm).await;
    assert_eq!(status(&owner, LEGACY).await, "awaiting_ack");
    assert!(!acknowledge_shutdown(&hub, &link, &first, marker).await?);
    let next = drain_machine(&hub, &link, "owner", marker).await?;
    assert_eq!(next.inspected_fence, marker.to_string());
    assert_eq!(status(&owner, LEGACY).await, "confirmed");
    drop(link);
    let link = open_link(&hub, LEGACY, Uuid::now_v7(), None, true).await?;
    record_interruption(&pool, OWNER, &link.lease, "archive").await?;
    hub.registry
        .announce_legacy_go(&link.lease, "owner", Some("archive"))
        .await;
    assert_eq!(status(&owner, LEGACY).await, "awaiting_ack");
    assert!(!acknowledge_shutdown(&hub, &link, &next, marker).await?);
    let changed = drain_machine(&hub, &link, "owner", Uuid::now_v7()).await?;
    assert_eq!(changed.inspected_fence, marker.to_string());
    assert_eq!(status(&owner, LEGACY).await, "interrupted");
    assert_eq!(put(&owner, &confirm).await, 409);
    Ok(())
}

#[sqlx::test(migrations = false)]
async fn offline_managed_runner_needs_owner_inspection_but_not_a_permanent_connection(
    pool: PgPool,
) -> Result {
    old_schema().run(&pool).await?;
    seed(&pool, false).await?;
    let runner = add_runner(&pool, "static-jobs").await?;
    let cloud = add_runner(&pool, "cloud-jobs").await?;
    sqlx::query("update cloud_budget set cloud_machine_id=$1")
        .bind(cloud)
        .execute(&pool)
        .await?;
    db::MIGRATOR.run(&pool).await?;
    let (hub, _, owner, _dir) = setup_with_release(&pool, ReleaseGates::RELEASE).await;
    assert_eq!(status(&owner, SOURCE).await, "offline");
    assert_eq!(status(&owner, cloud).await, "runner_cloud_begin");
    let window = Uuid::now_v7();
    sqlx::query("insert into cloud_windows(id,name,state,trigger,host_key_public,profiles,
        price_hourly_kopecks,reservation_kopecks,month,hard_cap_minutes,created_at,folder_id,preemptible)
        values($1,'canterlot-runner-'||$1::uuid::text,'create_intent','owner','test','[{}]',
        1,1,'2026-01',15,clock_timestamp(),'synthetic',false)")
        .bind(window).execute(&pool).await?;
    assert_eq!(status(&owner, cloud).await, "cloud_busy");
    sqlx::query("update cloud_windows set state='ended',final_cost_kopecks=0 where id=$1")
        .bind(window)
        .execute(&pool)
        .await?;
    assert_eq!(status(&owner, runner).await, "runner_begin");
    let begin = decision(&owner, runner, "begin").await;
    replay(&owner, &begin).await;
    let stale = decision(&owner, runner, "confirm_extinction").await;
    sqlx::query(
        "update go_legacy_drain set exposure_generation=gen_random_uuid() where machine_id=$1",
    )
    .bind(runner)
    .execute(&pool)
    .await?;
    assert_eq!(put(&owner, &stale).await, 409);
    for id in [runner, cloud] {
        replay(&owner, &decision(&owner, id, "begin").await).await;
        replay(&owner, &decision(&owner, id, "confirm_extinction").await).await;
        assert_eq!(status(&owner, id).await, "confirmed");
        let journal = sqlx::query_scalar("select cj_journal_id from machines where id=$1")
            .bind(id)
            .fetch_one(&pool)
            .await?;
        let digest = id.as_bytes().repeat(2);
        sqlx::query("insert into machine_credentials(machine_id,token_sha256) values($1,$2)")
            .bind(id)
            .bind(&digest)
            .execute(&pool)
            .await?;
        let denied = hub
            .admit_control(id, Uuid::now_v7(), journal, digest, false, false)
            .await?
            .err()
            .unwrap();
        assert_eq!(denied.reason, pb::RejectReason::ProtocolIncompatible as i32);
        for _ in 0..2 {
            let link = open_link(&hub, id, Uuid::now_v7(), None, true).await?;
            hub.registry.set_legacy_go_account(&link.lease, "").await;
            assert_eq!(status(&owner, id).await, "awaiting_ack");
            drain_machine(&hub, &link, "", Uuid::now_v7()).await?;
            assert_eq!(status(&owner, id).await, "confirmed");
            drop(link);
            assert_eq!(status(&owner, id).await, "confirmed");
        }
    }
    sqlx::query("update go_runner_inspections set postmaster_start=postmaster_start-interval '1 second' where machine_id=$1")
        .bind(cloud).execute(&pool).await?;
    assert_eq!(status(&owner, cloud).await, "runner_cloud_begin");
    sqlx::query("insert into go_legacy_drain(owner_id,machine_id,account,untracked) values ($1,$2,'owner',true)")
        .bind(OWNER).bind(runner).execute(&pool).await?;
    assert_eq!(status(&owner, runner).await, "offline");
    assert_eq!(status(&owner, SOURCE).await, "offline");
    Ok(())
}

async fn add_runner(pool: &PgPool, name: &str) -> Result<Uuid> {
    let runner = Uuid::now_v7();
    sqlx::query("update machines set is_carrier=true where id=$1")
        .bind(SOURCE)
        .execute(pool)
        .await?;
    sqlx::query("insert into machines(id,owner_id,name,cj_journal_id,reported_at,pending_enrollment,role,parent_machine_id,root_dir)
        values($1,$2,$4,gen_random_uuid(),clock_timestamp(),false,'runner',$3,'/srv/jobs')")
        .bind(runner).bind(OWNER).bind(SOURCE).bind(name).execute(pool).await?;
    Ok(runner)
}
