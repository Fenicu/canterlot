//! Каталоги именованных профилей Go: точные привязки, отсечение поздних
//! результатов, ошибки и границы без запуска настоящих CLI.

use std::{
    collections::BTreeSet,
    fs,
    os::unix::fs::PermissionsExt,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use canterlot_proto::worker::v1::{GoCatalogState, GoSourceState};
use canterlot_worker::{
    config::WorkerConfig,
    go_profiles::{GoProfiles, PublicProfile},
    machine::{
        go_catalog::{
            GoCatalogPipeline, GoCatalogProbeRequest, GoCatalogProber, GoCatalogSchedule,
        },
        go_discovery::{CatalogEvidence, declarations_from_status},
    },
};
use tokio::sync::{Notify, mpsc};

const MODEL_PAID: &str = "opencode-go/deepseek-v4.1-flash";
const MODEL_FREE: &str = "opencode-go/subq-savant-1.4-free";
const MODEL_OTHER: &str = "opencode-go/deepseek-v4-pro";

fn ready(models: Vec<String>) -> CatalogEvidence {
    CatalogEvidence::Ready(
        models
            .into_iter()
            .map(|model| canterlot_proto::worker::v1::GoLaunchModel {
                model,
                efforts: vec!["medium".into(), "high".into()],
                default_effort: "medium".into(),
            })
            .collect(),
    )
}

fn profile_rig() -> (tempfile::TempDir, GoProfiles) {
    let root = tempfile::tempdir().expect("fixture root");
    fs::set_permissions(root.path(), fs::Permissions::from_mode(0o700)).expect("private root");
    let data = root.path().join("store");
    fs::create_dir_all(&data).expect("data dir");
    fs::set_permissions(&data, fs::Permissions::from_mode(0o700)).expect("private data");
    let profiles = GoProfiles::new(data);
    (root, profiles)
}

fn create(profiles: &GoProfiles, account: &str, harnesses: &[&str], key: &str) -> PublicProfile {
    profiles
        .create(
            account,
            &harnesses
                .iter()
                .map(|name| (*name).to_owned())
                .collect::<Vec<_>>(),
            true,
            true,
            key.as_bytes(),
        )
        .expect("create profile")
}

fn fast_schedule() -> GoCatalogSchedule {
    GoCatalogSchedule {
        watch_interval: Duration::from_millis(20),
        refresh_interval: Duration::from_millis(20),
        retry_delays: vec![Duration::from_millis(20)],
        probe_timeout: Duration::from_secs(2),
        max_concurrency: 2,
    }
}

type Handler = Box<dyn Fn(&GoCatalogProbeRequest) -> CatalogEvidence + Send + Sync>;

struct SyntheticProber {
    handler: Mutex<Handler>,
    requests: Mutex<Vec<GoCatalogProbeRequest>>,
}

impl SyntheticProber {
    fn new(
        handler: impl Fn(&GoCatalogProbeRequest) -> CatalogEvidence + Send + Sync + 'static,
    ) -> Arc<Self> {
        Arc::new(Self {
            handler: Mutex::new(Box::new(handler)),
            requests: Mutex::new(Vec::new()),
        })
    }

    fn requests(&self) -> Vec<GoCatalogProbeRequest> {
        self.requests.lock().unwrap().clone()
    }

    fn set(
        &self,
        handler: impl Fn(&GoCatalogProbeRequest) -> CatalogEvidence + Send + Sync + 'static,
    ) {
        *self.handler.lock().unwrap() = Box::new(handler);
    }
}

impl GoCatalogProber for SyntheticProber {
    fn probe<'a>(
        &'a self,
        request: GoCatalogProbeRequest,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = CatalogEvidence> + Send + 'a>> {
        self.requests.lock().unwrap().push(request.clone());
        let evidence = (self.handler.lock().unwrap())(&request);
        Box::pin(async move { evidence })
    }
}

struct DeferredProber {
    started: mpsc::UnboundedSender<GoCatalogProbeRequest>,
    release: Arc<Notify>,
    result: Mutex<CatalogEvidence>,
}

impl GoCatalogProber for DeferredProber {
    fn probe<'a>(
        &'a self,
        request: GoCatalogProbeRequest,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = CatalogEvidence> + Send + 'a>> {
        let started = self.started.clone();
        let release = Arc::clone(&self.release);
        let result = self.result.lock().unwrap().clone();
        Box::pin(async move {
            let _ = started.send(request);
            release.notified().await;
            result
        })
    }
}

fn launch<'a>(
    declarations: &'a canterlot_proto::worker::v1::GoDeclarations,
    harness: &str,
    account: &str,
) -> &'a canterlot_proto::worker::v1::GoLaunchDeclaration {
    declarations
        .launches
        .iter()
        .find(|launch| launch.harness == harness && launch.account == account)
        .unwrap_or_else(|| panic!("missing launch {harness}/{account}"))
}

#[tokio::test]
async fn pipeline_probes_exact_pins_without_cartesian_synthesis() {
    let (_root, profiles) = profile_rig();
    let a = create(&profiles, "go-primary", &["pi", "opencode"], "key-a");
    let b = create(&profiles, "go-pi", &["pi"], "key-b");
    let status = profiles.status().unwrap();
    let prober = SyntheticProber::new(|request| {
        match (request.account.as_str(), request.harness.as_str()) {
            ("go-primary", "pi") => ready(vec![MODEL_PAID.into(), MODEL_FREE.into()]),
            ("go-primary", "opencode") => ready(vec![MODEL_PAID.into()]),
            ("go-pi", "pi") => ready(vec![MODEL_FREE.into()]),
            _ => CatalogEvidence::Unsupported,
        }
    });
    let pipeline = Arc::new(GoCatalogPipeline::new(prober.clone()).with_schedule(fast_schedule()));
    assert!(pipeline.reconcile(&status));
    let discovery = pipeline.discovery();
    for harness in ["pi", "opencode"] {
        let evidence = discovery.evidence(&descriptor(&a, harness));
        assert_eq!(evidence.len(), 1);
        assert!(
            matches!(
                evidence[0].evidence,
                CatalogEvidence::Stale | CatalogEvidence::Unsupported
            ),
            "before probes must not be ready"
        );
    }
    let updates = Arc::new(AtomicUsize::new(0));
    let updates_task = Arc::clone(&updates);
    pipeline
        .run_due(move || {
            updates_task.fetch_add(1, Ordering::SeqCst);
        })
        .await;
    assert!(updates.load(Ordering::SeqCst) >= 3);
    let requests: BTreeSet<(String, String, String, String)> = prober
        .requests()
        .into_iter()
        .map(|request| {
            (
                request.account,
                request.profile_id,
                request.binding_revision,
                request.harness,
            )
        })
        .collect();
    assert_eq!(
        requests.len(),
        3,
        "exactly A/pi, A/opencode, B/pi were probed"
    );
    assert!(requests.contains(&(
        "go-primary".into(),
        a.profile_id.clone(),
        a.binding_revision.clone(),
        "pi".into()
    )));
    assert!(requests.contains(&(
        "go-primary".into(),
        a.profile_id.clone(),
        a.binding_revision.clone(),
        "opencode".into()
    )));
    assert!(requests.contains(&(
        "go-pi".into(),
        b.profile_id.clone(),
        b.binding_revision.clone(),
        "pi".into()
    )));
    let declarations = declarations_from_status(&status, discovery.as_ref()).unwrap();
    assert!(canterlot_proto::go_declarations::valid_declarations(
        &declarations
    ));
    let a_pi = launch(&declarations, "pi", "go-primary");
    assert_eq!(a_pi.catalog_state, GoCatalogState::Ready as i32);
    assert_eq!(a_pi.models, vec![MODEL_PAID, MODEL_FREE]);
    let a_oc = launch(&declarations, "opencode", "go-primary");
    assert_eq!(a_oc.models, vec![MODEL_PAID]);
    let b_pi = launch(&declarations, "pi", "go-pi");
    assert_eq!(b_pi.models, vec![MODEL_FREE]);
    assert!(
        !declarations
            .launches
            .iter()
            .any(|l| l.account == "go-pi" && l.harness == "opencode")
    );
    assert_eq!(declarations.sources.len(), 2);
    assert!(
        declarations
            .sources
            .iter()
            .all(|s| s.source_state == GoSourceState::Ready as i32)
    );
}

fn descriptor(
    profile: &PublicProfile,
    harness: &str,
) -> canterlot_worker::machine::go_discovery::GoProfileDescriptor {
    canterlot_worker::machine::go_discovery::GoProfileDescriptor {
        account: profile.account.clone(),
        profile_id: profile.profile_id.clone(),
        binding_revision: profile.binding_revision.clone(),
        harnesses: vec![harness.to_owned()],
        source_state: profile.source_state.clone(),
    }
}

#[tokio::test]
async fn rotated_profile_rejects_late_result_from_old_revision() {
    let (_root, profiles) = profile_rig();
    let profile = create(&profiles, "rotating", &["pi"], "key-rot-1");
    let old_status = profiles.status().unwrap();
    let (started_tx, mut started_rx) = mpsc::unbounded_channel();
    let release = Arc::new(Notify::new());
    let prober = Arc::new(DeferredProber {
        started: started_tx,
        release: Arc::clone(&release),
        result: Mutex::new(ready(vec![MODEL_PAID.into()])),
    });
    let pipeline = Arc::new(GoCatalogPipeline::new(prober).with_schedule(fast_schedule()));
    assert!(pipeline.reconcile(&old_status));
    let task_pipeline = Arc::clone(&pipeline);
    let task = tokio::spawn(async move { task_pipeline.run_due(|| {}).await });
    let probed = started_rx.recv().await.expect("old probe started");
    assert_eq!(probed.binding_revision, profile.binding_revision);
    let rotated = profiles
        .rotate(
            "rotating",
            &profile.binding_revision,
            true,
            true,
            true,
            b"key-rot-2",
        )
        .expect("rotate");
    assert_ne!(rotated.binding_revision, profile.binding_revision);
    let new_status = profiles.status().unwrap();
    assert!(pipeline.reconcile(&new_status));
    let discovery = pipeline.discovery();
    let new_descriptor = descriptor(&rotated, "pi");
    let before = discovery.evidence(&new_descriptor);
    assert_eq!(before.len(), 1);
    assert!(
        matches!(before[0].evidence, CatalogEvidence::Stale),
        "new revision must not inherit old ready models"
    );
    release.notify_waiters();
    task.await.expect("probe task completes");
    let after = discovery.evidence(&new_descriptor);
    assert!(
        matches!(after[0].evidence, CatalogEvidence::Stale),
        "late old result must be discarded"
    );
    let declarations = declarations_from_status(&new_status, discovery.as_ref()).unwrap();
    let launch = launch(&declarations, "pi", "rotating");
    assert_eq!(launch.catalog_state, GoCatalogState::Stale as i32);
    assert!(launch.models.is_empty());
    let old_descriptor = descriptor(&profile, "pi");
    assert!(matches!(
        discovery.evidence(&old_descriptor)[0].evidence,
        CatalogEvidence::Stale
    ));
}

#[tokio::test]
async fn failure_timeout_missing_and_retry_never_keep_ready_models() {
    let (_root, profiles) = profile_rig();
    let _a = create(&profiles, "go-missing", &["pi"], "key-missing");
    let _b = create(&profiles, "go-timeout", &["opencode"], "key-timeout");
    let status = profiles.status().unwrap();
    let prober = SyntheticProber::new(|request| match request.account.as_str() {
        "go-missing" => CatalogEvidence::Missing,
        _ => ready(vec![MODEL_PAID.into()]),
    });
    let mut schedule = fast_schedule();
    schedule.probe_timeout = Duration::from_millis(20);
    let pipeline = Arc::new(GoCatalogPipeline::new(prober.clone()).with_schedule(schedule.clone()));
    assert!(pipeline.reconcile(&status));
    pipeline.run_due(|| {}).await;
    let discovery = pipeline.discovery();
    let declarations = declarations_from_status(&status, discovery.as_ref()).unwrap();
    assert_eq!(
        launch(&declarations, "pi", "go-missing").catalog_state,
        GoCatalogState::Missing as i32
    );
    assert_eq!(
        launch(&declarations, "opencode", "go-timeout").catalog_state,
        GoCatalogState::Ready as i32
    );

    // Ранее готовый каталог становится неопределённым, если обновление не удалось.
    prober.set(|_| CatalogEvidence::Uncertain);
    pipeline.force_refresh();
    pipeline.run_due(|| {}).await;
    let declarations = declarations_from_status(&status, discovery.as_ref()).unwrap();
    assert_eq!(
        launch(&declarations, "opencode", "go-timeout").catalog_state,
        GoCatalogState::Uncertain as i32
    );
    assert!(
        launch(&declarations, "opencode", "go-timeout")
            .models
            .is_empty()
    );

    // Зависший CLI ограничен сроком пробы и завершается неопределённостью, а не готовностью.
    let pending = Arc::new(SyntheticPending {
        started: Notify::new(),
    });
    let hung_pipeline = Arc::new(GoCatalogPipeline::new(pending).with_schedule(schedule));
    assert!(hung_pipeline.reconcile(&status));
    let completed = tokio::time::timeout(Duration::from_secs(1), hung_pipeline.run_due(|| {}))
        .await
        .expect("hung probe is bounded by schedule timeout");
    assert_eq!(completed, 2);
    let declarations =
        declarations_from_status(&status, hung_pipeline.discovery().as_ref()).unwrap();
    assert_eq!(
        launch(&declarations, "pi", "go-missing").catalog_state,
        GoCatalogState::Uncertain as i32
    );
    assert_eq!(
        launch(&declarations, "opencode", "go-timeout").catalog_state,
        GoCatalogState::Uncertain as i32
    );

    // Пропуск можно повторить после паузы, и успешное восстановление возвращает модели.
    prober.set(|_| ready(vec![MODEL_OTHER.into()]));
    pipeline.force_refresh();
    pipeline.run_due(|| {}).await;
    let declarations = declarations_from_status(&status, discovery.as_ref()).unwrap();
    assert_eq!(
        launch(&declarations, "pi", "go-missing").catalog_state,
        GoCatalogState::Ready as i32
    );
    assert_eq!(
        launch(&declarations, "pi", "go-missing").models,
        vec![MODEL_OTHER]
    );
}

struct SyntheticPending {
    started: Notify,
}

impl GoCatalogProber for SyntheticPending {
    fn probe<'a>(
        &'a self,
        _request: GoCatalogProbeRequest,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = CatalogEvidence> + Send + 'a>> {
        let started = &self.started;
        Box::pin(async move {
            started.notify_waiters();
            std::future::pending::<CatalogEvidence>().await
        })
    }
}

#[tokio::test]
async fn source_damage_clears_only_affected_profile_and_clear_withholds_all() {
    let (_root, profiles) = profile_rig();
    let a = create(&profiles, "go-healthy", &["pi"], "key-healthy");
    let b = create(&profiles, "go-damaged", &["pi"], "key-damaged");
    let status = profiles.status().unwrap();
    let prober = SyntheticProber::new(|_| ready(vec![MODEL_PAID.into()]));
    let pipeline = Arc::new(GoCatalogPipeline::new(prober).with_schedule(fast_schedule()));
    assert!(pipeline.reconcile(&status));
    pipeline.run_due(|| {}).await;
    let discovery = pipeline.discovery();
    let mut status2 = status.clone();
    for profile in &mut status2.profiles {
        if profile.account == "go-damaged" {
            profile.source_state = "changed".into();
        }
    }
    assert!(pipeline.reconcile(&status2));
    let declarations = declarations_from_status(&status2, discovery.as_ref()).unwrap();
    assert_eq!(
        launch(&declarations, "pi", "go-healthy").catalog_state,
        GoCatalogState::Ready as i32
    );
    assert_eq!(
        launch(&declarations, "pi", "go-healthy").models,
        vec![MODEL_PAID]
    );
    assert_eq!(
        launch(&declarations, "pi", "go-damaged").catalog_state,
        GoCatalogState::Stale as i32
    );
    assert!(launch(&declarations, "pi", "go-damaged").models.is_empty());
    pipeline.clear();
    let declarations = declarations_from_status(&status, discovery.as_ref()).unwrap();
    assert!(
        declarations
            .launches
            .iter()
            .all(
                |launch| launch.catalog_state == GoCatalogState::Stale as i32
                    && launch.models.is_empty()
            )
    );
    let _ = (a, b);
}

struct TrackingProber {
    active: AtomicUsize,
    max_active: AtomicUsize,
    started: mpsc::UnboundedSender<()>,
    release: Arc<Notify>,
}

impl GoCatalogProber for TrackingProber {
    fn probe<'a>(
        &'a self,
        _request: GoCatalogProbeRequest,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = CatalogEvidence> + Send + 'a>> {
        let active = &self.active;
        let max_active = &self.max_active;
        let started = self.started.clone();
        let release = Arc::clone(&self.release);
        Box::pin(async move {
            let now = active.fetch_add(1, Ordering::SeqCst) + 1;
            max_active.fetch_max(now, Ordering::SeqCst);
            let _ = started.send(());
            release.notified().await;
            active.fetch_sub(1, Ordering::SeqCst);
            ready(vec![MODEL_PAID.into()])
        })
    }
}

#[tokio::test]
async fn bounded_concurrency_limits_simultaneous_probes() {
    let (_root, profiles) = profile_rig();
    for index in 0..4 {
        create(
            &profiles,
            &format!("go-{index}"),
            &["pi"],
            &format!("key-{index}"),
        );
    }
    let status = profiles.status().unwrap();
    let (started_tx, mut started_rx) = mpsc::unbounded_channel();
    let release = Arc::new(Notify::new());
    let prober = Arc::new(TrackingProber {
        active: AtomicUsize::new(0),
        max_active: AtomicUsize::new(0),
        started: started_tx,
        release: Arc::clone(&release),
    });
    let mut schedule = fast_schedule();
    schedule.max_concurrency = 2;
    let pipeline = Arc::new(GoCatalogPipeline::new(prober.clone()).with_schedule(schedule.clone()));
    assert!(pipeline.reconcile(&status));
    let task_pipeline = Arc::clone(&pipeline);
    let task = tokio::spawn(async move { task_pipeline.run_due(|| {}).await });
    started_rx.recv().await.expect("first probe starts");
    started_rx.recv().await.expect("second probe starts");
    for _ in 0..8 {
        tokio::task::yield_now().await;
    }
    assert_eq!(prober.max_active.load(Ordering::SeqCst), 2);
    assert_eq!(prober.active.load(Ordering::SeqCst), 2);
    for _ in 0..2 {
        release.notify_one();
        started_rx.recv().await.expect("next probe starts");
    }
    release.notify_one();
    release.notify_one();
    let _ = tokio::time::timeout(Duration::from_secs(1), task)
        .await
        .expect("all probes finish")
        .expect("probe runner");
    assert!(prober.max_active.load(Ordering::SeqCst) <= 2);
    let declarations = declarations_from_status(&status, pipeline.discovery().as_ref()).unwrap();
    assert_eq!(declarations.launches.len(), 4);
    assert!(
        declarations
            .launches
            .iter()
            .all(|launch| launch.catalog_state == GoCatalogState::Ready as i32)
    );
}

#[allow(dead_code)]
fn _config_touch(config: &WorkerConfig) -> GoCatalogSchedule {
    GoCatalogSchedule::for_config(config)
}

struct FirstHungProber {
    calls: AtomicUsize,
}

impl GoCatalogProber for FirstHungProber {
    fn probe<'a>(
        &'a self,
        _request: GoCatalogProbeRequest,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = CatalogEvidence> + Send + 'a>> {
        let call = self.calls.fetch_add(1, Ordering::SeqCst);
        Box::pin(async move {
            if call == 0 {
                std::future::pending::<CatalogEvidence>().await
            } else {
                ready(vec![MODEL_PAID.to_owned()])
            }
        })
    }
}

#[tokio::test]
async fn cache_freshness_is_bounded_and_capacity_recovers_after_timeout() {
    let (_root, profiles) = profile_rig();
    create(&profiles, "go-a", &["pi"], "key-a");
    create(&profiles, "go-b", &["pi"], "key-b");
    let status = profiles.status().unwrap();

    let zero_schedule = GoCatalogSchedule {
        watch_interval: Duration::from_millis(20),
        refresh_interval: Duration::ZERO,
        retry_delays: vec![Duration::from_millis(20)],
        probe_timeout: Duration::ZERO,
        max_concurrency: 1,
    };
    let ready_prober = SyntheticProber::new(|_| ready(vec![MODEL_PAID.into()]));
    let expiring = Arc::new(GoCatalogPipeline::new(ready_prober).with_schedule(zero_schedule));
    assert!(expiring.reconcile(&status));
    for request in expiring.due_keys() {
        assert!(expiring.finish(request, ready(vec![MODEL_PAID.to_owned()])));
    }
    let declarations = declarations_from_status(&status, expiring.discovery().as_ref()).unwrap();
    assert!(
        declarations
            .launches
            .iter()
            .all(|launch| launch.catalog_state == GoCatalogState::Stale as i32)
    );

    let timed_schedule = GoCatalogSchedule {
        watch_interval: Duration::from_millis(20),
        refresh_interval: Duration::from_secs(60),
        retry_delays: vec![Duration::from_millis(20)],
        probe_timeout: Duration::from_millis(20),
        max_concurrency: 1,
    };
    let pipeline = Arc::new(
        GoCatalogPipeline::new(Arc::new(FirstHungProber {
            calls: AtomicUsize::new(0),
        }))
        .with_schedule(timed_schedule),
    );
    assert!(pipeline.reconcile(&status));
    let completed = pipeline.run_due(|| {}).await;
    assert_eq!(completed, 2);
    let declarations = declarations_from_status(&status, pipeline.discovery().as_ref()).unwrap();
    let states: BTreeSet<i32> = declarations
        .launches
        .iter()
        .map(|launch| launch.catalog_state)
        .collect();
    assert!(states.contains(&(GoCatalogState::Uncertain as i32)));
    assert!(states.contains(&(GoCatalogState::Ready as i32)));
    assert!(
        declarations
            .launches
            .iter()
            .any(
                |launch| launch.catalog_state == GoCatalogState::Ready as i32
                    && launch.models == vec![MODEL_PAID.to_owned()]
            )
    );
}

mod probe_cleanup {
    use super::*;
    use canterlot_worker::{
        adapter::opencode::go_catalog as opencode_catalog, config::OpenCodeConfig,
    };
    use rustix::fs::{FlockOperation, flock};

    fn fake_script(log: &std::path::Path, pids: &std::path::Path, stalled: bool) -> String {
        let log = serde_json::to_string(log.to_str().unwrap()).unwrap();
        let pids = serde_json::to_string(pids.to_str().unwrap()).unwrap();
        let stalled = if stalled { "True" } else { "False" };
        format!(
            r#"#!/usr/bin/python3
import json, os, sys, signal, threading, http.server
LOG = {log}
PIDS = {pids}
STALLED = {stalled}
def note(path, text):
    with open(path, "a") as f:
        f.write(text + "\n")
if "--version" in sys.argv:
    print("opencode v2.6.1")
    sys.exit(0)
note(LOG, "serve")
pid = os.getpid()
note(PIDS, str(pid))
data_home = os.environ.get("XDG_DATA_HOME")
if data_home:
    import pathlib
    db_dir = pathlib.Path(data_home) / "opencode"
    db_dir.mkdir(parents=True, exist_ok=True)
    db = db_dir / "opencode.db"
    if not db.exists():
        db.write_bytes(b"synthetic-opencode-db")
        os.chmod(db, 0o600)
with open(PIDS + ".count", "a+") as f:
    f.seek(0)
    invocation = len(f.read().splitlines()) + 1
    f.write(str(invocation) + "\n")
class Handler(http.server.BaseHTTPRequestHandler):
    def do_GET(self):
        if self.path == "/api/model":
            body = json.dumps({{"data": [{{"id": "deepseek-v4.1-flash", "providerID": "opencode-go", "name": "DeepSeek", "enabled": True, "status": "active"}}]}}).encode()
            self.send_response(200)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)
        else:
            self.send_response(404)
            self.end_headers()
    def log_message(self, *args):
        pass
class Server(http.server.ThreadingHTTPServer):
    allow_reuse_address = True
server = Server(("127.0.0.1", 0), Handler)
port = server.server_address[1]
print(json.dumps({{"url": f"http://127.0.0.1:{{port}}"}}), flush=True)
if STALLED and invocation > 1:
    signal.signal(signal.SIGTERM, signal.SIG_IGN)
    server.serve_forever()
else:
    threading.Thread(target=server.serve_forever, daemon=True).start()
    sys.stdin.buffer.read()
    server.shutdown()
"#
        )
    }

    fn write_script(path: &std::path::Path, body: &str) {
        fs::write(path, body).expect("write fake opencode");
        fs::set_permissions(path, fs::Permissions::from_mode(0o700)).expect("executable fake");
    }

    fn opencode_config(script: &std::path::Path) -> OpenCodeConfig {
        OpenCodeConfig {
            executable: script.to_path_buf(),
            ..OpenCodeConfig::default()
        }
    }

    #[tokio::test]
    async fn cancelled_probe_waiting_on_lifecycle_lock_never_spawns_or_publishes() {
        let (root, profiles) = profile_rig();
        let profile = profiles
            .create(
                "oc-cancel",
                &["opencode".to_owned()],
                true,
                true,
                b"key-oc-cancel",
            )
            .expect("create profile");
        let profile_root = profiles
            .acquire_pinned(
                &profile.account,
                &profile.profile_id,
                &profile.binding_revision,
            )
            .expect("acquire")
            .profile_root()
            .to_path_buf();
        let lifecycle = profile_root.join(".opencode-lifecycle");
        fs::create_dir(&lifecycle).unwrap();
        fs::set_permissions(&lifecycle, fs::Permissions::from_mode(0o700)).unwrap();
        let lock_path = lifecycle.join("warmup.lock");
        fs::write(&lock_path, b"").unwrap();
        fs::set_permissions(&lock_path, fs::Permissions::from_mode(0o600)).unwrap();
        let lock = fs::File::open(&lock_path).unwrap();
        flock(&lock, FlockOperation::LockExclusive).unwrap();
        let log = root.path().join("fake.log");
        let pids = root.path().join("fake.pids");
        let script = root.path().join("opencode");
        write_script(&script, &fake_script(&log, &pids, false));
        let cfg = opencode_config(&script);
        let data = root.path().join("store");
        let timed = tokio::time::timeout(
            Duration::from_millis(100),
            opencode_catalog::probe_named_models(
                &cfg,
                &profiles,
                &profile.account,
                &profile.profile_id,
                &profile.binding_revision,
                &data,
            ),
        )
        .await;
        assert!(timed.is_err(), "probe is cancelled while lock is held");
        flock(&lock, FlockOperation::Unlock).unwrap();
        drop(lock);
        let marker = lifecycle.join("marker.json");
        let appeared = tokio::time::timeout(Duration::from_millis(300), async {
            loop {
                if marker.exists() {
                    return;
                }
                tokio::task::yield_now().await;
            }
        })
        .await;
        assert!(
            appeared.is_err(),
            "cancelled warmup must not publish marker"
        );
        let models = tokio::time::timeout(
            Duration::from_secs(10),
            opencode_catalog::probe_named_models(
                &cfg,
                &profiles,
                &profile.account,
                &profile.profile_id,
                &profile.binding_revision,
                &data,
            ),
        )
        .await
        .expect("second probe bounded")
        .expect("second probe succeeds");
        assert_eq!(
            models
                .iter()
                .map(|model| model.model.as_str())
                .collect::<Vec<_>>(),
            vec!["opencode-go/deepseek-v4.1-flash"]
        );
        assert_eq!(models[0].efforts, vec!["default"]);
        assert_eq!(models[0].default_effort, "default");
        let log_lines: Vec<String> = fs::read_to_string(&log)
            .unwrap_or_default()
            .lines()
            .map(str::to_owned)
            .collect();
        assert_eq!(
            log_lines.len(),
            2,
            "only warmup + server of the second probe spawned"
        );
    }

    #[tokio::test]
    async fn stalled_probe_cleanup_is_bounded_and_leaves_no_process() {
        let (root, profiles) = profile_rig();
        let profile = profiles
            .create(
                "oc-stall",
                &["opencode".to_owned()],
                true,
                true,
                b"key-oc-stall",
            )
            .expect("create profile");
        let log = root.path().join("fake.log");
        let pids = root.path().join("fake.pids");
        let script = root.path().join("opencode");
        write_script(&script, &fake_script(&log, &pids, true));
        let cfg = opencode_config(&script);
        let data = root.path().join("store");
        let models = tokio::time::timeout(
            Duration::from_secs(20),
            opencode_catalog::probe_named_models(
                &cfg,
                &profiles,
                &profile.account,
                &profile.profile_id,
                &profile.binding_revision,
                &data,
            ),
        )
        .await
        .expect("stalled probe bounded")
        .expect("SIGTERM-ignoring server is killed and cleaned up");
        assert_eq!(
            models
                .iter()
                .map(|model| model.model.as_str())
                .collect::<Vec<_>>(),
            vec!["opencode-go/deepseek-v4.1-flash"]
        );
        assert_eq!(models[0].efforts, vec!["default"]);
        assert_eq!(models[0].default_effort, "default");
        let pids_text = fs::read_to_string(&pids).unwrap_or_default();
        for line in pids_text.lines() {
            let pid = line.trim();
            if !pid.is_empty() {
                assert!(!std::path::Path::new(&format!("/proc/{pid}")).exists());
            }
        }
    }
}

mod worker_flow {
    use super::*;
    use canterlot_hub::{
        config::HubTimers,
        machines,
        testkit::{self, TestHub, spawn_test_hub},
    };
    use canterlot_worker::{
        config::{WorkerConfig, WorkerTimers},
        session::Worker,
        store::WorkerStore,
    };
    use std::time::Duration as StdDuration;
    use tempfile::TempDir;
    use tokio::sync::watch;

    fn hub_timers() -> HubTimers {
        HubTimers {
            dispatch_sweep: StdDuration::from_millis(25),
            ..Default::default()
        }
    }

    async fn stop_worker(
        stop: watch::Sender<bool>,
        join: tokio::task::JoinHandle<Result<(), canterlot_worker::session::WorkerError>>,
    ) {
        stop.send(true).unwrap();
        tokio::time::timeout(StdDuration::from_secs(5), join)
            .await
            .expect("worker stops in time")
            .expect("worker task")
            .expect("worker result");
    }

    #[derive(Clone, Debug)]
    struct Decl {
        harness: String,
        account: String,
        binding_revision: String,
        catalog_state: String,
        models: Vec<String>,
    }

    async fn load_decls(pool: &sqlx::PgPool, machine: uuid::Uuid) -> Vec<Decl> {
        let rows: Vec<(String, String, String, String, Vec<String>)> = sqlx::query_as(
            "select l.harness, l.account, l.binding_revision::text, l.catalog_state, \
                    coalesce(array(select m.model from go_launch_models m \
                      where m.machine_id=l.machine_id and m.harness=l.harness \
                        and m.account=l.account order by m.model), '{}'::text[]) \
             from go_launch_declarations l where l.machine_id=$1 order by l.harness, l.account",
        )
        .bind(machine)
        .fetch_all(pool)
        .await
        .expect("declarations query");
        rows.into_iter()
            .map(
                |(harness, account, binding_revision, catalog_state, models)| Decl {
                    harness,
                    account,
                    binding_revision,
                    catalog_state,
                    models,
                },
            )
            .collect()
    }

    async fn wait_for_decls_for(
        pool: &sqlx::PgPool,
        machine: uuid::Uuid,
        limit: StdDuration,
        check: impl Fn(&[Decl]) -> bool,
    ) -> Vec<Decl> {
        tokio::time::timeout(limit, async {
            loop {
                let decls = load_decls(pool, machine).await;
                if check(&decls) {
                    return decls;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("declarations arrive")
    }

    async fn wait_for_decls(
        pool: &sqlx::PgPool,
        machine: uuid::Uuid,
        check: impl Fn(&[Decl]) -> bool,
    ) -> Vec<Decl> {
        wait_for_decls_for(pool, machine, StdDuration::from_secs(15), check).await
    }

    #[tokio::test]
    async fn worker_refreshes_rotates_fails_and_preserves_healthy_sibling() {
        let pool = testkit::db().await;
        let hub: TestHub = spawn_test_hub(pool.clone(), hub_timers()).await;
        let directory = TempDir::new().unwrap();
        fs::set_permissions(directory.path(), fs::Permissions::from_mode(0o700)).unwrap();
        let machine = machines::add(&pool, hub.installation.owner_id, "go-catalog-refresh-test")
            .await
            .expect("machine");
        let token_file = directory.path().join("token");
        fs::write(&token_file, machine.token).unwrap();
        fs::set_permissions(&token_file, fs::Permissions::from_mode(0o600)).unwrap();
        let ca_cert = directory.path().join("ca.pem");
        fs::write(&ca_cert, &hub.pki.ca_pem).unwrap();
        let data_dir = directory.path().join("store");
        let store = WorkerStore::open(&data_dir).expect("worker store");
        let profiles = GoProfiles::new(&data_dir);
        create(&profiles, "go-primary", &["pi", "opencode"], "key-a");
        let failing = Arc::new(AtomicUsize::new(0));
        let failing_prober = Arc::clone(&failing);
        let prober = SyntheticProber::new(move |request| {
            if failing_prober.load(Ordering::SeqCst) == 1
                && request.account == "go-primary"
                && request.harness == "opencode"
            {
                return CatalogEvidence::Uncertain;
            }
            // Разные ревизии дают разные наборы моделей без синтеза.
            let models = if request.harness == "opencode" {
                vec![MODEL_PAID.to_owned()]
            } else if request.account == "go-pi" {
                vec![MODEL_FREE.to_owned()]
            } else {
                vec![MODEL_PAID.to_owned(), MODEL_FREE.to_owned()]
            };
            ready(models)
        });
        let secrets_guard = crate::support::TempSecrets::new();
        let config = WorkerConfig {
            secrets: secrets_guard.config(),
            memory: Default::default(),
            jobs: Default::default(),
            machine: Default::default(),
            attachments: Default::default(),
            claude_code: None,
            codex: None,
            hub_url: format!("https://localhost:{}", hub.addr.port()),
            ca_cert,
            token_file,
            machine_id: machine.machine_id,
            installation_id: hub.installation.installation_id,
            restore_generation: hub.installation.restore_generation,
            data_dir: data_dir.clone(),
            timers: WorkerTimers {
                handshake: Duration::from_secs(2),
                heartbeat: Duration::from_millis(40),
                heartbeat_ack: Duration::from_millis(200),
                range_ack: Duration::from_millis(300),
                backoff_min: Duration::from_millis(200),
                backoff_max: Duration::from_millis(400),
                backoff_reset_after: Duration::from_millis(500),
                ..Default::default()
            },
            execution: Default::default(),
            opencode: None,
            pi: None,
            legacy_ignored: None,
            hub_dial: None,
            runners: Default::default(),
            shutdown_inhibit: false,
            container: Default::default(),
            go_profiles: Default::default(),
        };
        let schedule = GoCatalogSchedule {
            watch_interval: Duration::from_millis(20),
            refresh_interval: Duration::from_millis(20),
            retry_delays: vec![Duration::from_millis(20)],
            probe_timeout: Duration::from_secs(2),
            max_concurrency: 2,
        };
        let worker = Worker::new(config, store)
            .with_runtime_dir(data_dir.join("runtime"))
            .with_release_gates(
                canterlot_proto::release::ReleaseGates::tests_with_go_declarations(),
            )
            .with_go_catalog_prober(prober.clone())
            .with_go_catalog_schedule(schedule);
        let (stop, shutdown) = watch::channel(false);
        let join = tokio::spawn(worker.run(shutdown));
        let launches = wait_for_decls(&pool, machine.machine_id, |decls| {
            decls.len() == 2 && decls.iter().all(|decl| decl.catalog_state == "ready")
        })
        .await;
        assert_eq!(launches.len(), 2, "A pi+opencode initially");
        assert!(launches.iter().all(|decl| decl.catalog_state == "ready"));

        // B только для Pi добавляется на ходу: цикл наблюдения пробует его, не
        // синтезируя запуск OpenCode.
        create(&profiles, "go-pi", &["pi"], "key-b");
        let launches = wait_for_decls(&pool, machine.machine_id, |decls| {
            decls.len() == 3 && decls.iter().all(|decl| decl.catalog_state == "ready")
        })
        .await;
        assert_eq!(launches.len(), 3, "A pi+opencode and Pi-only B");
        assert!(launches.iter().all(|decl| decl.catalog_state == "ready"));
        assert!(
            !launches
                .iter()
                .any(|decl| decl.account == "go-pi" && decl.harness == "opencode")
        );

        // Ротация A: новое закрепление пробуется заново, старое не переносится.
        let before = profiles.status().unwrap();
        let revision_a = before
            .profiles
            .iter()
            .find(|profile| profile.account == "go-primary")
            .unwrap()
            .binding_revision
            .clone();
        let rotated = profiles
            .rotate(
                "go-primary",
                &revision_a,
                true,
                true,
                true,
                b"key-a-rotated",
            )
            .expect("rotate");
        let refreshed = wait_for_decls(&pool, machine.machine_id, |decls| {
            decls.iter().any(|decl| {
                decl.account == "go-primary"
                    && decl.harness == "pi"
                    && decl.binding_revision == rotated.binding_revision
                    && decl.catalog_state == "ready"
            })
        })
        .await;
        let a_pi = refreshed
            .iter()
            .find(|decl| decl.account == "go-primary" && decl.harness == "pi")
            .unwrap();
        assert_eq!(a_pi.binding_revision, rotated.binding_revision);
        assert_eq!(a_pi.catalog_state, "ready");

        // Сбой одного запуска даёт неопределённость и не затрагивает здоровых соседей.
        failing.store(1, Ordering::SeqCst);
        let failed = wait_for_decls(&pool, machine.machine_id, |decls| {
            decls.iter().any(|decl| {
                decl.account == "go-primary"
                    && decl.harness == "opencode"
                    && decl.catalog_state == "uncertain"
                    && decl.models.is_empty()
            })
        })
        .await;
        assert!(
            failed
                .iter()
                .all(|decl| decl.account != "go-pi" || decl.catalog_state == "ready")
        );
        assert!(failed.iter().any(|decl| {
            decl.account == "go-primary" && decl.harness == "pi" && decl.catalog_state == "ready"
        }));

        // Повтор возвращает сбойный запуск в готовность, не трогая здоровый B.
        failing.store(0, Ordering::SeqCst);
        let recovered = wait_for_decls(&pool, machine.machine_id, |decls| {
            decls.iter().any(|decl| {
                decl.account == "go-primary"
                    && decl.harness == "opencode"
                    && decl.catalog_state == "ready"
                    && decl.models == vec![MODEL_PAID.to_owned()]
            }) && decls.iter().all(|decl| decl.catalog_state == "ready")
        })
        .await;
        assert_eq!(recovered.len(), 3);

        stop_worker(stop, join).await;
        hub.shutdown.send(()).unwrap();
        tokio::time::timeout(StdDuration::from_secs(5), hub.join)
            .await
            .expect("hub stops in time")
            .expect("hub task")
            .expect("hub result");
        drop(secrets_guard);
    }

    struct BlockingProber {
        target: Mutex<Option<GoCatalogProbeRequest>>,
        block_all: std::sync::atomic::AtomicBool,
        started: tokio::sync::mpsc::UnboundedSender<GoCatalogProbeRequest>,
        cancelled: tokio::sync::mpsc::UnboundedSender<GoCatalogProbeRequest>,
        release: Arc<Notify>,
    }

    struct CancelSignal {
        request: Option<GoCatalogProbeRequest>,
        cancelled: tokio::sync::mpsc::UnboundedSender<GoCatalogProbeRequest>,
        armed: bool,
    }

    impl Drop for CancelSignal {
        fn drop(&mut self) {
            if self.armed
                && let Some(request) = self.request.take()
            {
                let _ = self.cancelled.send(request);
            }
        }
    }

    impl GoCatalogProber for BlockingProber {
        fn probe<'a>(
            &'a self,
            request: GoCatalogProbeRequest,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = CatalogEvidence> + Send + 'a>>
        {
            let blocked = self.block_all.load(std::sync::atomic::Ordering::SeqCst)
                || self
                    .target
                    .lock()
                    .unwrap()
                    .as_ref()
                    .is_some_and(|target| target == &request);
            let started = self.started.clone();
            let cancelled = self.cancelled.clone();
            let release = Arc::clone(&self.release);
            Box::pin(async move {
                let mut signal = CancelSignal {
                    request: Some(request.clone()),
                    cancelled,
                    armed: blocked,
                };
                if blocked {
                    let _ = started.send(request.clone());
                    release.notified().await;
                    signal.armed = false;
                }
                let models = if request.harness == "opencode" {
                    vec![MODEL_PAID.to_owned()]
                } else if request.account == "go-pi" {
                    vec![MODEL_FREE.to_owned()]
                } else {
                    vec![MODEL_PAID.to_owned(), MODEL_FREE.to_owned()]
                };
                ready(models)
            })
        }
    }

    struct WorkerCleanup {
        stop: Option<watch::Sender<bool>>,
        worker: Option<tokio::task::JoinHandle<Result<(), canterlot_worker::session::WorkerError>>>,
        hub_shutdown: Option<tokio::sync::oneshot::Sender<()>>,
        hub_join: Option<tokio::task::JoinHandle<Result<(), tonic::transport::Error>>>,
        release: Arc<Notify>,
    }

    impl WorkerCleanup {
        async fn finish(mut self) {
            self.release.notify_waiters();
            if let Some(stop) = self.stop.take() {
                let _ = stop.send(true);
            }
            if let Some(join) = self.worker.take() {
                tokio::time::timeout(StdDuration::from_secs(5), join)
                    .await
                    .expect("worker stops in time")
                    .expect("worker task")
                    .expect("worker result");
            }
            if let Some(shutdown) = self.hub_shutdown.take() {
                let _ = shutdown.send(());
            }
            if let Some(join) = self.hub_join.take() {
                tokio::time::timeout(StdDuration::from_secs(5), join)
                    .await
                    .expect("hub stops in time")
                    .expect("hub task")
                    .expect("hub result");
            }
        }
    }

    impl Drop for WorkerCleanup {
        fn drop(&mut self) {
            self.release.notify_waiters();
            if let Some(stop) = self.stop.take() {
                let _ = stop.send(true);
            }
            if let Some(join) = self.worker.take() {
                join.abort();
            }
            if let Some(shutdown) = self.hub_shutdown.take() {
                let _ = shutdown.send(());
            }
            if let Some(join) = self.hub_join.take() {
                join.abort();
            }
        }
    }

    #[tokio::test]
    async fn worker_reconciles_add_rotation_and_damage_while_a_sibling_probe_is_blocked() {
        let pool = testkit::db().await;
        let hub: TestHub = spawn_test_hub(pool.clone(), hub_timers()).await;
        let directory = TempDir::new().unwrap();
        fs::set_permissions(directory.path(), fs::Permissions::from_mode(0o700)).unwrap();
        let machine = machines::add(&pool, hub.installation.owner_id, "go-catalog-blocked-test")
            .await
            .expect("machine");
        let token_file = directory.path().join("token");
        fs::write(&token_file, machine.token).unwrap();
        fs::set_permissions(&token_file, fs::Permissions::from_mode(0o600)).unwrap();
        let ca_cert = directory.path().join("ca.pem");
        fs::write(&ca_cert, &hub.pki.ca_pem).unwrap();
        let data_dir = directory.path().join("store");
        let store = WorkerStore::open(&data_dir).expect("worker store");
        let profiles = GoProfiles::new(&data_dir);
        let a = create(&profiles, "go-primary", &["pi", "opencode"], "key-a");
        let blocked = GoCatalogProbeRequest {
            account: "go-primary".into(),
            profile_id: a.profile_id.clone(),
            binding_revision: a.binding_revision.clone(),
            harness: "opencode".into(),
        };
        let (started_tx, mut started_rx) = tokio::sync::mpsc::unbounded_channel();
        let (cancelled_tx, mut cancelled_rx) = tokio::sync::mpsc::unbounded_channel();
        let release = Arc::new(Notify::new());
        let prober = Arc::new(BlockingProber {
            target: Mutex::new(Some(blocked.clone())),
            block_all: std::sync::atomic::AtomicBool::new(false),
            started: started_tx,
            cancelled: cancelled_tx,
            release: Arc::clone(&release),
        });
        let secrets_guard = crate::support::TempSecrets::new();
        let config = WorkerConfig {
            secrets: secrets_guard.config(),
            memory: Default::default(),
            jobs: Default::default(),
            machine: Default::default(),
            attachments: Default::default(),
            claude_code: None,
            codex: None,
            hub_url: format!("https://localhost:{}", hub.addr.port()),
            ca_cert,
            token_file,
            machine_id: machine.machine_id,
            installation_id: hub.installation.installation_id,
            restore_generation: hub.installation.restore_generation,
            data_dir: data_dir.clone(),
            timers: WorkerTimers {
                handshake: Duration::from_secs(2),
                heartbeat: Duration::from_millis(40),
                heartbeat_ack: Duration::from_millis(200),
                range_ack: Duration::from_millis(300),
                backoff_min: Duration::from_millis(200),
                backoff_max: Duration::from_millis(400),
                backoff_reset_after: Duration::from_millis(500),
                ..Default::default()
            },
            execution: Default::default(),
            opencode: None,
            pi: None,
            legacy_ignored: None,
            hub_dial: None,
            runners: Default::default(),
            shutdown_inhibit: false,
            container: Default::default(),
            go_profiles: Default::default(),
        };
        let schedule = GoCatalogSchedule {
            watch_interval: Duration::from_millis(20),
            refresh_interval: Duration::from_secs(60),
            retry_delays: vec![Duration::from_millis(20)],
            probe_timeout: Duration::from_secs(5),
            max_concurrency: 2,
        };
        let worker = Worker::new(config, store)
            .with_runtime_dir(data_dir.join("runtime"))
            .with_release_gates(
                canterlot_proto::release::ReleaseGates::tests_with_go_declarations(),
            )
            .with_go_catalog_prober(prober.clone())
            .with_go_catalog_schedule(schedule);
        let (stop, shutdown) = watch::channel(false);
        let worker_join = tokio::spawn(worker.run(shutdown));
        let cleanup = WorkerCleanup {
            stop: Some(stop),
            worker: Some(worker_join),
            hub_shutdown: Some(hub.shutdown),
            hub_join: Some(hub.join),
            release: Arc::clone(&release),
        };

        let started = tokio::time::timeout(StdDuration::from_secs(3), started_rx.recv())
            .await
            .expect("blocked sibling starts")
            .expect("started request");
        assert_eq!(started, blocked);
        wait_for_decls_for(
            &pool,
            machine.machine_id,
            StdDuration::from_secs(3),
            |decls| {
                decls.iter().any(|decl| {
                    decl.account == "go-primary"
                        && decl.harness == "pi"
                        && decl.catalog_state == "ready"
                })
            },
        )
        .await;

        // Добавление B при заблокированном A/opencode не ждёт медленную пробу.
        let b = create(&profiles, "go-pi", &["pi"], "key-b");
        wait_for_decls_for(
            &pool,
            machine.machine_id,
            StdDuration::from_secs(3),
            |decls| {
                decls.iter().any(|decl| {
                    decl.account == "go-pi" && decl.harness == "pi" && decl.catalog_state == "ready"
                }) && decls.iter().any(|decl| {
                    decl.account == "go-primary"
                        && decl.harness == "pi"
                        && decl.catalog_state == "ready"
                })
            },
        )
        .await;

        // Ротация A отменяет старую пробу; поздний старый результат не публикуется.
        let rotated = profiles
            .rotate(
                "go-primary",
                &a.binding_revision,
                true,
                true,
                true,
                b"key-a-rotated",
            )
            .expect("rotate");
        let cancelled = tokio::time::timeout(StdDuration::from_secs(3), cancelled_rx.recv())
            .await
            .expect("old probe cancelled")
            .expect("cancelled request");
        assert_eq!(cancelled, blocked);
        let after_rotation = wait_for_decls_for(
            &pool,
            machine.machine_id,
            StdDuration::from_secs(3),
            |decls| {
                decls.iter().any(|decl| {
                    decl.account == "go-primary"
                        && decl.harness == "pi"
                        && decl.binding_revision == rotated.binding_revision
                        && decl.catalog_state == "ready"
                }) && decls.iter().any(|decl| {
                    decl.account == "go-primary"
                        && decl.harness == "opencode"
                        && decl.binding_revision == rotated.binding_revision
                        && decl.catalog_state == "ready"
                }) && decls.iter().any(|decl| {
                    decl.account == "go-pi" && decl.harness == "pi" && decl.catalog_state == "ready"
                })
            },
        )
        .await;
        assert!(
            after_rotation
                .iter()
                .all(|decl| decl.binding_revision != a.binding_revision)
        );

        // Повреждение источника B инвалидирует только B, не затрагивая A.
        fs::remove_file(
            data_dir
                .join("go-profiles")
                .join("profiles")
                .join(&b.profile_id)
                .join("keys")
                .join(format!("{}.key", b.binding_revision)),
        )
        .expect("remove B key source");
        let after_damage = wait_for_decls_for(
            &pool,
            machine.machine_id,
            StdDuration::from_secs(3),
            |decls| {
                decls.iter().any(|decl| {
                    decl.account == "go-pi"
                        && decl.harness == "pi"
                        && decl.catalog_state == "stale"
                        && decl.models.is_empty()
                }) && decls.iter().any(|decl| {
                    decl.account == "go-primary"
                        && decl.harness == "pi"
                        && decl.binding_revision == rotated.binding_revision
                        && decl.catalog_state == "ready"
                }) && decls.iter().any(|decl| {
                    decl.account == "go-primary"
                        && decl.harness == "opencode"
                        && decl.binding_revision == rotated.binding_revision
                        && decl.catalog_state == "ready"
                })
            },
        )
        .await;
        assert!(
            after_damage
                .iter()
                .all(|decl| decl.account != "go-pi" || decl.catalog_state == "stale")
        );

        cleanup.finish().await;
        drop(secrets_guard);
    }

    #[tokio::test]
    async fn clear_and_same_key_recovery_then_coordinator_abort_drops_blocked_probe() {
        let pool = testkit::db().await;
        let hub: TestHub = spawn_test_hub(pool.clone(), hub_timers()).await;
        let directory = TempDir::new().unwrap();
        fs::set_permissions(directory.path(), fs::Permissions::from_mode(0o700)).unwrap();
        let machine = machines::add(&pool, hub.installation.owner_id, "go-catalog-abort-test")
            .await
            .expect("machine");
        let token_file = directory.path().join("token");
        fs::write(&token_file, machine.token).unwrap();
        fs::set_permissions(&token_file, fs::Permissions::from_mode(0o600)).unwrap();
        let ca_cert = directory.path().join("ca.pem");
        fs::write(&ca_cert, &hub.pki.ca_pem).unwrap();
        let data_dir = directory.path().join("store");
        let store = WorkerStore::open(&data_dir).expect("worker store");
        let profiles = GoProfiles::new(&data_dir);
        let a = create(&profiles, "go-primary", &["pi"], "key-a");
        let blocked = GoCatalogProbeRequest {
            account: "go-primary".into(),
            profile_id: a.profile_id.clone(),
            binding_revision: a.binding_revision.clone(),
            harness: "pi".into(),
        };
        let (started_tx, mut started_rx) = tokio::sync::mpsc::unbounded_channel();
        let (cancelled_tx, mut cancelled_rx) = tokio::sync::mpsc::unbounded_channel();
        let release = Arc::new(Notify::new());
        let prober = Arc::new(BlockingProber {
            target: Mutex::new(Some(blocked.clone())),
            block_all: std::sync::atomic::AtomicBool::new(false),
            started: started_tx,
            cancelled: cancelled_tx,
            release: Arc::clone(&release),
        });
        let secrets_guard = crate::support::TempSecrets::new();
        let config = WorkerConfig {
            secrets: secrets_guard.config(),
            memory: Default::default(),
            jobs: Default::default(),
            machine: Default::default(),
            attachments: Default::default(),
            claude_code: None,
            codex: None,
            hub_url: format!("https://localhost:{}", hub.addr.port()),
            ca_cert,
            token_file,
            machine_id: machine.machine_id,
            installation_id: hub.installation.installation_id,
            restore_generation: hub.installation.restore_generation,
            data_dir: data_dir.clone(),
            timers: WorkerTimers {
                handshake: Duration::from_secs(2),
                heartbeat: Duration::from_millis(40),
                heartbeat_ack: Duration::from_millis(200),
                range_ack: Duration::from_millis(300),
                backoff_min: Duration::from_millis(200),
                backoff_max: Duration::from_millis(400),
                backoff_reset_after: Duration::from_millis(500),
                ..Default::default()
            },
            execution: Default::default(),
            opencode: None,
            pi: None,
            legacy_ignored: None,
            hub_dial: None,
            runners: Default::default(),
            shutdown_inhibit: false,
            container: Default::default(),
            go_profiles: Default::default(),
        };
        let schedule = GoCatalogSchedule {
            watch_interval: Duration::from_millis(20),
            refresh_interval: Duration::from_secs(60),
            retry_delays: vec![Duration::from_millis(20)],
            probe_timeout: Duration::from_secs(5),
            max_concurrency: 2,
        };
        let worker = Worker::new(config, store)
            .with_runtime_dir(data_dir.join("runtime"))
            .with_release_gates(
                canterlot_proto::release::ReleaseGates::tests_with_go_declarations(),
            )
            .with_go_catalog_prober(prober.clone())
            .with_go_catalog_schedule(schedule);
        let (stop, shutdown) = watch::channel(false);
        let worker_join = tokio::spawn(worker.run(shutdown));
        let cleanup = WorkerCleanup {
            stop: Some(stop),
            worker: Some(worker_join),
            hub_shutdown: Some(hub.shutdown),
            hub_join: Some(hub.join),
            release: Arc::clone(&release),
        };

        let started = tokio::time::timeout(StdDuration::from_secs(3), started_rx.recv())
            .await
            .expect("blocked probe starts")
            .expect("started request");
        assert_eq!(started, blocked);

        // Замок реестра даёт временную ошибку: цикл очищает кэш и отменяет пробу.
        let lock_path = data_dir.join("go-profiles").join("registry.lock");
        let lock = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&lock_path)
            .expect("open registry lock");
        rustix::fs::flock(&lock, rustix::fs::FlockOperation::LockExclusive)
            .expect("hold registry lock");
        let cancelled = tokio::time::timeout(StdDuration::from_secs(3), cancelled_rx.recv())
            .await
            .expect("clear cancels blocked probe")
            .expect("cancelled request");
        assert_eq!(cancelled, blocked);
        wait_for_decls_for(
            &pool,
            machine.machine_id,
            StdDuration::from_secs(3),
            |decls| decls.is_empty(),
        )
        .await;

        // Возврат того же закрепления создаёт новую пробу того же ключа.
        prober.target.lock().unwrap().take();
        rustix::fs::flock(&lock, rustix::fs::FlockOperation::Unlock).expect("unlock registry");
        drop(lock);
        wait_for_decls_for(
            &pool,
            machine.machine_id,
            StdDuration::from_secs(3),
            |decls| {
                decls.iter().any(|decl| {
                    decl.account == "go-primary"
                        && decl.harness == "pi"
                        && decl.binding_revision == a.binding_revision
                        && decl.catalog_state == "ready"
                })
            },
        )
        .await;

        // Новый заблокированный потомок отменяется уже при обрыве координатора.
        prober
            .block_all
            .store(true, std::sync::atomic::Ordering::SeqCst);
        let rotated = profiles
            .rotate(
                "go-primary",
                &a.binding_revision,
                true,
                true,
                true,
                b"key-a-abort",
            )
            .expect("rotate");
        let next = tokio::time::timeout(StdDuration::from_secs(3), started_rx.recv())
            .await
            .expect("rotated probe starts")
            .expect("started rotated request");
        assert_eq!(next.binding_revision, rotated.binding_revision);
        if let Some(stop) = &cleanup.stop {
            let _ = stop.send(true);
        }
        let dropped = tokio::time::timeout(StdDuration::from_secs(3), cancelled_rx.recv())
            .await
            .expect("aborting coordinator drops child future")
            .expect("child cancellation signal");
        assert_eq!(dropped, next);

        cleanup.finish().await;
        drop(secrets_guard);
    }
}
