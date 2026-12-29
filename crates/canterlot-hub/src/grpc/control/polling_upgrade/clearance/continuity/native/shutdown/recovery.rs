//! Откат на схеме до появления происхождения опросов и закреплений.
use super::*;

const B: &str = "secondary";

async fn upgraded(
    pool: &PgPool,
) -> Result<(
    HubGrpc,
    GoUsageScheduler,
    TestClient,
    tempfile::TempDir,
    Link,
)> {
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
