//! Откат на схеме до появления происхождения опросов и закреплений.
use super::*;

mod staged;

const B: &str = "secondary";

async fn seed_rollback(pool: &PgPool) -> Result {
    old_schema().run(pool).await?;
    seed(pool, false).await?;
    sqlx::raw_sql(
        "insert into go_usage_snapshots
         select (jsonb_populate_record(s,jsonb_build_object(
            'id',gen_random_uuid(),'attempt',s.attempt-d,
            'hub_started_at',s.hub_started_at-d*interval '6 minutes',
            'worker_fetched_at',s.worker_fetched_at-d*interval '6 minutes',
            'hub_received_at',s.hub_received_at-d*interval '6 minutes'))).*
         from go_usage_snapshots s cross join generate_series(1,2) d where account='secondary';
         insert into quota_pair_lifecycle(owner_id,provider,account,mode,origin,converted_at,
             confirmation_id,polling_machine_id)
         select owner_id,provider,account,'named','fresh',hub_received_at,gen_random_uuid(),source_machine_id
         from go_usage_snapshots where account='secondary' order by attempt limit 1;
         update quota_pair_lifecycle set mode='legacy',converted_at=null,confirmation_id=null,
            polling_machine_id=null,updated_at=clock_timestamp()-interval '10 minutes';"
    ).execute(pool).await?;
    Ok(())
}

async fn upgraded(
    pool: &PgPool,
) -> Result<(
    HubGrpc,
    GoUsageScheduler,
    TestClient,
    tempfile::TempDir,
    Link,
)> {
    seed_rollback(pool).await?;
    db::MIGRATOR.run(pool).await?;
    let (hub, scheduler, owner, dir) = setup_with_release(pool, ReleaseGates::RELEASE).await;
    let at: DateTime<Utc> = sqlx::query_scalar("select clock_timestamp()")
        .fetch_one(pool)
        .await?;
    assert_eq!(
        scheduler
            .startup_invalidate(at - Duration::minutes(10))
            .await?,
        1
    );
    let mut link = source(&hub, true).await?;
    scan(&hub, &scheduler, &mut link, &ACCOUNTS).await?;
    let row = history(pool).await?;
    assert_eq!(row, (3, 1, 0, 0));
    Ok((hub, scheduler, owner, dir, link))
}

async fn history(pool: &PgPool) -> Result<(i64, i64, i64, i64)> {
    Ok(sqlx::query_as(
        "select count(*) filter(where poll_kind is null), count(*) filter(where poll_kind='trial'),
         count(*) filter(where poll_kind='named'),(select count(*) from go_confirmed_source_pins)
         from go_usage_snapshots where account='secondary'",
    )
    .fetch_one(pool)
    .await?)
}

async fn preview(owner: &TestClient, kind: &str) -> Value {
    let response = owner
        .send(
            Method::POST,
            "/api/v1/go-accounts/conversion/preview",
            None,
            Some(json!({"kind":kind,"account":B,"polling_machine_id":SOURCE})),
        )
        .await;
    assert_eq!(
        response.status.as_u16(),
        200,
        "{kind} {:?}",
        response.json::<Value>()
    );
    response.json()
}

fn blocked(view: &Value, code: &str) {
    assert!(
        view["blockers"]
            .as_array()
            .unwrap()
            .iter()
            .any(|b| b["code"] == code),
        "{code} {view}"
    );
}

async fn confirm(owner: &TestClient, view: &Value, key: &str, attest: bool, status: u16) -> Value {
    let mut body = json!({"kind":"recovery","account":B,"preview_id":view["preview_id"],
        "confirmation_id":view["confirmation_id"],"expected":view["expected"]});
    if attest {
        body["same_subscription"] = json!(true);
    }
    let response = owner
        .send(
            Method::POST,
            "/api/v1/go-accounts/conversion/confirm",
            Some(key),
            Some(body),
        )
        .await;
    assert_eq!(
        response.status.as_u16(),
        status,
        "{key} {:?}",
        response.json::<Value>()
    );
    response.json()
}

#[sqlx::test(migrations = false)]
async fn rolled_back_pair_is_neither_fresh_nor_conversion(pool: PgPool) -> Result {
    let (_hub, _scheduler, owner, _dir, _link) = upgraded(&pool).await?;
    blocked(&preview(&owner, "fresh").await, "lifecycle_conflict");
    blocked(
        &preview(&owner, "conversion").await,
        "legacy_scopes_missing",
    );
    register_http(&owner, "main").await;
    Ok(())
}

#[sqlx::test(migrations = false)]
async fn recover_unused_pair_from_old_schema_by_owner_http(pool: PgPool) -> Result {
    let (_hub, _scheduler, owner, _dir, _link) = upgraded(&pool).await?;
    let view = preview(&owner, "recovery").await;
    assert_eq!(view["blockers"], json!([]));
    confirm(&owner, &view, "missing", false, 422).await;
    let first = confirm(&owner, &view, "once", true, 200).await;
    assert_eq!(first, confirm(&owner, &view, "once", true, 200).await);
    confirm(&owner, &view, "different", true, 409).await;
    assert_eq!(history(&pool).await?, (3, 1, 0, 1));
    let activated: bool = sqlx::query_scalar(
        "select mode='named' and origin='fresh' and activation_attempt_floor=9
        and activation_epoch is not null and confirmation_id=$1 and polling_machine_id=$2
        from quota_pair_lifecycle where account='secondary'",
    )
    .bind(Uuid::parse_str(view["confirmation_id"].as_str().unwrap())?)
    .bind(SOURCE)
    .fetch_one(&pool)
    .await?;
    assert!(activated);
    let audit: bool = sqlx::query_scalar(
        "select exists(select from go_confirmed_source_pins p join go_usage_snapshots s
           on p.recovery_trial_id=s.id and p.account=s.account
           where p.recovery_rollback_at<s.hub_started_at and s.poll_kind='trial' and s.attempt=9)",
    )
    .fetch_one(&pool)
    .await?;
    assert!(audit);
    denied_before_approval(&pool, &owner).await?;
    Ok(())
}

#[sqlx::test(migrations = false)]
async fn recovery_rechecks_history_connection_and_source_under_locks(pool: PgPool) -> Result {
    let (_hub, _scheduler, owner, _dir, _link) = upgraded(&pool).await?;
    let before = preview(&owner, "recovery").await;
    assert_eq!(before["blockers"], json!([]));
    sqlx::raw_sql(
        "create table original as select * from go_usage_snapshots where account='secondary';
         create table initial_lifecycle as select * from quota_pair_lifecycle;",
    )
    .execute(&pool)
    .await?;
    for (change,code) in [
        ("update go_usage_snapshots set profile_id=gen_random_uuid() where attempt=6", "recovery_history_conflict"),
        ("update go_usage_snapshots set restore_generation=gen_random_uuid() where attempt=5","recovery_history_conflict"),
        ("update go_usage_snapshots set binding_revision=gen_random_uuid() where attempt=6","recovery_history_conflict"),
        ("update go_usage_snapshots set completion_boundary=1 where attempt=6","recovery_history_conflict"),
        ("update go_usage_snapshots set poll_kind='named',source_revision=1,activation_epoch=gen_random_uuid(),confirmation_id=gen_random_uuid() where attempt=6","recovery_activation"),
        ("update go_usage_snapshots set connection_id=gen_random_uuid() where poll_kind='trial'","recovery_trial"),
        ("update go_usage_snapshots set source_revision=2 where poll_kind='trial'","recovery_trial"),
        ("update go_usage_snapshots set poll_kind=null where poll_kind='trial'","recovery_trial"),
        ("update quota_pair_lifecycle set updated_at=(select min(hub_received_at) from original)","recovery_history_missing"),
        ("update quota_pair_lifecycle set origin='converted'","recovery_lifecycle"),
        ("insert into quota_pair_legacy_scopes(owner_id,provider,account,machine_id,harness)
          select owner_id,provider,account,source_machine_id,'pi' from original limit 1","recovery_legacy"),
        ("insert into go_confirmed_source_pins(owner_id,restore_generation,account,machine_id,profile_id,
          binding_revision,account_revision,declaration_lineage,activation_epoch,confirmation_id)
          select owner_id,restore_generation,account,source_machine_id,gen_random_uuid(),binding_revision,
            1,gen_random_uuid(),gen_random_uuid(),gen_random_uuid() from original limit 1","recovery_activation"),
    ] {
        sqlx::raw_sql(change).execute(&pool).await?;
        blocked(&preview(&owner,"recovery").await,code);
        confirm(&owner,&before,&Uuid::now_v7().to_string(),true,409).await;
        sqlx::raw_sql(
            "delete from go_confirmed_source_pins;
             delete from quota_pair_legacy_scopes;
             update quota_pair_lifecycle set origin=i.origin,updated_at=i.updated_at from initial_lifecycle i;
             delete from go_usage_snapshots where account='secondary';
             insert into go_usage_snapshots select * from original;"
        ).execute(&pool).await?;
    }
    assert_eq!(history(&pool).await?, (3, 1, 0, 0));
    assert_eq!(preview(&owner, "recovery").await["blockers"], json!([]));
    sqlx::query("update machine_harnesses set account='secondary' where machine_id=$1 and provider='opencode'")
        .bind(LEGACY).execute(&pool).await?;
    blocked(&preview(&owner, "recovery").await, "legacy_source_conflict");
    confirm(&owner, &before, "old-route", true, 409).await;
    Ok(())
}

#[sqlx::test(migrations = false)]
async fn recovery_rejects_competing_work_and_unconfirmed_input(pool: PgPool) -> Result {
    let (_hub, _scheduler, owner, _dir, _link) = upgraded(&pool).await?;
    let view = preview(&owner, "recovery").await;
    assert_eq!(view["blockers"], json!([]));
    let chat = testkit::seed_conversation(&pool, OWNER, SOURCE).await;
    sqlx::query("update conversations set harness='pi',model=$2 where id=$1")
        .bind(chat)
        .bind(MODEL)
        .execute(&pool)
        .await?;
    sqlx::query("insert into executions(id,conversation_id,generation,state) values(gen_random_uuid(),$1,1,'owner_lost')")
        .bind(chat).execute(&pool).await?;
    confirm(&owner, &view, "competing", true, 409).await;
    blocked(&preview(&owner, "recovery").await, "recovery_work");
    sqlx::query("update executions set state='stopped' where conversation_id=$1")
        .bind(chat)
        .execute(&pool)
        .await?;
    sqlx::query(
        "with c as (insert into commands(id,machine_id,conversation_id,kind,payload,delivery_state,
             last_status,last_status_rank,completed_at) values(gen_random_uuid(),$1,$2,'deliver_input','{}','completed','accepted',3,now()) returning id)
         insert into inputs(id,conversation_id,owner_id,input_seq,idempotency_key,content,state,command_id,received_at)
          select gen_random_uuid(),$2,$3,1,'ambiguous','[]','acceptance_unconfirmed',id,now() from c"
    ).bind(SOURCE).bind(chat).bind(OWNER).execute(&pool).await?;
    blocked(&preview(&owner, "recovery").await, "recovery_work");
    confirm(&owner, &view, "unconfirmed", true, 409).await;
    assert_eq!(history(&pool).await?, (3, 1, 0, 0));
    Ok(())
}

#[sqlx::test(migrations = false)]
async fn recovery_rolls_back_if_pin_insert_writes_nothing(pool: PgPool) -> Result {
    let (_hub, _scheduler, owner, _dir, _link) = upgraded(&pool).await?;
    let view = preview(&owner, "recovery").await;
    assert_eq!(view["blockers"], json!([]));
    sqlx::raw_sql("create function omit_pin() returns trigger language plpgsql as $$
        begin return null; end; $$;
        create trigger omit before insert on go_confirmed_source_pins for each row execute function omit_pin();")
        .execute(&pool).await?;
    confirm(&owner, &view, "omitted", true, 409).await;
    assert_eq!(history(&pool).await?, (3, 1, 0, 0));
    assert_eq!(preview(&owner, "recovery").await["blockers"], json!([]));
    Ok(())
}

fn pi_report(hub: &HubGrpc, link: &Link) -> pb::MachineReport {
    let mut catalog = hub
        .registry
        .native_catalog_snapshot(OWNER, SOURCE, link.id, RESTORE)
        .unwrap()
        .catalog;
    catalog.entries.retain(|entry| entry.usage_source == B);
    pb::MachineReport {
        worker_version: "fixture".into(),
        allowed_roots: vec!["/tmp/synthetic".into()],
        harnesses: vec![
            pb::HarnessInfo {
                harness: "opencode".into(),
                provider: "opencode".into(),
                title: "Synthetic".into(),
                account: "other".into(),
                permission_modes: vec!["bypass".into()],
                ..Default::default()
            },
            pb::HarnessInfo {
                harness: "pi".into(),
                title: "Synthetic".into(),
                permission_modes: vec!["bypass".into()],
                ..Default::default()
            },
        ],
        go_declarations: Some(declarations()),
        go_native_catalog: Some(catalog),
        ..Default::default()
    }
}

#[sqlx::test(migrations = false)]
async fn recovery_rejects_source_round_trip_and_foreign_owner(pool: PgPool) -> Result {
    let (hub, _scheduler, owner, _dir, link) = upgraded(&pool).await?;
    let view = preview(&owner, "recovery").await;
    assert_eq!(view["blockers"], json!([]));
    let foreign = Uuid::now_v7();
    sqlx::query("insert into owners(id) values($1)")
        .bind(foreign)
        .execute(&pool)
        .await?;
    let request = go_sources::GoConversionPreviewBody {
        account: B.into(),
        kind: go_sources::GoConversionKind::Recovery,
        polling_machine_id: SOURCE,
        legacy_scopes: vec![],
    };
    assert!(matches!(
        go_sources::preview_for_owner(
            &pool,
            foreign,
            &request,
            sqlx::query_scalar("select clock_timestamp()")
                .fetch_one(&pool)
                .await?,
            &hub.limits,
            Some((&hub.registry, RESTORE))
        )
        .await,
        Err(go_sources::GoSourcesError::Invalid("polling_machine"))
    ));
    confirm(
        &owner.clone().without_header("Cookie"),
        &view,
        "anon",
        true,
        401,
    )
    .await;
    let original = pi_report(&hub, &link);
    let mut changed = original.clone();
    changed.go_declarations.as_mut().unwrap().sources[1].profile_id = Uuid::now_v7().to_string();
    publish_source(&hub, &link, changed).await?;
    confirm(&owner, &view, "changed", true, 409).await;
    publish_source(&hub, &link, original).await?;
    confirm(&owner, &view, "returned", true, 409).await;
    assert_ne!(preview(&owner, "recovery").await["status"], "ready");
    assert_eq!(
        sqlx::query_scalar::<_, i64>(
            "select account_revision from go_profile_sources where account='secondary'"
        )
        .fetch_one(&pool)
        .await?,
        3
    );
    assert_eq!(history(&pool).await?, (3, 1, 0, 0));
    Ok(())
}

#[sqlx::test(migrations = false)]
async fn recovery_rejects_changed_or_missing_catalog_generation(pool: PgPool) -> Result {
    let (hub, _scheduler, owner, _dir, link) = upgraded(&pool).await?;
    let view = preview(&owner, "recovery").await;
    assert_eq!(view["blockers"], json!([]));
    let changed = sqlx::query(
        "update go_native_pair_generations set generation=generation+1
          where owner_id=$1 and usage_source=$2",
    )
    .bind(OWNER)
    .bind(B)
    .execute(&pool)
    .await?;
    assert_eq!(changed.rows_affected(), 1);
    blocked(&preview(&owner, "recovery").await, "recovery_catalog");
    confirm(&owner, &view, "catalog-generation", true, 409).await;
    let restored = sqlx::query(
        "update go_native_pair_generations set generation=generation-1
          where owner_id=$1 and usage_source=$2",
    )
    .bind(OWNER)
    .bind(B)
    .execute(&pool)
    .await?;
    assert_eq!(restored.rows_affected(), 1);
    assert_eq!(preview(&owner, "recovery").await["blockers"], json!([]));
    let mut missing = pi_report(&hub, &link);
    missing.go_native_catalog = None;
    publish_source(&hub, &link, missing).await?;
    blocked(&preview(&owner, "recovery").await, "catalog_missing");
    confirm(&owner, &view, "catalog-missing", true, 409).await;
    assert_eq!(history(&pool).await?, (3, 1, 0, 0));
    Ok(())
}

async fn scheduled(
    hub: &HubGrpc,
    scheduler: &GoUsageScheduler,
    link: &mut Link,
    expected: &[&str],
) -> Result {
    let at = sqlx::query_scalar("select clock_timestamp()")
        .fetch_one(&hub.pool)
        .await?;
    let pass = scheduler.run_once(at).await?;
    let mut seen = BTreeSet::new();
    while let Ok(frame) = link.commands.try_recv() {
        let Some(Msg::GoUsagePoll(poll)) = frame.msg else {
            panic!("unexpected control frame")
        };
        assert!(seen.insert(poll.account.clone()));
        let mut result = reply(&poll, at, 21);
        if poll.account == "main" {
            let monthly = result.success.as_mut().unwrap().monthly.as_mut().unwrap();
            monthly.percent = Some(100);
            monthly.status = GoUsageWindowStatus::RateLimited as i32;
        }
        go_usage::record_transport_reply(
            &hub.pool,
            &hub.registry,
            &hub.limits,
            RESTORE,
            hub.go_usage_poll.as_ref().unwrap(),
            SOURCE,
            link.id,
            at,
            &result,
        )
        .await?;
    }
    assert_eq!(
        seen.iter().map(String::as_str).collect::<Vec<_>>(),
        expected
    );
    assert_eq!(pass.dispatched, expected.len());
    Ok(())
}

fn exhausted(view: &Value) {
    let a = view["accounts"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["account"] == "main")
        .unwrap();
    blocked(a, "catalog_missing");
    assert_eq!(a["evidence"], "trial");
    assert_eq!(a["windows"]["monthly"]["used_permille"], 1000);
}

fn pi_pair(view: &Value) -> &Value {
    view["native_pairs"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["usage_source"] == B)
        .unwrap()
}

#[sqlx::test(migrations = false)]
async fn recovered_pi_needs_retirement_then_two_distinct_named_readings(pool: PgPool) -> Result {
    let (hub, scheduler, owner, _dir, link) = staged::setup(&pool, true, true).await?;
    let prior = staged::preserved(&pool).await?;
    sqlx::query(
        "insert into free_tier_exhaustions
           (machine_id,harness,provider,model,resets_at,observed_at,account)
         values($1,'opencode','synthetic-prohibition','synthetic-prohibition/free',
                clock_timestamp()+interval '1 day',clock_timestamp(),'')",
    )
    .bind(SOURCE)
    .execute(&pool)
    .await?;
    let prohibition_before: Value = sqlx::query_scalar(
        "select to_jsonb(f) from free_tier_exhaustions f
          where machine_id=$1 and harness='opencode'
            and provider='synthetic-prohibition' and account=''",
    )
    .bind(SOURCE)
    .fetch_one(&pool)
    .await?;
    let stale = preview(&owner, "recovery").await;
    assert_eq!(stale["blockers"], json!([]));
    let catalog = hub
        .registry
        .native_catalog_snapshot(OWNER, SOURCE, link.id, RESTORE)
        .unwrap()
        .catalog;
    let pins = std::array::from_fn(|i| {
        let entry = &catalog.entries[i];
        (
            Uuid::parse_str(&entry.native_profile_id).unwrap(),
            Uuid::parse_str(&entry.native_revision).unwrap(),
        )
    });
    drop(link);
    let mut link = source_connection(&hub, true, Uuid::now_v7(), pins, false).await?;
    publish_source(&hub, &link, pi_report(&hub, &link)).await?;
    confirm(&owner, &stale, "reconnected", true, 409).await;
    blocked(&preview(&owner, "recovery").await, "recovery_trial");
    let old = connect(&hub, LEGACY, Some("owner"), true).await?;
    age_round(&pool).await?;
    scheduled(&hub, &scheduler, &mut link, &PAIRS).await?;
    exhausted(&inventory(&owner).await);
    sqlx::query("insert into go_account_permissions(owner_id,provider,account,auto_enabled,delegates_allowed)
        values($1,'opencode','secondary',true,true)").bind(OWNER).execute(&pool).await?;
    let view = preview(&owner, "recovery").await;
    assert_eq!(view["blockers"], json!([]));
    let rights_before: (bool, bool) = sqlx::query_as(
        "select auto_enabled,delegates_allowed
        from go_account_permissions where account='secondary'",
    )
    .fetch_one(&pool)
    .await?;
    assert_eq!(rights_before, (true, true));
    let before_recovery = history(&pool).await?;
    confirm(&owner, &view, "missing-continuity", false, 422).await;
    assert_eq!(history(&pool).await?, before_recovery);
    let registered = confirm(&owner, &view, "recover", true, 200).await;
    let registered_pair = pi_pair(&registered);
    assert!(registered_pair["live_revision"].is_null());
    assert_eq!(registered_pair["approved"], false);
    assert_eq!(registered_pair["delegates_allowed"], false);
    assert_eq!(registered_pair["owner_auto_allowed"], false);
    assert_eq!(registered_pair["delegate_auto_allowed"], false);
    let rights: (bool, bool, i64, i64) = sqlx::query_as(
        "select auto_enabled,delegates_allowed,auto_epoch,delegate_epoch
        from go_account_permissions where account='secondary'",
    )
    .fetch_one(&pool)
    .await?;
    assert_eq!(rights, (false, false, 1, 1));
    assert_eq!(history(&pool).await?, (3, 4, 0, 1));
    let prohibition_after: Value = sqlx::query_scalar(
        "select to_jsonb(f) from free_tier_exhaustions f
          where machine_id=$1 and harness='opencode'
            and provider='synthetic-prohibition' and account=''",
    )
    .bind(SOURCE)
    .fetch_one(&pool)
    .await?;
    assert_eq!(prohibition_after, prohibition_before);
    age_round(&pool).await?;
    scheduled(&hub, &scheduler, &mut link, &["main"]).await?;
    restart::retire(&hub, &owner, &link, "other", Uuid::now_v7()).await?;
    scheduled(&hub, &scheduler, &mut link, &[]).await?;
    restart::retire(&hub, &owner, &old, "owner", Uuid::now_v7()).await?;
    let before_first_named = inventory(&owner).await;
    let unmeasured_pair = pi_pair(&before_first_named);
    assert!(unmeasured_pair["live_revision"].is_null());
    assert_eq!(unmeasured_pair["approved"], false);
    assert_eq!(unmeasured_pair["delegates_allowed"], false);
    assert_eq!(unmeasured_pair["owner_auto_allowed"], false);
    assert_eq!(unmeasured_pair["delegate_auto_allowed"], false);
    scheduled(&hub, &scheduler, &mut link, &[B]).await?;
    let ready = inventory(&owner).await;
    exhausted(&ready);
    let pair = pi_pair(&ready);
    assert!(pair["live_revision"].is_string(), "{pair}");
    assert_eq!(pair["approved"], false);
    assert_eq!(pair["delegates_allowed"], false);
    assert_eq!(pair["owner_auto_allowed"], false);
    assert_eq!(pair["delegate_auto_allowed"], false);
    let res = owner
        .send(
            Method::PUT,
            "/api/v1/go-accounts/native-pair",
            Some("bind-pi"),
            Some(json!({"action":"confirm","revision":pair["live_revision"]})),
        )
        .await;
    assert_eq!(res.status.as_u16(), 204);
    let waiting = inventory(&owner).await;
    let bound_pair = pi_pair(&waiting);
    assert_eq!(bound_pair["approved"], true);
    assert_eq!(bound_pair["delegates_allowed"], false);
    assert_eq!(bound_pair["owner_auto_allowed"], false);
    assert_eq!(bound_pair["delegate_auto_allowed"], false);
    assert!(
        waiting["native_choices"]
            .as_array()
            .unwrap()
            .iter()
            .all(|c| c["revision"].is_null())
    );
    age_round(&pool).await?;
    scheduled(&hub, &scheduler, &mut link, &PAIRS).await?;
    let measured = inventory(&owner).await;
    exhausted(&measured);
    let measured_pair = pi_pair(&measured);
    assert_eq!(measured_pair["approved"], true);
    assert_eq!(measured_pair["delegates_allowed"], false);
    assert_eq!(measured_pair["owner_auto_allowed"], false);
    assert_eq!(measured_pair["delegate_auto_allowed"], false);
    assert_eq!(history(&pool).await?, (3, 4, 2, 1));
    Box::pin(delivery::selected(&hub, &owner, link, &[(B, "pi")])).await?;
    let independent: bool = sqlx::query_scalar(
        "select not exists(select from quota_turn_assignments where account='main')
        and not exists(select from quota_pair_lifecycle where account='main')
        and (select completion_seq=0 from go_usage_poll_state where account='main')
        and (select count(*)=1 from go_native_owner_approvals where usage_source='secondary'
           and state='active' and delegation_grant_id is null and owner_auto_grant_id is null)",
    )
    .fetch_one(&pool)
    .await?;
    assert!(independent);
    assert_eq!(prior, staged::preserved(&pool).await?);
    Ok(())
}
