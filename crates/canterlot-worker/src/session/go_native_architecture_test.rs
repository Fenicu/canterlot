use super::*;
use crate::config::NativeGoProfileConfig;
use crate::session::{
    MachineSendGate, Worker,
    catalog::CatalogState,
    tests::support::{Behavior, Observed, ProtocolHub},
};
use canterlot_proto::{
    go_declarations::{CAPABILITY_GO_DECLARATIONS_V1, empty_declarations},
    go_native_catalog::{CAPABILITY_GO_NATIVE_CATALOG_V1, valid_native_catalog},
    worker::v1::{GoCatalogState, GoLaunchModel, MachineReport, StreamKind, control_up},
};
use std::{
    os::unix::fs::PermissionsExt as _,
    sync::{
        Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
};
use tokio::sync::{Notify, Semaphore, oneshot, watch};

fn private_dir(path: &Path) {
    fs::create_dir_all(path).unwrap();
    fs::set_permissions(path, std::fs::Permissions::from_mode(0o700)).unwrap();
}

struct ReadyProber;

impl NativeCatalogProber for ReadyProber {
    fn probe(
        &self,
        _profile: NativeProfile,
        _config: WorkerConfig,
        _cancel: watch::Receiver<bool>,
    ) -> Pin<Box<dyn Future<Output = NativeProbeOutcome> + Send + 'static>> {
        Box::pin(async {
            NativeProbeOutcome {
                evidence: CatalogEvidence::Ready(vec![GoLaunchModel {
                    model: "opencode-go/fixture".into(),
                    efforts: vec!["default".into()],
                    default_effort: "default".into(),
                }]),
                connection_witness: Some("witness-1".into()),
                database: None,
            }
        })
    }
}

struct HeldIdleGate {
    enabled: Arc<AtomicBool>,
    entered_tx: Mutex<Option<oneshot::Sender<()>>>,
    release_rx: Mutex<Option<oneshot::Receiver<()>>>,
    active: Arc<AtomicUsize>,
    max_active: Arc<AtomicUsize>,
    entered_count: Arc<AtomicUsize>,
}

impl HeldIdleGate {
    fn hook(gate: &Arc<Self>) -> RootObservationHook {
        let gate = Arc::clone(gate);
        Arc::new(move |profile, _root, kind| {
            if profile != "main"
                || kind != RootObservationKind::Idle
                || !gate.enabled.load(Ordering::SeqCst)
            {
                return;
            }
            gate.entered_count.fetch_add(1, Ordering::SeqCst);
            let active = gate.active.fetch_add(1, Ordering::SeqCst) + 1;
            gate.max_active.fetch_max(active, Ordering::SeqCst);
            if let Some(tx) = gate.entered_tx.lock().unwrap().take() {
                let _ = tx.send(());
            }
            if let Some(rx) = gate.release_rx.lock().unwrap().take() {
                let _ = rx.blocking_recv();
            }
            gate.active.fetch_sub(1, Ordering::SeqCst);
        })
    }
}

struct GatedSecondProber {
    calls: AtomicUsize,
    second_started: Arc<Notify>,
    release: Arc<Semaphore>,
}

impl NativeCatalogProber for GatedSecondProber {
    fn probe(
        &self,
        _profile: NativeProfile,
        _config: WorkerConfig,
        _cancel: watch::Receiver<bool>,
    ) -> Pin<Box<dyn Future<Output = NativeProbeOutcome> + Send + 'static>> {
        let call = self.calls.fetch_add(1, Ordering::SeqCst);
        let started = Arc::clone(&self.second_started);
        let release = Arc::clone(&self.release);
        Box::pin(async move {
            if call > 0 {
                started.notify_one();
                let permit = release.acquire().await.unwrap();
                permit.forget();
            }
            NativeProbeOutcome {
                evidence: CatalogEvidence::Ready(vec![GoLaunchModel {
                    model: "opencode-go/fixture".into(),
                    efforts: vec!["default".into()],
                    default_effort: "default".into(),
                }]),
                connection_witness: None,
                database: None,
            }
        })
    }
}

#[tokio::test]
async fn direct_child_attribute_change_invalidates_and_reprobes_via_inotify() {
    let base = tempfile::tempdir().unwrap();
    private_dir(base.path());
    let data = base.path().join("data");
    let root = base.path().join("root");
    private_dir(&data);
    private_dir(&root);
    let child = root.join("fixture-child");
    fs::write(&child, "synthetic").unwrap();
    fs::set_permissions(&child, std::fs::Permissions::from_mode(0o644)).unwrap();
    let config = super::tests::config_for(&data, &root);
    let schedule = ProfileSchedule {
        watch_interval: Duration::from_secs(60),
        refresh_interval: Duration::from_secs(60),
        retry_interval: Duration::from_secs(60),
    };
    let prober = Arc::new(GatedSecondProber {
        calls: AtomicUsize::new(0),
        second_started: Arc::new(Notify::new()),
        release: Arc::new(Semaphore::new(0)),
    });
    let runtime = Arc::new(NativeCatalogRuntime::new());
    let catalogs = Arc::new(Catalogs::new());
    let mut reports = catalogs.subscribe();
    let _ = reports.borrow_and_update();
    let (guard, task) = start_native_catalog_mode(
        runtime,
        config.clone(),
        catalogs.clone(),
        prober.clone(),
        schedule,
    );
    wait_report(&mut reports, "initial Ready", |report| {
        state_of(report, "main") == Some(GoCatalogState::Ready)
    })
    .await;
    assert_eq!(prober.calls.load(Ordering::SeqCst), 1);

    fs::set_permissions(&child, std::fs::Permissions::from_mode(0o600)).unwrap();
    timeout(Duration::from_secs(3), prober.second_started.notified())
        .await
        .expect("attribute change triggered a reprobe");
    wait_report(&mut reports, "attribute invalidation", |report| {
        state_of(report, "main") == Some(GoCatalogState::Stale)
    })
    .await;
    assert_eq!(prober.calls.load(Ordering::SeqCst), 2);
    prober.release.add_permits(1);
    wait_report(&mut reports, "Ready after attribute reprobe", |report| {
        state_of(report, "main") == Some(GoCatalogState::Ready)
    })
    .await;
    drop(guard);
    timeout(Duration::from_secs(2), task)
        .await
        .unwrap()
        .unwrap();
}

async fn wait_report(
    reports: &mut watch::Receiver<Arc<MachineReport>>,
    what: &str,
    mut ready: impl FnMut(&MachineReport) -> bool,
) -> MachineReport {
    timeout(Duration::from_secs(5), async {
        loop {
            let report = reports.borrow_and_update().clone();
            if ready(&report) {
                return (*report).clone();
            }
            reports.changed().await.expect("report watch");
        }
    })
    .await
    .unwrap_or_else(|_| panic!("timed out waiting for {what}"))
}

fn state_of(report: &MachineReport, name: &str) -> Option<GoCatalogState> {
    report
        .go_native_catalog
        .as_ref()?
        .entries
        .iter()
        .find(|entry| entry.profile_name == name)
        .map(|entry| GoCatalogState::try_from(entry.catalog_state).unwrap())
}

#[tokio::test]
async fn held_idle_check_timeout_withdraws_only_its_ready_across_reconnect_and_drops_late_result() {
    let base = tempfile::tempdir().unwrap();
    let data = base.path().join("data");
    private_dir(base.path());
    private_dir(&data);
    let main_root = base.path().join("main");
    let pi_root = base.path().join("pi");
    private_dir(&main_root);
    private_dir(&pi_root);
    let mut config = super::tests::config_for(&data, &main_root);
    config.machine.catalog_refresh_interval = Duration::from_secs(60);
    config.go_profiles.insert(
        "pi-native".into(),
        NativeGoProfileConfig {
            opencode_worker_data: false,
            opencode_home: None,
            pi_home: Some(pi_root.clone()),
            revision: "00000000-0000-0000-0000-000000000022".into(),
            usage_source: "secondary".into(),
        },
    );
    let schedule = ProfileSchedule {
        watch_interval: Duration::from_millis(20),
        refresh_interval: Duration::from_secs(60),
        retry_interval: Duration::from_secs(60),
    };
    let gate = Arc::new(HeldIdleGate {
        enabled: Arc::new(AtomicBool::new(false)),
        entered_tx: Mutex::new(None),
        release_rx: Mutex::new(None),
        active: Arc::new(AtomicUsize::new(0)),
        max_active: Arc::new(AtomicUsize::new(0)),
        entered_count: Arc::new(AtomicUsize::new(0)),
    });
    let mut runtime = NativeCatalogRuntime::new();
    runtime.operation_timeout = Some(Duration::from_millis(80));
    runtime.root_observation_hook = Some(HeldIdleGate::hook(&gate));
    let runtime = Arc::new(runtime);
    let prober: Arc<dyn NativeCatalogProber> = Arc::new(ReadyProber);
    let catalogs = Arc::new(Catalogs::new());
    let mut reports = catalogs.subscribe();
    let _ = reports.borrow_and_update();
    let (guard, task) = start_native_catalog_mode(
        runtime.clone(),
        config.clone(),
        catalogs.clone(),
        prober.clone(),
        schedule.clone(),
    );
    let initial = wait_report(&mut reports, "both initial Ready", |report| {
        state_of(report, "main") == Some(GoCatalogState::Ready)
            && state_of(report, "pi-native") == Some(GoCatalogState::Ready)
    })
    .await
    .go_native_catalog
    .unwrap();
    let main_id = initial
        .entries
        .iter()
        .find(|entry| entry.profile_name == "main")
        .unwrap()
        .native_profile_id
        .clone();
    let pi_id = initial
        .entries
        .iter()
        .find(|entry| entry.profile_name == "pi-native")
        .unwrap()
        .native_profile_id
        .clone();
    let store_bytes = fs::read(data.join(go_native::STORE_FILE)).unwrap();
    let witness_before = runtime.accepted_witnesses.lock().unwrap().clone();

    let (entered_tx, entered_rx) = oneshot::channel();
    let (release_tx, release_rx) = oneshot::channel();
    *gate.entered_tx.lock().unwrap() = Some(entered_tx);
    *gate.release_rx.lock().unwrap() = Some(release_rx);
    gate.enabled.store(true, Ordering::SeqCst);
    timeout(Duration::from_secs(3), entered_rx)
        .await
        .expect("idle metadata check entered its per-root slot")
        .unwrap();
    assert_eq!(gate.active.load(Ordering::SeqCst), 1);
    assert_eq!(gate.max_active.load(Ordering::SeqCst), 1);

    let held = wait_report(&mut reports, "only main withdrawn while held", |report| {
        state_of(report, "main") == Some(GoCatalogState::Stale)
            && state_of(report, "pi-native") == Some(GoCatalogState::Ready)
    })
    .await;
    assert!(
        held.go_native_catalog
            .as_ref()
            .unwrap()
            .entries
            .iter()
            .find(|entry| entry.profile_name == "main")
            .unwrap()
            .models
            .is_empty()
    );
    assert_eq!(gate.active.load(Ordering::SeqCst), 1);
    assert_eq!(gate.entered_count.load(Ordering::SeqCst), 1);
    assert_eq!(
        fs::read(data.join(go_native::STORE_FILE)).unwrap(),
        store_bytes,
        "holding a metadata check must not rewrite identities"
    );

    catalogs.set_go_declarations(&config, Some(empty_declarations()));
    let ordinary = wait_report(&mut reports, "ordinary update while held", |report| {
        report.go_declarations.is_some()
            && state_of(report, "main") == Some(GoCatalogState::Stale)
            && state_of(report, "pi-native") == Some(GoCatalogState::Ready)
    })
    .await;
    assert!(ordinary.go_declarations.is_some());

    drop(guard);
    timeout(Duration::from_secs(2), task)
        .await
        .expect("old coordinator exits while idle check is held")
        .unwrap();
    assert!(
        reports.borrow().go_native_catalog.is_none(),
        "disconnect drops native evidence"
    );
    assert_eq!(gate.active.load(Ordering::SeqCst), 1);

    let (new_guard, new_task) = start_native_catalog_mode(
        runtime.clone(),
        config.clone(),
        catalogs.clone(),
        prober.clone(),
        schedule,
    );
    let reconnected = wait_report(&mut reports, "sibling ready after reconnect", |report| {
        report.go_declarations.is_some()
            && state_of(report, "pi-native") == Some(GoCatalogState::Ready)
            && state_of(report, "main") != Some(GoCatalogState::Ready)
    })
    .await;
    assert_eq!(
        reconnected
            .go_native_catalog
            .as_ref()
            .unwrap()
            .entries
            .iter()
            .find(|entry| entry.profile_name == "pi-native")
            .unwrap()
            .native_profile_id,
        pi_id
    );
    assert_eq!(
        gate.active.load(Ordering::SeqCst),
        1,
        "a reconnect waits for the occupied root slot instead of starting another blocking operation"
    );
    assert_eq!(
        gate.max_active.load(Ordering::SeqCst),
        1,
        "one occupied slot per root"
    );
    assert_eq!(
        gate.entered_count.load(Ordering::SeqCst),
        1,
        "late reconnect does not enter the old blocked check"
    );
    assert_eq!(
        fs::read(data.join(go_native::STORE_FILE)).unwrap(),
        store_bytes
    );

    gate.enabled.store(false, Ordering::SeqCst);
    release_tx.send(()).unwrap();
    let ready = wait_report(&mut reports, "both Ready after release", |report| {
        state_of(report, "main") == Some(GoCatalogState::Ready)
            && state_of(report, "pi-native") == Some(GoCatalogState::Ready)
    })
    .await;
    let native = ready.go_native_catalog.as_ref().unwrap();
    assert_eq!(
        native
            .entries
            .iter()
            .find(|entry| entry.profile_name == "main")
            .unwrap()
            .native_profile_id,
        main_id
    );
    assert_eq!(
        native
            .entries
            .iter()
            .find(|entry| entry.profile_name == "pi-native")
            .unwrap()
            .native_profile_id,
        pi_id
    );
    assert_eq!(gate.active.load(Ordering::SeqCst), 0);
    assert_eq!(gate.entered_count.load(Ordering::SeqCst), 1);
    assert_eq!(
        *runtime.accepted_witnesses.lock().unwrap(),
        witness_before,
        "late completion must not change the accepted witness"
    );
    drop(new_guard);
    timeout(Duration::from_secs(2), new_task)
        .await
        .unwrap()
        .unwrap();
}

async fn control_hello(hub: &mut ProtocolHub) -> canterlot_proto::worker::v1::Hello {
    timeout(Duration::from_secs(3), async {
        loop {
            if let Observed::Hello(hello, _) = hub.event().await
                && hello.stream_kind == StreamKind::Control as i32
            {
                return hello;
            }
        }
    })
    .await
    .expect("worker Control Hello")
}

async fn next_machine_report(hub: &mut ProtocolHub) -> MachineReport {
    timeout(Duration::from_secs(5), async {
        loop {
            if let Observed::Control(frame) = hub.events.recv().await.unwrap()
                && let Some(control_up::Msg::MachineReport(report)) = frame.msg
            {
                return report;
            }
        }
    })
    .await
    .expect("MachineReport")
}

#[tokio::test]
async fn machine_send_backpressure_recomposes_latest_native_invalidation_at_actual_enqueue() {
    let capabilities = [
        "pilot_v1",
        CAPABILITY_GO_DECLARATIONS_V1,
        CAPABILITY_GO_NATIVE_CATALOG_V1,
    ]
    .map(str::to_owned)
    .into();
    let (mut hub, store) = ProtocolHub::start(Behavior {
        capabilities,
        ..Default::default()
    })
    .await;
    let base = tempfile::tempdir().unwrap();
    let main_root = base.path().join("prepared-main");
    private_dir(&main_root);
    let mut config = hub.config.clone();
    let mut profile = super::tests::config_for(&config.data_dir, &main_root).go_profiles;
    config.go_profiles = profile.split_off("main");
    let project = base.path().join("project");
    config.execution.allowed_workdir_roots = vec![project.clone()];
    let mut runtime = NativeCatalogRuntime::new();
    runtime.prober_override = Some(Arc::new(ReadyProber));
    let mut worker = Worker::new(config.clone(), store);
    worker.native_catalog_runtime = Arc::new(runtime);
    let gate = Arc::new(MachineSendGate::new());
    worker.machine_send_gate = Some(gate.clone());
    let catalogs = worker.catalogs.clone();
    let (stop, shutdown) = watch::channel(false);
    let join = tokio::spawn(worker.run(shutdown));

    let _hello = control_hello(&mut hub).await;
    let ready = timeout(Duration::from_secs(5), async {
        loop {
            let report = next_machine_report(&mut hub).await;
            if state_of(&report, "main") == Some(GoCatalogState::Ready) {
                return report;
            }
        }
    })
    .await
    .expect("initial Ready report");
    let entries = &ready.go_native_catalog.as_ref().unwrap().entries;
    assert_eq!(entries.len(), 1);
    assert!(valid_native_catalog(
        ready.go_native_catalog.as_ref().unwrap()
    ));

    let mut entered = gate.watch_entered();
    gate.arm();
    private_dir(&project);
    catalogs.publish(&config, CatalogState::default());
    timeout(Duration::from_secs(3), async {
        loop {
            if *entered.borrow_and_update() {
                return;
            }
            entered.changed().await.unwrap();
        }
    })
    .await
    .expect("send slot blocked before acquiring its permit");
    let epoch = catalogs.active_native_epoch().expect("active native epoch");
    assert!(catalogs.invalidate_native_catalog_entry(&config, epoch, "main"));
    gate.release();

    let report = next_machine_report(&mut hub).await;
    let native = report
        .go_native_catalog
        .as_ref()
        .expect("present native state after invalidation");
    assert!(valid_native_catalog(native));
    let row = &native.entries[0];
    assert_ne!(row.catalog_state, GoCatalogState::Ready as i32);
    assert!(row.models.is_empty());
    let root_text = main_root.to_string_lossy().into_owned();
    assert_eq!(
        report.allowed_roots,
        vec![project.to_string_lossy().into_owned()]
    );
    assert!(!root_text.is_empty());
    assert!(
        report.go_declarations.is_some(),
        "ordinary v1 fields remain in the same frame"
    );

    stop.send_replace(true);
    timeout(Duration::from_secs(3), join)
        .await
        .expect("worker shutdown")
        .unwrap()
        .unwrap();
}

fn create_primary_database(root: &Path) -> PathBuf {
    let dir = root.join(".local/share/opencode");
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true).mode(0o700);
    builder.create(&dir).unwrap();
    let database = dir.join("opencode.db");
    fs::File::create(&database).unwrap();
    database
}

struct TypedOnceProber {
    database: go_native::PrimaryDatabaseIdentity,
    witness: Option<String>,
    calls: AtomicUsize,
}

impl NativeCatalogProber for TypedOnceProber {
    fn probe(
        &self,
        _profile: NativeProfile,
        _config: WorkerConfig,
        mut cancel: watch::Receiver<bool>,
    ) -> Pin<Box<dyn Future<Output = NativeProbeOutcome> + Send + 'static>> {
        let call = self.calls.fetch_add(1, Ordering::SeqCst);
        let database = self.database;
        let witness = self.witness.clone();
        Box::pin(async move {
            if call > 0 {
                wait_cancel(&mut cancel).await;
                return NativeProbeOutcome::evidence(CatalogEvidence::Uncertain);
            }
            NativeProbeOutcome {
                evidence: CatalogEvidence::Ready(vec![GoLaunchModel {
                    model: "opencode-go/fixture".into(),
                    efforts: vec!["default".into()],
                    default_effort: "default".into(),
                }]),
                connection_witness: witness,
                database: Some(database),
            }
        })
    }
}

struct CountingReadyProber {
    calls: AtomicUsize,
    second: Arc<Notify>,
}

impl NativeCatalogProber for CountingReadyProber {
    fn probe(
        &self,
        _profile: NativeProfile,
        _config: WorkerConfig,
        _cancel: watch::Receiver<bool>,
    ) -> Pin<Box<dyn Future<Output = NativeProbeOutcome> + Send + 'static>> {
        let call = self.calls.fetch_add(1, Ordering::SeqCst);
        let second = Arc::clone(&self.second);
        Box::pin(async move {
            if call > 0 {
                second.notify_one();
            }
            NativeProbeOutcome {
                evidence: CatalogEvidence::Ready(vec![GoLaunchModel {
                    model: "opencode-go/fixture".into(),
                    efforts: vec!["default".into()],
                    default_effort: "default".into(),
                }]),
                connection_witness: None,
                database: None,
            }
        })
    }
}

#[tokio::test]
async fn primary_database_typed_handoff_derives_idle_baseline_and_revokes_replacement() {
    let base = tempfile::tempdir().unwrap();
    private_dir(base.path());
    let data = base.path().join("data");
    let root = base.path().join("root");
    private_dir(&data);
    private_dir(&root);
    let _ = create_primary_database(&root);
    let config = super::tests::config_for(&data, &root);
    let schedule = ProfileSchedule {
        watch_interval: Duration::from_millis(20),
        refresh_interval: Duration::from_secs(60),
        retry_interval: Duration::from_secs(60),
    };
    let prober = Arc::new(TypedOnceProber {
        database: go_native::PrimaryDatabaseIdentity::Present { dev: 999, ino: 999 },
        witness: Some("witness-typed".into()),
        calls: AtomicUsize::new(0),
    });
    let runtime = Arc::new(NativeCatalogRuntime::new());
    let catalogs = Arc::new(Catalogs::new());
    let mut reports = catalogs.subscribe();
    let _ = reports.borrow_and_update();
    let (guard, task) = start_native_catalog_mode(runtime, config, catalogs, prober, schedule);
    wait_report(&mut reports, "initial typed database Ready", |report| {
        state_of(report, "main") == Some(GoCatalogState::Ready)
    })
    .await;
    wait_report(
        &mut reports,
        "actual database replacement revokes Ready",
        |report| state_of(report, "main") == Some(GoCatalogState::Stale),
    )
    .await;
    drop(guard);
    timeout(Duration::from_secs(2), task)
        .await
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn retained_live_baseline_change_on_refresh_revokes_pi_before_new_ready() {
    let base = tempfile::tempdir().unwrap();
    private_dir(base.path());
    let data = base.path().join("data");
    let root = base.path().join("root");
    private_dir(&data);
    private_dir(&root);
    let agent = root.join(".pi/agent");
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true).mode(0o700);
    builder.create(&agent).unwrap();
    let auth = agent.join("auth.json");
    fs::write(&auth, "synthetic-a").unwrap();
    fs::set_permissions(&auth, std::fs::Permissions::from_mode(0o600)).unwrap();
    let mut config = super::tests::config_for(&data, &root);
    config.go_profiles.clear();
    config.go_profiles.insert(
        "pi-native".into(),
        NativeGoProfileConfig {
            opencode_worker_data: false,
            opencode_home: None,
            pi_home: Some(root.clone()),
            revision: "00000000-0000-0000-0000-000000000022".into(),
            usage_source: "secondary".into(),
        },
    );
    let schedule = ProfileSchedule {
        watch_interval: Duration::from_secs(60),
        refresh_interval: Duration::from_millis(20),
        retry_interval: Duration::from_secs(60),
    };
    let prober = Arc::new(CountingReadyProber {
        calls: AtomicUsize::new(0),
        second: Arc::new(Notify::new()),
    });
    let runtime = Arc::new(NativeCatalogRuntime::new());
    let catalogs = Arc::new(Catalogs::new());
    let mut reports = catalogs.subscribe();
    let _ = reports.borrow_and_update();
    let (guard, task) =
        start_native_catalog_mode(runtime, config, catalogs, prober.clone(), schedule);
    wait_report(&mut reports, "initial Pi Ready", |report| {
        state_of(report, "pi-native") == Some(GoCatalogState::Ready)
    })
    .await;
    fs::write(&auth, "synthetic-b-changed").unwrap();
    timeout(Duration::from_secs(3), prober.second.notified())
        .await
        .expect("scheduled refresh probe ran");
    wait_report(
        &mut reports,
        "refresh baseline revokes Pi Ready",
        |report| state_of(report, "pi-native") == Some(GoCatalogState::Stale),
    )
    .await;
    drop(guard);
    timeout(Duration::from_secs(2), task)
        .await
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn invalid_policy_short_circuits_evidence_reads_on_prep_post_and_idle() {
    // Prep: root is a symlink, policy rejects before any evidence read.
    let base = tempfile::tempdir().unwrap();
    private_dir(base.path());
    let data = base.path().join("data");
    private_dir(&data);
    let target = base.path().join("target");
    private_dir(&target);
    let root = base.path().join("root");
    std::os::unix::fs::symlink(&target, &root).unwrap();
    let config = super::tests::config_for(&data, &root);
    let schedule = ProfileSchedule {
        watch_interval: Duration::from_secs(60),
        refresh_interval: Duration::from_secs(60),
        retry_interval: Duration::from_secs(60),
    };
    let prober = Arc::new(CountingReadyProber {
        calls: AtomicUsize::new(0),
        second: Arc::new(Notify::new()),
    });
    let runtime = Arc::new(NativeCatalogRuntime::new());
    let catalogs = Arc::new(Catalogs::new());
    let mut reports = catalogs.subscribe();
    let _ = reports.borrow_and_update();
    go_native::reset_evidence_reads();
    let (guard, task) = start_native_catalog_mode(
        runtime.clone(),
        config.clone(),
        catalogs.clone(),
        prober.clone(),
        schedule.clone(),
    );
    wait_report(&mut reports, "invalid root reported nonready", |report| {
        state_of(report, "main") == Some(GoCatalogState::Uncertain)
    })
    .await;
    assert_eq!(
        go_native::evidence_reads(),
        0,
        "prep policy rejection read evidence"
    );
    assert_eq!(prober.calls.load(Ordering::SeqCst), 0);
    drop(guard);
    timeout(Duration::from_secs(2), task)
        .await
        .unwrap()
        .unwrap();

    // Post: root is replaced during the probe; post policy check rejects first.
    let base = tempfile::tempdir().unwrap();
    private_dir(base.path());
    let data = base.path().join("data");
    private_dir(&data);
    let root = base.path().join("root");
    private_dir(&root);
    let target = base.path().join("target");
    private_dir(&target);
    let displaced = base.path().join("displaced");
    let config = super::tests::config_for(&data, &root);
    struct ReplacingProber {
        root: PathBuf,
        target: PathBuf,
        displaced: PathBuf,
    }
    impl NativeCatalogProber for ReplacingProber {
        fn probe(
            &self,
            _profile: NativeProfile,
            _config: WorkerConfig,
            _cancel: watch::Receiver<bool>,
        ) -> Pin<Box<dyn Future<Output = NativeProbeOutcome> + Send + 'static>> {
            let root = self.root.clone();
            let target = self.target.clone();
            let displaced = self.displaced.clone();
            Box::pin(async move {
                go_native::reset_evidence_reads();
                fs::rename(&root, &displaced).unwrap();
                std::os::unix::fs::symlink(&target, &root).unwrap();
                NativeProbeOutcome {
                    evidence: CatalogEvidence::Ready(vec![GoLaunchModel {
                        model: "opencode-go/fixture".into(),
                        efforts: vec!["default".into()],
                        default_effort: "default".into(),
                    }]),
                    connection_witness: Some("witness-post".into()),
                    database: Some(go_native::PrimaryDatabaseIdentity::Absent),
                }
            })
        }
    }
    let runtime = Arc::new(NativeCatalogRuntime::new());
    let catalogs = Arc::new(Catalogs::new());
    let mut reports = catalogs.subscribe();
    let _ = reports.borrow_and_update();
    let (guard, task) = start_native_catalog_mode(
        runtime,
        config,
        catalogs,
        Arc::new(ReplacingProber {
            root: root.clone(),
            target,
            displaced,
        }),
        schedule.clone(),
    );
    wait_report(
        &mut reports,
        "post policy rejection reported Stale",
        |report| state_of(report, "main") == Some(GoCatalogState::Stale),
    )
    .await;
    assert_eq!(
        go_native::evidence_reads(),
        0,
        "post policy rejection read evidence"
    );
    drop(guard);
    timeout(Duration::from_secs(2), task)
        .await
        .unwrap()
        .unwrap();

    // Idle: nested fixed directory is replaced without a direct-child event;
    // the idle policy check rejects before any evidence read.
    let base = tempfile::tempdir().unwrap();
    private_dir(base.path());
    let data = base.path().join("data");
    private_dir(&data);
    let root = base.path().join("root");
    private_dir(&root);
    let nested = root.join(".local/share/opencode");
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true).mode(0o700);
    builder.create(&nested).unwrap();
    let outside = base.path().join("outside");
    private_dir(&outside);
    let config = super::tests::config_for(&data, &root);
    let runtime = Arc::new(NativeCatalogRuntime::new());
    let catalogs = Arc::new(Catalogs::new());
    let mut reports = catalogs.subscribe();
    let _ = reports.borrow_and_update();
    let (guard, task) = start_native_catalog_mode(
        runtime,
        config,
        catalogs,
        Arc::new(CountingReadyProber {
            calls: AtomicUsize::new(0),
            second: Arc::new(Notify::new()),
        }),
        ProfileSchedule {
            watch_interval: Duration::from_millis(20),
            refresh_interval: Duration::from_secs(60),
            retry_interval: Duration::from_secs(60),
        },
    );
    wait_report(
        &mut reports,
        "initial Ready before idle policy failure",
        |report| state_of(report, "main") == Some(GoCatalogState::Ready),
    )
    .await;
    fs::remove_dir(&nested).unwrap();
    std::os::unix::fs::symlink(&outside, &nested).unwrap();
    go_native::reset_evidence_reads();
    wait_report(
        &mut reports,
        "idle policy rejection reported Stale",
        |report| state_of(report, "main") == Some(GoCatalogState::Stale),
    )
    .await;
    assert_eq!(
        go_native::evidence_reads(),
        0,
        "idle policy rejection read evidence"
    );
    drop(guard);
    timeout(Duration::from_secs(2), task)
        .await
        .unwrap()
        .unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn late_witness_commit_is_fenced_by_connection_retirement() {
    let base = tempfile::tempdir().unwrap();
    private_dir(base.path());
    let data = base.path().join("data");
    let root = base.path().join("root");
    private_dir(&data);
    private_dir(&root);
    let config = super::tests::config_for(&data, &root);
    let schedule = ProfileSchedule {
        watch_interval: Duration::from_secs(60),
        refresh_interval: Duration::from_secs(60),
        retry_interval: Duration::from_secs(60),
    };
    let prober = Arc::new(TypedOnceProber {
        database: go_native::PrimaryDatabaseIdentity::Absent,
        witness: Some("late-witness".into()),
        calls: AtomicUsize::new(0),
    });
    let (entered_tx, entered_rx) = oneshot::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
    let entered_tx = Mutex::new(Some(entered_tx));
    let release_rx = Mutex::new(Some(release_rx));
    let mut runtime = NativeCatalogRuntime::new();
    runtime.witness_commit_hook = Some(Arc::new(move || {
        if let Some(tx) = entered_tx.lock().unwrap().take() {
            let _ = tx.send(());
        }
        if let Some(rx) = release_rx.lock().unwrap().take() {
            let _ = rx.recv();
        }
    }));
    let runtime = Arc::new(runtime);
    let catalogs = Arc::new(Catalogs::new());
    let mut reports = catalogs.subscribe();
    let _ = reports.borrow_and_update();
    let (guard, task) =
        start_native_catalog_mode(runtime.clone(), config, catalogs, prober, schedule);
    timeout(Duration::from_secs(3), entered_rx)
        .await
        .expect("witness commit reached its hook")
        .unwrap();
    drop(guard);
    release_tx.send(()).unwrap();
    timeout(Duration::from_secs(2), task)
        .await
        .unwrap()
        .unwrap();
    assert!(
        runtime.accepted_witnesses.lock().unwrap().is_empty(),
        "late witness committed after epoch retirement"
    );
    assert!(reports.borrow().go_native_catalog.is_none());
}

#[tokio::test]
async fn canceled_preparation_holds_root_slot_and_never_invokes_prober() {
    let base = tempfile::tempdir().unwrap();
    private_dir(base.path());
    let data = base.path().join("data");
    let root = base.path().join("root");
    private_dir(&data);
    private_dir(&root);
    let config = super::tests::config_for(&data, &root);
    let schedule = ProfileSchedule {
        watch_interval: Duration::from_secs(60),
        refresh_interval: Duration::from_secs(60),
        retry_interval: Duration::from_secs(60),
    };
    let prober = Arc::new(CountingReadyProber {
        calls: AtomicUsize::new(0),
        second: Arc::new(Notify::new()),
    });
    let (entered_tx, entered_rx) = oneshot::channel();
    let (release_tx, release_rx) = oneshot::channel();
    let (done_tx, done_rx) = oneshot::channel();
    let entered_tx = Mutex::new(Some(entered_tx));
    let release_rx = Mutex::new(Some(release_rx));
    let done_tx = Mutex::new(Some(done_tx));
    let active = Arc::new(AtomicUsize::new(0));
    let active_hook = Arc::clone(&active);
    let mut runtime = NativeCatalogRuntime::new();
    runtime.root_observation_hook = Some(Arc::new(move |_profile, _root, kind| {
        if kind != RootObservationKind::Validate {
            return;
        }
        let held = entered_tx.lock().unwrap().take();
        if let Some(tx) = held {
            active_hook.fetch_add(1, Ordering::SeqCst);
            let _ = tx.send(());
            if let Some(rx) = release_rx.lock().unwrap().take() {
                let _ = rx.blocking_recv();
            }
            active_hook.fetch_sub(1, Ordering::SeqCst);
            if let Some(done) = done_tx.lock().unwrap().take() {
                let _ = done.send(());
            }
        }
    }));
    let runtime = Arc::new(runtime);
    let catalogs = Arc::new(Catalogs::new());
    let (guard, task) =
        start_native_catalog_mode(runtime.clone(), config, catalogs, prober.clone(), schedule);
    timeout(Duration::from_secs(3), entered_rx)
        .await
        .expect("preparation reached its gate")
        .unwrap();
    assert_eq!(active.load(Ordering::SeqCst), 1);
    drop(guard);
    timeout(Duration::from_secs(2), task)
        .await
        .expect("coordinator exits while preparation is held")
        .unwrap();
    assert_eq!(active.load(Ordering::SeqCst), 1);
    release_tx.send(()).unwrap();
    timeout(Duration::from_secs(2), done_rx)
        .await
        .expect("preparation completed")
        .unwrap();
    assert_eq!(active.load(Ordering::SeqCst), 0);
    let slot = runtime.root_slot(&root);
    timeout(Duration::from_secs(2), async {
        let _permit = slot.acquire().await.unwrap();
    })
    .await
    .expect("root slot released after preparation cleanup");
    assert_eq!(
        prober.calls.load(Ordering::SeqCst),
        0,
        "prober spawned after cancel/closed channel"
    );
}

struct SequencedWitnessProber {
    witnesses: Vec<Option<String>>,
    calls: AtomicUsize,
}

impl NativeCatalogProber for SequencedWitnessProber {
    fn probe(
        &self,
        _profile: NativeProfile,
        _config: WorkerConfig,
        mut cancel: watch::Receiver<bool>,
    ) -> Pin<Box<dyn Future<Output = NativeProbeOutcome> + Send + 'static>> {
        let call = self.calls.fetch_add(1, Ordering::SeqCst);
        let witness = self.witnesses.get(call).cloned();
        Box::pin(async move {
            let Some(witness) = witness else {
                wait_cancel(&mut cancel).await;
                return NativeProbeOutcome::evidence(CatalogEvidence::Uncertain);
            };
            NativeProbeOutcome {
                evidence: CatalogEvidence::Ready(vec![GoLaunchModel {
                    model: "opencode-go/fixture".into(),
                    efforts: vec!["default".into()],
                    default_effort: "default".into(),
                }]),
                connection_witness: witness,
                database: Some(go_native::PrimaryDatabaseIdentity::Absent),
            }
        })
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn late_witness_does_not_replace_reconnected_distinct_witness() {
    let base = tempfile::tempdir().unwrap();
    private_dir(base.path());
    let data = base.path().join("data");
    let root = base.path().join("root");
    private_dir(&data);
    private_dir(&root);
    let config = super::tests::config_for(&data, &root);
    let schedule = ProfileSchedule {
        watch_interval: Duration::from_secs(60),
        refresh_interval: Duration::from_secs(60),
        retry_interval: Duration::from_secs(60),
    };
    let prober = Arc::new(SequencedWitnessProber {
        witnesses: vec![Some("old-witness".into()), Some("new-witness".into())],
        calls: AtomicUsize::new(0),
    });
    let (entered_tx, entered_rx) = oneshot::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
    let held = Mutex::new(Some((entered_tx, release_rx)));
    let mut runtime = NativeCatalogRuntime::new();
    runtime.witness_commit_hook = Some(Arc::new(move || {
        let held = held.lock().unwrap().take();
        if let Some((tx, rx)) = held {
            let _ = tx.send(());
            let _ = rx.recv();
        }
    }));
    let runtime = Arc::new(runtime);
    let catalogs = Arc::new(Catalogs::new());
    let mut reports = catalogs.subscribe();
    let _ = reports.borrow_and_update();
    let (guard1, task1) = start_native_catalog_mode(
        runtime.clone(),
        config.clone(),
        catalogs.clone(),
        prober.clone(),
        schedule.clone(),
    );
    timeout(Duration::from_secs(3), entered_rx)
        .await
        .expect("old witness commit entered its gate")
        .unwrap();
    drop(guard1);
    let (guard2, task2) = start_native_catalog_mode(
        runtime.clone(),
        config.clone(),
        catalogs.clone(),
        prober.clone(),
        schedule.clone(),
    );
    wait_report(
        &mut reports,
        "new epoch Ready with distinct witness",
        |report| state_of(report, "main") == Some(GoCatalogState::Ready),
    )
    .await;
    {
        let accepted = runtime.accepted_witnesses.lock().unwrap();
        assert!(
            accepted.values().any(|witness| witness == "new-witness"),
            "new epoch witness was not recorded"
        );
        assert!(
            !accepted.values().any(|witness| witness == "old-witness"),
            "late old witness was recorded"
        );
    }
    release_tx.send(()).unwrap();
    timeout(Duration::from_secs(2), task1)
        .await
        .expect("old coordinator exits after late witness release")
        .unwrap();
    assert_eq!(
        state_of(&reports.borrow_and_update(), "main"),
        Some(GoCatalogState::Ready),
        "late old witness changed the new epoch report"
    );
    drop(guard2);
    timeout(Duration::from_secs(2), task2)
        .await
        .unwrap()
        .unwrap();
}
