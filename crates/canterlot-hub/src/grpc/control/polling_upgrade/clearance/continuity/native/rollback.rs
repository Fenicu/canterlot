//! Один архив до обновления. Проверяем старые данные до запуска фоновых задач,
//! затем заново проходим подтверждения на каждой из двух независимых баз.
use super::*;
use crate::session_tools::routing;

const AUTO: &str = "/api/v1/conversations/go-native-auto";
const MANUAL: &str = "/api/v1/conversations/go-native";
const PAIR: &str = "/api/v1/go-accounts/native-pair";

async fn populate(pool: &PgPool) -> Result {
    seed(pool, false).await?;
    let mut tx = db::begin(pool).await?;
    sqlx::query(
        "insert into conversations(id,owner_id,machine_id,harness,workdir,title,model,permission_mode)
         select gen_random_uuid(),$1,$2,h,'/tmp/synthetic',title,$3,'bypass'
         from (values ('pi','ordinary'),('opencode','stopped')) t(h,title)",
    )
    .bind(OWNER)
    .bind(LEGACY)
    .bind(MODEL)
    .execute(&mut *tx).await?;
    sqlx::raw_sql(
        "insert into executions(id,conversation_id,generation,state)
         select gen_random_uuid(),id,1,case title when 'stopped' then 'stopped' else 'running' end
         from conversations;
         insert into queue_state(conversation_id,closed) select id,title='stopped' from conversations;
         insert into conversation_derived(conversation_id,activity_state)
         select id,case title when 'stopped' then 'stopped' else 'idle' end from conversations;
         insert into blocks(block_id,execution_id,conversation_id,kind,state,rev,created_seq,content)
         select gen_random_uuid(),e.id,c.id,'text','final',1,1,'history '||c.title
         from executions e join conversations c on c.id=e.conversation_id;
         insert into schedules(id,owner_id,name,cron,timezone,target,prompt,next_fire_at)
         select gen_random_uuid(),owner_id,'daily','0 9 * * *','UTC',
           jsonb_build_object('kind','existing_session','conversation_id',id),'summary',
           now()+interval '1 day' from conversations where title='ordinary';
         insert into limit_snapshots(provider,account,machine_id,execution_id,source,window_kind,
             used_permille,resets_at,observed_at)
         select 'opencode','owner',c.machine_id,e.id,'session','five_hour',
             case title when 'ordinary' then 730 else 750 end,five_hour_resets_at,
             five_hour_observed_at-interval '2 minutes'
         from executions e join conversations c on e.conversation_id=c.id cross join provider_limits;
         insert into limit_snapshots(provider,account,machine_id,source,window_kind,
             used_permille,resets_at,observed_at)
         select provider,account,m.id,'poll','five_hour',five_hour_used_permille,
             five_hour_resets_at,five_hour_observed_at
         from provider_limits cross join machines m where m.name='machine-b';
         insert into go_account_permissions(owner_id,provider,account)
         select id,'opencode','disabled' from owners;
         insert into go_account_revisions(machine_id,account,revision)
         select id,'disabled',1 from machines where name='machine-b';
         insert into go_profile_sources(machine_id,account,profile_id,binding_revision,source_state,
             account_revision,connection_id,restore_generation)
         select m.id,'disabled',gen_random_uuid(),gen_random_uuid(),'missing',1,gen_random_uuid(),
             i.restore_generation from machines m cross join installation i where m.name='machine-b';
         insert into go_selection_settings(owner_id) select id from owners;"
    ).execute(&mut *tx).await?;
    let policy: routing::Policy = serde_json::from_value(json!({
        "task_types":{"shared":{"title":"Synthetic route","isolated":false,"expected_minutes":35,
        "candidates":[{"harness":"pi","model":MODEL,"effort":"low"},
                      {"harness":"opencode","model":MODEL,"effort":"low"}]}},
        "providers":{"opencode":{"max_weekly_percent":100,"max_monthly_percent":100,"max_five_hour_percent":100}}
    }))?;
    sqlx::query("update owners set spawn_whitelist=$1,spawn_whitelist_revision=1")
        .bind(json!([{"harness":"pi","model":MODEL},{"harness":"opencode","model":MODEL}]))
        .execute(&mut *tx)
        .await?;
    routing::save_policy(&mut tx, OWNER, Some(&policy), None).await?;
    tx.commit().await?;
    Ok(())
}

// Сравниваем все старые столбцы, включая времена, указатели попыток и права.
// У новых столбцов отдельно проверяем безопасные начальные значения.
async fn snapshot(pool: &PgPool, version: i64) -> Result<Value> {
    let ledger: (i64, i64, bool) =
        sqlx::query_as("select max(version),count(*),bool_and(success) from _sqlx_migrations")
            .fetch_one(pool)
            .await?;
    let count = db::MIGRATOR.iter().filter(|m| m.version <= version).count();
    assert_eq!(ledger, (version, count as i64, true));
    let state: Value = sqlx::query_scalar(
        "select jsonb_build_object(
        'ledger',(select jsonb_agg(to_jsonb(t) order by version) from _sqlx_migrations t where version<=213),
        'owner',(select to_jsonb(t) from owners t),
        'installation',(select to_jsonb(t) from installation t),
        'machines',(select jsonb_agg(to_jsonb(t) order by id) from machines t),
        'chats',(select jsonb_agg(to_jsonb(t) order by title) from conversations t),
        'executions',(select jsonb_agg(to_jsonb(t) order by state) from executions t),
        'blocks',(select jsonb_agg(to_jsonb(t) order by content) from blocks t),
        'queue',(select jsonb_agg(to_jsonb(t)-array['journal_fatal_pause','auto_resume_arm_revision',
           'auto_resume_cancel_revision'] order by conversation_id) from queue_state t),
        'schedule',(select to_jsonb(t)-array['go_native_choice','visible_revision'] from schedules t),
        'permissions',(select to_jsonb(t) from go_account_permissions t),
        'settings',(select to_jsonb(t) from go_selection_settings t),
        'usage',(select jsonb_agg(to_jsonb(t) order by id) from limit_snapshots t),
        'limits',(select to_jsonb(t)-array['kimi_five_hour_exact_poll_written_at',
           'kimi_monthly_exact_poll_written_at','kimi_exhaustion_selection_changed_at'] from provider_limits t),
        'sources',(select jsonb_agg(to_jsonb(t)-'declaration_lineage' order by account) from go_profile_sources t),
        'attempts',(select jsonb_agg(to_jsonb(t)-array['attempt_provenance_attempt','attempt_poll_kind',
           'attempt_activation_epoch','attempt_confirmation_id','attempt_source_revision','last_selected_profile_id']
           order by account) from go_usage_poll_state t),
        'trials',(select jsonb_agg(to_jsonb(t)-array['poll_kind','activation_epoch','confirmation_id',
           'source_revision'] order by account) from go_usage_snapshots t))"
    ).fetch_one(pool).await?;
    for (name, n) in [
        ("chats", 2),
        ("executions", 2),
        ("blocks", 2),
        ("queue", 2),
        ("usage", 3),
        ("sources", 4),
        ("attempts", 3),
        ("trials", 3),
    ] {
        assert_eq!(state[name].as_array().unwrap().len(), n, "{name}");
    }
    assert_eq!(state["executions"][1]["state"], "stopped");
    assert_eq!(state["limits"]["five_hour_used_permille"], 790);
    assert_eq!(state["permissions"]["auto_enabled"], false);
    assert_eq!(state["permissions"]["delegates_allowed"], false);
    assert_eq!(state["sources"][0]["source_state"], "missing");
    assert_eq!(state["settings"]["turn_cost"], 5);
    assert_eq!(state["schedule"]["enabled"], true);
    assert_eq!(state["schedule"]["go_intent"], Value::Null);
    assert_eq!(state["schedule"]["go_account"], Value::Null);
    if version == 213 {
        assert!(
            sqlx::query_scalar::<_, bool>(
                "select to_regclass('go_native_owner_approvals') is null"
            )
            .fetch_one(pool)
            .await?
        );
    } else {
        let safe:bool=sqlx::query_scalar(
            "select not exists(select from go_native_owner_approvals)
             and not exists(select from go_native_reservations)
             and not exists(select from go_confirmed_source_pins)
             and not exists(select from go_legacy_retirement)
             and not exists(select from quota_pair_lifecycle)
             and not exists(select from schedules where go_native_choice is not null
                 or visible_revision <> greatest(revision, 1))
             and not exists(select from queue_state where journal_fatal_pause
                 or auto_resume_arm_revision<>0 or auto_resume_cancel_revision<>0)
             and not exists(select from go_usage_snapshots where poll_kind is not null or activation_epoch is not null)
             and (select count(*)=2 from go_legacy_drain where account='' and historical and untracked)"
        ).fetch_one(pool).await?;
        assert!(safe);
    }
    use sha2::{Digest, Sha256};
    let hash = crate::attachments::blobstore::hex(&Sha256::digest(serde_json::to_vec(&state)?));
    println!(
        "schema={version} ledger={count} chats=2 stopped=1 blocks=2 owner_history=3 trials=3 disabled=1 schedules=1 old_columns_sha256={hash}"
    );
    Ok(state)
}

fn route() -> Value {
    json!({"kind":"native_auto","machine_id":SOURCE,"task_type":"shared","model":MODEL,
           "effort":"low","workdir":"/tmp/synthetic","permission_mode":"bypass"})
}

async fn post(owner: &TestClient, path: &str, body: Value, status: u16) -> Value {
    let res = owner
        .send(
            Method::POST,
            path,
            Some(&Uuid::now_v7().to_string()),
            Some(body),
        )
        .await;
    assert_eq!(
        res.status.as_u16(),
        status,
        "{path} detail={}",
        res.json::<Value>()["error"]["details"]["detail"]
    );
    res.json()
}

async fn consent(owner: &TestClient, label: &str, action: &str) {
    let view = inventory(owner).await;
    let pair = view["native_pairs"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["usage_source"] == label)
        .unwrap();
    assert_eq!(pair["owner_auto_allowed"], false);
    assert_eq!(pair["delegate_auto_allowed"], false);
    assert!(pair["live_revision"].is_string());
    let res = owner
        .send(
            Method::PUT,
            PAIR,
            Some(&Uuid::now_v7().to_string()),
            Some(json!({"action":action,"revision":pair["live_revision"]})),
        )
        .await;
    assert_eq!(res.status.as_u16(), 204);
}

async fn preview(owner: &TestClient, label: &str, index: usize, reason: &str) {
    let view = inventory(owner).await;
    choices(&view, true);
    for row in view["native_choices"].as_array().unwrap() {
        assert_eq!(
            row["owner_auto_allowed"] == true,
            row["label"] == "secondary" || index == 1
        );
    }
    let choice = post(owner, &format!("{AUTO}/preview"), route(), 200).await;
    assert_eq!(choice["label"], label);
    assert_eq!(choice["candidate_index"], index);
    assert_eq!(choice["reason"], reason);
}

struct Previous {
    proof: RetirementCheck,
    manual: Value,
}

async fn upgrade_and_check(pool: &PgPool, before: &Value) -> Result {
    db::MIGRATOR.run(pool).await?;
    assert_eq!(
        &snapshot(pool, db::MIGRATOR.iter().last().unwrap().version).await?,
        before
    );
    assert!(ReleaseGates::RELEASE.go_native_execution());
    Ok(())
}

async fn check_route(pool: &PgPool, previous: Option<Previous>) -> Result<Previous> {
    let (hub, scheduler, owner, _dir) = setup(pool).await;
    let at = sqlx::query_scalar("select clock_timestamp()")
        .fetch_one(pool)
        .await?;
    assert_eq!(scheduler.startup_invalidate(at).await?, 1);
    let mut link = source(&hub, true).await?;
    let mut old = connect(&hub, LEGACY, Some("owner"), true).await?;
    scan(&hub, &scheduler, &mut link, &ACCOUNTS).await?;
    for label in PAIRS {
        register(&hub, &owner, label).await?;
    }
    let current = observation(&hub, SOURCE).await?;
    if let Some(prior) = &previous {
        assert!(!verify(&hub, prior.proof.clone()).await?);
    }
    assert!(verify(&hub, current.clone()).await?);
    scan(&hub, &scheduler, &mut link, &[]).await?;
    let blocked = inventory(&owner).await;
    choices(&blocked, false);
    assert!(
        blocked["native_pairs"]
            .as_array()
            .unwrap()
            .iter()
            .all(|p| p["live_revision"].is_null())
    );
    post(&owner, AUTO, route(), 409).await;
    assert!(link.commands.is_empty() && old.commands.is_empty());
    println!("partial history: named polls=0 live revisions=0 Auto=409");

    isolated_owner(&hub, &old).await?;
    refresh(&hub, &mut old, at, true).await?;
    scan(&hub, &scheduler, &mut link, &PAIRS).await?;
    for label in PAIRS {
        consent(&owner, label, "confirm").await;
    }
    paid(pool, &hub, &link, false).await?;
    choices(&inventory(&owner).await, false);
    scan(&hub, &scheduler, &mut link, &PAIRS).await?;
    paid(pool, &hub, &link, true).await?;
    let ready = inventory(&owner).await;
    choices(&ready, true);
    let rows = ready["native_choices"].as_array().unwrap();
    assert!(rows.iter().all(|r| r["owner_auto_allowed"] != true));
    let denied = post(&owner, AUTO, route(), 409).await;
    assert_eq!(
        denied["error"]["details"]["detail"],
        "native_auto_consent_required"
    );
    if let Some(prior) = previous {
        post(&owner, MANUAL, prior.manual, 409).await;
        println!("re-upgrade: prior retirement and prior manual choice rejected");
    }
    let counts: (i64, i64, i64) = sqlx::query_as(
        "select (select count(*) from go_native_owner_approvals where auto_revision=0
           and owner_auto_grant_id is null and delegate_auto_grant_id is null and delegation_grant_id is null),
           (select count(*) from go_native_reservations),(select count(*) from commands)"
    ).fetch_one(pool).await?;
    assert_eq!(counts, (2, 0, 0));
    let choice = rows.iter().find(|r| r["label"] == "secondary").unwrap();
    let manual = json!({"machine_id":SOURCE,"label":choice["label"],"revision":choice["revision"],
        "harness":choice["harness"],"model":MODEL,"effort":"low",
        "workdir":"/tmp/synthetic","permission_mode":"bypass"});
    let receipt = post(&owner, MANUAL, manual.clone(), 201).await;
    assert_eq!(receipt["started"], false);

    // У main больше остаток, но только secondary получил разрешение.
    consent(&owner, "secondary", "grant_owner_auto").await;
    preview(&owner, "secondary", 0, "only_eligible_profile").await;
    let sole = post(&owner, AUTO, route(), 201).await;
    assert_eq!(sole["label"], "secondary");
    assert_eq!(sole["candidate_index"], 0);
    assert_eq!(sole["started"], false);
    consent(&owner, "main", "grant_owner_auto").await;
    preview(&owner, "main", 1, "highest_headroom").await;
    let selected = post(&owner, AUTO, route(), 201).await;
    assert_eq!(selected["label"], "main");
    assert_eq!(selected["candidate_index"], 1);
    assert_eq!(selected["started"], false);
    let pins: (bool, i64, i64, i64) = sqlx::query_as(
        "select exists(select from go_native_reservations where conversation_id=$1
           and start_anchor and authority_selection='explicit' and harness='pi'),
        (select count(*) from go_native_reservations r join go_native_owner_approvals a
           on a.owner_auto_grant_id=(r.provenance #>> '{auto_selection,grant}')::uuid
           where r.start_anchor and r.authority_selection='auto' and r.authority_actor='owner'
             and ((r.conversation_id=$2 and r.harness='opencode' and a.usage_source='main')
               or (r.conversation_id=$3 and r.harness='pi' and a.usage_source='secondary'))),
        (select count(*) from quota_turn_assignments),(select count(*) from go_native_reservations)"
    ).bind(serde_json::from_value::<Uuid>(receipt["conversation_id"].clone())?)
     .bind(serde_json::from_value::<Uuid>(selected["conversation_id"].clone())?)
     .bind(serde_json::from_value::<Uuid>(sole["conversation_id"].clone())?)
     .fetch_one(pool).await?;
    assert_eq!(pins, (true, 2, 0, 3));
    println!(
        "manual secondary=201 before Auto consent, sole permitted secondary=0, both main=1, Auto=201 each anchors=3 charged turns=0"
    );
    // Утрата обязательного доказательства закрывает выбор при сохранённых согласиях.
    observation(&hub, LEGACY).await?;
    choices(&inventory(&owner).await, false);
    paid(pool, &hub, &link, false).await?;
    post(&owner, AUTO, route(), 409).await;
    post(&owner, MANUAL, manual.clone(), 409).await;
    Ok(Previous {
        proof: current,
        manual,
    })
}

#[sqlx::test(migrations = false)]
async fn populated_upgrade_rechecks_route_after_rollback(pool: PgPool) -> Result {
    old_schema().run(&pool).await?;
    populate(&pool).await?;
    let before = snapshot(&pool, 213).await?;
    let dir = tempfile::tempdir()?;
    let archive = dir.path().join("pre-upgrade.dump");
    let disposable = dump_if_enabled(&pool, &archive).await?;
    if disposable {
        assert!(
            tokio::process::Command::new("pg_restore")
                .arg("--list")
                .arg(&archive)
                .stdout(std::process::Stdio::null())
                .status()
                .await?
                .success()
        );
        println!("pre-upgrade archive list verified");
    }
    upgrade_and_check(&pool, &before).await?;
    if disposable {
        // Отдельная чистая копия для запуска прежнего хаба на том же архиве.
        let service = restore(&pool, &archive).await?;
        assert_eq!(snapshot(&service, 213).await?, before);
        println!(
            "rollback_service_db={}",
            service.connect_options().get_database().unwrap()
        );
    }
    let previous = check_route(&pool, None).await?;
    if disposable {
        let copy = restore(&pool, &archive).await?;
        assert_eq!(snapshot(&copy, 213).await?, before);
        upgrade_and_check(&copy, &before).await?;
        check_route(&copy, Some(previous)).await?;
    }
    Ok(())
}
