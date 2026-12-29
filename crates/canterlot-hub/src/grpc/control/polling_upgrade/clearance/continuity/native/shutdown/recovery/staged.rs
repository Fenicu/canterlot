//! До включения нативного запуска машина объявляла управляемые профили.
//! У старого входа OpenCode сохранились сообщения с разными исходами.
use super::*;

async fn old_inputs(pool: &PgPool) -> Result {
    sqlx::query(
        "insert into machine_harnesses(machine_id,harness,provider,title,account)
         values($1,'pi','pi','Synthetic','owner')",
    )
    .bind(LEGACY)
    .execute(pool)
    .await?;
    for (kind, minutes, attempt) in [
        ("queued", 1, 0),
        ("withdrawn", 70, 1),
        ("acceptance_undetermined", 60, 1),
    ] {
        let chat = testkit::seed_conversation(pool, OWNER, LEGACY).await;
        sqlx::query("update conversations set harness='opencode',model=$2,created_at=now()-interval '2 hours' where id=$1")
          .bind(chat).bind(MODEL).execute(pool).await?;
        sqlx::query(
            "with t as (select now()-make_interval(mins=>$3) as at), c as (
             insert into commands(id,machine_id,conversation_id,kind,payload,delivery_state,dispatch_attempt,
                last_status,last_status_rank,created_at,stored_at,completed_at)
             select gen_random_uuid(),$1,$2,'deliver_input','{}',
               case when $4='acceptance_undetermined' then 'completed' else 'held' end,
               $5,nullif($4,'queued'),case when $5>0 then 3 else 0 end,at,case when $5>0 then at end,
               case when $4='acceptance_undetermined' then at end from t returning id,created_at)
             insert into inputs(id,conversation_id,owner_id,input_seq,idempotency_key,content,state,command_id,
                  received_at,committed_at)
             select gen_random_uuid(),$2,$6,1,$4,'[]',
               case when $4='acceptance_undetermined' then 'acceptance_unconfirmed' else 'queued' end,
               id,created_at,created_at from c"
        ).bind(LEGACY).bind(chat).bind(minutes).bind(kind).bind(attempt).bind(OWNER).execute(pool).await?;
    }
    Ok(())
}

pub(super) async fn preserved(pool: &PgPool) -> Result<Value> {
    Ok(sqlx::query_scalar(
        "select jsonb_build_object(
        'inputs',(select jsonb_agg(jsonb_build_array(to_jsonb(c),to_jsonb(i)) order by c.id)
          from commands c join inputs i on i.command_id=c.id where c.machine_id=$1),
        'samples',(select jsonb_agg(to_jsonb(s) order by s.attempt)
          from go_usage_snapshots s where account='secondary' and source_revision is null))",
    )
    .bind(LEGACY)
    .fetch_one(pool)
    .await?)
}

async fn startup_trials(pool: &PgPool) -> Result {
    sqlx::raw_sql(
        "insert into go_usage_snapshots
         select (jsonb_populate_record(s,jsonb_build_object(
            'id',gen_random_uuid(),'connection_id',gen_random_uuid(),'attempt',8+d,
            'poll_kind','trial','hub_started_at',now()-(10-d)*interval '1 minute',
            'worker_fetched_at',now()-(10-d)*interval '1 minute',
            'hub_received_at',now()-(10-d)*interval '1 minute'))).*
         from go_usage_snapshots s cross join generate_series(1,2) d where account='secondary' and attempt=7;
         update go_usage_poll_state t set latest_attempt=s.attempt,last_success_attempt=s.attempt,
           last_success_fetched_at=s.worker_fetched_at,last_success_received_at=s.hub_received_at,
           next_due_at=s.hub_received_at+interval '5 minutes'
         from go_usage_snapshots s where t.account=s.account and s.account='secondary' and s.attempt=10;"
    ).execute(pool).await?;
    Ok(())
}

fn managed_report(ready: bool) -> GoDeclarations {
    let mut report = declarations();
    for (idx, harness) in ["opencode", "pi"].into_iter().enumerate() {
        let src = &report.sources[idx];
        let available = ready && harness == "pi";
        report.launches.push(pb::GoLaunchDeclaration {
            account: src.account.clone(),
            harness: harness.into(),
            profile_id: src.profile_id.clone(),
            binding_revision: src.binding_revision.clone(),
            catalog_state: if available {
                pb::GoCatalogState::Ready
            } else {
                pb::GoCatalogState::Uncertain
            } as i32,
            models: if available {
                vec![MODEL.into()]
            } else {
                vec![]
            },
            model_details: if available {
                vec![pb::GoLaunchModel {
                    model: MODEL.into(),
                    efforts: vec!["low".into()],
                    default_effort: "low".into(),
                }]
            } else {
                vec![]
            },
        });
    }
    report
}

async fn managed(pool: &PgPool, ready: bool) -> Result {
    let report = managed_report(ready);
    let mut tx = db::begin(pool).await?;
    let at = sqlx::query_scalar("select clock_timestamp()")
        .fetch_one(&mut *tx)
        .await?;
    let outcome = go_declarations::apply_report_declarations_in_tx(
        &mut tx,
        OWNER,
        SOURCE,
        Uuid::now_v7(),
        RESTORE,
        true,
        Some(&report),
        at,
    )
    .await?;
    assert_eq!(
        outcome,
        go_declarations::DeclarationOutcome::Applied {
            sources: 3,
            launches: 2
        }
    );
    tx.commit().await?;
    Ok(())
}

pub(super) async fn setup(
    pool: &PgPool,
    trials: bool,
    inputs: bool,
) -> Result<(
    HubGrpc,
    GoUsageScheduler,
    TestClient,
    tempfile::TempDir,
    Link,
)> {
    seed_rollback(pool).await?;
    if inputs {
        old_inputs(pool).await?;
    }
    db::MIGRATOR.run(pool).await?;
    if trials {
        startup_trials(pool).await?;
    }
    let before = preserved(pool).await?;
    if inputs {
        assert_eq!(before["inputs"].as_array().unwrap().len(), 3);
    }
    assert_eq!(
        before["samples"].as_array().unwrap().len(),
        if trials { 5 } else { 3 }
    );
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
    managed(pool, false).await?;
    managed(pool, true).await?;
    let prepared: bool = sqlx::query_scalar(
        "select not exists(select from go_native_pair_generations)
        and exists(select from go_launch_declarations where account='secondary' and harness='pi'
          and catalog_generation>1 and catalog_state='ready')
        and exists(select from go_launch_declarations where account='main' and harness='opencode'
          and catalog_state='uncertain')",
    )
    .fetch_one(pool)
    .await?;
    assert!(prepared);
    blocked(&preview(&owner, "recovery").await, "catalog_missing");
    let mut link = source(&hub, true).await?;
    scan(&hub, &scheduler, &mut link, &ACCOUNTS).await?;
    assert_eq!(before, preserved(pool).await?);
    Ok((hub, scheduler, owner, dir, link))
}

#[sqlx::test(migrations = false)]
async fn superseded_trial_is_history_only(pool: PgPool) -> Result {
    let (_hub, _scheduler, owner, _dir, _link) = setup(&pool, true, false).await?;
    let view = preview(&owner, "recovery").await;
    assert_eq!(view["blockers"], json!([]));
    sqlx::query(
        "update go_usage_snapshots set source_revision=2 where attempt=9 and account='secondary'",
    )
    .execute(&pool)
    .await?;
    blocked(
        &preview(&owner, "recovery").await,
        "recovery_history_conflict",
    );
    confirm(&owner, &view, "contradiction", true, 409).await;
    Ok(())
}

#[sqlx::test(migrations = false)]
async fn unrelated_legacy_inputs_preserved_but_mixed_scope_blocks(pool: PgPool) -> Result {
    let (_hub, _scheduler, owner, _dir, _link) = setup(&pool, false, true).await?;
    let view = preview(&owner, "recovery").await;
    assert_eq!(view["blockers"], json!([]));
    sqlx::query(
        "insert into go_catalog_generations(machine_id,harness,account,generation)
                 values($1,'opencode','secondary',1)",
    )
    .bind(SOURCE)
    .execute(&pool)
    .await?;
    blocked(&preview(&owner, "recovery").await, "recovery_work");
    confirm(&owner, &view, "mixed", true, 409).await;
    Ok(())
}

#[sqlx::test(migrations = false)]
async fn incomplete_trial_never_proves_current_or_changed_source(pool: PgPool) -> Result {
    let (_hub, _scheduler, owner, _dir, _link) = setup(&pool, true, false).await?;
    let view = preview(&owner, "recovery").await;
    assert_eq!(view["blockers"], json!([]));
    sqlx::raw_sql(
        "create table trials_before as select * from go_usage_snapshots where account='secondary'",
    )
    .execute(&pool)
    .await?;
    for (change, code) in [
        (
            "update go_usage_snapshots set source_revision=null where account='secondary' and attempt=11",
            "recovery_trial",
        ),
        (
            "update go_usage_snapshots set connection_id=(select connection_id from trials_before where attempt=11) where account='secondary' and attempt=9",
            "recovery_history_conflict",
        ),
        (
            "update go_usage_snapshots set connection_id=(select connection_id from trials_before where attempt=9) where account='secondary' and attempt=10",
            "recovery_history_conflict",
        ),
        (
            "update go_usage_snapshots set profile_id=gen_random_uuid() where account='secondary' and attempt=9",
            "recovery_history_conflict",
        ),
        (
            "update go_usage_snapshots set completion_boundary=1 where account='secondary' and attempt=10",
            "recovery_history_conflict",
        ),
        (
            "update go_usage_snapshots set restore_generation=gen_random_uuid() where account='secondary' and attempt=10",
            "recovery_history_conflict",
        ),
        (
            "update go_usage_snapshots set account='alternate' where account='secondary' and attempt=9",
            "recovery_history_conflict",
        ),
    ] {
        sqlx::raw_sql(change).execute(&pool).await?;
        blocked(&preview(&owner, "recovery").await, code);
        confirm(&owner, &view, &Uuid::now_v7().to_string(), true, 409).await;
        sqlx::raw_sql(
            "update go_usage_snapshots s set account=b.account,profile_id=b.profile_id,
          restore_generation=b.restore_generation,connection_id=b.connection_id,
          source_revision=b.source_revision,completion_boundary=b.completion_boundary
          from trials_before b where s.id=b.id",
        )
        .execute(&pool)
        .await?;
    }
    Ok(())
}

#[sqlx::test(migrations = false)]
async fn recent_uncertain_opencode_and_possible_dispatch_block_recovery(pool: PgPool) -> Result {
    let (_hub, _scheduler, owner, _dir, _link) = setup(&pool, false, true).await?;
    let view = preview(&owner, "recovery").await;
    assert_eq!(view["blockers"], json!([]));
    sqlx::raw_sql("create table before_commands as select * from commands")
        .execute(&pool)
        .await?;
    for change in [
        "update commands set completed_at=now() where last_status='acceptance_undetermined'",
        "update commands set dispatch_attempt=1 where dispatch_attempt=0",
        "update commands set stored_at=now() where last_status='withdrawn'",
        "update commands set dispatch_claimed_at=now() where dispatch_attempt=0",
    ] {
        sqlx::raw_sql(change).execute(&pool).await?;
        blocked(&preview(&owner, "recovery").await, "recovery_work");
        confirm(&owner, &view, &Uuid::now_v7().to_string(), true, 409).await;
        sqlx::raw_sql("update commands c set completed_at=b.completed_at,dispatch_attempt=b.dispatch_attempt,
           stored_at=b.stored_at,dispatch_claimed_at=b.dispatch_claimed_at from before_commands b where c.id=b.id").execute(&pool).await?;
    }
    sqlx::query(
        "insert into go_purged_paid_workload(owner_id,subscription,account,unresolved_paid)
        values($1,'opencode','secondary',1)",
    )
    .bind(OWNER)
    .execute(&pool)
    .await?;
    blocked(&preview(&owner, "recovery").await, "recovery_work");
    confirm(&owner, &view, "unclaimed", true, 409).await;
    Ok(())
}

#[sqlx::test(migrations = false)]
async fn recovered_activation_refuses_restored_managed_pi(pool: PgPool) -> Result {
    use crate::{
        go_named::{self, AuthorizedGoChoice, GoPricing, NamedError},
        go_policy::{NamedPolicyOrigin, NamedTurnContext},
        session_tools::go_selection::{AccountIntent, Actor},
    };
    let (hub, scheduler, owner, _dir, mut link) = setup(&pool, false, false).await?;
    let old = connect(&hub, LEGACY, Some("owner"), true).await?;
    let view = preview(&owner, "recovery").await;
    confirm(&owner, &view, "recover", true, 200).await;
    age_round(&pool).await?;
    scheduled(&hub, &scheduler, &mut link, &["main"]).await?;
    restart::retire(&hub, &owner, &link, "other", Uuid::now_v7()).await?;
    restart::retire(&hub, &owner, &old, "owner", Uuid::now_v7()).await?;

    // После снятия usage_source обнаружение возвращает тот же профиль
    // в управляемый каталог. Согласия на нативную связь ещё нет.
    let mut report = pi_report(&hub, &link);
    report.go_native_catalog.as_mut().unwrap().entries.clear();
    report.go_declarations = Some(managed_report(true));
    report.max_attachment_bytes = canterlot_proto::limits::MAX_ATTACHMENT_BYTES;
    report.max_attachments_per_input = canterlot_proto::limits::MAX_ATTACHMENTS_PER_INPUT as u32;
    publish_source(&hub, &link, report).await?;
    sqlx::query("update owners set spawn_whitelist=$2,spawn_whitelist_revision=1 where id=$1")
        .bind(OWNER)
        .bind(json!([{"harness":"pi","model":MODEL}]))
        .execute(&pool)
        .await?;
    scheduled(&hub, &scheduler, &mut link, &[B]).await?;
    assert_eq!(history(&pool).await?, (3, 1, 1, 1));
    let eligible: bool = sqlx::query_scalar(
        "select exists(select from go_usage_snapshots where account='secondary' and poll_kind='named'
            and rolling_percent=21 and weekly_percent=22 and monthly_percent=23)
         and not exists(select from go_native_owner_approvals)",
    )
    .fetch_one(&pool)
    .await?;
    assert!(eligible);
    let launch = go_declarations::load_launch_set_in_tx(
        &mut *pool.acquire().await?,
        OWNER,
        SOURCE,
        link.id,
        RESTORE,
        "pi",
        B,
    )
    .await?
    .unwrap();
    assert_eq!(launch.account_revision, 1);
    let choice = AuthorizedGoChoice::new(
        OWNER,
        SOURCE,
        "pi",
        B,
        launch.profile_id,
        launch.binding_revision,
        launch.account_revision,
        launch.catalog_generation,
        MODEL,
        GoPricing::Paid,
    );
    let response = owner
        .send(
            Method::POST,
            "/api/v1/conversations",
            Some("explicit-managed"),
            Some(json!({
                "machine_id":SOURCE,"harness":"pi","model":MODEL,"effort":"low",
                "workdir":"/tmp/synthetic","permission_mode":"bypass","start":true,
                "instruction_profile":"clean","go_intent":{"kind":"explicit","account":B}
            })),
        )
        .await;
    let body: Value = response.json();
    assert_eq!(response.status.as_u16(), 422, "{body}");
    assert_eq!(body["error"]["code"], "no_executor_available", "{body}");

    // Ранее выбранный точный профиль также проверяется при привязке чата.
    let chat = testkit::seed_conversation(&pool, OWNER, SOURCE).await;
    sqlx::query("update conversations set harness='pi',model=$2 where id=$1")
        .bind(chat)
        .bind(MODEL)
        .execute(&pool)
        .await?;
    let mut tx = db::begin(&pool).await?;
    let turn = NamedTurnContext::placement(
        OWNER,
        Actor::Owner,
        NamedPolicyOrigin::NewChat,
        &AccountIntent::Explicit(B.into()),
        None,
    )?;
    let ctx =
        crate::go_owner::named_context(&mut tx, &hub.registry, SOURCE, hub.limits.stale_after)
            .await?
            .with_turn(Some(turn));
    let now = sqlx::query_scalar("select clock_timestamp()")
        .fetch_one(&mut *tx)
        .await?;
    let result = go_named::bind_chat_in_tx(&mut tx, OWNER, chat, &choice, now, &ctx).await;
    assert!(
        matches!(result, Err(NamedError::PairConflict("native_recovery"))),
        "{result:?}"
    );
    let untouched: bool = sqlx::query_scalar(
        "select not exists(select from go_chat_bindings)
         and not exists(select from quota_turn_assignments)
         and not exists(select from quota_dispatch_assignments)
         and not exists(select from commands) and not exists(select from executions)",
    )
    .fetch_one(&mut *tx)
    .await?;
    assert!(untouched);
    assert!(link.commands.is_empty());
    Ok(())
}
