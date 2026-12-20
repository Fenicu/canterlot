#![forbid(unsafe_code)]

//! Настоящий хаб и воркер: согласование возможностей опроса Go и подавление
//! старого CodexBar `opencodego` для подтверждённой именованной пары. Хаб
//! гоняется на PostgreSQL 18, воркер запускает только синтетический скрипт-шпион.
//! Проверка идёт на уже подключённом воркере, поэтому обновление статуса обязано
//! дойти по живому управляющему потоку.

use std::{
    collections::HashMap,
    fs,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::Duration,
};

use canterlot_hub::{
    config::HubTimers,
    go_declarations, go_usage, machines,
    testkit::{self, Method, TestClient, TestHub, TestHubOptions, spawn_test_hub_with},
};
use canterlot_proto::{
    go_declarations::SCHEMA_VERSION,
    release::ReleaseGates,
    worker::v1::{
        ControlDown, GoCatalogState, GoDeclarations, GoLaunchDeclaration, GoLaunchModel,
        GoSourceDeclaration, GoSourceState, GoUsagePollResult, GoUsagePollSuccess,
        GoUsagePollWindow, GoUsageWindowStatus, PollLimits, control_down,
    },
};
use canterlot_worker::{
    config::{WorkerConfig, WorkerTimers},
    machine::{
        codexbar::CodexBarLimitsSource,
        limits::{LimitsSource, NoLimitsSource, RoutedLimitsSource},
    },
    session::{SessionState, Worker, WorkerError},
    store::WorkerStore,
};
use chrono::{DateTime, Duration as ChronoDuration, Utc};
use serde_json::{Value, json};
use sqlx::PgPool;
use tempfile::TempDir;
use tokio::{
    sync::watch,
    task::{JoinHandle, yield_now},
    time::{Instant, timeout},
};
use uuid::Uuid;

const OPENCODEGO: &str = include_str!("fixtures/codexbar/opencodego.json");
const CLAUDE: &str = include_str!("fixtures/codexbar/claude_weekly_only.json");

fn config() -> canterlot_hub::go_usage::GoUsageSchedulerConfig {
    canterlot_hub::go_usage::GoUsageSchedulerConfig {
        tick: Duration::from_millis(20),
        periodic_target: Duration::from_secs(240),
        reply_timeout: Duration::from_secs(5),
        candidate_limit: 16,
        startup_invalidate: true,
        failure_jitter: Duration::ZERO,
    }
}

fn hub_timers() -> HubTimers {
    HubTimers {
        handshake: Duration::from_secs(5),
        dispatch_sweep: Duration::from_secs(60),
        ..HubTimers::default()
    }
}

fn spy_script(root: &Path) -> (PathBuf, PathBuf) {
    let log = root.join("spy.log");
    let opencodego = root.join("opencodego.json");
    let claude = root.join("claude.json");
    fs::write(&opencodego, OPENCODEGO).unwrap();
    fs::write(&claude, CLAUDE).unwrap();
    let script = root.join("codexbar-spy");
    let body = format!(
        "#!/bin/sh\nprovider=\"\"\nwhile [ $# -gt 0 ]; do\n  if [ \"$1\" = \"--provider\" ]; then shift; provider=\"$1\"; fi\n  shift\ndone\ncase \"$provider\" in\n  opencodego) cat '{opencode}' ;;\n  claude) cat '{claude}' ;;\n  *) exit 3 ;;\nesac\necho \"$provider\" >> '{log}'\n",
        opencode = opencodego.display(),
        claude = claude.display(),
        log = log.display(),
    );
    crate::fake_exec::write_executable(&script, body, 0o700);
    (script, log)
}

fn provider_count(path: &Path, provider: &str) -> usize {
    fs::read_to_string(path)
        .map(|text| text.lines().filter(|line| *line == provider).count())
        .unwrap_or_default()
}

async fn wait_provider_count(path: &Path, provider: &str, expected: usize) {
    timeout(Duration::from_secs(15), async {
        loop {
            if provider_count(path, provider) >= expected {
                break;
            }
            yield_now().await;
        }
    })
    .await
    .unwrap_or_else(|_| {
        panic!(
            "expected {expected} {provider} invocations, got {}",
            provider_count(path, provider)
        )
    });
}

async fn wait_connection_gone(hub: &TestHub, machine: Uuid) {
    timeout(Duration::from_secs(10), async {
        loop {
            if hub.registry.connection_id(machine).is_none() {
                break;
            }
            yield_now().await;
        }
    })
    .await
    .expect("worker connection must disappear");
}

async fn wait_status(status: &mut watch::Receiver<Option<bool>>, expected: bool) {
    timeout(Duration::from_secs(15), async {
        status
            .wait_for(|value| *value == Some(expected))
            .await
            .expect("legacy status watch open")
    })
    .await
    .unwrap_or_else(|_| panic!("legacy status {expected} was not delivered"));
}

async fn insert_named_in_tx(
    tx: &mut sqlx::PgConnection,
    owner: Uuid,
    account: &str,
    polling_machine: Uuid,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "insert into quota_pair_lifecycle
           (owner_id, provider, account, mode, origin, converted_at, confirmation_id,
            polling_machine_id, updated_at)
         values($1, 'opencode', $2, 'named', 'fresh', now(), $3, $4, now())",
    )
    .bind(owner)
    .bind(account)
    .bind(Uuid::now_v7())
    .bind(polling_machine)
    .execute(tx)
    .await?;
    Ok(())
}

async fn append_invalidation_in_tx(
    tx: &mut sqlx::PgConnection,
    owner: Uuid,
    account: &str,
) -> Result<(), sqlx::Error> {
    canterlot_hub::events::append(
        tx,
        canterlot_hub::events::NewEvent {
            scope: canterlot_hub::events::Scope::Conversations { owner_id: owner },
            kind: "limits_pair_invalidated",
            conversation_id: None,
            execution_id: None,
            payload: serde_json::json!({"provider": "opencode", "account": account}),
            correlation_id: Uuid::now_v7(),
        },
    )
    .await?;
    Ok(())
}

struct Running {
    stop: watch::Sender<bool>,
    join: JoinHandle<Result<(), WorkerError>>,
    _secrets: crate::support::TempSecrets,
}

struct WorkerFixture {
    root: PathBuf,
    token_file: PathBuf,
    ca_cert: PathBuf,
    machine_id: Uuid,
}

struct LegacyDiscovery {
    claude: PathBuf,
    opencode: PathBuf,
    owner_config: PathBuf,
}

impl LegacyDiscovery {
    fn new(root: &Path) -> Self {
        let claude = crate::fake_exec::write_executable(
            &root.join("claude-discovery"),
            "#!/bin/sh\n[ \"$1\" = --version ] || exit 2\necho '2.1.332 (Claude Code)'\n",
            0o700,
        );
        let opencode = crate::fake_exec::write_executable(
            &root.join("opencode-discovery"),
            r#"#!/usr/bin/python3
import json
import selectors
import sys
from http.server import BaseHTTPRequestHandler, HTTPServer

if sys.argv[1:] == ["--version"]:
    print("opencode v2.1.4")
    sys.exit(0)
if sys.argv[1:] != ["serve", "--stdio", "--port", "0"]:
    sys.exit(2)

class Catalog(BaseHTTPRequestHandler):
    def do_GET(self):
        if self.path != "/api/model":
            self.send_error(404)
            return
        body = json.dumps({"data": [{
            "id": "legacy-fixture", "providerID": "opencode-go", "name": "Legacy Fixture"
        }]}).encode()
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

with HTTPServer(("127.0.0.1", 0), Catalog) as server, selectors.DefaultSelector() as ready:
    ready.register(server, selectors.EVENT_READ)
    ready.register(sys.stdin, selectors.EVENT_READ)
    print(json.dumps({"url": f"http://127.0.0.1:{server.server_port}"}), flush=True)
    while True:
        for event, _ in ready.select():
            if event.fileobj is sys.stdin:
                sys.exit(0)
            server.handle_request()
"#,
            0o700,
        );
        let owner_config = root.join("opencode-owner-config");
        fs::create_dir(&owner_config).unwrap();
        Self {
            claude,
            opencode,
            owner_config,
        }
    }
}

async fn start_worker(
    hub: &TestHub,
    fixture: WorkerFixture,
    account: &str,
    codexbar: PathBuf,
    clock: Arc<Mutex<Instant>>,
) -> (
    Running,
    watch::Receiver<SessionState>,
    watch::Receiver<Option<bool>>,
) {
    start_worker_with_discovery(hub, fixture, account, codexbar, clock, None).await
}

async fn start_worker_with_discovery(
    hub: &TestHub,
    fixture: WorkerFixture,
    account: &str,
    codexbar: PathBuf,
    clock: Arc<Mutex<Instant>>,
    discovery: Option<&LegacyDiscovery>,
) -> (
    Running,
    watch::Receiver<SessionState>,
    watch::Receiver<Option<bool>>,
) {
    let WorkerFixture {
        root,
        token_file,
        ca_cert,
        machine_id,
    } = fixture;
    let data_dir = root.join(format!("store-{machine_id}"));
    let store = WorkerStore::open(&data_dir).expect("worker store");
    crate::support::seed_npm_cache(&data_dir, "0.0.0");
    let secrets = crate::support::TempSecrets::new();
    let config = WorkerConfig {
        secrets: secrets.config(),
        memory: Default::default(),
        jobs: Default::default(),
        machine: Default::default(),
        attachments: Default::default(),
        claude_code: Some(canterlot_worker::config::ClaudeCodeConfig {
            executable: discovery.map_or_else(|| "/bin/false".into(), |cli| cli.claude.clone()),
            account: account.into(),
            ..Default::default()
        }),
        codex: None,
        hub_url: format!("https://localhost:{}", hub.addr.port()),
        ca_cert,
        token_file,
        machine_id,
        installation_id: hub.installation.installation_id,
        restore_generation: hub.installation.restore_generation,
        data_dir: data_dir.clone(),
        timers: WorkerTimers {
            handshake: Duration::from_secs(3),
            heartbeat: Duration::from_millis(40),
            heartbeat_ack: Duration::from_millis(200),
            range_ack: Duration::from_millis(300),
            backoff_min: Duration::from_millis(200),
            backoff_max: Duration::from_millis(400),
            backoff_reset_after: Duration::from_millis(500),
            ..Default::default()
        },
        execution: Default::default(),
        opencode: Some(canterlot_worker::config::OpenCodeConfig {
            executable: discovery.map_or_else(|| "/bin/false".into(), |cli| cli.opencode.clone()),
            owner_config: discovery.map(|cli| cli.owner_config.clone()),
            account: account.into(),
            ..Default::default()
        }),
        pi: None,
        legacy_ignored: None,
        hub_dial: None,
        runners: Default::default(),
        shutdown_inhibit: false,
        container: Default::default(),
    };
    let route = Arc::new(
        CodexBarLimitsSource::new(Some(codexbar), Duration::from_secs(900), None)
            .with_clock(move || *clock.lock().expect("test clock lock")),
    ) as Arc<dyn LimitsSource>;
    let routes = HashMap::from([
        ("opencode".to_owned(), Arc::clone(&route)),
        ("claude".to_owned(), route),
    ]);
    let limits_source: Arc<dyn LimitsSource> =
        Arc::new(RoutedLimitsSource::new(routes, Arc::new(NoLimitsSource)));
    let (status_tx, status_rx) = watch::channel(None);
    let worker = Worker::new(config, store)
        .with_runtime_dir(data_dir.join("runtime"))
        .with_release_gates(ReleaseGates::tests_with_go_usage_poll())
        .with_legacy_go_status_watch(status_tx)
        .with_limits_source(limits_source);
    let mut state = worker.state();
    let (stop, shutdown) = watch::channel(false);
    let join = tokio::spawn(worker.run(shutdown));
    timeout(Duration::from_secs(15), async {
        while *state.borrow_and_update() != SessionState::Live {
            state.changed().await.expect("session state channel");
        }
    })
    .await
    .expect("worker must become live");
    (
        Running {
            stop,
            join,
            _secrets: secrets,
        },
        state,
        status_rx,
    )
}

async fn wait_legacy_discovery(hub: &TestHub, pool: &PgPool, machine: Uuid, account: &str) -> Uuid {
    let connection = hub
        .registry
        .connection_id(machine)
        .expect("live connection");
    timeout(Duration::from_secs(15), async {
        loop {
            assert_eq!(hub.registry.connection_id(machine), Some(connection));
            let reported: bool = sqlx::query_scalar(
                "select
                    exists(select 1 from machine_harnesses
                           where machine_id=$1 and provider='opencode' and account=$2
                             and models @> '[{\"id\":\"opencode-go/legacy-fixture\"}]'::jsonb)
                    and exists(select 1 from machine_harnesses
                               where machine_id=$1 and provider='claude' and account=$2)",
            )
            .bind(machine)
            .bind(account)
            .fetch_one(pool)
            .await
            .expect("legacy discovery query");
            if reported {
                break;
            }
            yield_now().await;
        }
    })
    .await
    .expect("worker must report matching OpenCode and Claude on its current connection");
    assert_eq!(hub.registry.connection_id(machine), Some(connection));
    eprintln!(
        "delivery fixture: machine={machine} connection={connection} account={account} discovered"
    );
    connection
}

async fn request_legacy_opencode_poll(hub: &TestHub, pool: &PgPool, account: &str) {
    use canterlot_hub::crunch::{PollRequest, request_poll_outcome};

    let outcome = request_poll_outcome(
        pool,
        &hub.registry,
        "opencode",
        account,
        Duration::ZERO,
        true,
        db_now(pool).await,
    )
    .await
    .expect("hub legacy poll request");
    assert_eq!(
        outcome,
        PollRequest::Sent,
        "hub must select the discovered legacy scope"
    );
}

async fn stop_worker(running: Running) {
    running.stop.send_replace(true);
    timeout(Duration::from_secs(10), running.join)
        .await
        .expect("worker stop must finish")
        .expect("worker task")
        .expect("worker run result");
}

fn send_poll(hub: &TestHub, machine_id: Uuid, provider: &str, account: &str) {
    let sender = hub
        .registry
        .command_sender(machine_id)
        .expect("live worker connection");
    sender
        .try_send(ControlDown {
            msg: Some(control_down::Msg::PollLimits(PollLimits {
                provider: provider.into(),
                owner_refresh: true,
                account: account.into(),
            })),
        })
        .expect("poll message fits control queue");
}

fn advance_clock(clock: &Mutex<Instant>) {
    let mut now = clock.lock().expect("test clock lock");
    *now += Duration::from_secs(10);
}

async fn write_machine_credentials(
    root: &Path,
    name: &str,
    machine: &machines::NewMachine,
) -> PathBuf {
    let path = root.join(format!("token-{name}"));
    fs::write(&path, &machine.token).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
    path
}

#[tokio::test]
async fn connected_worker_stops_after_committed_named_transition_and_stays_bounded() {
    let pool = testkit::db().await;
    let hub = spawn_test_hub_with(
        pool.clone(),
        TestHubOptions {
            timers: hub_timers(),
            go_usage_poll: Some(config()),
            ..Default::default()
        },
    )
    .await;
    timeout(
        Duration::from_secs(10),
        canterlot_hub::bus::EventBus::local().wait_ready(),
    )
    .await
    .expect("postcommit event bus listener must be ready");
    let owner = hub.installation.owner_id;
    let root = TempDir::new().unwrap();
    let (codexbar, log) = spy_script(root.path());
    let discovery = LegacyDiscovery::new(root.path());
    let ca_cert = root.path().join("ca.pem");
    fs::write(&ca_cert, &hub.pki.ca_pem).unwrap();

    let machine_a = machines::add(&pool, owner, "legacy-a-worker-one")
        .await
        .expect("machine A");
    let token_a = write_machine_credentials(root.path(), "a", &machine_a).await;
    let origin = crate::frozen_clock::Timeline::start().origin();
    let clock_a = Arc::new(Mutex::new(origin));
    let clock_b = Arc::new(Mutex::new(origin));

    // Один и тот же живой воркер проходит все переходы без переподключений.
    let fixture_a = WorkerFixture {
        root: root.path().to_path_buf(),
        token_file: token_a,
        ca_cert: ca_cert.clone(),
        machine_id: machine_a.machine_id,
    };
    let (worker_a, _state_a, mut status_a) = start_worker_with_discovery(
        &hub,
        fixture_a,
        "legacy-a",
        codexbar.clone(),
        Arc::clone(&clock_a),
        Some(&discovery),
    )
    .await;
    let connection_a = wait_legacy_discovery(&hub, &pool, machine_a.machine_id, "legacy-a").await;
    wait_status(&mut status_a, false).await;
    request_legacy_opencode_poll(&hub, &pool, "legacy-a").await;
    wait_provider_count(&log, "opencodego", 1).await;

    // >32 подтверждённых чужих пар владельца не должны превращаться в огромный
    // невалидный список и закрывать A.
    let mut unrelated = canterlot_hub::db::begin(&pool)
        .await
        .expect("begin unrelated named pairs");
    for index in 0..40 {
        let account = format!("other-{index:02}");
        insert_named_in_tx(&mut unrelated, owner, &account, machine_a.machine_id)
            .await
            .expect("unrelated named pair");
        append_invalidation_in_tx(&mut unrelated, owner, &account)
            .await
            .expect("unrelated invalidation");
    }
    unrelated
        .commit()
        .await
        .expect("commit unrelated named pairs");
    advance_clock(&clock_a);
    request_legacy_opencode_poll(&hub, &pool, "legacy-a").await;
    wait_provider_count(&log, "opencodego", 2).await;

    // Откат подтверждения A (вместе с событием) не должен оставить подавление.
    let mut rolled_back = canterlot_hub::db::begin(&pool)
        .await
        .expect("begin rolled-back confirmation");
    insert_named_in_tx(&mut rolled_back, owner, "legacy-a", machine_a.machine_id)
        .await
        .expect("uncommitted named A");
    append_invalidation_in_tx(&mut rolled_back, owner, "legacy-a")
        .await
        .expect("uncommitted invalidation");
    rolled_back.rollback().await.expect("rollback confirmation");
    advance_clock(&clock_a);
    request_legacy_opencode_poll(&hub, &pool, "legacy-a").await;
    wait_provider_count(&log, "opencodego", 3).await;

    // Подтверждение A и настоящее postcommit-уведомление в одной транзакции.
    let mut confirmed = canterlot_hub::db::begin(&pool)
        .await
        .expect("begin confirmation A");
    insert_named_in_tx(&mut confirmed, owner, "legacy-a", machine_a.machine_id)
        .await
        .expect("named A");
    append_invalidation_in_tx(&mut confirmed, owner, "legacy-a")
        .await
        .expect("postcommit invalidation A");
    confirmed.commit().await.expect("commit confirmation A");
    wait_status(&mut status_a, true).await;
    advance_clock(&clock_a);

    // Устаревший запрос уже в очереди хаба. Следом идёт контрольный опрос того же потока.
    send_poll(&hub, machine_a.machine_id, "opencode", "legacy-a");
    send_poll(&hub, machine_a.machine_id, "claude", "legacy-a");
    wait_provider_count(&log, "claude", 1).await;
    assert_eq!(
        provider_count(&log, "opencodego"),
        3,
        "connected worker must not start CodexBar A after postcommit named update"
    );

    // Второй уже подключённый воркер с тем же старым входом A получает тот же
    // точный авторитетный статус; другой провайдер с той же строкой работает.
    let machine_b = machines::add(&pool, owner, "legacy-a-worker-two")
        .await
        .expect("machine B");
    let token_b = write_machine_credentials(root.path(), "b", &machine_b).await;
    let fixture_b = WorkerFixture {
        root: root.path().to_path_buf(),
        token_file: token_b,
        ca_cert,
        machine_id: machine_b.machine_id,
    };
    let (worker_b, _state_b, mut status_b) = start_worker_with_discovery(
        &hub,
        fixture_b,
        "legacy-a",
        codexbar,
        Arc::clone(&clock_b),
        Some(&discovery),
    )
    .await;
    let connection_b = wait_legacy_discovery(&hub, &pool, machine_b.machine_id, "legacy-a").await;
    wait_status(&mut status_b, true).await;
    send_poll(&hub, machine_b.machine_id, "opencode", "legacy-a");
    send_poll(&hub, machine_b.machine_id, "claude", "legacy-a");
    wait_provider_count(&log, "claude", 2).await;
    assert_eq!(
        provider_count(&log, "opencodego"),
        3,
        "every relevant connected worker with converted legacy account A must stop CodexBar"
    );
    assert_eq!(
        hub.registry.connection_id(machine_a.machine_id),
        Some(connection_a)
    );
    assert_eq!(
        hub.registry.connection_id(machine_b.machine_id),
        Some(connection_b)
    );

    stop_worker(worker_b).await;
    wait_connection_gone(&hub, machine_b.machine_id).await;
    stop_worker(worker_a).await;
    wait_connection_gone(&hub, machine_a.machine_id).await;
    assert_eq!(provider_count(&log, "opencodego"), 3);
    assert_eq!(provider_count(&log, "claude"), 2);
    eprintln!("legacy CodexBar totals: opencodego=3 claude=2");

    // Без локальных профилей воркер не создаёт реестр и безопасно принимает статус.
    for machine_id in [machine_a.machine_id, machine_b.machine_id] {
        assert!(
            !root
                .path()
                .join(format!("store-{machine_id}"))
                .join("go-profiles")
                .exists(),
            "worker without named profiles must not create a local profile registry"
        );
    }
    hub.shutdown.send(()).unwrap();
    timeout(Duration::from_secs(10), hub.join)
        .await
        .expect("hub stops in time")
        .expect("hub task")
        .expect("hub result");
}

const TRANSITION_PROFILE: Uuid = Uuid::from_u128(0x4740_0000_0000_7000_8000_0000_0000_0001);
const TRANSITION_REVISION: Uuid = Uuid::from_u128(0x4740_0000_0000_7000_8000_0000_0000_0002);
const TRANSITION_CONNECTION: Uuid = Uuid::from_u128(0x4740_0000_0000_7000_8000_0000_0000_0003);
const TRANSITION_MODEL: &str = "opencode-go/deepseek-v4.1-flash";

fn idle_scheduler_config() -> go_usage::GoUsageSchedulerConfig {
    go_usage::GoUsageSchedulerConfig {
        tick: Duration::from_secs(3600),
        candidate_limit: 0,
        startup_invalidate: false,
        ..Default::default()
    }
}

async fn db_now(pool: &PgPool) -> DateTime<Utc> {
    sqlx::query_scalar("select clock_timestamp()")
        .fetch_one(pool)
        .await
        .expect("database now")
}

fn transition_declarations(account: &str) -> GoDeclarations {
    let models = vec![TRANSITION_MODEL.to_owned()];
    GoDeclarations {
        schema_version: SCHEMA_VERSION,
        sources: vec![GoSourceDeclaration {
            account: account.into(),
            profile_id: TRANSITION_PROFILE.to_string(),
            binding_revision: TRANSITION_REVISION.to_string(),
            source_state: GoSourceState::Ready as i32,
        }],
        launches: vec![GoLaunchDeclaration {
            harness: "opencode".into(),
            account: account.into(),
            profile_id: TRANSITION_PROFILE.to_string(),
            binding_revision: TRANSITION_REVISION.to_string(),
            catalog_state: GoCatalogState::Ready as i32,
            models,
            model_details: vec![GoLaunchModel {
                model: TRANSITION_MODEL.into(),
                efforts: vec!["medium".into(), "high".into()],
                default_effort: "medium".into(),
            }],
        }],
    }
}

async fn wait_machine_report(pool: &PgPool, machine: Uuid) {
    timeout(Duration::from_secs(15), async {
        loop {
            let done: bool =
                sqlx::query_scalar("select reported_at is not null from machines where id=$1")
                    .bind(machine)
                    .fetch_one(pool)
                    .await
                    .expect("machine report query");
            if done {
                break;
            }
            yield_now().await;
        }
    })
    .await
    .expect("machine report must be applied before synthetic harness row");
}

async fn apply_transition_declarations(pool: &PgPool, owner: Uuid, machine: Uuid, account: &str) {
    let restore: Uuid = sqlx::query_scalar("select restore_generation from installation")
        .fetch_one(pool)
        .await
        .expect("installation restore generation");
    let mut tx = canterlot_hub::db::begin(pool)
        .await
        .expect("begin synthetic declarations");
    let outcome = go_declarations::apply_report_declarations_in_tx(
        &mut tx,
        owner,
        machine,
        TRANSITION_CONNECTION,
        restore,
        true,
        Some(&transition_declarations(account)),
        db_now(pool).await,
    )
    .await
    .expect("apply synthetic declarations");
    assert!(matches!(
        outcome,
        go_declarations::DeclarationOutcome::Applied { .. }
    ));
    tx.commit().await.expect("commit synthetic declarations");
}

fn transition_window(
    status: GoUsageWindowStatus,
    percent: u32,
    reset: DateTime<Utc>,
) -> GoUsagePollWindow {
    GoUsagePollWindow {
        status: status as i32,
        percent: Some(percent),
        resets_at_seconds: u64::try_from(reset.timestamp()).unwrap(),
        resets_at_nanos: reset.timestamp_subsec_nanos(),
    }
}

async fn publish_transition_snapshot(pool: &PgPool, owner: Uuid, machine: Uuid, account: &str) {
    sqlx::query(
        "insert into provider_limits(provider,account) values('opencode',$1)
         on conflict do nothing",
    )
    .bind(account)
    .execute(pool)
    .await
    .expect("seed provider limits row");
    let restore: Uuid = sqlx::query_scalar("select restore_generation from installation")
        .fetch_one(pool)
        .await
        .expect("installation restore generation");
    let now = db_now(pool).await;
    {
        let mut tx = canterlot_hub::db::begin(pool)
            .await
            .expect("begin poll source");
        go_usage::set_poll_source_in_tx(
            &mut tx,
            owner,
            account,
            go_usage::PollSource {
                machine_id: machine,
                profile_id: TRANSITION_PROFILE,
                binding_revision: TRANSITION_REVISION,
            },
            now,
        )
        .await
        .expect("set synthetic poll source");
        tx.commit().await.expect("commit poll source");
    }
    let mut tx = canterlot_hub::db::begin(pool)
        .await
        .expect("begin synthetic poll");
    sqlx::query("update go_usage_poll_state set next_due_at=null where owner_id=$1 and account=$2")
        .bind(owner)
        .bind(account)
        .execute(&mut *tx)
        .await
        .expect("clear next due");
    go_usage::request_poll_in_tx(&mut tx, owner, account, now)
        .await
        .expect("request synthetic poll");
    let started = match go_usage::start_poll_in_tx(
        &mut tx,
        &go_usage::PollStartRequest {
            owner_id: owner,
            account: account.to_owned(),
            connection: go_usage::AuthenticatedConnection {
                machine_id: machine,
                connection_id: TRANSITION_CONNECTION,
            },
            restore_generation: restore,
            reply_deadline: now + ChronoDuration::seconds(60),
        },
        now,
    )
    .await
    .expect("start synthetic poll")
    {
        go_usage::PollStart::Started(started) => started,
        other => panic!("expected started synthetic poll, got {other:?}"),
    };
    tx.commit().await.expect("commit synthetic poll start");
    let fetched = db_now(pool).await;
    let reply = GoUsagePollResult {
        account: started.request.account.clone(),
        profile_id: started.request.profile_id.to_string(),
        binding_revision: started.request.binding_revision.to_string(),
        attempt: started.request.attempt,
        restore_generation: started.request.restore_generation.to_string(),
        connection_id: started.request.connection_id.to_string(),
        success: Some(GoUsagePollSuccess {
            fetched_at_ms: u64::try_from(fetched.timestamp_millis()).unwrap(),
            rolling: Some(transition_window(
                GoUsageWindowStatus::Ok,
                20,
                fetched + ChronoDuration::hours(4),
            )),
            weekly: Some(transition_window(
                GoUsageWindowStatus::Ok,
                30,
                fetched + ChronoDuration::days(6),
            )),
            monthly: Some(transition_window(
                GoUsageWindowStatus::Ok,
                40,
                fetched + ChronoDuration::days(20),
            )),
        }),
        failure: None,
    };
    let mut tx = canterlot_hub::db::begin(pool)
        .await
        .expect("begin synthetic publish");
    let outcome = go_usage::record_reply_in_tx(
        &mut tx,
        go_usage::PollReplyTrust {
            owner_id: owner,
            connection: go_usage::AuthenticatedConnection {
                machine_id: machine,
                connection_id: TRANSITION_CONNECTION,
            },
            restore_generation: restore,
            hub_received_at: db_now(pool).await,
            next_due_at: fetched + ChronoDuration::minutes(4),
        },
        &reply,
    )
    .await
    .expect("record synthetic poll reply");
    assert!(matches!(
        outcome,
        go_usage::RecordedPollReply::Published { .. }
    ));
    tx.commit().await.expect("commit synthetic poll reply");
}

fn status_of(response: &testkit::TestResponse) -> u16 {
    response.status.as_u16()
}

#[tokio::test]
async fn http_conversion_confirm_publishes_evidence_and_suppresses_connected_worker_without_reconnect()
 {
    let pool = testkit::db().await;
    let hub = spawn_test_hub_with(
        pool.clone(),
        TestHubOptions {
            timers: hub_timers(),
            http: Some(testkit::test_http_config()),
            go_usage_poll: Some(idle_scheduler_config()),
            ..Default::default()
        },
    )
    .await;
    timeout(
        Duration::from_secs(10),
        canterlot_hub::bus::EventBus::local().wait_ready(),
    )
    .await
    .expect("postcommit event bus listener must be ready");
    let owner = hub.installation.owner_id;
    let root = TempDir::new().unwrap();
    let (codexbar_a, log_a) = spy_script(root.path());
    let ca_cert = root.path().join("ca.pem");
    fs::write(&ca_cert, &hub.pki.ca_pem).unwrap();
    let root_b = TempDir::new().unwrap();
    let (codexbar_b, log_b) = spy_script(root_b.path());

    let machine_b = machines::add(&pool, owner, "legacy-b-http-worker")
        .await
        .expect("machine B");
    let token_b = write_machine_credentials(root.path(), "b", &machine_b).await;
    let clock_b = Arc::new(Mutex::new(crate::frozen_clock::Timeline::start().origin()));
    let fixture_b = WorkerFixture {
        root: root_b.path().to_path_buf(),
        token_file: token_b,
        ca_cert: ca_cert.clone(),
        machine_id: machine_b.machine_id,
    };
    let (worker_b, _state_b, mut status_b) = start_worker(
        &hub,
        fixture_b,
        "legacy-b",
        codexbar_b,
        Arc::clone(&clock_b),
    )
    .await;
    wait_status(&mut status_b, false).await;

    let machine_a = machines::add(&pool, owner, "legacy-a-http-worker")
        .await
        .expect("machine A");
    let token_a = write_machine_credentials(root.path(), "a", &machine_a).await;
    let clock_a = Arc::new(Mutex::new(crate::frozen_clock::Timeline::start().origin()));
    let fixture_a = WorkerFixture {
        root: root.path().to_path_buf(),
        token_file: token_a,
        ca_cert,
        machine_id: machine_a.machine_id,
    };
    let (worker_a, _state_a, mut status_a) = start_worker(
        &hub,
        fixture_a,
        "legacy-a",
        codexbar_a,
        Arc::clone(&clock_a),
    )
    .await;
    wait_status(&mut status_a, false).await;
    wait_machine_report(&pool, machine_a.machine_id).await;
    sqlx::query(
        "insert into machine_harnesses(machine_id,harness,provider,title,account,models)
         values($1,'opencode','opencode','OpenCode','legacy-a','[]')
         on conflict (machine_id,harness)
         do update set provider=excluded.provider, account=excluded.account",
    )
    .bind(machine_a.machine_id)
    .execute(&pool)
    .await
    .unwrap();

    send_poll(&hub, machine_a.machine_id, "opencode", "legacy-a");
    wait_provider_count(&log_a, "opencodego", 1).await;

    apply_transition_declarations(&pool, owner, machine_a.machine_id, "legacy-a").await;
    publish_transition_snapshot(&pool, owner, machine_a.machine_id, "legacy-a").await;
    let client = TestClient::in_process(canterlot_hub::http::router(
        hub.app()
            .clone()
            .with_go_declarations_and_usage_poll_for_tests(),
    ))
    .as_owner();
    let preview_path = "/api/v1/go-accounts/conversion/preview";
    let confirm_path = "/api/v1/go-accounts/conversion/confirm";
    let preview_body = json!({
        "kind": "conversion",
        "account": "legacy-a",
        "polling_machine_id": machine_a.machine_id,
        "legacy_scopes": [],
    });
    let preview = client
        .send(Method::POST, preview_path, None, Some(preview_body.clone()))
        .await;
    assert_eq!(status_of(&preview), 200, "{:?}", preview.json::<Value>());
    let preview_json: Value = preview.json();
    assert_eq!(preview_json["status"], "ready", "{preview_json}");
    let confirm_body = json!({
        "preview_id": preview_json["preview_id"],
        "confirmation_id": preview_json["confirmation_id"],
        "kind": "conversion",
        "account": "legacy-a",
        "expected": preview_json["expected"],
    });

    // Пока идёт пробный опрос, старый A ещё разрешён.
    advance_clock(&clock_a);
    send_poll(&hub, machine_a.machine_id, "opencode", "legacy-a");
    wait_provider_count(&log_a, "opencodego", 2).await;

    // Устаревшее подтверждение из-за сдвинутого снимка отклоняется без перехода.
    sqlx::query(
        "update go_usage_snapshots
            set hub_started_at = hub_started_at - interval '86400 seconds'
          where owner_id=$1 and account='legacy-a'",
    )
    .bind(owner)
    .execute(&pool)
    .await
    .unwrap();
    let stale = client
        .send(
            Method::POST,
            confirm_path,
            Some("confirm-stale-a"),
            Some(confirm_body.clone()),
        )
        .await;
    assert_eq!(status_of(&stale), 409, "{:?}", stale.json::<Value>());
    assert_eq!(
        stale.json::<Value>()["error"]["code"],
        "go_accounts_conflict"
    );
    let lifecycle_before: i64 = sqlx::query_scalar(
        "select count(*) from quota_pair_lifecycle
          where owner_id=$1 and provider='opencode' and account='legacy-a'",
    )
    .bind(owner)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(lifecycle_before, 0);
    let invalidations_before: i64 = sqlx::query_scalar(
        "select count(*) from events
          where kind='limits_pair_invalidated' and payload->>'account'='legacy-a'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(invalidations_before, 0);

    // После неудачного подтверждения старый A всё ещё разрешён.
    advance_clock(&clock_a);
    send_poll(&hub, machine_a.machine_id, "opencode", "legacy-a");
    wait_provider_count(&log_a, "opencodego", 3).await;
    sqlx::query(
        "update go_usage_snapshots
            set hub_started_at = hub_started_at + interval '86400 seconds'
          where owner_id=$1 and account='legacy-a'",
    )
    .bind(owner)
    .execute(&pool)
    .await
    .unwrap();

    let preview2 = client
        .send(Method::POST, preview_path, None, Some(preview_body))
        .await;
    assert_eq!(status_of(&preview2), 200, "{:?}", preview2.json::<Value>());
    let preview2_json: Value = preview2.json();
    assert_eq!(preview2_json["status"], "ready", "{preview2_json}");
    let confirm_body2 = json!({
        "preview_id": preview2_json["preview_id"],
        "confirmation_id": preview2_json["confirmation_id"],
        "kind": "conversion",
        "account": "legacy-a",
        "expected": preview2_json["expected"],
    });
    let connection_before = hub
        .registry
        .connection_id(machine_a.machine_id)
        .expect("worker A connection before confirmation");
    let confirmed = client
        .send(
            Method::POST,
            confirm_path,
            Some("confirm-ok-a"),
            Some(confirm_body2),
        )
        .await;
    assert_eq!(
        status_of(&confirmed),
        200,
        "{:?}",
        confirmed.json::<Value>()
    );
    let view: Value = confirmed.json();
    let account_view = view["accounts"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["account"] == "legacy-a")
        .expect("confirmed legacy-a in inventory");
    assert_eq!(account_view["lifecycle"]["mode"], "named");
    assert_eq!(account_view["lifecycle"]["origin"], "converted");
    assert_eq!(
        account_view["lifecycle"]["polling_machine_id"],
        machine_a.machine_id.to_string()
    );
    assert_eq!(account_view["evidence"], "published");

    let lifecycle: (String, String, Option<Uuid>) = sqlx::query_as(
        "select mode, origin, polling_machine_id from quota_pair_lifecycle
          where owner_id=$1 and provider='opencode' and account='legacy-a'",
    )
    .bind(owner)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(
        lifecycle,
        (
            "named".to_owned(),
            "converted".to_owned(),
            Some(machine_a.machine_id)
        )
    );
    let projection: (Option<i32>, Option<i32>, Option<i32>) = sqlx::query_as(
        "select five_hour_used_permille, weekly_used_permille, monthly_used_permille
           from provider_limits where provider='opencode' and account='legacy-a'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(projection, (Some(200), Some(300), Some(400)));
    let invalidations_after: i64 = sqlx::query_scalar(
        "select count(*) from events
          where kind='limits_pair_invalidated' and payload->>'account'='legacy-a'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert!(
        invalidations_after > invalidations_before,
        "successful confirmation must publish real postcommit invalidation"
    );

    // Барьер доставки — наблюдаемый применённый статус; соединение не пересоздано.
    wait_status(&mut status_a, true).await;
    assert_eq!(
        hub.registry.connection_id(machine_a.machine_id),
        Some(connection_before),
        "transition must not reconnect worker A"
    );
    advance_clock(&clock_a);
    send_poll(&hub, machine_a.machine_id, "opencode", "legacy-a");
    send_poll(&hub, machine_a.machine_id, "claude", "legacy-a");
    wait_provider_count(&log_a, "claude", 1).await;
    assert_eq!(
        provider_count(&log_a, "opencodego"),
        3,
        "no legacy CodexBar A invocation after confirmation barrier"
    );

    // Несвязанная пара B и её старый путь остаются нетронутыми.
    {
        let current = *status_b.borrow();
        assert_eq!(current, Some(false), "unrelated worker B stays allowing");
    }
    advance_clock(&clock_b);
    send_poll(&hub, machine_b.machine_id, "opencode", "legacy-b");
    wait_provider_count(&log_b, "opencodego", 1).await;

    stop_worker(worker_b).await;
    wait_connection_gone(&hub, machine_b.machine_id).await;
    stop_worker(worker_a).await;
    wait_connection_gone(&hub, machine_a.machine_id).await;
    hub.shutdown.send(()).unwrap();
    timeout(Duration::from_secs(10), hub.join)
        .await
        .expect("hub stops in time")
        .expect("hub task")
        .expect("hub result");
}
