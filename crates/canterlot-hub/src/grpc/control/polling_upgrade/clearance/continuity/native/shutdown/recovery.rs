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
