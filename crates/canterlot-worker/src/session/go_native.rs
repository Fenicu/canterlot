//! Нативный каталог подготовленных профилей на управляющем соединении.
//!
//! Работа привязана к живому согласованному соединению и текущей конфигурации:
//! до согласования обеих возможностей пробы не запускаются, при разрыве или
//! отказе возможности задачи отменяются и перерабатываются, а эпоха не даёт
//! позднему ответу прошлого соединения попасть в новый снимок.

use std::{
    fs,
    future::Future,
    io,
    os::unix::fs::{DirBuilderExt as _, MetadataExt as _},
    path::{Path, PathBuf},
    pin::Pin,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use canterlot_proto::worker::v1::GoLaunchModel;
use tokio::{
    sync::{Semaphore, mpsc, watch},
    task::JoinSet,
    time::{Instant, sleep_until},
};

use crate::{
    adapter::{opencode::go_catalog as opencode_catalog, pi::go_catalog as pi_catalog},
    config::WorkerConfig,
    machine::{
        go_discovery::CatalogEvidence,
        go_native::{
            self, METADATA_WATCH_INTERVAL, NativeProfile, WORK_DIR, acquire_profile_lease,
            initial_catalog, login_evidence, profile_root_valid, stable_login_evidence,
            validate_profiles,
        },
    },
    session::catalog::Catalogs,
};

const MAX_CONCURRENT_PROBES: usize = 2;
const UNREADY_RETRY: Duration = Duration::from_secs(15);
const CHECK_GAP_RETRY: Duration = Duration::from_secs(1);

/// Итог одной пробы: типизированное доказательство каталога и внутренняя
/// примета подключений OpenCode (на провод не передаётся).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NativeProbeOutcome {
    pub evidence: CatalogEvidence,
    pub connection_witness: Option<String>,
}

impl NativeProbeOutcome {
    fn evidence(evidence: CatalogEvidence) -> Self {
        Self {
            evidence,
            connection_witness: None,
        }
    }
}

/// Доверенный исполнитель одной пробы подготовленного профиля. Возвращает
/// только типизированное доказательство каталога, без путей и сырых ошибок.
pub trait NativeCatalogProber: Send + Sync {
    fn probe(
        &self,
        profile: NativeProfile,
        config: WorkerConfig,
        cancel: watch::Receiver<bool>,
    ) -> Pin<Box<dyn Future<Output = NativeProbeOutcome> + Send + 'static>>;
}

/// Общий на воркер предел блокирующих сверок личностей: не больше одной
/// одновременно на каталог данных, даже после серии переподключений.
pub(super) struct NativeCatalogRuntime {
    reconcile_permit: Arc<Semaphore>,
    #[cfg(test)]
    reconcile_override: Option<ReconcileProfiles>,
    accepted_witnesses: std::sync::Mutex<std::collections::BTreeMap<(String, String), String>>,
}

impl NativeCatalogRuntime {
    pub(super) fn new() -> Self {
        Self {
            reconcile_permit: Arc::new(Semaphore::new(1)),
            #[cfg(test)]
            reconcile_override: None,
            accepted_witnesses: std::sync::Mutex::new(std::collections::BTreeMap::new()),
        }
    }

    fn accepted_witness(&self, profile: &NativeProfile) -> Option<String> {
        self.accepted_witnesses
            .lock()
            .expect("witness map lock")
            .get(&(profile.native_profile_id.clone(), profile.revision.clone()))
            .cloned()
    }

    fn remember_witness(&self, profile: &NativeProfile, witness: &str) {
        self.accepted_witnesses
            .lock()
            .expect("witness map lock")
            .insert(
                (profile.native_profile_id.clone(), profile.revision.clone()),
                witness.to_owned(),
            );
    }
}

type ReconcileProfiles = Arc<
    dyn Fn(WorkerConfig, Arc<dyn Fn() -> bool + Send + Sync>) -> Vec<NativeProfile> + Send + Sync,
>;

fn reconcile_with_guard(
    config: WorkerConfig,
    live: Arc<dyn Fn() -> bool + Send + Sync>,
) -> Vec<NativeProfile> {
    let check = || live();
    go_native::reconcile_profiles_guarded(&config, &check)
}

/// Штатный исполнитель: настоящие адаптеры OpenCode и Pi в изолированных
/// каталогах подготовленного профиля, без управляемого ключа и проекции.
pub struct RealNativeCatalogProber;

fn opencode_outcome(
    result: Result<
        opencode_catalog::PreparedOpenCodeCatalog,
        opencode_catalog::OpenCodeCatalogError,
    >,
) -> NativeProbeOutcome {
    match result {
        Ok(prepared) => NativeProbeOutcome {
            evidence: CatalogEvidence::Ready(prepared.models),
            connection_witness: Some(prepared.connection_witness),
        },
        Err(error) => {
            tracing::debug!(
                kind = error.code(),
                harness = "opencode",
                "native Go catalog probe did not prove a catalog"
            );
            NativeProbeOutcome::evidence(match error {
                opencode_catalog::OpenCodeCatalogError::Missing => CatalogEvidence::Missing,
                opencode_catalog::OpenCodeCatalogError::Stale => CatalogEvidence::Stale,
                opencode_catalog::OpenCodeCatalogError::Uncertain => CatalogEvidence::Uncertain,
            })
        }
    }
}

fn pi_evidence(result: Result<Vec<GoLaunchModel>, pi_catalog::PiCatalogError>) -> CatalogEvidence {
    match result {
        Ok(models) => CatalogEvidence::Ready(models),
        Err(error) => {
            tracing::debug!(
                kind = error.code(),
                harness = "pi",
                "native Go catalog probe did not prove a catalog"
            );
            match error {
                pi_catalog::PiCatalogError::Missing => CatalogEvidence::Missing,
                pi_catalog::PiCatalogError::Stale => CatalogEvidence::Stale,
                pi_catalog::PiCatalogError::Uncertain
                | pi_catalog::PiCatalogError::PrivateTmpfsRequired => CatalogEvidence::Uncertain,
            }
        }
    }
}

struct PrivateProbeWork {
    path: PathBuf,
}

impl Drop for PrivateProbeWork {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn current_uid() -> u32 {
    rustix::process::geteuid().as_raw()
}

fn ensure_private_dir(path: &Path, recursive_parent: bool) -> io::Result<()> {
    match fs::symlink_metadata(path) {
        Ok(meta) => {
            if meta.file_type().is_symlink()
                || !meta.is_dir()
                || meta.uid() != current_uid()
                || meta.mode() & 0o077 != 0
            {
                return Err(io::Error::from(io::ErrorKind::PermissionDenied));
            }
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            let mut builder = fs::DirBuilder::new();
            builder.mode(0o700);
            if recursive_parent {
                builder.recursive(true);
            }
            match builder.create(path) {
                Ok(()) => {}
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
                Err(error) => return Err(error),
            }
            let meta = fs::symlink_metadata(path)?;
            if meta.file_type().is_symlink()
                || !meta.is_dir()
                || meta.uid() != current_uid()
                || meta.mode() & 0o077 != 0
            {
                return Err(io::Error::from(io::ErrorKind::PermissionDenied));
            }
        }
        Err(error) => return Err(error),
    }
    Ok(())
}

impl PrivateProbeWork {
    fn create(data_dir: &Path, native_profile_id: &str) -> io::Result<Self> {
        if !canterlot_proto::go_declarations::canonical_uuid(native_profile_id) {
            return Err(io::Error::from(io::ErrorKind::InvalidInput));
        }
        let base = data_dir.join(WORK_DIR);
        ensure_private_dir(&base, true)?;
        let profile_dir = base.join(native_profile_id);
        ensure_private_dir(&profile_dir, false)?;
        let path = profile_dir.join(uuid::Uuid::now_v7().simple().to_string());
        let mut builder = fs::DirBuilder::new();
        builder.mode(0o700);
        builder.create(&path)?;
        Ok(Self { path })
    }
}

impl NativeCatalogProber for RealNativeCatalogProber {
    fn probe(
        &self,
        profile: NativeProfile,
        config: WorkerConfig,
        cancel: watch::Receiver<bool>,
    ) -> Pin<Box<dyn Future<Output = NativeProbeOutcome> + Send + 'static>> {
        Box::pin(async move {
            if !profile_root_valid(&profile) {
                return NativeProbeOutcome::evidence(CatalogEvidence::Stale);
            }
            let Some(_lease) = acquire_profile_lease(&config.data_dir, &profile.native_profile_id)
            else {
                return NativeProbeOutcome::evidence(CatalogEvidence::Uncertain);
            };
            let Ok(work) = PrivateProbeWork::create(&config.data_dir, &profile.native_profile_id)
            else {
                return NativeProbeOutcome::evidence(CatalogEvidence::Uncertain);
            };
            let outcome = match profile.harness.as_str() {
                "opencode" => match &config.opencode {
                    Some(cfg) => opencode_outcome(
                        opencode_catalog::probe_prepared_models(
                            cfg,
                            &profile.root,
                            &work.path,
                            cancel,
                        )
                        .await,
                    ),
                    None => NativeProbeOutcome::evidence(CatalogEvidence::Missing),
                },
                "pi" => match &config.pi {
                    Some(cfg) => NativeProbeOutcome::evidence(pi_evidence(
                        pi_catalog::probe_prepared_models(cfg, &profile.root, &work.path, cancel)
                            .await,
                    )),
                    None => NativeProbeOutcome::evidence(CatalogEvidence::Missing),
                },
                _ => NativeProbeOutcome::evidence(CatalogEvidence::Unsupported),
            };
            if matches!(outcome.evidence, CatalogEvidence::Ready(_))
                && !profile_root_valid(&profile)
            {
                return NativeProbeOutcome::evidence(CatalogEvidence::Stale);
            }
            outcome
        })
    }
}

enum ProfileUpdate {
    Evidence {
        profile_name: String,
        evidence: CatalogEvidence,
    },
    Invalidate {
        profile_name: String,
    },
}

async fn wait_cancel(cancel: &mut watch::Receiver<bool>) {
    loop {
        if *cancel.borrow_and_update() {
            return;
        }
        if cancel.changed().await.is_err() {
            return;
        }
    }
}

#[derive(Clone)]
struct ProfileSchedule {
    watch_interval: Duration,
    refresh_interval: Duration,
    retry_interval: Duration,
}

impl ProfileSchedule {
    fn from_config(config: &WorkerConfig) -> Self {
        Self {
            watch_interval: METADATA_WATCH_INTERVAL,
            refresh_interval: config.machine.catalog_refresh_interval(),
            retry_interval: UNREADY_RETRY.min(config.machine.catalog_refresh_interval()),
        }
    }
}

struct ProfileShared {
    all_profiles: Arc<Vec<NativeProfile>>,
    runtime: Arc<NativeCatalogRuntime>,
    config: WorkerConfig,
    prober: Arc<dyn NativeCatalogProber>,
    semaphore: Arc<Semaphore>,
    updates: mpsc::UnboundedSender<ProfileUpdate>,
    schedule: ProfileSchedule,
}

async fn run_profile(
    profile: NativeProfile,
    shared: Arc<ProfileShared>,
    mut cancel: watch::Receiver<bool>,
) {
    let ProfileShared {
        all_profiles,
        runtime,
        config,
        prober,
        semaphore,
        updates,
        schedule,
    } = shared.as_ref();
    let profile_name = profile.profile_name.clone();
    let root = profile.root.clone();
    let harness = profile.harness.clone();
    let mut accepted_witness = runtime.accepted_witness(&profile);
    let mut next_probe = Instant::now();
    loop {
        if *cancel.borrow() {
            return;
        }
        if !validate_profiles(all_profiles.as_slice()).contains(&profile_name) {
            let _ = updates.send(ProfileUpdate::Invalidate {
                profile_name: profile_name.clone(),
            });
            tokio::select! {
                _ = wait_cancel(&mut cancel) => return,
                _ = sleep_until(Instant::now() + schedule.watch_interval) => {}
            }
            continue;
        }
        tokio::select! {
            _ = wait_cancel(&mut cancel) => return,
            _ = sleep_until(next_probe) => {}
        }
        let permit = tokio::select! {
            _ = wait_cancel(&mut cancel) => return,
            permit = semaphore.acquire() => match permit {
                Ok(permit) => permit,
                Err(_) => return,
            }
        };
        if !validate_profiles(all_profiles.as_slice()).contains(&profile_name) {
            drop(permit);
            let _ = updates.send(ProfileUpdate::Invalidate {
                profile_name: profile_name.clone(),
            });
            next_probe = Instant::now() + schedule.watch_interval;
            continue;
        }
        let before_stable = stable_login_evidence(&harness, &root);
        let outcome = prober
            .probe(profile.clone(), config.clone(), cancel.clone())
            .await;
        drop(permit);
        if *cancel.borrow() {
            return;
        }
        let after_full = login_evidence(&harness, &root);
        let after_stable = stable_login_evidence(&harness, &root);
        let root_valid_after = validate_profiles(all_profiles.as_slice()).contains(&profile_name);
        let stable_changed = before_stable != after_stable;
        let mut evidence = outcome.evidence;
        let witness = outcome.connection_witness;
        let mut ready = matches!(evidence, CatalogEvidence::Ready(_));
        if ready && let Some(observed) = witness.as_ref() {
            match accepted_witness.as_ref() {
                Some(accepted) if accepted != observed => {
                    ready = false;
                    evidence = CatalogEvidence::Stale;
                }
                None => {
                    runtime.remember_witness(&profile, observed);
                    accepted_witness = Some(observed.clone());
                }
                Some(_) => {}
            }
        }
        if ready && (!root_valid_after || stable_changed) {
            ready = false;
            evidence = CatalogEvidence::Stale;
        }
        let _ = updates.send(ProfileUpdate::Evidence {
            profile_name: profile_name.clone(),
            evidence,
        });
        let delay = if !ready && stable_changed {
            CHECK_GAP_RETRY
        } else if ready {
            schedule.refresh_interval
        } else {
            schedule.retry_interval
        };
        next_probe = Instant::now() + delay;
        let fingerprint = after_full;
        loop {
            let now = Instant::now();
            if now >= next_probe {
                break;
            }
            let wake = (now + schedule.watch_interval).min(next_probe);
            tokio::select! {
                _ = wait_cancel(&mut cancel) => return,
                _ = sleep_until(wake) => {}
            }
            if *cancel.borrow() {
                return;
            }
            let current = login_evidence(&harness, &root);
            if current != fingerprint {
                let _ = updates.send(ProfileUpdate::Invalidate {
                    profile_name: profile_name.clone(),
                });
                // Заметная смена метаданных входа отзывает готовность и сразу
                // запускает ограниченную перепроверку того же профиля.
                next_probe = Instant::now();
                break;
            }
        }
    }
}

/// Запустить нативный каталог для текущего согласованного соединения без
/// ожидания файловой сверки: эпоха и пустой снимок выдаются сразу, старая
/// готовность очищается, а сверка личностей идёт в ограниченной фоновой задаче.
pub(super) fn start_native_catalog(
    runtime: Arc<NativeCatalogRuntime>,
    config: WorkerConfig,
    catalogs: Arc<Catalogs>,
    prober: Arc<dyn NativeCatalogProber>,
) -> (NativeCatalogGuard, tokio::task::JoinHandle<()>) {
    let schedule = ProfileSchedule::from_config(&config);
    let reconcile: ReconcileProfiles = Arc::new(reconcile_with_guard);
    #[cfg(test)]
    let reconcile = runtime.reconcile_override.clone().unwrap_or(reconcile);
    start_native_catalog_inner(runtime, config, catalogs, prober, schedule, reconcile)
}

fn start_native_catalog_inner(
    runtime: Arc<NativeCatalogRuntime>,
    config: WorkerConfig,
    catalogs: Arc<Catalogs>,
    prober: Arc<dyn NativeCatalogProber>,
    schedule: ProfileSchedule,
    reconcile: ReconcileProfiles,
) -> (NativeCatalogGuard, tokio::task::JoinHandle<()>) {
    let (cancel, cancel_rx) = watch::channel(false);
    let live = Arc::new(AtomicBool::new(true));
    let epoch = catalogs.begin_native_catalog(
        &config,
        canterlot_proto::go_native_catalog::empty_native_catalog(),
    );
    let guard = NativeCatalogGuard {
        epoch,
        cancel: cancel.clone(),
        live: Arc::clone(&live),
        config: config.clone(),
        catalogs: Arc::clone(&catalogs),
    };
    let task = tokio::spawn(run_coordinator(
        Coordinator {
            runtime,
            config,
            catalogs,
            epoch,
            prober,
            live,
            schedule,
            reconcile,
        },
        cancel_rx,
    ));
    (guard, task)
}

/// Сторож соединения: при любом выходе отменяет задачи, запрещает устаревшую
/// запись личностей и снимает снимок с отчёта; эпоха не допускает позднюю публикацию.
pub(super) struct NativeCatalogGuard {
    epoch: u64,
    cancel: watch::Sender<bool>,
    live: Arc<AtomicBool>,
    config: WorkerConfig,
    catalogs: Arc<Catalogs>,
}

impl Drop for NativeCatalogGuard {
    fn drop(&mut self) {
        self.live.store(false, Ordering::SeqCst);
        let _ = self.cancel.send(true);
        self.catalogs.end_native_catalog(&self.config, self.epoch);
    }
}

struct Coordinator {
    runtime: Arc<NativeCatalogRuntime>,
    config: WorkerConfig,
    catalogs: Arc<Catalogs>,
    epoch: u64,
    prober: Arc<dyn NativeCatalogProber>,
    live: Arc<AtomicBool>,
    schedule: ProfileSchedule,
    reconcile: ReconcileProfiles,
}

async fn run_coordinator(co: Coordinator, mut cancel: watch::Receiver<bool>) {
    let Coordinator {
        runtime,
        config,
        catalogs,
        epoch,
        prober,
        live,
        schedule,
        reconcile,
    } = co;
    // Один блокирующий проход на каталог данных: ожидание разрешения идёт в
    // фоне и не занимает управляющий цикл; отмена тоже снимает ожидание.
    let permit = {
        let mut waiting = cancel.clone();
        tokio::select! {
            _ = wait_cancel(&mut waiting) => return,
            permit = runtime.reconcile_permit.clone().acquire_owned() => match permit {
                Ok(permit) => permit,
                Err(_) => return,
            },
        }
    };
    if *cancel.borrow() {
        return;
    }
    let config_for_reconcile = config.clone();
    let live_for_reconcile = Arc::clone(&live);
    let catalogs_for_live = Arc::clone(&catalogs);
    let live_check: Arc<dyn Fn() -> bool + Send + Sync> = Arc::new(move || {
        live_for_reconcile.load(Ordering::SeqCst) && catalogs_for_live.native_epoch_active(epoch)
    });
    let blocking = tokio::task::spawn_blocking(move || {
        let _permit = permit;
        reconcile(config_for_reconcile, live_check)
    });
    let profiles = tokio::select! {
        _ = wait_cancel(&mut cancel) => return,
        result = blocking => result.unwrap_or_default(),
    };
    if *cancel.borrow() {
        return;
    }
    let Some(initial) = initial_catalog(&profiles) else {
        tracing::warn!(
            kind = "go_native_catalog_over_capacity",
            "native Go profile catalog exceeds bounds; withholding snapshot"
        );
        let _ = catalogs.publish_native_catalog(
            &config,
            epoch,
            canterlot_proto::go_native_catalog::empty_native_catalog(),
        );
        return;
    };
    if !catalogs.publish_native_catalog(&config, epoch, initial) {
        return;
    }
    if *cancel.borrow() {
        return;
    }
    let profiles = Arc::new(profiles);
    let (updates, mut updates_rx) = mpsc::unbounded_channel();
    let semaphore = Arc::new(Semaphore::new(MAX_CONCURRENT_PROBES));
    let shared = Arc::new(ProfileShared {
        all_profiles: Arc::clone(&profiles),
        runtime: Arc::clone(&runtime),
        config: config.clone(),
        prober: Arc::clone(&prober),
        semaphore: Arc::clone(&semaphore),
        updates: updates.clone(),
        schedule: ProfileSchedule {
            watch_interval: schedule.watch_interval,
            refresh_interval: schedule.refresh_interval,
            retry_interval: schedule.retry_interval,
        },
    });
    let mut tasks = JoinSet::new();
    for profile in profiles.iter().filter(|profile| profile.usable).cloned() {
        tasks.spawn(run_profile(profile, Arc::clone(&shared), cancel.clone()));
    }
    drop(updates);
    let mut canceled = cancel.clone();
    let mut updates_open = true;
    loop {
        tokio::select! {
            _ = wait_cancel(&mut canceled) => break,
            update = updates_rx.recv(), if updates_open => {
                match update {
                    Some(ProfileUpdate::Evidence { profile_name, evidence }) => {
                        let effective = if matches!(evidence, CatalogEvidence::Ready(_))
                            && !validate_profiles(&profiles).contains(&profile_name)
                        {
                            CatalogEvidence::Stale
                        } else {
                            evidence
                        };
                        catalogs.update_native_catalog_entry(&config, epoch, &profile_name, &effective);
                    }
                    Some(ProfileUpdate::Invalidate { profile_name }) => {
                        catalogs.invalidate_native_catalog_entry(&config, epoch, &profile_name);
                    }
                    None => updates_open = false,
                }
            }
            joined = tasks.join_next(), if !tasks.is_empty() => {
                let _ = joined;
            }
        }
    }
    while tasks.join_next().await.is_some() {}
}

#[cfg(test)]
#[path = "go_native_control_test.rs"]
mod control_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::machine::go_native::reconcile_profiles;
    use std::{
        os::unix::fs::PermissionsExt as _,
        sync::{
            Mutex,
            atomic::{AtomicUsize, Ordering},
        },
        time::SystemTime,
    };
    use tokio::sync::{Notify, oneshot};

    fn private_dir(path: &Path) {
        fs::create_dir_all(path).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
    }

    pub(super) fn config_for(data_dir: &Path, root: &Path) -> WorkerConfig {
        let mut config: WorkerConfig = toml::from_str(&format!(
            r#"
hub_url = "https://hub.example.invalid"
ca_cert = "/srv/ca.pem"
token_file = "/srv/token"
machine_id = "00000000-0000-0000-0000-000000000001"
installation_id = "00000000-0000-0000-0000-000000000002"
restore_generation = "00000000-0000-0000-0000-000000000003"
data_dir = "{}"

[go_profiles.main]
opencode_home = "{}"
revision = "00000000-0000-0000-0000-000000000011"
usage_source = "main"
"#,
            data_dir.display(),
            root.display()
        ))
        .unwrap();
        config.machine.catalog_refresh_interval = Duration::from_secs(60);
        config
    }

    struct FirstReadyThenBlocked {
        calls: AtomicUsize,
        second_started: Arc<Notify>,
    }

    impl NativeCatalogProber for FirstReadyThenBlocked {
        fn probe(
            &self,
            _profile: NativeProfile,
            _config: WorkerConfig,
            mut cancel: watch::Receiver<bool>,
        ) -> Pin<Box<dyn Future<Output = NativeProbeOutcome> + Send + 'static>> {
            let call = self.calls.fetch_add(1, Ordering::SeqCst) + 1;
            let second_started = Arc::clone(&self.second_started);
            Box::pin(async move {
                if call == 1 {
                    NativeProbeOutcome::evidence(CatalogEvidence::Ready(vec![GoLaunchModel {
                        model: "opencode-go/fixture".into(),
                        efforts: vec!["default".into()],
                        default_effort: "default".into(),
                    }]))
                } else {
                    second_started.notify_one();
                    wait_cancel(&mut cancel).await;
                    NativeProbeOutcome::evidence(CatalogEvidence::Uncertain)
                }
            })
        }
    }

    #[tokio::test]
    async fn ready_is_published_then_metadata_change_invalidates_before_new_probe() {
        let base = tempfile::tempdir().unwrap();
        private_dir(base.path());
        let data = base.path().join("data");
        private_dir(&data);
        let root = base.path().join("root");
        private_dir(&root);
        let login = root.join("fixture-login");
        fs::write(&login, "synthetic").unwrap();
        let config = config_for(&data, &root);
        let profiles = reconcile_profiles(&config);
        assert_eq!(profiles.len(), 1);
        let prober = Arc::new(FirstReadyThenBlocked {
            calls: AtomicUsize::new(0),
            second_started: Arc::new(Notify::new()),
        });
        let catalogs = Arc::new(Catalogs::new());
        let mut reports = catalogs.subscribe();
        reports.borrow_and_update();
        let schedule = ProfileSchedule {
            watch_interval: Duration::from_millis(10),
            refresh_interval: Duration::from_secs(60),
            retry_interval: Duration::from_secs(60),
        };
        let runtime = Arc::new(NativeCatalogRuntime::new());
        let (_guard, task) = start_native_catalog_inner(
            runtime,
            config.clone(),
            catalogs.clone(),
            prober.clone(),
            schedule,
            Arc::new(reconcile_with_guard),
        );

        let ready = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let report = reports.borrow_and_update().clone();
                if let Some(catalog) = &report.go_native_catalog
                    && let Some(entry) = catalog.entries.first()
                    && entry.catalog_state
                        == canterlot_proto::worker::v1::GoCatalogState::Ready as i32
                {
                    return catalog.clone();
                }
                reports.changed().await.unwrap();
            }
        })
        .await
        .expect("ready native report");
        assert_eq!(ready.entries[0].models.len(), 1);

        let changed = SystemTime::UNIX_EPOCH + Duration::from_secs(1_900_000_000);
        let file = fs::OpenOptions::new().write(true).open(&login).unwrap();
        file.set_modified(changed).unwrap();
        drop(file);
        tokio::time::timeout(Duration::from_secs(5), prober.second_started.notified())
            .await
            .expect("metadata change triggered second probe");
        let invalidated = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let report = reports.borrow_and_update().clone();
                if let Some(catalog) = &report.go_native_catalog
                    && let Some(entry) = catalog.entries.first()
                    && entry.catalog_state
                        == canterlot_proto::worker::v1::GoCatalogState::Stale as i32
                {
                    return catalog.clone();
                }
                reports.changed().await.unwrap();
            }
        })
        .await
        .expect("invalidated native report");
        assert!(invalidated.entries[0].models.is_empty());

        drop(_guard);
        let _ = task.await;
        assert!(reports.borrow().go_native_catalog.is_none());
    }

    type LiveCheck = Arc<dyn Fn() -> bool + Send + Sync>;

    struct PendingProber;

    impl NativeCatalogProber for PendingProber {
        fn probe(
            &self,
            _profile: NativeProfile,
            _config: WorkerConfig,
            mut cancel: watch::Receiver<bool>,
        ) -> Pin<Box<dyn Future<Output = NativeProbeOutcome> + Send + 'static>> {
            Box::pin(async move {
                wait_cancel(&mut cancel).await;
                NativeProbeOutcome::evidence(CatalogEvidence::Uncertain)
            })
        }
    }

    pub(super) fn marker_profile(id: &str) -> NativeProfile {
        NativeProfile {
            profile_name: "main".into(),
            harness: "opencode".into(),
            root: PathBuf::from("/srv/marker-profile"),
            revision: "00000000-0000-0000-0000-000000000011".into(),
            usage_source: "main".into(),
            native_profile_id: id.into(),
            root_dev: None,
            root_ino: None,
            usable: true,
        }
    }

    #[tokio::test]
    async fn held_reconcile_keeps_epoch_control_and_reconnect_usable_without_stale_publication() {
        let base = tempfile::tempdir().unwrap();
        private_dir(base.path());
        let data = base.path().join("data");
        private_dir(&data);
        let root = base.path().join("root");
        private_dir(&root);
        let config = config_for(&data, &root);
        let catalogs = Arc::new(Catalogs::new());
        let mut reports = catalogs.subscribe();
        reports.borrow_and_update();

        // Прежняя готовая запись должна исчезнуть сразу при новой эпохе.
        let old_ready = canterlot_proto::worker::v1::GoNativeCatalog {
            schema_version: canterlot_proto::go_native_catalog::SCHEMA_VERSION,
            entries: vec![canterlot_proto::worker::v1::GoNativeCatalogEntry {
                profile_name: "main".into(),
                harness: "opencode".into(),
                native_profile_id: "00000000-0000-0000-0000-000000000050".into(),
                native_revision: "00000000-0000-0000-0000-000000000011".into(),
                usage_source: "main".into(),
                catalog_state: canterlot_proto::worker::v1::GoCatalogState::Ready as i32,
                models: vec![GoLaunchModel {
                    model: "opencode-go/old".into(),
                    efforts: vec!["default".into()],
                    default_effort: "default".into(),
                }],
            }],
        };
        let old_epoch = catalogs.begin_native_catalog(&config, old_ready);
        assert!(
            reports.borrow_and_update().go_native_catalog.is_some(),
            "old ready snapshot visible before reconnect"
        );

        let runtime = Arc::new(NativeCatalogRuntime::new());
        let (entered1_tx, entered1_rx) = oneshot::channel();
        let (release1_tx, release1_rx) = oneshot::channel();
        let (entered2_tx, entered2_rx) = oneshot::channel();
        let (release2_tx, release2_rx) = oneshot::channel();
        let entered1_tx = Mutex::new(Some(entered1_tx));
        let entered2_tx = Mutex::new(Some(entered2_tx));
        let release1_rx = Mutex::new(Some(release1_rx));
        let release2_rx = Mutex::new(Some(release2_rx));
        let calls = Arc::new(AtomicUsize::new(0));
        let live_checks: Arc<Mutex<Vec<LiveCheck>>> = Arc::new(Mutex::new(Vec::new()));
        let reconcile: ReconcileProfiles = {
            let calls = Arc::clone(&calls);
            let live_checks = Arc::clone(&live_checks);
            Arc::new(move |_config, live| {
                let call = calls.fetch_add(1, Ordering::SeqCst) + 1;
                live_checks.lock().unwrap().push(Arc::clone(&live));
                if call == 1 {
                    if let Some(tx) = entered1_tx.lock().unwrap().take() {
                        let _ = tx.send(());
                    }
                    if let Some(rx) = release1_rx.lock().unwrap().take() {
                        let _ = rx.blocking_recv();
                    }
                    vec![marker_profile("00000000-0000-0000-0000-000000000051")]
                } else {
                    if let Some(tx) = entered2_tx.lock().unwrap().take() {
                        let _ = tx.send(());
                    }
                    if let Some(rx) = release2_rx.lock().unwrap().take() {
                        let _ = rx.blocking_recv();
                    }
                    vec![marker_profile("00000000-0000-0000-0000-000000000052")]
                }
            })
        };
        let prober: Arc<dyn NativeCatalogProber> = Arc::new(PendingProber);
        let schedule = ProfileSchedule {
            watch_interval: Duration::from_millis(10),
            refresh_interval: Duration::from_secs(60),
            retry_interval: Duration::from_secs(60),
        };

        let (guard1, task1) = start_native_catalog_inner(
            runtime.clone(),
            config.clone(),
            catalogs.clone(),
            prober.clone(),
            schedule.clone(),
            reconcile.clone(),
        );
        let immediate = reports.borrow_and_update().clone();
        let immediate_native = immediate
            .go_native_catalog
            .clone()
            .expect("new epoch snapshot");
        assert!(
            immediate_native.entries.is_empty(),
            "old readiness must be cleared before background reconcile"
        );
        assert!(!catalogs.native_epoch_active(old_epoch));
        assert!(catalogs.native_epoch_active(old_epoch + 1));
        entered1_rx.await.expect("blocking reconcile started");
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        // Пока сверка заблокирована, обычная публикация и управляющий прогресс идут.
        catalogs.set_go_declarations(
            &config,
            Some(canterlot_proto::go_declarations::empty_declarations()),
        );
        let progressed = reports.borrow_and_update().clone();
        assert!(progressed.go_declarations.is_some());
        assert!(
            progressed
                .go_native_catalog
                .as_ref()
                .is_some_and(|catalog| catalog.entries.is_empty())
        );

        // Отключение отменяет координатор, не дожидаясь заблокированной сверки.
        drop(guard1);
        tokio::time::timeout(Duration::from_secs(2), task1)
            .await
            .expect("canceled coordinator exits while reconcile is held")
            .expect("coordinator task join");
        assert!(
            !live_checks.lock().unwrap()[0](),
            "live guard flips false on disconnect/end"
        );
        assert!(reports.borrow_and_update().go_native_catalog.is_none());

        // Новое согласованное соединение тоже не ждёт старую блокировку:
        // его эпоха и пустой снимок выданы сразу, второй blocking-проход не начат.
        let (guard2, task2) = start_native_catalog_inner(
            runtime.clone(),
            config.clone(),
            catalogs.clone(),
            prober.clone(),
            schedule.clone(),
            reconcile.clone(),
        );
        let new_epoch_report = reports.borrow_and_update().clone();
        assert_eq!(
            new_epoch_report
                .go_native_catalog
                .clone()
                .unwrap()
                .entries
                .len(),
            0
        );
        assert_eq!(
            calls.load(Ordering::SeqCst),
            1,
            "one outstanding blocking reconcile per store across reconnects"
        );

        // Отпускаем устаревшую сверку: её результат не публикуется и не
        // возвращает старую запись, а разрешение освобождается для новой эпохи.
        release1_tx.send(()).unwrap();
        entered2_rx
            .await
            .expect("second reconcile starts after stale permit release");
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        let while_second_held = reports.borrow_and_update().clone();
        let catalog = while_second_held.go_native_catalog.clone().unwrap();
        assert!(
            catalog.entries.is_empty(),
            "stale completion must not publish profiles into the new epoch"
        );
        release2_tx.send(()).unwrap();
        let published = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                let report = reports.borrow_and_update().clone();
                if let Some(catalog) = &report.go_native_catalog
                    && catalog.entries.iter().any(|entry| {
                        entry.native_profile_id == "00000000-0000-0000-0000-000000000052"
                    })
                {
                    return catalog.clone();
                }
                reports.changed().await.unwrap();
            }
        })
        .await
        .expect("live epoch publishes its own reconciliation");
        assert_eq!(published.entries.len(), 1);
        assert_ne!(
            published.entries[0].native_profile_id,
            "00000000-0000-0000-0000-000000000051"
        );

        drop(guard2);
        let _ = task2.await;
        assert!(reports.borrow().go_native_catalog.is_none());
    }

    struct ChangingWitnessProber {
        calls: AtomicUsize,
    }

    impl NativeCatalogProber for ChangingWitnessProber {
        fn probe(
            &self,
            _profile: NativeProfile,
            _config: WorkerConfig,
            _cancel: watch::Receiver<bool>,
        ) -> Pin<Box<dyn Future<Output = NativeProbeOutcome> + Send + 'static>> {
            let call = self.calls.fetch_add(1, Ordering::SeqCst);
            Box::pin(async move {
                NativeProbeOutcome {
                    evidence: CatalogEvidence::Ready(vec![GoLaunchModel {
                        model: "opencode-go/fixture".into(),
                        efforts: vec!["default".into()],
                        default_effort: "default".into(),
                    }]),
                    connection_witness: Some(if call == 0 { "a" } else { "b" }.into()),
                }
            })
        }
    }

    #[tokio::test]
    async fn changed_opencode_connection_witness_revokes_ready_without_revision_change() {
        let base = tempfile::tempdir().unwrap();
        private_dir(base.path());
        let data = base.path().join("data");
        private_dir(&data);
        let root = base.path().join("root");
        private_dir(&root);
        let config = config_for(&data, &root);
        let profiles = Arc::new(reconcile_profiles(&config));
        assert_eq!(profiles.len(), 1);
        let catalogs = Arc::new(Catalogs::new());
        let mut reports = catalogs.subscribe();
        reports.borrow_and_update();
        let prober = Arc::new(ChangingWitnessProber {
            calls: AtomicUsize::new(0),
        });
        let schedule = ProfileSchedule {
            watch_interval: Duration::from_millis(10),
            refresh_interval: Duration::from_millis(10),
            retry_interval: Duration::from_millis(10),
        };
        let profiles_for_reconcile = Arc::clone(&profiles);
        let reconcile: ReconcileProfiles =
            Arc::new(move |_config, _live| (*profiles_for_reconcile).clone());
        let (guard, task) = start_native_catalog_inner(
            Arc::new(NativeCatalogRuntime::new()),
            config.clone(),
            catalogs.clone(),
            prober,
            schedule,
            reconcile,
        );
        let ready = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                let report = reports.borrow_and_update().clone();
                if let Some(catalog) = &report.go_native_catalog
                    && let Some(entry) = catalog.entries.first()
                    && entry.catalog_state
                        == canterlot_proto::worker::v1::GoCatalogState::Ready as i32
                {
                    return catalog.clone();
                }
                reports.changed().await.unwrap();
            }
        })
        .await
        .expect("first witness publishes Ready");
        assert_eq!(ready.entries[0].models.len(), 1);
        let stale = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                let report = reports.borrow_and_update().clone();
                if let Some(catalog) = &report.go_native_catalog
                    && let Some(entry) = catalog.entries.first()
                    && entry.catalog_state
                        == canterlot_proto::worker::v1::GoCatalogState::Stale as i32
                {
                    return catalog.clone();
                }
                reports.changed().await.unwrap();
            }
        })
        .await
        .expect("changed connection witness revokes Ready");
        assert!(stale.entries[0].models.is_empty());
        drop(guard);
        let _ = task.await;
    }
}
