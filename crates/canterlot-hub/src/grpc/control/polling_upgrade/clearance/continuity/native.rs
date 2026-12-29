use super::*;
use crate::{
    go_native_approval::{
        self as native, ExecutionControl, NewOperationDecision, NewOperationDenial,
    },
    http, machine_info,
    testkit::{self, Method, TestClient},
};
use canterlot_proto::{go_native_execution, worker::v1 as pb};
use serde_json::{Value, json};

const MODEL: &str = "opencode-go/deepseek-v4.1-flash";
const PAIRS: [&str; 2] = ["main", "secondary"];

mod rollback;
mod shutdown;

async fn source(hub: &HubGrpc, routed: bool) -> Result<Link> {
    let id = Uuid::now_v7();
    source_connection(
        hub,
        routed,
        id,
        PAIRS.map(|_| (Uuid::now_v7(), Uuid::now_v7())),
        true,
    )
    .await
}

async fn source_connection(
    hub: &HubGrpc,
    routed: bool,
    id: Uuid,
    pins: [(Uuid, Uuid); 2],
    initial: bool,
) -> Result<Link> {
    let registry = &hub.registry;
    let digest = vec![1u8; 32];
    if initial {
        sqlx::query("insert into machine_credentials(machine_id,token_sha256) values($1,$2)")
            .bind(SOURCE)
            .bind(&digest)
            .execute(&hub.pool)
            .await?;
    }
    let (lease, commands) = registry.register(SOURCE, id, digest.clone()).unwrap();
    let caps = [
        session::CAPABILITY_PILOT_V1,
        session::CAPABILITY_INSTRUCTIONS_V1,
        session::CAPABILITY_GO_DECLARATIONS_V1,
        session::CAPABILITY_GO_EXECUTION_V1,
        session::CAPABILITY_GO_USAGE_POLL_V1,
        session::CAPABILITY_GO_LEGACY_SUPPRESSION_V1,
        CAPABILITY_GO_LEGACY_SUPPRESSION_ACK_V1,
        canterlot_proto::limits::CAPABILITY_GO_LEGACY_SHUTDOWN_V1,
        session::CAPABILITY_GO_NATIVE_CATALOG_V1,
        go_native_execution::CAPABILITY_DATA_INCARNATION_V1,
        go_native_execution::CAPABILITY_GO_NATIVE_EXECUTION_V1,
        canterlot_proto::go_native_input_readiness::CAPABILITY_GO_NATIVE_INPUT_READY_V1,
    ]
    .map(str::to_owned);
    registry.accept_control(&lease, &caps).unwrap();
    let data = registry.attach_data(SOURCE, id, &digest).unwrap();
    let entries = PAIRS
        .into_iter()
        .zip([
            ("opencode", if routed { "low" } else { "default" }),
            ("pi", "low"),
        ])
        .zip(pins)
        .map(
            |((name, (harness, effort)), (profile, revision))| pb::GoNativeCatalogEntry {
                harness: harness.into(),
                profile_name: name.into(),
                usage_source: name.into(),
                native_profile_id: profile.to_string(),
                native_revision: revision.to_string(),
                catalog_state: pb::GoCatalogState::Ready as i32,
                models: vec![pb::GoLaunchModel {
                    model: MODEL.into(),
                    efforts: vec![effort.into()],
                    default_effort: effort.into(),
                }],
            },
        )
        .collect();
    let mut report = pb::MachineReport {
        worker_version: "fixture".into(),
        harnesses: vec![pb::HarnessInfo {
            harness: "opencode".into(),
            provider: "opencode".into(),
            title: "Synthetic".into(),
            account: "other".into(),
            ..Default::default()
        }],
        go_declarations: Some(declarations()),
        go_native_catalog: Some(pb::GoNativeCatalog {
            schema_version: canterlot_proto::go_native_catalog::SCHEMA_VERSION,
            entries,
            ..Default::default()
        }),
        ..Default::default()
    };
    if routed {
        report.allowed_roots = vec!["/tmp/synthetic".into()];
        report.harnesses[0].permission_modes = vec!["bypass".into()];
        report.harnesses.push(pb::HarnessInfo {
            harness: "pi".into(),
            title: "Synthetic".into(),
            permission_modes: vec!["bypass".into()],
            ..Default::default()
        });
    }
    let link = Link {
        id,
        lease,
        _data: data,
        commands,
    };
    publish_source(hub, &link, report).await?;
    let lease = &link.lease;
    registry.set_legacy_go_account(lease, "other").await;
    if initial {
        let down = legacy_suppression_if_changed(
            hub,
            OWNER,
            lease,
            Some("other"),
            &mut LegacySuppressionSync::default(),
        )
        .await?
        .unwrap();
        assert!(matches!(down.msg,Some(Msg::GoLegacySuppression(s)) if !s.suppressed));
        registry.mark_legacy_go_status_allowed(lease);
    }
    Ok(link)
}

async fn publish_source(hub: &HubGrpc, link: &Link, report: pb::MachineReport) -> Result {
    let registry = &hub.registry;
    let id = link.id;
    let lease = &link.lease;
    let caps = registry
        .legacy_control_channel(SOURCE)
        .unwrap()
        .capabilities;
    machine_info::apply_report_with_origin(
        &hub.pool,
        OWNER,
        SOURCE,
        &report,
        &caps,
        Uuid::now_v7(),
        machine_info::ReportOrigin::Control {
            registry,
            link: lease.report_link(),
        },
    )
    .await?;
    let scopes = limits::report_harness_scope(&report.harnesses, &[]);
    let live = registry.live_connection_scope(SOURCE, id).unwrap();
    assert!(live.report_sync_pending);
    assert!(matches!(
        registry
            .finish_report_scope_update_and_send(
                SOURCE,
                id,
                live.report_generation,
                &scopes,
                vec![]
            )
            .await,
        session::SnapshotFinish::Sent(0)
    ));
    Ok(())
}

async fn inventory(owner: &TestClient) -> Value {
    let res = owner
        .send(Method::GET, "/api/v1/go-accounts", None, None)
        .await;
    assert_eq!(res.status.as_u16(), 200);
    res.json()
}

async fn register(hub: &HubGrpc, owner: &TestClient, account: &str) -> Result {
    let res = owner
        .send(
            Method::POST,
            "/api/v1/go-accounts/conversion/preview",
            None,
            Some(json!({"kind":"fresh","account":account,"polling_machine_id":SOURCE})),
        )
        .await;
    assert_eq!(res.status.as_u16(), 200);
    let v = res.json::<Value>();
    assert_eq!(v["blockers"], json!([]));
    assert_eq!(v["expected"]["snapshot_attempt"], 9);
    // В тестовом шве HTTP нативного каталога выключен прямой опрос.
    // Подтверждаем тем же обработчиком транзакции, что и при регистрации с телефона.
    let body = serde_json::from_value(json!({"kind":"fresh","account":account,
        "preview_id":v["preview_id"],"confirmation_id":v["confirmation_id"],"expected":v["expected"]}))?;
    let mut tx = db::begin(&hub.pool).await?;
    go_sources::register_in_tx(
        &mut tx,
        OWNER,
        &body,
        &hub.limits,
        Some((&hub.registry, RESTORE)),
    )
    .await?;
    tx.commit().await?;
    Ok(())
}

async fn scan(
    hub: &HubGrpc,
    scheduler: &GoUsageScheduler,
    link: &mut Link,
    expected: &[&str],
) -> Result {
    let mut tx = db::begin(&hub.pool).await?;
    let at = sqlx::query_scalar("select clock_timestamp()")
        .fetch_one(&mut *tx)
        .await?;
    for account in PAIRS {
        go_usage::request_poll_in_tx(&mut tx, OWNER, account, at).await?;
    }
    tx.commit().await?;
    polls(hub, scheduler, link, at, expected).await
}

async fn paid(pool: &PgPool, hub: &HubGrpc, link: &Link, allowed: bool) -> Result {
    let scope = native::Scope {
        owner: OWNER,
        machine: SOURCE,
        control: link.id,
        restore: RESTORE,
    };
    let control = ExecutionControl::capture(&hub.registry, scope).unwrap();
    for account in PAIRS {
        use sqlx::Row;
        let row=sqlx::query("select * from go_native_owner_approvals where profile_name=$1 and state='active' and delegation_grant_id is null")
            .bind(account).fetch_one(pool).await?;
        let pin = |name: &str| row.get::<Uuid, _>(name).to_string();
        let binding = pb::GoNativeExecutionBinding {
            profile_name: account.into(),
            harness: row.get("harness"),
            native_profile_id: pin("native_profile_id"),
            native_revision: pin("native_revision"),
            usage_source: row.get("usage_source"),
            source_profile_id: pin("source_profile_id"),
            source_binding_revision: pin("source_binding_revision"),
            account_revision: row.get("account_revision"),
            pair_generation: row.get("pair_generation"),
            approval_request_id: pin("request_id"),
            restore_generation: pin("restore_generation"),
            target_machine_id: pin("machine_id"),
            model: MODEL.into(),
            pricing: pb::GoPricing::Paid as i32,
        };
        let mut tx = db::begin(pool).await?;
        let verdict = native::check_new_operation_in_tx(
            &mut tx,
            &hub.registry,
            control,
            &binding,
            &hub.limits,
        )
        .await?;
        match verdict {
            NewOperationDecision::Paid { .. } if allowed => (),
            NewOperationDecision::Denied(NewOperationDenial::ProofUnavailable) if !allowed => (),
            other => panic!("{account} paid={allowed}: {other:?}"),
        }
        tx.rollback().await?;
    }
    Ok(())
}

fn choices(view: &Value, measured: bool) {
    let rows = view["native_choices"].as_array().unwrap();
    assert_eq!(rows.len(), 2);
    for account in PAIRS {
        let choice = rows.iter().find(|c| c["label"] == account).unwrap();
        assert_eq!(choice["status"] == "measured", measured, "{choice}");
        assert_eq!(choice["revision"].is_string(), measured);
    }
}

async fn setup(pool: &PgPool) -> (HubGrpc, GoUsageScheduler, TestClient, tempfile::TempDir) {
    setup_with_release(pool, ReleaseGates::tests_with_native_input_and_catalog()).await
}

async fn setup_with_release(
    pool: &PgPool,
    release: ReleaseGates,
) -> (HubGrpc, GoUsageScheduler, TestClient, tempfile::TempDir) {
    let (mut deps, dir) =
        testkit::test_app_deps(pool.clone(), testkit::test_http_config(), None).await;
    if !release.go_direct_poll() {
        deps.limits
            .poll_floor
            .insert("opencode".into(), std::time::Duration::ZERO);
    }
    let mut app = http::AppState::new(deps);
    app.release = release;
    let config = GoUsageSchedulerConfig::default();
    let hub = HubGrpc::new(
        pool.clone(),
        app.registry.clone(),
        app.installation,
        Default::default(),
    )
    .with_limits((*app.limits).clone())
    .with_go_usage_poll(Some(config.clone()));
    let scheduler = GoUsageScheduler::new(
        pool.clone(),
        hub.registry.clone(),
        hub.limits.clone(),
        RESTORE,
        config,
    );
    let owner = TestClient::in_process(http::router(app)).as_owner();
    (hub, scheduler, owner, dir)
}

async fn rehearse(pool: PgPool, verified: bool) -> Result {
    old_schema().run(&pool).await?;
    seed(&pool, false).await?;
    db::MIGRATOR.run(&pool).await?;
    let (hub, scheduler, owner, _dir) = setup(&pool).await;
    let at = sqlx::query_scalar("select clock_timestamp()")
        .fetch_one(&pool)
        .await?;
    assert_eq!(scheduler.startup_invalidate(at).await?, 1);
    let mut link = source(&hub, false).await?;
    let mut old = connect(&hub, LEGACY, Some("owner"), true).await?;
    scan(&hub, &scheduler, &mut link, &ACCOUNTS).await?;
    for account in PAIRS {
        register(&hub, &owner, account).await?;
    }
    assert!(verify(&hub, observation(&hub, SOURCE).await?).await?);
    scan(&hub, &scheduler, &mut link, &[]).await?;
    let blocked = inventory(&owner).await;
    let pairs = blocked["native_pairs"].as_array().unwrap();
    assert_eq!(pairs.len(), 2);
    assert!(pairs.iter().all(|p| p["live_revision"].is_null()));
    choices(&blocked, false);
    if !verified {
        return Ok(());
    }

    isolated_owner(&hub, &old).await?;
    refresh(&hub, &mut old, at, true).await?;
    scan(&hub, &scheduler, &mut link, &PAIRS).await?;
    for account in PAIRS {
        assert!(
            go_usage::has_current_named_provenance_in_tx(
                &mut *pool.acquire().await?,
                OWNER,
                account,
                10
            )
            .await?
        );
        println!("{account}: registered fresh, named poll 10 published");
    }
    let ready = inventory(&owner).await;
    let pairs = ready["native_pairs"].as_array().unwrap();
    assert_eq!(
        pairs
            .iter()
            .filter(|p| p["live_revision"].is_string())
            .count(),
        2,
        "both upgraded subscriptions need live approval after verified retirement"
    );
    for pair in pairs {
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
    choices(&inventory(&owner).await, false);
    paid(&pool, &hub, &link, false).await?;
    scan(&hub, &scheduler, &mut link, &PAIRS).await?;
    choices(&inventory(&owner).await, true);
    paid(&pool, &hub, &link, true).await?;
    assert!(old.commands.is_empty());

    let dir = tempfile::tempdir()?;
    let archive = dir.path().join("approved.dump");
    if dump_if_enabled(&pool, &archive).await? {
        paid(&restore(&pool, &archive).await?, &hub, &link, false).await?;
    }
    let pending = observation(&hub, LEGACY).await?;
    choices(&inventory(&owner).await, false);
    paid(&pool, &hub, &link, false).await?;
    isolated_owner(&hub, &old).await?;
    assert!(!verify(&hub, pending).await?);
    paid(&pool, &hub, &link, true).await?;
    publish(&hub, &old, &["owner", "other"]).await;
    paid(&pool, &hub, &link, false).await?;
    choices(&inventory(&owner).await, false);
    Ok(())
}

#[sqlx::test(migrations = false)]
async fn incomplete_retirement_blocks_both_upgraded_profiles(pool: PgPool) -> Result {
    rehearse(pool, false).await
}

#[sqlx::test(migrations = false)]
async fn verified_upgrade_requires_new_paid_measurements_for_both_profiles(pool: PgPool) -> Result {
    rehearse(pool, true).await
}
