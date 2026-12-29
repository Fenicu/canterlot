use super::*;
use crate::{cloud::*, config::*, singleton, testkit};
use std::{cell::RefCell, collections::HashMap, sync::Arc, time::Duration};
use tokio::time::timeout;

type Faults = HashMap<&'static str, (usize, watch::Sender<usize>)>;

// Тесты работают на однопоточном runtime. Каждая точка сообщает и о повторном входе.
thread_local! {
    static FAULTS: RefCell<Faults> = RefCell::default();
}

pub(crate) fn arm(point: &'static str, failures: usize) -> watch::Receiver<usize> {
    let (tx, rx) = watch::channel(0);
    FAULTS.with_borrow_mut(|faults| faults.insert(point, (failures, tx)));
    rx
}

pub(crate) fn checkpoint(point: &'static str) {
    FAULTS.with_borrow(|faults| {
        if let Some((failures, tx)) = faults.get(point) {
            tx.send_modify(|count| *count += 1);
            assert!(*tx.borrow() > *failures, "synthetic private panic");
        }
    });
}

pub(crate) async fn reached(rx: &mut watch::Receiver<usize>, target: usize) {
    timeout(
        Duration::from_secs(8),
        rx.wait_for(|count| *count >= target),
    )
    .await
    .expect("service did not resume")
    .unwrap();
}

struct Offline;

#[async_trait::async_trait]
impl CloudProvider for Offline {
    async fn price(&self, _: &CloudProfile, _: bool) -> Result<Price, yandex::PriceError> {
        Err(yandex::PriceError::Invalid)
    }
    async fn create(&self, _: &str, _: &CreateInstance) -> CreateOutcome {
        unreachable!()
    }
    async fn operation(&self, _: &str) -> Result<OperationState, ProviderError> {
        unreachable!()
    }
    async fn get(&self, _: &str) -> Result<InstanceLookup, ProviderError> {
        unreachable!()
    }
    async fn delete(&self, _: &str) -> DeleteOutcome {
        unreachable!()
    }
    async fn list_instances(&self, _: &str) -> Result<Vec<InstanceSummary>, ListError> {
        Ok(Vec::new())
    }
    async fn list_disks(&self, _: &str) -> Result<Vec<Disk>, ListError> {
        Ok(Vec::new())
    }
    async fn delete_disk(&self, _: &str) -> DeleteOutcome {
        unreachable!()
    }
    async fn latest_image(&self, _: &str) -> Result<String, ProviderError> {
        unreachable!()
    }
}

fn benchmark_config() -> ModelBenchmarksConfig {
    ModelBenchmarksConfig {
        key: Some(crate::model_benchmarks::BenchmarkKey::new("synthetic")),
        url: "http://127.0.0.1:1".into(),
        ..Default::default()
    }
}

#[tokio::test]
async fn every_background_service_resumes_after_panic() {
    let pool = testkit::db().await;
    let (deps, dir) = testkit::test_app_deps(pool.clone(), testkit::test_http_config(), None).await;
    let registry = deps.registry;
    let (dispatcher, dispatch_rx) = dispatcher::Dispatcher::channel();
    let (config, store) = testkit::test_blob_store(dir.path());
    let cloud = toml::from_str(&format!(
        r#"
provider = "yandex"
key_file = "unused"
folder_id = "synthetic"
zone = "synthetic"
subnet_id = "synthetic"
runner_public_key = "unused"
carrier_machine_id = "{}"
profile = []
"#,
        Uuid::nil()
    ))
    .unwrap();
    let push: GotifyConfig = toml::from_str(
        r#"
url = "http://127.0.0.1:1"
token_file = "unused"
app_url = "http://127.0.0.1:1"
"#,
    )
    .unwrap();
    let page = Some(StatusPageOverride {
        url: Some("http://127.0.0.1:1".into()),
        components: None,
    });
    let checker =
        crate::updates::Checker::new(pool.clone(), &Default::default(), DeploymentKind::Compose)
            .with_updater_socket(dir.path().join("offline"))
            .with_api_base("http://127.0.0.1:1".into());
    let (_handle, refresh) =
        crate::model_benchmarks::Handle::channel(true, Duration::from_secs(3600));
    let mut entries = [
        "activity",
        "hibernate",
        "maintenance",
        "scheduler",
        "outbox",
        "machine_status",
        "opencode_login",
        "machine_outage",
        "machine_disk",
        "lease_long_hold",
        "dispatcher",
        "inplace_jobs",
        "secret_requests",
        "owner_push",
        "cloud_windows",
        "provider_status",
        "model_benchmarks",
        "release_check",
        "go_usage_poll",
        "attachment-gc",
        "event_bus",
    ]
    .map(|name| (name, arm(name, 1)));
    let bg = Background::start(BackgroundDeps {
        pool: pool.clone(),
        registry: registry.clone(),
        timers: Default::default(),
        dispatch_rx,
        scheduler: crate::scheduler::Scheduler::new(pool.clone(), dispatcher, Default::default()),
        activity: Default::default(),
        hibernate: Default::default(),
        presence: Default::default(),
        machines: Default::default(),
        session_tools: Default::default(),
        jobs: Default::default(),
        nudge_enabled: true,
        lease_warn_hold: OrchestratorConfig::default().lease_warn_hold(),
        attachments: Some((store, config)),
        owner_push: Some(crate::notify::Sender::new(&push).unwrap()),
        provider_status: Some(ProviderStatusConfig {
            enabled: true,
            claude: page.clone(),
            codex: page.clone(),
            opencode: page,
            ..Default::default()
        }),
        model_benchmarks: Some((benchmark_config(), refresh)),
        release_check: Some(Arc::new(checker)),
        cloud: Some(service::CloudService::new(
            pool.clone(),
            registry,
            Arc::new(Offline),
            cloud,
        )),
        secrets_ready: None,
        go_usage_poll: Some(crate::go_usage::GoUsageBackground {
            config: Default::default(),
            limits: Default::default(),
            restore_generation: Uuid::now_v7(),
        }),
    });
    for (_, rx) in &mut entries {
        reached(rx, 1).await;
    }
    for (name, rx) in &mut entries {
        assert!(
            singleton::down_services(&pool).contains(name) || *rx.borrow() > 1,
            "{name}"
        );
        reached(rx, 2).await;
    }
    timeout(Duration::from_secs(5), bg.bus.wait_ready())
        .await
        .unwrap();
    assert!(singleton::down_services(&pool).is_empty());
    timeout(Duration::from_secs(8), bg.stop())
        .await
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn repeated_panic_reports_readiness_and_safe_push_then_stops_in_backoff() {
    let pool = testkit::db().await;
    let (deps, _dir) =
        testkit::test_app_deps(pool.clone(), testkit::test_http_config(), None).await;
    let client =
        testkit::TestClient::in_process(crate::http::router(crate::http::AppState::new(deps)));
    sqlx::query(
        "insert into push_settings(waiting,turn_finished,failures) values(false,false,true)",
    )
    .execute(&pool)
    .await
    .unwrap();
    let mut attempts = arm("hibernate", 10);
    let (stop, stopped) = watch::channel(false);
    let task = tokio::spawn(crate::hibernate::run(
        pool.clone(),
        Default::default(),
        Duration::from_secs(60),
        Duration::ZERO,
        stopped,
    ));
    reached(&mut attempts, 1).await;
    let response = client
        .send(axum::http::Method::GET, "/readyz", None, None)
        .await;
    assert_eq!(response.status, 503);
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&response.body).unwrap()["services"],
        serde_json::json!(["hibernate"])
    );
    reached(&mut attempts, 3).await;
    let alerts = sqlx::query_scalar::<_, serde_json::Value>("select payload from owner_pushes")
        .fetch_all(&pool)
        .await
        .unwrap();
    assert_eq!(
        alerts,
        [serde_json::json!({"code":"service_failure","service":"hibernate"})]
    );
    stop.send(true).unwrap();
    timeout(Duration::from_millis(500), task)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(*attempts.borrow(), 3);
}

#[tokio::test]
async fn manual_request_survives_receiver_restart() {
    use crate::model_benchmarks::{Handle, RefreshOutcome::Refused, RefreshRefusal, run};
    let pool = testkit::db().await;
    sqlx::query("update model_benchmarks_state set last_attempt_at=now()")
        .execute(&pool)
        .await
        .unwrap();
    let (handle, rx) = Handle::channel(true, Duration::from_secs(3600));
    let (stop, stopped) = watch::channel(false);
    let _fault = arm("manual_received", 1);
    let task = tokio::spawn(run(pool, benchmark_config(), rx, stopped));
    let request = || timeout(Duration::from_secs(8), handle.refresh());
    assert_eq!(
        request().await.unwrap(),
        Refused(RefreshRefusal::Unavailable)
    );
    assert!(matches!(
        request().await.unwrap(),
        Refused(RefreshRefusal::TooSoon { .. })
    ));
    stop.send(true).unwrap();
    task.await.unwrap();
}

async fn settings_wake(point: &'static str, failures: usize) {
    let pool = testkit::db().await;
    let seed = testkit::seed(&pool).await;
    let (dispatcher, rx) = dispatcher::Dispatcher::channel();
    let (stop, stopped) = watch::channel(false);
    let timers = HubTimers {
        dispatch_sweep: Duration::from_secs(3600),
        ..Default::default()
    };
    let mut failure = arm(point, failures);
    let change = || {
        sqlx::query(
            "update conversations set pending_settings='{\"model\":\"removed\"}' where id=$1",
        )
        .bind(seed.conversation_id)
        .execute(&pool)
    };
    change().await.unwrap();
    dispatcher.trigger(seed.conversation_id);
    let task = tokio::spawn(dispatcher::run(
        pool.clone(),
        Registry::new(timers.clone()),
        rx,
        timers,
        stopped,
    ));
    reached(&mut failure, 1).await;
    // Повторная доставка пробуждения не должна зависеть от наличия очереди ввода.
    for attempt in 0..2 {
        if attempt != 0 {
            change().await.unwrap();
            dispatcher.trigger(seed.conversation_id);
        }
        timeout(Duration::from_secs(8), async {
            while !sqlx::query_scalar::<_, bool>(
                "select pending_settings='{}' from conversations where id=$1",
            )
            .bind(seed.conversation_id)
            .fetch_one(&pool)
            .await
            .unwrap()
            {}
        })
        .await
        .expect("lost settings-only wake");
    }
    stop.send(true).unwrap();
    task.await.unwrap();
}

#[tokio::test]
async fn dispatcher_settings_control() {
    settings_wake("dispatch_received", 0).await;
}

#[tokio::test]
async fn dispatcher_recovers_before_receive() {
    settings_wake("dispatcher", 1).await;
}

#[tokio::test]
async fn dispatcher_recovers_after_receive() {
    settings_wake("dispatch_received", 1).await;
}

async fn outbox_handoff(point: &'static str, failures: usize) {
    use crate::ingest::{Ingest, IngestOutcome, JournalKind};
    use canterlot_proto::worker::v1::{
        CommandStored, JournalRecord, JournalRecords, RecordBody, control_down, record_body,
    };

    let pool = testkit::db().await;
    let seed = testkit::seed(&pool).await;
    testkit::seed_catalog(&pool, seed.machine_id).await;
    crate::executions::start(&pool, seed.owner_id, seed.conversation_id, Uuid::now_v7())
        .await
        .unwrap();
    let expected: (Uuid, i32) =
        sqlx::query_as("select id,dispatch_attempt from commands where conversation_id=$1")
            .bind(seed.conversation_id)
            .fetch_one(&pool)
            .await
            .unwrap();
    let timers = HubTimers {
        dispatch_sweep: Duration::from_secs(3600),
        command_stored_receipt: Duration::from_secs(60),
        ..Default::default()
    };
    let registry = Registry::new(timers.clone());
    let connection = Uuid::now_v7();
    let (control, mut commands) = registry
        .register(seed.machine_id, connection, seed.credential_digest())
        .unwrap();
    registry
        .accept_control(&control, &["instructions_v1".into()])
        .unwrap();
    let _data = registry
        .attach_data(seed.machine_id, connection, &seed.credential_digest())
        .unwrap();
    let mut hit = arm(point, failures);
    let (stop, stopped) = watch::channel(false);
    let task = tokio::spawn(outbox::run(pool.clone(), registry, timers, stopped));
    reached(&mut hit, 1).await;
    let mut stored = None;
    for _ in 0..=usize::from(failures > 0 && point == "after_handoff") {
        let frame = timeout(Duration::from_secs(5), commands.recv())
            .await
            .unwrap()
            .unwrap();
        let Some(control_down::Msg::Command(command)) = frame.msg else {
            panic!("expected command");
        };
        assert_eq!(command.command_id, expected.0.to_string());
        assert_eq!(i32::try_from(command.dispatch_attempt).unwrap(), expected.1);
        let fact = CommandStored {
            machine_time_ms: 0,
            command_id: command.command_id,
            dispatch_attempt: command.dispatch_attempt,
        };
        // Квитанция первого кадра потеряна. Повтор должен относиться к той же записи журнала.
        if let Some(first) = &stored {
            assert_eq!(first, &fact);
        } else {
            stored = Some(fact);
        }
    }
    let batch = JournalRecords {
        journal_id: Uuid::now_v7().to_string(),
        records: vec![JournalRecord {
            seq: 1,
            body: Some(RecordBody {
                body: Some(record_body::Body::CommandStored(stored.unwrap())),
            }),
        }],
    };
    let ingest = Ingest::new(pool.clone());
    for _ in 0..2 {
        assert_eq!(
            ingest
                .apply_batch(
                    seed.machine_id,
                    &seed.credential_digest(),
                    JournalKind::Cj,
                    &batch
                )
                .await
                .unwrap(),
            IngestOutcome::Committed { up_to_seq: 1 }
        );
    }
    let rows: Vec<(String, i32)> = sqlx::query_as(
        "select delivery_state,dispatch_attempt from commands where conversation_id=$1",
    )
    .bind(seed.conversation_id)
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(rows, [("stored_on_machine".to_owned(), expected.1)]);
    stop.send(true).unwrap();
    task.await.unwrap();
    assert!(commands.try_recv().is_err());
}

#[tokio::test]
async fn outbox_handoff_control() {
    outbox_handoff("before_handoff", 0).await;
}

#[tokio::test]
async fn outbox_recovers_before_handoff() {
    outbox_handoff("before_handoff", 1).await;
}

#[tokio::test]
async fn outbox_recovers_after_handoff() {
    outbox_handoff("after_handoff", 1).await;
}

#[tokio::test]
async fn blocked_local_secret_sweep_stops_before_database_unlock() {
    let pool = testkit::db().await;
    let mut gate = crate::db::begin(&pool).await.unwrap();
    let pid: i32 = sqlx::query_scalar("select pg_backend_pid()")
        .fetch_one(&mut *gate)
        .await
        .unwrap();
    sqlx::query("lock table secret_requests in access exclusive mode")
        .execute(&mut *gate)
        .await
        .unwrap();
    let (stop, stopped) = watch::channel(false);
    let task = tokio::spawn(crate::secrets::run(
        pool.clone(),
        Registry::new(Default::default()),
        stopped,
        None,
    ));
    timeout(Duration::from_secs(5), async {
        while !sqlx::query_scalar::<_, bool>(
            "select exists(select from pg_stat_activity where datname=current_database() and $1=any(pg_blocking_pids(pid)))",
        ).bind(pid).fetch_one(&pool).await.unwrap() {}
    }).await.unwrap();
    stop.send(true).unwrap();
    timeout(Duration::from_secs(4), task)
        .await
        .expect("local service still waiting for the database")
        .unwrap();
    gate.rollback().await.unwrap();
    assert!(singleton::down_services(&pool).is_empty());
}

#[tokio::test]
async fn child_alert_retry_after_temporary_insert_failure() {
    let pool = testkit::db().await;
    sqlx::query(
        "insert into push_settings(waiting,turn_finished,failures) values(false,false,true)",
    )
    .execute(&pool)
    .await
    .unwrap();
    let failures = crate::notify::ServiceFailures::default();
    failures.record(&pool, "scheduler").await;
    sqlx::query("alter table owner_pushes add constraint unavailable check (false)")
        .execute(&pool)
        .await
        .unwrap();
    failures.record(&pool, "scheduler").await;
    sqlx::query("alter table owner_pushes drop constraint unavailable")
        .execute(&pool)
        .await
        .unwrap();
    failures.record(&pool, "scheduler").await;
    failures.record(&pool, "scheduler").await;
    assert_eq!(
        sqlx::query_scalar::<_, i64>(
            "select count(*) from owner_pushes where payload->>'service'='scheduler'"
        )
        .fetch_one(&pool)
        .await
        .unwrap(),
        1
    );
}

#[tokio::test]
async fn sibling_sender_panic_preserves_other_machine_receipt_wait() {
    use canterlot_proto::worker::v1::control_down;
    let pool = testkit::db().await;
    sqlx::query(
        "insert into push_settings(waiting,turn_finished,failures) values(false,false,true)",
    )
    .execute(&pool)
    .await
    .unwrap();
    let timers = HubTimers {
        dispatch_sweep: Duration::from_secs(3600),
        command_stored_receipt: Duration::from_secs(60),
        ..Default::default()
    };
    let registry = Registry::new(timers.clone());
    let mut peers = Vec::new();
    for _ in 0..2 {
        let seed = testkit::seed(&pool).await;
        testkit::seed_catalog(&pool, seed.machine_id).await;
        let connection = Uuid::now_v7();
        let (control, rx) = registry
            .register(seed.machine_id, connection, seed.credential_digest())
            .unwrap();
        registry
            .accept_control(&control, &["instructions_v1".into()])
            .unwrap();
        let data = registry
            .attach_data(seed.machine_id, connection, &seed.credential_digest())
            .unwrap();
        peers.push((seed, control, data, rx));
    }
    let (a, _ca, _da, mut first) = peers.remove(0);
    let (b, _cb, _db, mut second) = peers.remove(0);
    let (stop, stopped) = watch::channel(false);
    crate::executions::start(&pool, a.owner_id, a.conversation_id, Uuid::now_v7())
        .await
        .unwrap();
    let task = tokio::spawn(outbox::run(pool.clone(), registry, timers, stopped));
    let frame = timeout(Duration::from_secs(5), first.recv())
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(frame.msg, Some(control_down::Msg::Command(_))));
    let mut hits = arm("before_handoff", 2);
    crate::executions::start(&pool, b.owner_id, b.conversation_id, Uuid::now_v7())
        .await
        .unwrap();
    sqlx::query("select pg_notify('canterlot_outbox',$1)")
        .bind(b.machine_id.to_string())
        .execute(&pool)
        .await
        .unwrap();
    reached(&mut hits, 3).await;
    let frame = timeout(Duration::from_secs(5), second.recv())
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(frame.msg, Some(control_down::Msg::Command(_))));
    let alerts = sqlx::query_scalar::<_, serde_json::Value>("select payload from owner_pushes")
        .fetch_all(&pool)
        .await
        .unwrap();
    assert_eq!(
        alerts,
        [serde_json::json!({"code":"service_failure","service":"outbox"})]
    );
    stop.send(true).unwrap();
    task.await.unwrap();
    assert!(
        first.try_recv().is_err(),
        "healthy machine lost its receipt wait"
    );
}
