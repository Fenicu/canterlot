//! Переход через последнюю схему 1.79.0. Наблюдаем выдачу в очередях Control,
//! поскольку ответ на ручное обновление подтверждает только запись спроса.

use super::{
    HubGrpc, LegacySuppressionSync, acknowledge_legacy_suppression, legacy_suppression_if_changed,
};
use crate::{
    crunch::{self, OwnerPollTarget, PollRequest},
    db, go_declarations, go_sources, go_usage,
    go_usage::{GoUsageScheduler, GoUsageSchedulerConfig, legacy_drain},
    installation::Installation,
    limits, session,
};
use canterlot_proto::{
    limits::{CAPABILITY_GO_LEGACY_SUPPRESSION_ACK_V1, valid_go_legacy_drain, valid_go_usage_poll},
    release::ReleaseGates,
    worker::v1::{
        ControlDown, GoDeclarations, GoSourceDeclaration, GoSourceState, GoUsagePoll,
        GoUsagePollResult, GoUsagePollSuccess, GoUsagePollWindow, GoUsageWindowStatus,
        control_down::Msg,
    },
};
use chrono::{DateTime, Duration, Utc};
use sqlx::PgPool;
use std::collections::BTreeSet;
use uuid::Uuid;

mod clearance;

type Result<T = ()> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;

const OWNER: Uuid = Uuid::from_u128(1);
const SOURCE: Uuid = Uuid::from_u128(2);
const LEGACY: Uuid = Uuid::from_u128(3);
const RESTORE: Uuid = Uuid::from_u128(4);
const OLD_LINK: Uuid = Uuid::from_u128(5);
const ACCOUNTS: [&str; 3] = ["main", "secondary", "trial"];

fn declarations() -> GoDeclarations {
    GoDeclarations {
        schema_version: canterlot_proto::go_declarations::SCHEMA_VERSION,
        sources: ACCOUNTS
            .iter()
            .enumerate()
            .map(|(i, account)| GoSourceDeclaration {
                account: account.to_string(),
                profile_id: Uuid::from_u128(100 + i as u128).to_string(),
                binding_revision: Uuid::from_u128(200 + i as u128).to_string(),
                source_state: GoSourceState::Ready as i32,
            })
            .collect(),
        launches: vec![],
    }
}

async fn report(pool: &PgPool, connection: Uuid, now: DateTime<Utc>) -> Result {
    let mut tx = db::begin(pool).await?;
    let outcome = go_declarations::apply_report_declarations_in_tx(
        &mut tx,
        OWNER,
        SOURCE,
        connection,
        RESTORE,
        true,
        Some(&declarations()),
        now,
    )
    .await?;
    assert_eq!(
        outcome,
        go_declarations::DeclarationOutcome::Applied {
            sources: 3,
            launches: 0
        }
    );
    if connection != OLD_LINK {
        go_usage::reconcile_declared_sources_in_tx(&mut tx, OWNER, SOURCE, &[], now).await?;
    }
    tx.commit().await?;
    Ok(())
}

async fn seed(pool: &PgPool, named: bool) -> Result {
    let at: DateTime<Utc> = sqlx::query_scalar("select clock_timestamp() - interval '20 minutes'")
        .fetch_one(pool)
        .await?;
    sqlx::query("insert into owners(id) values($1)")
        .bind(OWNER)
        .execute(pool)
        .await?;
    sqlx::query(
        "insert into installation(installation_id, restore_generation, owner_id)
        values(gen_random_uuid(), $1, $2)",
    )
    .bind(RESTORE)
    .bind(OWNER)
    .execute(pool)
    .await?;
    for (id, name, account) in [
        (SOURCE, "machine-a", named.then_some("main")),
        (LEGACY, "machine-b", Some("owner")),
    ] {
        sqlx::query(
            "insert into machines(id,owner_id,name,cj_journal_id,reported_at,pending_enrollment)
            values($1,$2,$3,gen_random_uuid(),$4,false)",
        )
        .bind(id)
        .bind(OWNER)
        .bind(name)
        .bind(at)
        .execute(pool)
        .await?;
        if let Some(account) = account {
            sqlx::query(
                "insert into machine_harnesses(machine_id,harness,provider,title,account)
                values($1,'opencode','opencode','Synthetic',$2)",
            )
            .bind(id)
            .bind(account)
            .execute(pool)
            .await?;
        }
    }
    sqlx::query("insert into provider_limits(provider,account,five_hour_used_permille,
        five_hour_resets_at,five_hour_observed_at) values('opencode','owner',790,$1::timestamptz+interval '4 hours',$1)")
        .bind(at).execute(pool).await?;
    report(pool, OLD_LINK, at).await?;
    // У main следующий опрос оборвался, у secondary осталась последняя
    // удачная тройка после временной ошибки. У trial нет публикации в лимитах.
    sqlx::query("insert into go_usage_snapshots
        (id,owner_id,account,source_machine_id,connection_id,restore_generation,profile_id,
         binding_revision,attempt,hub_started_at,worker_fetched_at,hub_received_at,completion_boundary,
         rolling_status,rolling_percent,rolling_resets_at,weekly_status,weekly_percent,weekly_resets_at,
         monthly_status,monthly_percent,monthly_resets_at)
        select gen_random_uuid(),$1,account,machine_id,connection_id,restore_generation,profile_id,
               binding_revision,7,$2::timestamptz,$2,$2,0,'ok',n,$2+interval '4 hours','ok',n+1,$2+interval '6 days',
               'ok',n+2,$2+interval '28 days'
        from go_profile_sources join (values('main',11),('secondary',41),('trial',71)) v(account,n)
        using(account)").bind(OWNER).bind(at).execute(pool).await?;
    sqlx::query("insert into go_usage_poll_state
        (owner_id,account,source_machine_id,source_profile_id,source_binding_revision,latest_attempt,
         last_success_attempt,last_success_fetched_at,last_success_received_at,next_due_at)
        select owner_id,account,source_machine_id,profile_id,binding_revision,attempt,attempt,
               worker_fetched_at,hub_received_at,hub_received_at+interval '5 minutes'
        from go_usage_snapshots").execute(pool).await?;
    sqlx::query(
        "update go_usage_poll_state set latest_attempt=8,outstanding_attempt=8,
        attempt_machine_id=source_machine_id,attempt_profile_id=source_profile_id,
        attempt_binding_revision=source_binding_revision,attempt_connection_id=$1,
        attempt_restore_generation=$2,attempt_cutoff=0,attempt_started_at=clock_timestamp(),
        attempt_reply_deadline=clock_timestamp()+interval '30 seconds',pending_refresh=true
        where account='main'",
    )
    .bind(OLD_LINK)
    .bind(RESTORE)
    .execute(pool)
    .await?;
    sqlx::query("update go_usage_poll_state set latest_attempt=8,last_failure_attempt=8,
        last_failure_at=last_success_received_at+interval '5 minutes',last_failure_code='wire_server_error',
        next_due_at=last_success_received_at+interval '10 minutes' where account='secondary'")
        .execute(pool).await?;
    if named {
        sqlx::query("insert into quota_pair_lifecycle
            (owner_id,provider,account,mode,origin,converted_at,confirmation_id,polling_machine_id)
            select owner_id,provider,account,'named',case account when 'main' then 'converted' else 'fresh' end,
                   hub_started_at-interval '1 hour',gen_random_uuid(),source_machine_id
            from go_usage_snapshots where account<>'trial'").execute(pool).await?;
        sqlx::query(
            "insert into quota_pair_legacy_scopes(owner_id,provider,account,machine_id,harness)
            values($1,'opencode','main',$2,'opencode')",
        )
        .bind(OWNER)
        .bind(SOURCE)
        .execute(pool)
        .await?;
        sqlx::query(
            "insert into provider_limits(provider,account,
            five_hour_used_permille,five_hour_resets_at,five_hour_observed_at,
            weekly_used_permille,weekly_resets_at,weekly_observed_at,
            monthly_used_permille,monthly_resets_at,monthly_observed_at)
            select provider,account,rolling_percent*10,rolling_resets_at,worker_fetched_at,
                   weekly_percent*10,weekly_resets_at,worker_fetched_at,
                   monthly_percent*10,monthly_resets_at,worker_fetched_at
            from go_usage_snapshots where account<>'trial'",
        )
        .execute(pool)
        .await?;
        sqlx::query("insert into limit_snapshots(provider,account,machine_id,source,window_kind,
            used_permille,resets_at,observed_at,received_at)
            select provider,account,source_machine_id,'poll',kind,used*10,reset,worker_fetched_at,hub_received_at
            from go_usage_snapshots cross join lateral (values('five_hour',rolling_percent,rolling_resets_at),
                ('weekly',weekly_percent,weekly_resets_at),('monthly',monthly_percent,monthly_resets_at)
            ) w(kind,used,reset) where account<>'trial'").execute(pool).await?;
    }
    Ok(())
}

struct Link {
    id: Uuid,
    lease: session::ControlLease,
    _data: session::DataLease,
    commands: tokio::sync::mpsc::Receiver<ControlDown>,
}

async fn open_link(
    hub: &HubGrpc,
    machine: Uuid,
    id: Uuid,
    account: Option<&str>,
    ack: bool,
) -> Result<Link> {
    let registry = &hub.registry;
    let (lease, commands) = registry.register(machine, id, vec![]).unwrap();
    let mut caps = vec![
        session::CAPABILITY_PILOT_V1.to_owned(),
        session::CAPABILITY_GO_DECLARATIONS_V1.to_owned(),
        session::CAPABILITY_GO_USAGE_POLL_V1.to_owned(),
        session::CAPABILITY_GO_LEGACY_SUPPRESSION_V1.to_owned(),
    ];
    if ack {
        caps.push(CAPABILITY_GO_LEGACY_SUPPRESSION_ACK_V1.into());
        caps.push(canterlot_proto::limits::CAPABILITY_GO_LEGACY_SHUTDOWN_V1.into());
    }
    registry.accept_control(&lease, &caps).unwrap();
    let data = registry.attach_data(machine, id, &[]).unwrap();
    let scopes: Vec<_> = account
        .into_iter()
        .map(|a| ("opencode".to_owned(), a.to_owned()))
        .collect();
    let generation = registry
        .set_report_scope(
            machine,
            id,
            registry.begin_report_apply(machine, id),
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
            .finish_report_scope_update_and_send(machine, id, generation, &scopes, vec![])
            .await,
        session::SnapshotFinish::Sent(0)
    ));
    if let Some(account) = account {
        registry.set_legacy_go_account(&lease, account).await;
    }
    Ok(Link {
        id,
        lease,
        _data: data,
        commands,
    })
}

async fn connect(hub: &HubGrpc, machine: Uuid, account: Option<&str>, ack: bool) -> Result<Link> {
    let link = open_link(hub, machine, Uuid::now_v7(), account, ack).await?;
    let registry = &hub.registry;
    let Link { id, lease, .. } = &link;
    let id = *id;
    let mut sent = LegacySuppressionSync::default();
    let down = legacy_suppression_if_changed(hub, OWNER, lease, account, &mut sent).await?;
    match down.and_then(|m| m.msg) {
        Some(Msg::GoLegacyDrain(request)) => {
            assert!(ack && valid_go_legacy_drain(&request));
            assert_eq!(account, Some("main"));
            assert_eq!(request.account, "main");
            assert_eq!(request.connection_id, id.to_string());
            assert_eq!(sent.request.as_ref(), Some(&request));
            assert!(acknowledge_legacy_suppression(hub, OWNER, lease, &request).await?);
            println!("drain main ACK accepted");
        }
        Some(Msg::GoLegacySuppression(status)) => {
            assert_eq!(account, Some(status.account.as_str()));
            assert_eq!(status.suppressed, machine == SOURCE);
            assert!(!ack || machine == LEGACY);
            if !status.suppressed {
                registry.mark_legacy_go_status_allowed(lease);
            }
            println!("legacy {} suppressed={}", status.account, status.suppressed);
        }
        None => assert!(account.is_none()),
        _ => panic!("unexpected suppression message"),
    }
    assert!(
        legacy_suppression_if_changed(hub, OWNER, lease, account, &mut sent)
            .await?
            .is_none()
    );
    Ok(link)
}

fn reply(poll: &GoUsagePoll, at: DateTime<Utc>, used: u32) -> GoUsagePollResult {
    let window = |offset: u32, delay: Duration| {
        Some(GoUsagePollWindow {
            status: GoUsageWindowStatus::Ok as i32,
            percent: Some(used + offset),
            resets_at_seconds: (at + delay).timestamp() as u64,
            resets_at_nanos: 0,
        })
    };
    GoUsagePollResult {
        account: poll.account.clone(),
        profile_id: poll.profile_id.clone(),
        binding_revision: poll.binding_revision.clone(),
        connection_id: poll.connection_id.clone(),
        restore_generation: poll.restore_generation.clone(),
        attempt: poll.attempt,
        success: Some(GoUsagePollSuccess {
            fetched_at_ms: at.timestamp_millis() as u64,
            rolling: window(0, Duration::hours(4)),
            weekly: window(1, Duration::days(6)),
            monthly: window(2, Duration::days(28)),
        }),
        failure: None,
    }
}

async fn inspect(hub: &HubGrpc, now: DateTime<Utc>) -> Result {
    let inventory = go_sources::inventory(&hub.pool, OWNER, now, &hub.limits).await?;
    assert!(inventory.native_choices.is_none());
    let mut conn = hub.pool.acquire().await?;
    let shown =
        limits::shown_with_readings(&mut conn, OWNER, Some("opencode"), None, now, &hub.limits)
            .await?;
    for view in inventory.accounts {
        let account = &view.account;
        let row = shown.iter().find(|row| row.account == *account);
        if account == "owner" {
            assert!(view.windows.is_none());
            let legacy = row.unwrap();
            assert!(legacy.subscription.is_none());
            println!(
                "owner legacy used_permille={}",
                legacy.five_hour.as_ref().unwrap().used_permille
            );
            continue;
        }
        let windows = view.windows.unwrap();
        let used = [windows.five_hour, windows.weekly, windows.monthly]
            .map(|w| w.unwrap().used_permille / 10);
        let subscription = row.and_then(|r| r.subscription.as_ref());
        let remaining = subscription.map(|s| {
            [&s.five_hour, &s.weekly, &s.monthly].map(|w| w.as_ref().map(|w| w.remaining_percent))
        });
        let named = view.lifecycle.mode == go_sources::GoPairLifecycleMode::Named;
        assert_eq!(subscription.is_some(), named);
        let snapshot = go_usage::load_latest_snapshot_in_tx(&mut conn, OWNER, account)
            .await?
            .unwrap();
        assert_eq!(
            used,
            [snapshot.rolling, snapshot.weekly, snapshot.monthly].map(|w| u16::from(w.percent))
        );
        assert_eq!(
            view.poll.age_seconds,
            Some((now - snapshot.hub_started_at).num_seconds())
        );
        if let Some(s) = subscription {
            assert!(s.source_available);
            if go_usage::has_current_named_provenance_in_tx(
                &mut conn,
                OWNER,
                account,
                snapshot.attempt,
            )
            .await?
            {
                assert_eq!(remaining, Some(used.map(|n| Some(100 - n as u8))));
            }
        }
        println!(
            "{account} inventory={:?} attempt={} used={used:?} age={:?} retained={} limits={remaining:?}",
            view.evidence, snapshot.attempt, view.poll.age_seconds, view.poll.last_good_retained
        );
    }
    Ok(())
}

async fn round(
    hub: &HubGrpc,
    scheduler: &GoUsageScheduler,
    now: DateTime<Utc>,
    main_scope: bool,
    ack: bool,
    step: u32,
) -> Result {
    let mut source = connect(hub, SOURCE, main_scope.then_some("main"), ack).await?;
    let mut legacy = connect(hub, LEGACY, Some("owner"), ack).await?;
    report(&hub.pool, source.id, now).await?;
    let drains: Vec<(String, bool, bool, bool, bool)> = sqlx::query_as(
        "select account,historical,untracked,request_id is not null,drained_epoch is not null
         from go_legacy_drain order by machine_id,account",
    )
    .fetch_all(&hub.pool)
    .await?;
    println!("drains (account,historical,untracked,pending,drained)={drains:?}");
    let clean = drains.iter().all(|d| !d.1);
    let candidates = {
        let mut conn = hub.pool.acquire().await?;
        go_usage::poll_scan_page_in_tx(&mut conn, now, None, 10).await?
    };
    assert_eq!(candidates.len(), 3);
    let mut ready = BTreeSet::new();
    for c in &candidates {
        assert_eq!(c.source_machine_id, Some(SOURCE));
        let mut tx = db::begin(&hub.pool).await?;
        go_usage::lock_poll_pair_in_tx(&mut tx, OWNER, &c.account).await?;
        let allowed = legacy_drain::cutover_matches_in_tx(
            &mut tx,
            OWNER,
            &c.account,
            c.named,
            c.activation_epoch,
        )
        .await?;
        println!("due {} named={} cutover={allowed}", c.account, c.named);
        if allowed {
            ready.insert(c.account.clone());
        }
        tx.rollback().await?;
    }
    // Сначала обычный срок, затем ручное обновление в том же интервале.
    let pass = scheduler.run_once(now).await?;
    assert_eq!(pass.dispatched, ready.len());
    assert_eq!(pass.skipped, 3 - ready.len());
    for account in ACCOUNTS.into_iter().chain(["owner"]) {
        let outcome = crunch::request_poll_outcome_for_owner_with_limits(
            &hub.pool,
            &hub.registry,
            &hub.limits,
            OwnerPollTarget {
                owner_id: OWNER,
                provider: "opencode",
                account,
                direct_poll_enabled: ReleaseGates::RELEASE.go_direct_poll(),
            },
            hub.limits.poll_min_interval,
            true,
            now,
        )
        .await?;
        assert_eq!(outcome, PollRequest::Sent, "{account}");
    }
    assert_eq!(scheduler.run_once(now).await?.dispatched, 0);
    let Some(Msg::PollLimits(poll)) = legacy.commands.try_recv()?.msg else {
        panic!("missing legacy poll")
    };
    assert_eq!(poll.provider, "opencode");
    assert_eq!(poll.account, "owner");
    assert!(legacy.commands.is_empty());
    let mut received = BTreeSet::new();
    while let Ok(message) = source.commands.try_recv() {
        let Some(Msg::GoUsagePoll(poll)) = message.msg else {
            panic!("unexpected source command")
        };
        assert!(valid_go_usage_poll(&poll));
        assert!(received.insert(poll.account.clone()));
        let index = ACCOUNTS.iter().position(|a| *a == poll.account).unwrap();
        let pin = &declarations().sources[index];
        assert_eq!(poll.profile_id, pin.profile_id);
        assert_eq!(poll.binding_revision, pin.binding_revision);
        assert_eq!(poll.connection_id, source.id.to_string());
        assert_eq!(poll.restore_generation, RESTORE.to_string());
        let used = 20 + index as u32 * 20 + step;
        let result = reply(&poll, now, used);
        // Ошибочная метка с настоящими остальными полями не должна погасить соседнюю попытку.
        let mut wrong = result.clone();
        wrong.account = ACCOUNTS[(index + 1) % 3].into();
        for response in [&wrong, &result, &result] {
            go_usage::record_transport_reply(
                &hub.pool,
                &hub.registry,
                &hub.limits,
                RESTORE,
                hub.go_usage_poll.as_ref().unwrap(),
                SOURCE,
                source.id,
                now,
                response,
            )
            .await?;
        }
        let mut conn = hub.pool.acquire().await?;
        let stored = go_usage::load_latest_snapshot_in_tx(&mut conn, OWNER, &poll.account)
            .await?
            .unwrap();
        assert_eq!(stored.attempt, poll.attempt);
        assert_eq!(stored.rolling.percent, used as u8);
        assert_eq!(stored.connection_id, source.id);
    }
    assert_eq!(received, ready);
    assert!(received.contains("trial"));
    if clean || candidates.iter().all(|c| !c.named) {
        assert_eq!(received.len(), ACCOUNTS.len());
    }
    println!("Control GoUsagePoll={received:?} PollLimits=owner; duplicate dispatches=0");
    let mut tx = db::begin(&hub.pool).await?;
    for account in ["owner", "main", "secondary"] {
        let old = account == "owner";
        let observation = limits::Observation {
            provider: "opencode".into(),
            account: account.into(),
            window: limits::Window::FiveHour,
            used_permille: 800 + step as u16,
            resets_at: Some(now + Duration::hours(4)),
            observed_at: now,
            source: limits::ObservationSource::Poll,
            data_confidence: limits::DataConfidence::Exact,
            machine_id: if old { LEGACY } else { SOURCE },
            execution_id: None,
        };
        if !old && !candidates.iter().any(|c| c.account == account && c.named) {
            continue;
        }
        let stored = limits::record_observation_in_tx(
            &mut tx,
            OWNER,
            &observation,
            now,
            &hub.limits,
            Uuid::now_v7(),
        )
        .await?;
        assert_eq!(stored.snapshot_stored, old);
    }
    tx.commit().await?;
    assert!(source.lease.is_current() && legacy.lease.is_current());
    let legacy_used: i32 = sqlx::query_scalar(
        "select five_hour_used_permille from provider_limits
        where provider='opencode' and account='owner'",
    )
    .fetch_one(&hub.pool)
    .await?;
    assert_eq!(legacy_used, 800 + step as i32);
    inspect(hub, now).await?;
    assert_eq!(scheduler.run_once(now).await?.dispatched, 0);
    assert!(source.commands.is_empty() && legacy.commands.is_empty());
    Ok(())
}

fn old_schema() -> sqlx::migrate::Migrator {
    sqlx::migrate::Migrator {
        migrations: db::MIGRATOR
            .iter()
            .filter(|m| m.version <= 213)
            .cloned()
            .collect::<Vec<_>>()
            .into(),
        ..sqlx::migrate::Migrator::DEFAULT
    }
}

async fn boundary(pool: &PgPool) -> Result<serde_json::Value> {
    let (version,no_drain,rows):(i64,bool,serde_json::Value)=sqlx::query_as(
        "select max(version),to_regclass('go_legacy_drain') is null,jsonb_build_object(
            'schema',(select jsonb_agg(to_jsonb(m) order by version) from _sqlx_migrations m),
            'installation',(select to_jsonb(i) from installation i),
            'machines',(select jsonb_agg(to_jsonb(m) order by id) from machines m),
            'reports',(select jsonb_agg(to_jsonb(h) order by machine_id) from machine_harnesses h),
            'sources',(select jsonb_agg(to_jsonb(s) order by account) from go_profile_sources s),
            'pairs',(select jsonb_agg(to_jsonb(l) order by account) from quota_pair_lifecycle l),
            'scopes',(select jsonb_agg(to_jsonb(s) order by account) from quota_pair_legacy_scopes s),
            'state',(select jsonb_agg(to_jsonb(p) order by account) from go_usage_poll_state p),
            'snapshots',(select jsonb_agg(to_jsonb(s) order by account) from go_usage_snapshots s),
            'history',(select jsonb_agg(to_jsonb(s) order by id) from limit_snapshots s),
            'limits',(select jsonb_agg(to_jsonb(p) order by account) from provider_limits p))
        from _sqlx_migrations").fetch_one(pool).await?;
    assert_eq!(version, 213);
    assert!(no_drain);
    assert_eq!(rows["scopes"][0]["account"], "main");
    assert_eq!(rows["history"].as_array().unwrap().len(), 6);
    assert_eq!(rows["state"][0]["outstanding_attempt"], 8);
    for (i, used) in [11, 41, 71].into_iter().enumerate() {
        let row = &rows["snapshots"][i];
        assert_eq!(row["account"], ACCOUNTS[i]);
        assert_eq!(row["rolling_percent"], used);
        assert_eq!(row["weekly_percent"], used + 1);
        assert_eq!(row["monthly_percent"], used + 2);
    }
    println!("0213 main=11/12/13 secondary=41/42/43 trial=71/72/73 history=6 scope=main");
    Ok(rows)
}

async fn exercise(pool: &PgPool, main_scope: bool, fresh: bool) -> Result {
    let gates = ReleaseGates::RELEASE;
    assert!(gates.go_direct_poll() && gates.go_native_execution());
    db::MIGRATOR.run(pool).await?;
    let version: i64 = sqlx::query_scalar("select max(version) from _sqlx_migrations")
        .fetch_one(pool)
        .await?;
    println!("schema={version} fresh={fresh} converted_main={main_scope} native_supported=true");
    assert!(db::schema_newer_than(pool, &old_schema()).await?.is_some());
    let installation: Installation =
        sqlx::query_as("select installation_id,restore_generation,owner_id from installation")
            .fetch_one(pool)
            .await?;
    let setup = || {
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
        (hub, scheduler)
    };
    let (hub, scheduler) = setup();
    let start: DateTime<Utc> = sqlx::query_scalar("select clock_timestamp()")
        .fetch_one(pool)
        .await?;
    let historical: i64 = sqlx::query_scalar(
        "select count(*) from go_legacy_drain
        where historical and untracked and account=''",
    )
    .fetch_one(pool)
    .await?;
    assert_eq!(historical, if fresh { 0 } else { 2 });
    assert_eq!(scheduler.startup_invalidate(start).await?, 1);
    inspect(&hub, start).await?;
    // Все проходы за пределом минимального интервала, включая отказ при перезапуске.
    let first = start + Duration::minutes(10);
    println!("first connection");
    round(&hub, &scheduler, first, main_scope, fresh, 1).await?;
    if !main_scope {
        // Отдельный случай: на старой схеме были только пробные снимки.
        for account in ["main", "secondary"] {
            let mut tx = db::begin(pool).await?;
            let confirmation = crate::quota_lifecycle::FreshPairConfirmation {
                confirmation_id: Uuid::now_v7(),
                polling_machine_id: SOURCE,
                expected: None,
            };
            crate::quota_lifecycle::confirm_fresh_named_pair_in_tx(
                &mut tx,
                OWNER,
                &crate::quota_identity::QuotaPair::new("opencode", account)?,
                &confirmation,
                first,
            )
            .await?;
            tx.commit().await?;
        }
    }
    println!("reconnect with ACK capability");
    round(
        &hub,
        &scheduler,
        first + Duration::minutes(10),
        main_scope,
        true,
        2,
    )
    .await?;
    drop((hub, scheduler));
    db::MIGRATOR.run(pool).await?;
    let (hub, scheduler) = setup();
    let restarted = first + Duration::minutes(20);
    assert_eq!(scheduler.startup_invalidate(restarted).await?, 0);
    println!("same-version restart");
    round(&hub, &scheduler, restarted, main_scope, true, 3).await?;
    let inactive: bool = sqlx::query_scalar(
        "select not exists(select from go_native_owner_approvals)
        and not exists(select from go_native_pair_generations)
        and not exists(select from go_native_reservations)
        and not exists(select from go_legacy_shutdown)",
    )
    .fetch_one(pool)
    .await?;
    assert!(inactive);
    Ok(())
}

// Только для одноразового сервера с локальными клиентами PostgreSQL.
// Копию поднимаем в новой базе после обновления исходной, без замены её таблиц.
async fn restore(pool: &PgPool, archive: &std::path::Path) -> Result<PgPool> {
    use tokio::process::Command;
    let name = format!("go_copy_{}", Uuid::now_v7().simple());
    assert!(
        Command::new("createdb")
            .arg(&name)
            .status()
            .await?
            .success()
    );
    assert!(
        Command::new("pg_restore")
            .args(["--no-password", "--single-transaction", "--dbname", &name])
            .arg(archive)
            .status()
            .await?
            .success()
    );
    let copy = PgPool::connect_with((*pool.connect_options()).clone().database(&name)).await?;
    println!("pg_restore separate database complete");
    Ok(copy)
}

async fn dump_if_enabled(pool: &PgPool, archive: &std::path::Path) -> Result<bool> {
    let rehearsal = std::env::var("CANTERLOT_TEST_GO_DISPOSABLE_RESTORE").as_deref() == Ok("1");
    if rehearsal {
        use sha2::{Digest, Sha256};
        let options = pool.connect_options();
        assert_eq!(options.get_host(), "127.0.0.1");
        assert_eq!(std::env::var("PGHOST")?, options.get_host());
        assert_eq!(std::env::var("PGPORT")?, options.get_port().to_string());
        assert!(
            tokio::process::Command::new("pg_dump")
                .args([
                    "--no-password",
                    "-Fc",
                    "--dbname",
                    options.get_database().unwrap(),
                    "-f"
                ])
                .arg(archive)
                .status()
                .await?
                .success()
        );
        println!(
            "pg_dump sha256={}",
            crate::attachments::blobstore::hex(&Sha256::digest(std::fs::read(archive)?))
        );
    }
    Ok(rehearsal)
}

#[sqlx::test(migrations = false)]
async fn named_pair_upgrade_preserves_scopes_and_routes_polls(pool: PgPool) -> Result {
    old_schema().run(&pool).await?;
    seed(&pool, true).await?;
    let before = boundary(&pool).await?;
    let dir = tempfile::tempdir()?;
    let archive = dir.path().join("before.dump");
    let rehearsal = dump_if_enabled(&pool, &archive).await?;
    exercise(&pool, true, false).await?;
    if rehearsal {
        let copy = restore(&pool, &archive).await?;
        assert_eq!(boundary(&copy).await?, before);
        println!("restored migration ledger, readings, scopes, machines and attempts match");
        exercise(&copy, true, false).await?;
    }
    Ok(())
}

#[sqlx::test(migrations = false)]
async fn upgraded_trial_sources_refresh_independently_before_confirmation(pool: PgPool) -> Result {
    old_schema().run(&pool).await?;
    seed(&pool, false).await?;
    exercise(&pool, false, false).await
}

#[sqlx::test(migrations = false)]
async fn new_registration_polls_both_named_sources_and_legacy_separately(pool: PgPool) -> Result {
    db::MIGRATOR.run(&pool).await?;
    seed(&pool, true).await?;
    exercise(&pool, true, true).await
}

async fn main_epoch(pool: &PgPool) -> Result<Uuid> {
    Ok(
        sqlx::query_scalar(
            "select activation_epoch from quota_pair_lifecycle where account='main'",
        )
        .fetch_one(pool)
        .await?,
    )
}

#[sqlx::test(migrations = false)]
async fn historical_issuance_checks_legacy_obligations(pool: PgPool) -> Result {
    db::MIGRATOR.run_to(234, &pool).await?;
    seed(&pool, true).await?;
    let epoch = Some(main_epoch(&pool).await?);
    let mut conn = pool.acquire().await?;
    assert!(legacy_drain::cutover_matches_in_tx(&mut conn, OWNER, "main", true, epoch).await?);
    sqlx::query(
        "insert into go_legacy_drain(owner_id,machine_id,account,untracked) values($1,$2,'',true)",
    )
    .bind(OWNER)
    .bind(LEGACY)
    .execute(&mut *conn)
    .await?;
    assert!(!legacy_drain::cutover_matches_in_tx(&mut conn, OWNER, "main", true, epoch).await?);
    // Номер последней миграции сам по себе не подтверждает прежнюю схему.
    sqlx::query("update _sqlx_migrations set checksum='' where version=216")
        .execute(&mut *conn)
        .await?;
    assert!(
        legacy_drain::shutdown::closed(&mut conn, SOURCE)
            .await
            .is_err()
    );
    Ok(())
}

#[tokio::test]
async fn missing_shutdown_view_on_current_schema_propagates_errors() -> Result {
    let pool = crate::testkit::db().await;
    seed(&pool, true).await?;
    let epoch = Some(main_epoch(&pool).await?);
    let mut conn = pool.acquire().await?;
    sqlx::query("drop view go_legacy_shutdown_scope")
        .execute(&mut *conn)
        .await?;
    for error in [
        legacy_drain::shutdown::closed(&mut conn, SOURCE)
            .await
            .unwrap_err(),
        legacy_drain::cutover_matches_in_tx(&mut conn, OWNER, "main", true, epoch)
            .await
            .unwrap_err(),
    ] {
        assert_eq!(
            error.as_database_error().unwrap().code().as_deref(),
            Some("42P01")
        );
    }
    Ok(())
}
