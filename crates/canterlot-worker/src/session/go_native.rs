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
    sync::Arc,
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
            initial_catalog, login_evidence,
        },
    },
    session::catalog::Catalogs,
};

const MAX_CONCURRENT_PROBES: usize = 2;
const UNREADY_RETRY: Duration = Duration::from_secs(15);
const CHECK_GAP_RETRY: Duration = Duration::from_secs(1);

/// Доверенный исполнитель одной пробы подготовленного профиля. Возвращает
/// только типизированное доказательство каталога, без путей и сырых ошибок.
pub trait NativeCatalogProber: Send + Sync {
    fn probe(
        &self,
        profile: NativeProfile,
        config: WorkerConfig,
        cancel: watch::Receiver<bool>,
    ) -> Pin<Box<dyn Future<Output = CatalogEvidence> + Send + 'static>>;
}

/// Штатный исполнитель: настоящие адаптеры OpenCode и Pi в изолированных
/// каталогах подготовленного профиля, без управляемого ключа и проекции.
pub struct RealNativeCatalogProber;

fn opencode_evidence(
    result: Result<Vec<GoLaunchModel>, opencode_catalog::OpenCodeCatalogError>,
) -> CatalogEvidence {
    match result {
        Ok(models) => CatalogEvidence::Ready(models),
        Err(error) => {
            tracing::debug!(
                kind = error.code(),
                harness = "opencode",
                "native Go catalog probe did not prove a catalog"
            );
            match error {
                opencode_catalog::OpenCodeCatalogError::Missing => CatalogEvidence::Missing,
                opencode_catalog::OpenCodeCatalogError::Stale => CatalogEvidence::Stale,
                opencode_catalog::OpenCodeCatalogError::Uncertain => CatalogEvidence::Uncertain,
            }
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
    ) -> Pin<Box<dyn Future<Output = CatalogEvidence> + Send + 'static>> {
        Box::pin(async move {
            if !profile.usable {
                return CatalogEvidence::Uncertain;
            }
            let Some(_lease) = acquire_profile_lease(&config.data_dir, &profile.native_profile_id)
            else {
                return CatalogEvidence::Uncertain;
            };
            let Ok(work) = PrivateProbeWork::create(&config.data_dir, &profile.native_profile_id)
            else {
                return CatalogEvidence::Uncertain;
            };
            match profile.harness.as_str() {
                "opencode" => match &config.opencode {
                    Some(cfg) => opencode_evidence(
                        opencode_catalog::probe_prepared_models(
                            cfg,
                            &profile.root,
                            &work.path,
                            cancel,
                        )
                        .await,
                    ),
                    None => CatalogEvidence::Missing,
                },
                "pi" => match &config.pi {
                    Some(cfg) => pi_evidence(
                        pi_catalog::probe_prepared_models(cfg, &profile.root, &work.path, cancel)
                            .await,
                    ),
                    None => CatalogEvidence::Missing,
                },
                _ => CatalogEvidence::Unsupported,
            }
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

async fn run_profile(
    profile: NativeProfile,
    config: WorkerConfig,
    prober: Arc<dyn NativeCatalogProber>,
    semaphore: Arc<Semaphore>,
    updates: mpsc::UnboundedSender<ProfileUpdate>,
    mut cancel: watch::Receiver<bool>,
    schedule: ProfileSchedule,
) {
    let profile_name = profile.profile_name.clone();
    let root = profile.root.clone();
    let harness = profile.harness.clone();
    let mut next_probe = Instant::now();
    loop {
        if *cancel.borrow() {
            return;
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
        let before = login_evidence(&harness, &root);
        let evidence = prober
            .probe(profile.clone(), config.clone(), cancel.clone())
            .await;
        drop(permit);
        if *cancel.borrow() {
            return;
        }
        let after = login_evidence(&harness, &root);
        let changed_during_probe = before != after;
        let evidence = if changed_during_probe {
            CatalogEvidence::Stale
        } else {
            evidence
        };
        let ready = matches!(evidence, CatalogEvidence::Ready(_));
        let _ = updates.send(ProfileUpdate::Evidence {
            profile_name: profile_name.clone(),
            evidence,
        });
        let delay = if changed_during_probe {
            CHECK_GAP_RETRY
        } else if ready {
            schedule.refresh_interval
        } else {
            schedule.retry_interval
        };
        next_probe = Instant::now() + delay;
        let fingerprint = after;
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

/// Запустить нативный каталог для текущего согласованного соединения.
/// Сверка личностей и начальный снимок делаются в блокирующей задаче, чтобы
/// не задерживать управляющий цикл файловыми операциями.
pub(super) async fn start_native_catalog(
    config: WorkerConfig,
    catalogs: Arc<Catalogs>,
    prober: Arc<dyn NativeCatalogProber>,
) -> Option<(NativeCatalogGuard, tokio::task::JoinHandle<()>)> {
    let schedule = ProfileSchedule::from_config(&config);
    start_native_catalog_with_schedule(config, catalogs, prober, schedule).await
}

async fn start_native_catalog_with_schedule(
    config: WorkerConfig,
    catalogs: Arc<Catalogs>,
    prober: Arc<dyn NativeCatalogProber>,
    schedule: ProfileSchedule,
) -> Option<(NativeCatalogGuard, tokio::task::JoinHandle<()>)> {
    let reconcile_config = config.clone();
    let profiles =
        tokio::task::spawn_blocking(move || go_native::reconcile_profiles(&reconcile_config))
            .await
            .ok()?;
    let initial = initial_catalog(&profiles)?;
    let epoch = catalogs.begin_native_catalog(&config, initial);
    let (cancel, cancel_rx) = watch::channel(false);
    let guard = NativeCatalogGuard {
        epoch,
        cancel: cancel.clone(),
        config: config.clone(),
        catalogs: Arc::clone(&catalogs),
    };
    let task = tokio::spawn(run_coordinator(
        profiles, config, catalogs, epoch, prober, cancel_rx, schedule,
    ));
    Some((guard, task))
}

/// Сторож соединения: при любом выходе отменяет задачи, перерабатывает старые
/// пробы и снимает снимок с отчёта; эпоха не допускает позднюю публикацию.
pub(super) struct NativeCatalogGuard {
    epoch: u64,
    cancel: watch::Sender<bool>,
    config: WorkerConfig,
    catalogs: Arc<Catalogs>,
}

impl Drop for NativeCatalogGuard {
    fn drop(&mut self) {
        let _ = self.cancel.send(true);
        self.catalogs.end_native_catalog(&self.config, self.epoch);
    }
}

async fn run_coordinator(
    profiles: Vec<NativeProfile>,
    config: WorkerConfig,
    catalogs: Arc<Catalogs>,
    epoch: u64,
    prober: Arc<dyn NativeCatalogProber>,
    cancel: watch::Receiver<bool>,
    schedule: ProfileSchedule,
) {
    let (updates, mut updates_rx) = mpsc::unbounded_channel();
    let semaphore = Arc::new(Semaphore::new(MAX_CONCURRENT_PROBES));
    let mut tasks = JoinSet::new();
    for profile in profiles {
        if !profile.usable {
            continue;
        }
        tasks.spawn(run_profile(
            profile,
            config.clone(),
            Arc::clone(&prober),
            Arc::clone(&semaphore),
            updates.clone(),
            cancel.clone(),
            ProfileSchedule {
                watch_interval: schedule.watch_interval,
                refresh_interval: schedule.refresh_interval,
                retry_interval: schedule.retry_interval,
            },
        ));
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
                        catalogs.update_native_catalog_entry(&config, epoch, &profile_name, &evidence);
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
mod tests {
    use super::*;
    use crate::machine::go_native::reconcile_profiles;
    use std::{
        os::unix::fs::PermissionsExt as _,
        sync::atomic::{AtomicUsize, Ordering},
        time::SystemTime,
    };
    use tokio::sync::Notify;

    fn private_dir(path: &Path) {
        fs::create_dir_all(path).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
    }

    fn config_for(data_dir: &Path, root: &Path) -> WorkerConfig {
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
        ) -> Pin<Box<dyn Future<Output = CatalogEvidence> + Send + 'static>> {
            let call = self.calls.fetch_add(1, Ordering::SeqCst) + 1;
            let second_started = Arc::clone(&self.second_started);
            Box::pin(async move {
                if call == 1 {
                    CatalogEvidence::Ready(vec![GoLaunchModel {
                        model: "opencode-go/fixture".into(),
                        efforts: vec!["default".into()],
                        default_effort: "default".into(),
                    }])
                } else {
                    second_started.notify_one();
                    wait_cancel(&mut cancel).await;
                    CatalogEvidence::Uncertain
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
        let (_guard, task) = start_native_catalog_with_schedule(
            config.clone(),
            catalogs.clone(),
            prober.clone(),
            schedule,
        )
        .await
        .expect("native catalog start");

        let deadline = Instant::now() + Duration::from_secs(5);
        let ready = tokio::time::timeout_at(deadline, async {
            loop {
                let report = reports.borrow_and_update().clone();
                if let Some(catalog) = &report.go_native_catalog {
                    if catalog.entries[0].catalog_state
                        == canterlot_proto::worker::v1::GoCatalogState::Ready as i32
                    {
                        return catalog.clone();
                    }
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
        let invalidated = tokio::time::timeout_at(deadline, async {
            loop {
                let report = reports.borrow_and_update().clone();
                if let Some(catalog) = &report.go_native_catalog {
                    if catalog.entries[0].catalog_state
                        == canterlot_proto::worker::v1::GoCatalogState::Stale as i32
                    {
                        return catalog.clone();
                    }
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
}
