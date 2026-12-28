//! Нативный каталог подготовленных профилей на управляющем соединении.
//!
//! Работа привязана к живому согласованному соединению и текущей конфигурации:
//! до согласования обеих возможностей пробы не запускаются, при разрыве или
//! отказе возможности задачи отменяются, а эпоха не даёт позднему ответу
//! прошлого соединения попасть в новый снимок. Наблюдение каждого корня идёт
//! независимо в своём ограниченном слоте; локальное хранилище личностей
//! сериализует только слияние записей.

use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    future::Future,
    io,
    mem::MaybeUninit,
    os::fd::OwnedFd,
    os::unix::fs::{DirBuilderExt as _, MetadataExt as _},
    path::{Path, PathBuf},
    pin::Pin,
    sync::Arc,
    time::Duration,
};

use canterlot_proto::{
    go_native_catalog::{MAX_ENTRIES, SCHEMA_VERSION, empty_native_catalog},
    worker::v1::{GoLaunchModel, GoNativeCatalog, GoNativeCatalogEntry},
};
use rustix::fs::inotify::{self, CreateFlags, ReadFlags, WatchFlags};
use tokio::{
    io::unix::AsyncFd,
    sync::{Semaphore, mpsc, oneshot, watch},
    task::JoinSet,
    time::{Instant, sleep_until, timeout},
};

use crate::{
    adapter::{opencode::go_catalog as opencode_catalog, pi::go_catalog as pi_catalog},
    config::WorkerConfig,
    machine::{
        go_discovery::CatalogEvidence,
        go_native::{
            self, Layout, METADATA_WATCH_INTERVAL, NativeProfile, PI_PROBE_DIR, RootPolicy,
            WORK_DIR, acquire_catalog_lease, initial_catalog, set_entry_evidence,
        },
    },
    session::catalog::Catalogs,
};

const UNREADY_RETRY: Duration = Duration::from_secs(15);
const CHECK_GAP_RETRY: Duration = Duration::from_secs(1);
const OBSERVATION_TIMEOUT: Duration = Duration::from_secs(60);
const MAX_WATCH_EVENTS: usize = 256;
const WATCH_BATCH: usize = 4096;

/// Итог одной пробы: типизированное доказательство каталога и внутренняя
/// примета подключений OpenCode (на провод не передаётся).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NativeProbeOutcome {
    pub evidence: CatalogEvidence,
    pub connection_witness: Option<String>,
    pub database: Option<go_native::PrimaryDatabaseIdentity>,
}

impl NativeProbeOutcome {
    fn evidence(evidence: CatalogEvidence) -> Self {
        Self {
            evidence,
            connection_witness: None,
            database: None,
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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ProfileDecision {
    Pending,
    Proceed,
    Stop,
}

/// Вид блокирующей операции над корнем; используется узким тестовым барьером.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum RootObservationKind {
    Validate,
    Idle,
    #[cfg(test)]
    Post,
}

#[cfg(test)]
pub(super) type RootObservationHook = Arc<dyn Fn(&str, &Path, RootObservationKind) + Send + Sync>;

pub(super) struct NativeCatalogRuntime {
    root_slots: std::sync::Mutex<BTreeMap<PathBuf, Arc<Semaphore>>>,
    store_lock: Arc<tokio::sync::Mutex<()>>,
    #[cfg(test)]
    pub(super) prober_override: Option<Arc<dyn NativeCatalogProber>>,
    #[cfg(test)]
    pub(super) root_observation_hook: Option<RootObservationHook>,
    #[cfg(test)]
    pub(super) identity_stage_hook: Option<go_native::IdentityStageHook>,
    #[cfg(test)]
    pub(super) witness_commit_hook: Option<Arc<dyn Fn() + Send + Sync>>,
    #[cfg(test)]
    pub(super) operation_timeout: Option<Duration>,
    accepted_witnesses: std::sync::Mutex<BTreeMap<(String, String), String>>,
}

impl NativeCatalogRuntime {
    pub(super) fn new() -> Self {
        Self {
            root_slots: std::sync::Mutex::new(BTreeMap::new()),
            store_lock: Arc::new(tokio::sync::Mutex::new(())),
            #[cfg(test)]
            prober_override: None,
            #[cfg(test)]
            root_observation_hook: None,
            #[cfg(test)]
            identity_stage_hook: None,
            #[cfg(test)]
            witness_commit_hook: None,
            #[cfg(test)]
            operation_timeout: None,
            accepted_witnesses: std::sync::Mutex::new(BTreeMap::new()),
        }
    }

    fn root_slot(&self, root: &Path) -> Arc<Semaphore> {
        self.root_slots
            .lock()
            .expect("root slot map lock")
            .entry(root.to_path_buf())
            .or_insert_with(|| Arc::new(Semaphore::new(1)))
            .clone()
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
            database: Some(prepared.database),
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
            let mut cancel_after = cancel.clone();
            let pre_profile = profile.clone();
            let pre_config = config.clone();
            let prepared = tokio::task::spawn_blocking(move || {
                if !go_native::profile_root_valid(&pre_profile) {
                    return Err(NativeProbeOutcome::evidence(CatalogEvidence::Stale));
                }
                let Some(lease) = acquire_catalog_lease(&pre_config.data_dir, &pre_profile) else {
                    return Err(NativeProbeOutcome::evidence(CatalogEvidence::Uncertain));
                };
                let work = match PrivateProbeWork::create(
                    &pre_config.data_dir,
                    &pre_profile.native_profile_id,
                ) {
                    Ok(work) => work,
                    Err(_) => return Err(NativeProbeOutcome::evidence(CatalogEvidence::Uncertain)),
                };
                Ok((lease, work))
            })
            .await
            .unwrap_or_else(|_| Err(NativeProbeOutcome::evidence(CatalogEvidence::Uncertain)));
            let (lease, work) = match prepared {
                Ok(prepared) => prepared,
                Err(outcome) => return outcome,
            };
            if cancel_requested(&mut cancel_after) {
                let _ = tokio::task::spawn_blocking(move || drop((lease, work))).await;
                return NativeProbeOutcome::evidence(CatalogEvidence::Uncertain);
            }
            let outcome = match profile.harness.as_str() {
                "opencode" => match &config.opencode {
                    Some(cfg) => opencode_outcome(
                        opencode_catalog::probe_prepared_models(cfg, &profile, &work.path, cancel)
                            .await,
                    ),
                    None => NativeProbeOutcome::evidence(CatalogEvidence::Missing),
                },
                "pi" => match &config.pi {
                    Some(cfg) => NativeProbeOutcome::evidence(pi_evidence(
                        pi_catalog::probe_prepared_models(
                            cfg,
                            &profile.root,
                            &work.path,
                            cancel,
                            profile.layout == Layout::PiAgent,
                        )
                        .await,
                    )),
                    None => NativeProbeOutcome::evidence(CatalogEvidence::Missing),
                },
                _ => NativeProbeOutcome::evidence(CatalogEvidence::Unsupported),
            };
            if cancel_requested(&mut cancel_after) {
                let _ = tokio::task::spawn_blocking(move || drop((lease, work))).await;
                return NativeProbeOutcome::evidence(CatalogEvidence::Uncertain);
            }
            let check_profile = profile.clone();
            let ready = matches!(&outcome.evidence, CatalogEvidence::Ready(_));
            let worker_layout = profile.layout.worker();
            let root_valid = tokio::task::spawn_blocking(move || {
                let _lease = lease;
                let _work = work;
                go_native::profile_root_valid(&check_profile)
            })
            .await
            .unwrap_or(false);
            if cancel_requested(&mut cancel_after) {
                return NativeProbeOutcome::evidence(CatalogEvidence::Uncertain);
            }
            if (ready || worker_layout) && !root_valid {
                return NativeProbeOutcome::evidence(CatalogEvidence::Stale);
            }
            outcome
        })
    }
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

struct ConnectionAlive {
    retired: std::sync::Mutex<bool>,
}

impl ConnectionAlive {
    fn new() -> Self {
        Self {
            retired: std::sync::Mutex::new(false),
        }
    }

    fn live(&self) -> bool {
        !*self.retired.lock().expect("connection fence")
    }

    fn stop(&self) {
        *self.retired.lock().expect("connection fence") = true;
    }

    fn with_live<R>(
        &self,
        epoch_live: impl FnOnce() -> bool,
        work: impl FnOnce() -> R,
    ) -> Option<R> {
        let retired = self.retired.lock().expect("connection fence");
        if *retired || !epoch_live() {
            None
        } else {
            Some(work())
        }
    }

    /// Проверка отставки и необратимый rename идут под одним замком: отставка
    /// до fence доказуемо отменяет замену, а уже допущенный rename в том же
    /// локальном каталоге предполагается коротким — его завершения могут
    /// дождаться отставка и переподключение, глобальный замок не вводится.
    fn commit_staged(
        &self,
        epoch_live: impl FnOnce() -> bool,
        staged: &Path,
        target: &Path,
    ) -> io::Result<bool> {
        let retired = self.retired.lock().expect("connection fence");
        if *retired || !epoch_live() {
            return Ok(false);
        }
        fs::rename(staged, target)?;
        Ok(true)
    }
}

struct EpochCommitFence<'a> {
    alive: &'a ConnectionAlive,
    catalogs: &'a Catalogs,
    epoch: u64,
}

impl go_native::IdentityCommitFence for EpochCommitFence<'_> {
    fn commit_staged(&self, staged: &Path, target: &Path) -> io::Result<bool> {
        self.alive.commit_staged(
            || self.catalogs.native_epoch_active(self.epoch),
            staged,
            target,
        )
    }
}

fn cancel_requested(cancel: &mut watch::Receiver<bool>) -> bool {
    if *cancel.borrow_and_update() {
        return true;
    }
    cancel.has_changed().is_err()
}

struct ProfileSpec {
    layout: Layout,
    name: String,
    harness: String,
    root: PathBuf,
    revision: String,
    usage_source: String,
}

struct Shared {
    runtime: Arc<NativeCatalogRuntime>,
    config: WorkerConfig,
    catalogs: Arc<Catalogs>,
    prober: Arc<dyn NativeCatalogProber>,
    schedule: ProfileSchedule,
    epoch: u64,
    alive: Arc<ConnectionAlive>,
}

impl Shared {
    fn live(&self) -> bool {
        self.alive.live() && self.catalogs.native_epoch_active(self.epoch)
    }

    fn with_live<R>(&self, work: impl FnOnce() -> R) -> Option<R> {
        self.alive
            .with_live(|| self.catalogs.native_epoch_active(self.epoch), work)
    }

    fn observation_timeout(&self) -> Duration {
        #[cfg(test)]
        if let Some(limit) = self.runtime.operation_timeout {
            return limit;
        }
        OBSERVATION_TIMEOUT
    }

    fn live_check(&self) -> Arc<dyn Fn() -> bool + Send + Sync> {
        let alive = self.alive.clone();
        let catalogs = self.catalogs.clone();
        let epoch = self.epoch;
        Arc::new(move || alive.live() && catalogs.native_epoch_active(epoch))
    }
}

enum RootBlocking<T> {
    Done(T),
    Timeout,
    Canceled,
    Failed,
}

async fn wait_stop(mut decision: watch::Receiver<ProfileDecision>) {
    loop {
        if *decision.borrow_and_update() == ProfileDecision::Stop {
            return;
        }
        if decision.changed().await.is_err() {
            return;
        }
    }
}

async fn wait_proceed(decision: &mut watch::Receiver<ProfileDecision>) -> bool {
    loop {
        match *decision.borrow_and_update() {
            ProfileDecision::Proceed => return true,
            ProfileDecision::Stop => return false,
            ProfileDecision::Pending => {}
        }
        if decision.changed().await.is_err() {
            return false;
        }
    }
}

async fn acquire_root_slot(
    runtime: &NativeCatalogRuntime,
    root: &Path,
    stop: Option<watch::Receiver<ProfileDecision>>,
) -> Option<tokio::sync::OwnedSemaphorePermit> {
    let semaphore = runtime.root_slot(root);
    match stop {
        Some(stop) => {
            tokio::select! {
                _ = wait_stop(stop) => None,
                permit = semaphore.acquire_owned() => permit.ok(),
            }
        }
        None => semaphore.acquire_owned().await.ok(),
    }
}

async fn run_root_blocking<T: Send + 'static>(
    shared: &Shared,
    profile_name: &str,
    root: &Path,
    kind: RootObservationKind,
    stop: Option<watch::Receiver<ProfileDecision>>,
    work: impl FnOnce() -> T + Send + 'static,
) -> RootBlocking<T> {
    let Some(permit) = acquire_root_slot(&shared.runtime, root, stop.clone()).await else {
        return RootBlocking::Canceled;
    };
    let hook = {
        #[cfg(test)]
        {
            shared.runtime.root_observation_hook.clone()
        }
        #[cfg(not(test))]
        {
            None::<()>
        }
    };
    let name = profile_name.to_owned();
    let path = root.to_path_buf();
    let join = tokio::task::spawn_blocking(move || {
        let _permit = permit;
        #[cfg(test)]
        if let Some(hook) = hook {
            hook(&name, &path, kind);
        }
        #[cfg(not(test))]
        let _ = (&name, &path, kind, hook);
        work()
    });
    let limited = timeout(shared.observation_timeout(), async {
        match stop {
            Some(stop) => {
                tokio::select! {
                    _ = wait_stop(stop) => None,
                    result = join => Some(result),
                }
            }
            None => Some(join.await),
        }
    })
    .await;
    match limited {
        Ok(Some(Ok(value))) => RootBlocking::Done(value),
        Ok(Some(Err(_))) => RootBlocking::Failed,
        Ok(None) => RootBlocking::Canceled,
        Err(_) => RootBlocking::Timeout,
    }
}

fn register_watch(fd: OwnedFd) -> io::Result<AsyncFd<OwnedFd>> {
    #[allow(deprecated)]
    AsyncFd::with_interest(fd, tokio::io::Interest::READABLE)
}

fn arm_root_watch(root: &Path) -> Option<OwnedFd> {
    let fd = inotify::init(CreateFlags::NONBLOCK | CreateFlags::CLOEXEC).ok()?;
    let flags = WatchFlags::ATTRIB
        | WatchFlags::CLOSE_WRITE
        | WatchFlags::CREATE
        | WatchFlags::DELETE
        | WatchFlags::DELETE_SELF
        | WatchFlags::MOVE_SELF
        | WatchFlags::MOVED_FROM
        | WatchFlags::MOVED_TO
        | WatchFlags::MODIFY
        | WatchFlags::DONT_FOLLOW;
    inotify::add_watch(&fd, root, flags).ok()?;
    Some(fd)
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct WatchDrain {
    changed: bool,
    lost: bool,
    overflow: bool,
    saw_any: bool,
}

impl WatchDrain {
    fn relevant(self) -> bool {
        self.changed || self.lost || self.overflow
    }

    fn merge(&mut self, other: Self) {
        self.changed |= other.changed;
        self.lost |= other.lost;
        self.overflow |= other.overflow;
        self.saw_any |= other.saw_any;
    }
}

fn read_watch_batch(fd: &OwnedFd) -> io::Result<Option<WatchDrain>> {
    let mut buffer = [MaybeUninit::<u8>::uninit(); WATCH_BATCH];
    let mut reader = inotify::Reader::new(fd, &mut buffer);
    let mut drain = WatchDrain::default();
    let mut count = 0usize;
    loop {
        match reader.next() {
            Ok(event) => {
                drain.saw_any = true;
                let flags = event.events();
                if flags.contains(ReadFlags::QUEUE_OVERFLOW) {
                    drain.overflow = true;
                    return Ok(Some(drain));
                }
                if flags.intersects(ReadFlags::IGNORED | ReadFlags::UNMOUNT) {
                    drain.lost = true;
                }
                let scratch = event
                    .file_name()
                    .is_some_and(|name| name.to_bytes() == PI_PROBE_DIR.as_bytes());
                if !scratch {
                    drain.changed = true;
                }
                count += 1;
                if count >= MAX_WATCH_EVENTS {
                    drain.changed = true;
                    return Ok(Some(drain));
                }
            }
            Err(rustix::io::Errno::WOULDBLOCK) => {
                if drain.saw_any {
                    return Ok(Some(drain));
                }
                return Ok(None);
            }
            Err(_) => {
                drain.lost = true;
                return Ok(Some(drain));
            }
        }
    }
}

async fn wait_watch_event(fd: &AsyncFd<OwnedFd>) -> WatchDrain {
    loop {
        let mut guard = match fd.readable().await {
            Ok(guard) => guard,
            Err(_) => {
                return WatchDrain {
                    lost: true,
                    ..WatchDrain::default()
                };
            }
        };
        let result = match read_watch_batch(guard.get_inner()) {
            Ok(Some(drain)) => drain,
            Ok(None) => {
                guard.clear_ready();
                continue;
            }
            Err(_) => {
                return WatchDrain {
                    lost: true,
                    ..WatchDrain::default()
                };
            }
        };
        if result.relevant() {
            return result;
        }
        // События собственного временного каталога Pi не отзывают готовность.
        if result.saw_any {
            continue;
        }
    }
}

async fn drain_watch(fd: &AsyncFd<OwnedFd>) -> WatchDrain {
    let mut total = WatchDrain::default();
    for _ in 0..8 {
        match fd.try_io(
            tokio::io::Interest::READABLE,
            |inner| match read_watch_batch(inner) {
                Ok(Some(drain)) => Ok(Some(drain)),
                Ok(None) => Err(io::Error::from(io::ErrorKind::WouldBlock)),
                Err(error) => Err(error),
            },
        ) {
            Ok(Some(drain)) => {
                total.merge(drain);
                if total.relevant() {
                    break;
                }
            }
            Ok(None) => break,
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => break,
            Err(_) => {
                total.lost = true;
                break;
            }
        }
    }
    total
}

fn new_row(
    profile: &NativeProfile,
    evidence: Option<&CatalogEvidence>,
) -> Option<GoNativeCatalogEntry> {
    let mut catalog = initial_catalog(std::slice::from_ref(profile))?;
    if let Some(evidence) = evidence {
        set_entry_evidence(&mut catalog, &profile.profile_name, evidence);
    }
    catalog.entries.pop()
}

fn update_row(
    rows: &mut BTreeMap<String, GoNativeCatalogEntry>,
    profile_name: &str,
    evidence: &CatalogEvidence,
) -> bool {
    let Some(row) = rows.get(profile_name).cloned() else {
        return false;
    };
    let mut one = GoNativeCatalog {
        pending_profiles: Vec::new(),
        schema_version: SCHEMA_VERSION,
        entries: vec![row],
    };
    let changed = set_entry_evidence(&mut one, profile_name, evidence);
    if let Some(updated) = one.entries.pop() {
        rows.insert(profile_name.to_owned(), updated);
    }
    changed
}

fn catalog_with_pending(
    configured: &BTreeSet<String>,
    rows: &BTreeMap<String, GoNativeCatalogEntry>,
) -> GoNativeCatalog {
    let pending_profiles = configured
        .iter()
        .filter(|name| !rows.contains_key(name.as_str()))
        .cloned()
        .collect();
    GoNativeCatalog {
        schema_version: SCHEMA_VERSION,
        entries: rows.values().cloned().collect(),
        pending_profiles,
    }
}

fn publish_rows(
    shared: &Shared,
    configured: &BTreeSet<String>,
    rows: &BTreeMap<String, GoNativeCatalogEntry>,
) {
    let snapshot = catalog_with_pending(configured, rows);
    shared
        .catalogs
        .publish_native_catalog(&shared.config, shared.epoch, snapshot);
}

enum CoordinatorEvent {
    Resolved {
        profile: Box<NativeProfile>,
        policy_valid: bool,
        binding: Option<(u64, u64)>,
    },
    StoreFailed,
    Evidence {
        profile_name: String,
        attempt: u64,
        evidence: CatalogEvidence,
        witness: Option<String>,
        stable: bool,
    },
    Invalidate {
        profile_name: String,
        attempt: u64,
    },
}

enum ProbePrep {
    Invalid,
    Ready {
        watch: OwnedFd,
        before_stable: go_native::LoginEvidence,
    },
}

struct ProbeCycle {
    evidence: CatalogEvidence,
    witness: Option<String>,
    stable: bool,
    retry_soon: bool,
    watch: Option<AsyncFd<OwnedFd>>,
    idle_baseline: Option<go_native::LoginEvidence>,
}

struct IdleCheck {
    evidence: Option<go_native::LoginEvidence>,
}

async fn probe_cycle(
    shared: &Shared,
    profile: NativeProfile,
    anchor: PathBuf,
    prober: Arc<dyn NativeCatalogProber>,
    config: WorkerConfig,
    cancel: watch::Receiver<bool>,
    permit: tokio::sync::OwnedSemaphorePermit,
) -> Option<ProbeCycle> {
    let _permit = permit;
    let mut cancel_after = cancel.clone();
    let pre_runtime = shared.runtime.clone();
    let pre_name = profile.profile_name.clone();
    let pre_root = profile.root.clone();
    let pre_harness = profile.harness.clone();
    let pre_anchor = anchor.clone();
    let pre = profile.clone();
    let prep = tokio::task::spawn_blocking(move || {
        #[cfg(test)]
        if let Some(hook) = pre_runtime.root_observation_hook.clone() {
            hook(&pre_name, &pre_root, RootObservationKind::Validate);
        }
        #[cfg(not(test))]
        let _ = (&pre_runtime, &pre_name);
        if !pre.checked(&pre_anchor) {
            return ProbePrep::Invalid;
        }
        let watch_root = if pre.layout == Layout::PiAgent {
            pre_root.join(".pi/agent")
        } else {
            pre_root.clone()
        };
        let Some(fd) = arm_root_watch(&watch_root) else {
            return ProbePrep::Invalid;
        };
        let (before_stable, _) = pre.layout.evidence(&pre_harness, &pre_root, None);
        ProbePrep::Ready {
            watch: fd,
            before_stable,
        }
    })
    .await
    .ok()?;
    let (fd, before_stable) = match prep {
        ProbePrep::Invalid => return None,
        ProbePrep::Ready {
            watch,
            before_stable,
        } => (watch, before_stable),
    };
    let watch = register_watch(fd).ok()?;
    if cancel_requested(&mut cancel_after) {
        return None;
    }
    let outcome = prober.probe(profile.clone(), config, cancel).await;
    if cancel_requested(&mut cancel_after) {
        return None;
    }
    let drain = drain_watch(&watch).await;
    if cancel_requested(&mut cancel_after) {
        return None;
    }
    #[cfg(test)]
    let post_runtime = shared.runtime.clone();
    #[cfg(test)]
    let post_name = profile.profile_name.clone();
    let post_root = profile.root.clone();
    let post_harness = profile.harness.clone();
    let post_anchor = anchor.clone();
    let database = if profile.harness == "opencode" {
        Some(
            outcome
                .database
                .unwrap_or(go_native::PrimaryDatabaseIdentity::Absent),
        )
    } else {
        None
    };
    let post_profile = profile.clone();
    let post = tokio::task::spawn_blocking(move || {
        #[cfg(test)]
        if let Some(hook) = post_runtime.root_observation_hook.clone() {
            hook(&post_name, &post_root, RootObservationKind::Post);
        }
        if !post_profile.checked(&post_anchor) {
            return None;
        }
        // Если запуск блокировался до пробы, отсутствие результата не
        // означает исчезновение базы. Иначе фоновая сверка отзовёт пару.
        let database = if post_profile.layout.worker() && outcome.database.is_none() {
            post_profile
                .layout
                .database(&post_harness, &post_root)
                .ok()?
        } else {
            database
        };
        Some(
            post_profile
                .layout
                .evidence(&post_harness, &post_root, database),
        )
    })
    .await
    .ok()
    .flatten();
    let (after_stable, after_idle) = post?;
    if cancel_requested(&mut cancel_after) {
        return None;
    }
    let late_drain = drain_watch(&watch).await;
    let event_changed = drain.relevant() || late_drain.relevant();
    let stable = !event_changed && before_stable == after_stable;
    let retry_soon = event_changed || before_stable != after_stable;
    if cancel_requested(&mut cancel_after) {
        return None;
    }
    Some(ProbeCycle {
        evidence: outcome.evidence,
        witness: outcome.connection_witness,
        stable,
        retry_soon,
        watch: Some(watch),
        idle_baseline: Some(after_idle),
    })
}

async fn accept_worker_connection(shared: &Shared, profile: &NativeProfile, witness: &str) -> bool {
    let lock = shared.runtime.store_lock.clone().lock_owned().await;
    let profile = profile.clone();
    let data = shared.config.data_dir.clone();
    let alive = shared.alive.clone();
    let catalogs = shared.catalogs.clone();
    let epoch = shared.epoch;
    let observed = witness.to_owned();
    tokio::task::spawn_blocking(move || {
        let _lock = lock;
        let fence = EpochCommitFence {
            alive: &alive,
            catalogs: &catalogs,
            epoch,
        };
        go_native::worker_connection_matches(&data, &profile, &observed, Some(&fence))
    })
    .await
    .unwrap_or(false)
}

async fn run_probe_loop(
    shared: Arc<Shared>,
    profile: NativeProfile,
    anchor: PathBuf,
    mut decision: watch::Receiver<ProfileDecision>,
    events: mpsc::Sender<CoordinatorEvent>,
) {
    let mut attempt = 0u64;
    let mut watch: Option<AsyncFd<OwnedFd>> = None;
    let mut baseline: Option<go_native::LoginEvidence> = None;
    let mut next_probe = Instant::now();
    let mut idle_at = Instant::now();
    loop {
        if *decision.borrow_and_update() == ProfileDecision::Stop {
            return;
        }
        let now = Instant::now();
        if next_probe <= now {
            attempt += 1;
            let Some(permit) =
                acquire_root_slot(&shared.runtime, &profile.root, Some(decision.clone())).await
            else {
                return;
            };
            let (probe_cancel, probe_cancel_rx) = watch::channel(false);
            let (done_tx, mut done_rx) = oneshot::channel();
            let task_shared = shared.clone();
            let task_profile = profile.clone();
            let task_anchor = anchor.clone();
            let task_prober = shared.prober.clone();
            let task_config = shared.config.clone();
            let task = tokio::spawn(async move {
                let result = probe_cycle(
                    &task_shared,
                    task_profile,
                    task_anchor,
                    task_prober,
                    task_config,
                    probe_cancel_rx,
                    permit,
                )
                .await;
                let _ = done_tx.send(result);
            });
            enum WaitForProbe {
                Done(Result<Option<ProbeCycle>, tokio::sync::oneshot::error::RecvError>),
                Stop,
            }
            let waited = timeout(shared.observation_timeout(), async {
                tokio::select! {
                    result = &mut done_rx => WaitForProbe::Done(result),
                    _ = wait_stop(decision.clone()) => WaitForProbe::Stop,
                }
            })
            .await;
            let cycle = match waited {
                Ok(WaitForProbe::Done(Ok(Some(cycle)))) => {
                    let _ = task.await;
                    cycle
                }
                Ok(WaitForProbe::Stop) => {
                    let _ = probe_cancel.send(true);
                    drop(task);
                    return;
                }
                Ok(WaitForProbe::Done(Ok(None) | Err(_))) => {
                    let _ = task.await;
                    let _ = events
                        .send(CoordinatorEvent::Invalidate {
                            profile_name: profile.profile_name.clone(),
                            attempt,
                        })
                        .await;
                    watch = None;
                    baseline = None;
                    next_probe = now + shared.schedule.watch_interval;
                    continue;
                }
                Err(_) => {
                    let _ = probe_cancel.send(true);
                    drop(task);
                    let _ = events
                        .send(CoordinatorEvent::Invalidate {
                            profile_name: profile.profile_name.clone(),
                            attempt,
                        })
                        .await;
                    watch = None;
                    baseline = None;
                    next_probe = Instant::now();
                    continue;
                }
            };
            let baseline_changed = baseline
                .as_ref()
                .zip(cycle.idle_baseline.as_ref())
                .is_some_and(|(previous, current)| previous != current);
            let mut stable = cycle.stable && !baseline_changed;
            if stable
                && profile.layout.worker()
                && matches!(cycle.evidence, CatalogEvidence::Ready(_))
            {
                stable = match cycle.witness.as_deref() {
                    Some(witness) => accept_worker_connection(&shared, &profile, witness).await,
                    None => false,
                };
            }
            let retry_soon = cycle.retry_soon || baseline_changed;
            let ready = matches!(&cycle.evidence, CatalogEvidence::Ready(_)) && stable;
            let witness_changed = ready
                && cycle.witness.as_ref().is_some_and(|observed| {
                    shared
                        .runtime
                        .accepted_witness(&profile)
                        .is_some_and(|accepted| accepted != *observed)
                });
            watch = cycle.watch;
            baseline = cycle.idle_baseline;
            let _ = events
                .send(CoordinatorEvent::Evidence {
                    profile_name: profile.profile_name.clone(),
                    attempt,
                    evidence: cycle.evidence,
                    witness: cycle.witness,
                    stable,
                })
                .await;
            let delay = if ready && !witness_changed {
                shared.schedule.refresh_interval
            } else if retry_soon {
                CHECK_GAP_RETRY
            } else {
                shared.schedule.retry_interval
            };
            next_probe = now + delay;
            idle_at = now + shared.schedule.watch_interval;
            continue;
        }

        // Ожидание следующей пробы: события каталога корня и проверка
        // фиксированных путей ограничены временем и отдельным слотом корня.
        if watch.is_none() || baseline.is_none() {
            tokio::select! {
                _ = sleep_until(next_probe) => {}
                _ = wait_stop(decision.clone()) => return,
            }
            continue;
        }
        let now = Instant::now();
        if now >= idle_at {
            let harness = profile.harness.clone();
            let root = profile.root.clone();
            let anchor = anchor.clone();
            let idle_profile = profile.clone();
            let check = run_root_blocking(
                &shared,
                &profile.profile_name,
                &profile.root,
                RootObservationKind::Idle,
                Some(decision.clone()),
                move || {
                    if !idle_profile.checked(&anchor) {
                        return IdleCheck { evidence: None };
                    }
                    let Ok(database) = idle_profile.layout.database(&harness, &root) else {
                        return IdleCheck { evidence: None };
                    };
                    let (_, idle) = idle_profile.layout.evidence(&harness, &root, database);
                    IdleCheck {
                        evidence: Some(idle),
                    }
                },
            )
            .await;
            match check {
                RootBlocking::Done(check) => {
                    if check.evidence.is_none() || baseline.as_ref() != check.evidence.as_ref() {
                        let _ = events
                            .send(CoordinatorEvent::Invalidate {
                                profile_name: profile.profile_name.clone(),
                                attempt,
                            })
                            .await;
                        watch = None;
                        baseline = None;
                        next_probe = Instant::now();
                    } else {
                        idle_at = Instant::now() + shared.schedule.watch_interval;
                    }
                }
                RootBlocking::Timeout => {
                    let _ = events
                        .send(CoordinatorEvent::Invalidate {
                            profile_name: profile.profile_name.clone(),
                            attempt,
                        })
                        .await;
                    watch = None;
                    baseline = None;
                    next_probe = Instant::now();
                }
                RootBlocking::Canceled => return,
                RootBlocking::Failed => {
                    let _ = events
                        .send(CoordinatorEvent::Invalidate {
                            profile_name: profile.profile_name.clone(),
                            attempt,
                        })
                        .await;
                    watch = None;
                    baseline = None;
                    next_probe = Instant::now();
                }
            }
            continue;
        }
        let deadline = idle_at.min(next_probe);
        let watch_ref = watch.as_ref().expect("watch present");
        tokio::select! {
            _ = sleep_until(deadline) => {}
            _ = wait_stop(decision.clone()) => return,
            event = wait_watch_event(watch_ref) => {
                if event.relevant() {
                    let _ = events
                        .send(CoordinatorEvent::Invalidate {
                            profile_name: profile.profile_name.clone(),
                            attempt,
                        })
                        .await;
                    watch = None;
                    baseline = None;
                    next_probe = Instant::now();
                }
            }
        }
    }
}

async fn run_profile_identity(
    spec: ProfileSpec,
    anchor: PathBuf,
    lexical_conflict: bool,
    shared: Arc<Shared>,
    mut decision: watch::Receiver<ProfileDecision>,
    events: mpsc::Sender<CoordinatorEvent>,
) {
    let policy = if lexical_conflict {
        RootPolicy {
            binding: None,
            valid: false,
        }
    } else {
        let harness = spec.harness.clone();
        let root = spec.root.clone();
        let layout = spec.layout.clone();
        let config = shared.config.clone();
        let anchor_for_check = anchor.clone();
        let result = run_root_blocking(
            &shared,
            &spec.name,
            &spec.root,
            RootObservationKind::Validate,
            None,
            move || {
                let mut policy = layout.policy(&harness, &root, &anchor_for_check, None);
                policy.valid &= layout.check_worker(&config, &root);
                if !policy.valid && layout != Layout::Home {
                    policy.binding = None;
                }
                policy
            },
        )
        .await;
        match result {
            RootBlocking::Done(policy) => policy,
            RootBlocking::Canceled | RootBlocking::Timeout | RootBlocking::Failed => return,
        }
    };
    let binding = policy.binding;
    let guard = shared.runtime.store_lock.clone().lock_owned().await;
    let data_dir = shared.config.data_dir.clone();
    let live = shared.live_check();
    let name = spec.name.clone();
    let harness = spec.harness.clone();
    let root = spec.root.clone();
    let revision = spec.revision.clone();
    let usage_source = spec.usage_source.clone();
    let alive = shared.alive.clone();
    let catalogs = shared.catalogs.clone();
    let epoch = shared.epoch;
    #[cfg(test)]
    let stage_hook = shared.runtime.identity_stage_hook.clone();
    let merged = tokio::task::spawn_blocking(move || {
        let _guard = guard;
        if !live() {
            return Ok(None);
        }
        let fence = EpochCommitFence {
            alive: &alive,
            catalogs: &catalogs,
            epoch,
        };
        let input = go_native::ProfileIdentityInput {
            layout: &spec.layout,
            data_dir: &data_dir,
            profile_name: &name,
            harness: &harness,
            root: &root,
            revision: &revision,
            usage_source: &usage_source,
            binding,
            #[cfg(test)]
            stage_hook,
        };
        go_native::merge_profile_identity(&input, &fence, &|| live())
    })
    .await
    .unwrap_or(Err(go_native::IdentityStoreError));
    let mut profile = match merged {
        Ok(Some(profile)) => profile,
        Ok(None) => return,
        Err(_) => {
            let _ = events.send(CoordinatorEvent::StoreFailed).await;
            return;
        }
    };
    profile.usable &= policy.valid && binding.is_some() && !lexical_conflict;
    let policy_valid = profile.usable;
    let _ = events
        .send(CoordinatorEvent::Resolved {
            profile: Box::new(profile.clone()),
            policy_valid,
            binding,
        })
        .await;
    if !wait_proceed(&mut decision).await {
        return;
    }
    run_probe_loop(shared, profile, anchor, decision, events).await;
}

async fn run_observer_coordinator(shared: Arc<Shared>, mut cancel: watch::Receiver<bool>) {
    let resolved = go_native::resolved_profiles(&shared.config);
    let mut specs = Vec::new();
    for (name, cfg) in &shared.config.go_profiles {
        let Some(harness) = cfg.harness() else {
            continue;
        };
        let Some((root, layout)) = resolved.get(name) else {
            continue;
        };
        specs.push(ProfileSpec {
            layout: layout.clone(),
            name: name.clone(),
            harness: harness.to_owned(),
            root: root.to_path_buf(),
            revision: cfg.revision.clone(),
            usage_source: cfg.usage_source.clone(),
        });
    }
    if specs.is_empty() {
        shared.catalogs.publish_native_catalog(
            &shared.config,
            shared.epoch,
            empty_native_catalog(),
        );
        return;
    }
    if specs.len() > MAX_ENTRIES {
        tracing::warn!(
            kind = "go_native_catalog_over_capacity",
            "native Go profile catalog exceeds bounds; withholding snapshot"
        );
        shared.catalogs.publish_native_catalog(
            &shared.config,
            shared.epoch,
            empty_native_catalog(),
        );
        return;
    }
    let lexical_conflicts = go_native::layout_conflicts(&resolved);
    let Some(anchor) = go_native::layout_anchor(&resolved) else {
        shared.catalogs.publish_native_catalog(
            &shared.config,
            shared.epoch,
            empty_native_catalog(),
        );
        return;
    };
    let configured: BTreeSet<String> = specs.iter().map(|spec| spec.name.clone()).collect();
    let (events_tx, mut events_rx) = mpsc::channel::<CoordinatorEvent>(128);
    let mut tasks = JoinSet::new();
    let mut rows: BTreeMap<String, GoNativeCatalogEntry> = BTreeMap::new();
    let mut profiles: BTreeMap<String, NativeProfile> = BTreeMap::new();
    let mut decisions: BTreeMap<String, watch::Sender<ProfileDecision>> = BTreeMap::new();
    let mut claims: BTreeMap<(u64, u64), BTreeSet<String>> = BTreeMap::new();
    let mut conflicted: BTreeSet<String> = BTreeSet::new();
    let mut attempts: BTreeMap<String, u64> = BTreeMap::new();
    for spec in specs {
        let (decision_tx, decision_rx) = watch::channel(ProfileDecision::Pending);
        decisions.insert(spec.name.clone(), decision_tx);
        let lexical_conflict = lexical_conflicts.contains(&spec.name);
        let shared_for_task = shared.clone();
        let events = events_tx.clone();
        let anchor = anchor.clone();
        tasks.spawn(async move {
            run_profile_identity(
                spec,
                anchor,
                lexical_conflict,
                shared_for_task,
                decision_rx,
                events,
            )
            .await;
        });
    }
    drop(events_tx);
    let mut events_open = true;
    loop {
        tokio::select! {
            _ = wait_cancel(&mut cancel) => break,
            event = events_rx.recv(), if events_open => {
                let Some(event) = event else { events_open = false; continue; };
                if !shared.live() {
                    continue;
                }
                match event {
                    CoordinatorEvent::Resolved { profile, policy_valid, binding } => {
                        let profile = *profile;
                        let _ = shared.with_live(|| {
                            let name = profile.profile_name.clone();
                            let mut changed = false;
                            if let Some(row) = new_row(&profile, None) {
                                rows.insert(name.clone(), row);
                                changed = true;
                            }
                            profiles.insert(name.clone(), profile.clone());
                            if policy_valid && let Some(binding) = binding {
                                let group = claims.entry(binding).or_default();
                                group.insert(name.clone());
                                if group.len() > 1 {
                                    let members: Vec<String> = group.iter().cloned().collect();
                                    for member in members {
                                        conflicted.insert(member.clone());
                                        if let Some(tx) = decisions.get(&member) {
                                            tx.send_replace(ProfileDecision::Stop);
                                        }
                                        changed |= update_row(
                                            &mut rows,
                                            &member,
                                            &CatalogEvidence::Stale,
                                        );
                                    }
                                }
                            }
                            if policy_valid && !conflicted.contains(&name) && binding.is_some() {
                                if let Some(tx) = decisions.get(&name) {
                                    tx.send_replace(ProfileDecision::Proceed);
                                }
                            } else if let Some(tx) = decisions.get(&name) {
                                tx.send_replace(ProfileDecision::Stop);
                            }
                            if changed {
                                publish_rows(&shared, &configured, &rows);
                            }
                        });
                    }
                    CoordinatorEvent::StoreFailed => {
                        tracing::warn!(
                            kind = "go_native_profiles_store_failed",
                            "cannot persist local native profile identities; withholding native catalog"
                        );
                        let _ = shared.with_live(|| {
                            shared.catalogs.publish_native_catalog(
                                &shared.config,
                                shared.epoch,
                                empty_native_catalog(),
                            );
                        });
                        shared.alive.stop();
                        break;
                    }
                    CoordinatorEvent::Evidence { profile_name, attempt, evidence, witness, stable } => {
                        #[cfg(test)]
                        if let Some(hook) = shared.runtime.witness_commit_hook.clone() {
                            hook();
                        }
                        let _ = shared.with_live(|| {
                            let Some(profile) = profiles.get(&profile_name).cloned() else { return; };
                            let last = attempts.entry(profile_name.clone()).or_insert(0);
                            if attempt < *last {
                                return;
                            }
                            *last = attempt;
                            if conflicted.contains(&profile_name) {
                                return;
                            }
                            let effective = if matches!(evidence, CatalogEvidence::Ready(_)) {
                                if !stable {
                                    CatalogEvidence::Stale
                                } else if let Some(observed) = witness.as_ref() {
                                    match shared.runtime.accepted_witness(&profile) {
                                        Some(accepted) if accepted != *observed => {
                                            CatalogEvidence::Stale
                                        }
                                        None => {
                                            shared.runtime.remember_witness(&profile, observed);
                                            evidence
                                        }
                                        Some(_) => evidence,
                                    }
                                } else {
                                    evidence
                                }
                            } else {
                                evidence
                            };
                            if update_row(&mut rows, &profile_name, &effective) {
                                publish_rows(&shared, &configured, &rows);
                            }
                        });
                    }
                    CoordinatorEvent::Invalidate { profile_name, attempt } => {
                        let _ = shared.with_live(|| {
                            let last = attempts.entry(profile_name.clone()).or_insert(0);
                            if attempt < *last {
                                return;
                            }
                            *last = attempt;
                            if conflicted.contains(&profile_name) {
                                return;
                            }
                            if update_row(&mut rows, &profile_name, &CatalogEvidence::Stale) {
                                publish_rows(&shared, &configured, &rows);
                            }
                        });
                    }
                }
            }
            joined = tasks.join_next(), if !tasks.is_empty() => {
                let _ = joined;
            }
        }
    }
    tasks.abort_all();
}

async fn run_coordinator(shared: Arc<Shared>, cancel: watch::Receiver<bool>) {
    run_observer_coordinator(shared, cancel).await;
}

/// Запустить нативный каталог для текущего согласованного соединения: поле
/// отсутствует до первого устойчивого результата; задачи идут независимо по
/// корням и не задерживают обычные отчёты.
pub(super) fn start_native_catalog(
    runtime: Arc<NativeCatalogRuntime>,
    config: WorkerConfig,
    catalogs: Arc<Catalogs>,
    prober: Arc<dyn NativeCatalogProber>,
    #[cfg(feature = "fault-injection")] refresh: Option<Duration>,
) -> (NativeCatalogGuard, tokio::task::JoinHandle<()>) {
    let schedule = ProfileSchedule::from_config(&config);
    #[cfg(feature = "fault-injection")]
    let schedule = match refresh {
        Some(interval) => ProfileSchedule {
            refresh_interval: interval,
            retry_interval: interval,
            ..schedule
        },
        None => schedule,
    };
    start_native_catalog_mode(runtime, config, catalogs, prober, schedule)
}

fn start_native_catalog_mode(
    runtime: Arc<NativeCatalogRuntime>,
    config: WorkerConfig,
    catalogs: Arc<Catalogs>,
    prober: Arc<dyn NativeCatalogProber>,
    schedule: ProfileSchedule,
) -> (NativeCatalogGuard, tokio::task::JoinHandle<()>) {
    let (cancel, cancel_rx) = watch::channel(false);
    let alive = Arc::new(ConnectionAlive::new());
    let epoch = catalogs.begin_native_view(&config);
    let guard = NativeCatalogGuard {
        epoch,
        cancel: cancel.clone(),
        alive: alive.clone(),
        config: config.clone(),
        catalogs: catalogs.clone(),
    };
    let shared = Arc::new(Shared {
        runtime,
        config,
        catalogs,
        prober,
        schedule,
        epoch,
        alive,
    });
    let task = tokio::spawn(run_coordinator(shared, cancel_rx));
    (guard, task)
}

/// Сторож соединения: при любом выходе отменяет задачи, запрещает устаревшую
/// запись личностей и снимает снимок с отчёта; эпоха не допускает позднюю публикацию.
pub(super) struct NativeCatalogGuard {
    epoch: u64,
    cancel: watch::Sender<bool>,
    alive: Arc<ConnectionAlive>,
    config: WorkerConfig,
    catalogs: Arc<Catalogs>,
}

impl NativeCatalogGuard {
    pub(super) fn epoch(&self) -> u64 {
        self.epoch
    }
}

impl Drop for NativeCatalogGuard {
    fn drop(&mut self) {
        self.alive.stop();
        let _ = self.cancel.send(true);
        self.catalogs.end_native_catalog(&self.config, self.epoch);
    }
}

#[cfg(test)]
#[path = "go_native_control_test.rs"]
mod control_tests;

#[cfg(test)]
#[path = "go_native_architecture_test.rs"]
mod architecture_tests;

#[cfg(test)]
mod tests {
    use super::*;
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

    #[tokio::test]
    async fn worker_data_catalog_during_native_input() {
        probe_occupied_worker_data(false).await;
    }

    #[tokio::test]
    async fn worker_data_catalog_suspends_during_ordinary_use() {
        probe_occupied_worker_data(true).await;
    }

    async fn probe_occupied_worker_data(ordinary: bool) {
        crate::tls::install_crypto_provider();
        let base = tempfile::tempdir().unwrap();
        let data = base.path().join("worker");
        let root = data.join("opencode");
        let db = root.join("data/opencode");
        let owner = base.path().join("config/opencode");
        let exe = base.path().join("bin/opencode");
        for dir in [&data, &root, &db, &owner, exe.parent().unwrap()] {
            private_dir(dir);
        }
        fs::write(db.join("opencode.db"), "synthetic").unwrap();
        fs::write(db.join("fixture-login"), "ready-main").unwrap();
        fs::write(base.path().join("store-path"), "").unwrap();
        fs::write(base.path().join("calls.jsonl"), "").unwrap();
        fs::write(&exe, include_bytes!("../../tests/go_native_catalog/cli.py")).unwrap();
        fs::set_permissions(&exe, fs::Permissions::from_mode(0o700)).unwrap();
        let mut config = config_for(&data, &root);
        config.opencode = Some(crate::config::OpenCodeConfig {
            executable: exe,
            ..Default::default()
        });
        // Задаём проверенные каталоги напрямую, не меняя HOME процесса тестов.
        let mut profile = go_native::reconcile_profiles(&config).remove(0);
        profile.layout = Layout::Worker {
            config: owner.clone(),
            owner,
        };
        profile.pin =
            go_native::LayoutPin::observe(&profile.layout, &profile.revision, "opencode", &root);
        assert!(go_native::profile_root_valid(&profile));
        let (_tx, cancel) = watch::channel(false);
        let probe =
            || RealNativeCatalogProber.probe(profile.clone(), config.clone(), cancel.clone());
        assert!(
            matches!(probe().await.evidence, CatalogEvidence::Ready(_)),
            "idle control"
        );
        if ordinary {
            use crate::adapter::opencode::process::ServerProcess;
            let script = base.path().join("ordinary");
            fs::write(
                &script,
                r#"#!/bin/sh
echo '{"url":"http://127.0.0.1:1234"}'
read line || exit 0
"#,
            )
            .unwrap();
            fs::set_permissions(&script, fs::Permissions::from_mode(0o700)).unwrap();
            let env = [("XDG_DATA_HOME".into(), root.join("data").into_os_string())];
            let mut child = ServerProcess::spawn_probe(&script, base.path(), &env)
                .await
                .unwrap();
            child.ready_url(Duration::from_secs(5)).await.unwrap();
            let log = base.path().join("calls.jsonl");
            let before = fs::read(&log).unwrap();
            let blocked = probe().await.evidence;
            child.close_stdin();
            assert!(child.wait().await.unwrap().success());
            assert_eq!(before, fs::read(&log).unwrap());
            assert!(
                matches!(blocked, CatalogEvidence::Uncertain),
                "ordinary occupancy revoked the native pin: {blocked:?}"
            );
            let row = new_row(&profile, Some(&blocked)).unwrap();
            assert!(row.models.is_empty());
            let next = new_row(&profile, Some(&probe().await.evidence)).unwrap();
            assert!(!next.models.is_empty());
            assert_eq!(row.native_profile_id, next.native_profile_id);
            assert_eq!(row.native_revision, next.native_revision);
            fs::write(db.join(".canterlot-access-v1"), "{").unwrap();
            assert!(matches!(probe().await.evidence, CatalogEvidence::Stale));
            return;
        }
        let _input =
            go_native::acquire_profile_execution_lease(&data, &profile.native_profile_id).unwrap();
        assert!(
            matches!(probe().await.evidence, CatalogEvidence::Ready(_)),
            "catalog collided with compatible native input"
        );
        assert!(
            !fs::read_to_string(base.path().join("calls.jsonl"))
                .unwrap()
                .contains("unexpected-http")
        );
    }

    #[tokio::test]
    async fn publish_rows_marks_only_unresolved_configured_profiles_and_empty_has_no_pending() {
        let base = tempfile::tempdir().unwrap();
        private_dir(base.path());
        let data = base.path().join("data");
        private_dir(&data);
        let root = base.path().join("root");
        private_dir(&root);
        let root2 = base.path().join("root2");
        private_dir(&root2);
        let mut config = config_for(&data, &root);
        config.go_profiles.insert(
            "secondary".into(),
            crate::config::NativeGoProfileConfig {
                opencode_worker_data: false,
                opencode_home: None,
                pi_home: Some(root2),
                revision: uuid::Uuid::now_v7().to_string(),
                usage_source: "secondary".into(),
            },
        );
        let catalogs = Arc::new(Catalogs::new());
        let mut reports = catalogs.subscribe();
        let epoch = catalogs.begin_native_view(&config);
        reports.borrow_and_update();
        let shared = Shared {
            runtime: Arc::new(NativeCatalogRuntime::new()),
            config,
            catalogs,
            prober: Arc::new(RealNativeCatalogProber),
            schedule: ProfileSchedule {
                watch_interval: Duration::from_secs(60),
                refresh_interval: Duration::from_secs(60),
                retry_interval: Duration::from_secs(60),
            },
            epoch,
            alive: Arc::new(ConnectionAlive::new()),
        };
        let configured: BTreeSet<String> = ["main".to_owned(), "secondary".to_owned()]
            .into_iter()
            .collect();
        let row = |name: &str, id: &str, revision: &str, source: &str| GoNativeCatalogEntry {
            profile_name: name.into(),
            harness: "opencode".into(),
            native_profile_id: id.into(),
            native_revision: revision.into(),
            usage_source: source.into(),
            catalog_state: canterlot_proto::worker::v1::GoCatalogState::Uncertain as i32,
            models: Vec::new(),
        };
        let main_id = uuid::Uuid::now_v7().to_string();
        let main_rev = uuid::Uuid::now_v7().to_string();
        let secondary_id = uuid::Uuid::now_v7().to_string();
        let secondary_rev = uuid::Uuid::now_v7().to_string();
        let main = row("main", &main_id, &main_rev, "main");
        let secondary = row("secondary", &secondary_id, &secondary_rev, "secondary");
        let mut rows = BTreeMap::new();
        rows.insert("main".to_owned(), main.clone());
        publish_rows(&shared, &configured, &rows);
        let first = reports.borrow_and_update().clone();
        let catalog = first
            .go_native_catalog
            .as_ref()
            .expect("partial startup snapshot");
        assert_eq!(catalog.entries, vec![main.clone()]);
        assert_eq!(catalog.pending_profiles, vec!["secondary".to_owned()]);
        assert!(canterlot_proto::go_native_catalog::valid_native_catalog(
            catalog
        ));

        rows.insert("secondary".to_owned(), secondary.clone());
        publish_rows(&shared, &configured, &rows);
        let second = reports.borrow_and_update().clone();
        let catalog = second
            .go_native_catalog
            .as_ref()
            .expect("resolved snapshot");
        assert_eq!(catalog.entries.len(), 2);
        assert!(catalog.pending_profiles.is_empty());

        assert!(shared.catalogs.publish_native_catalog(
            &shared.config,
            shared.epoch,
            empty_native_catalog()
        ));
        let empty = reports.borrow_and_update().clone();
        let catalog = empty.go_native_catalog.as_ref().expect("explicit empty");
        assert!(catalog.entries.is_empty());
        assert!(
            catalog.pending_profiles.is_empty(),
            "explicit empty/store failure has no pending names"
        );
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
        let (_guard, task) = start_native_catalog_mode(
            runtime,
            config.clone(),
            catalogs.clone(),
            prober.clone(),
            schedule,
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

    fn staged_identity(staged: &Path) -> String {
        let value: serde_json::Value = serde_json::from_slice(&fs::read(staged).unwrap()).unwrap();
        value["profiles"]["main"]["native_profile_id"]
            .as_str()
            .unwrap()
            .to_owned()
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
            pending_profiles: Vec::new(),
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

        let (entered1_tx, entered1_rx) = oneshot::channel::<String>();
        let (release1_tx, release1_rx) = oneshot::channel();
        let (completed1_tx, completed1_rx) = oneshot::channel();
        let (entered2_tx, entered2_rx) = oneshot::channel::<String>();
        let (release2_tx, release2_rx) = oneshot::channel();
        let first = Mutex::new(Some((entered1_tx, release1_rx, completed1_tx)));
        let second = Mutex::new(Some((entered2_tx, release2_rx)));
        let calls = Arc::new(AtomicUsize::new(0));
        let hook: go_native::IdentityStageHook = {
            let calls = Arc::clone(&calls);
            Arc::new(move |staged: &Path, live: &(dyn Fn() -> bool + Sync)| {
                let call = calls.fetch_add(1, Ordering::SeqCst) + 1;
                if call == 1 {
                    let id = staged_identity(staged);
                    if let Some((entered, release, completed)) = first.lock().unwrap().take() {
                        let _ = entered.send(id);
                        if release.blocking_recv().is_err() {
                            return;
                        }
                        let _ = completed.send(live());
                    }
                } else if call == 2 {
                    let id = staged_identity(staged);
                    if let Some((entered, release)) = second.lock().unwrap().take() {
                        let _ = entered.send(id);
                        let _ = release.blocking_recv();
                    }
                }
            })
        };
        let mut runtime = NativeCatalogRuntime::new();
        runtime.identity_stage_hook = Some(hook);
        let runtime = Arc::new(runtime);
        let prober: Arc<dyn NativeCatalogProber> = Arc::new(PendingProber);
        let schedule = ProfileSchedule {
            watch_interval: Duration::from_millis(10),
            refresh_interval: Duration::from_secs(60),
            retry_interval: Duration::from_secs(60),
        };

        let (guard1, task1) = start_native_catalog_mode(
            runtime.clone(),
            config.clone(),
            catalogs.clone(),
            prober.clone(),
            schedule.clone(),
        );
        let immediate = reports.borrow_and_update().clone();
        assert!(
            immediate.go_native_catalog.is_none(),
            "old readiness must be cleared before background reconcile"
        );
        assert!(!catalogs.native_epoch_active(old_epoch));
        assert!(catalogs.native_epoch_active(old_epoch + 1));
        let old_id = entered1_rx.await.expect("blocking staged write started");
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        // Пока хранилище заблокировано, обычная публикация и управляющий прогресс идут.
        catalogs.set_go_declarations(
            &config,
            Some(canterlot_proto::go_declarations::empty_declarations()),
        );
        let progressed = reports.borrow_and_update().clone();
        assert!(progressed.go_declarations.is_some());
        assert!(
            progressed.go_native_catalog.is_none(),
            "native view stays absent until the identity store resolves"
        );

        // Отключение отменяет координатор, не дожидаясь заблокированной сверки.
        drop(guard1);
        tokio::time::timeout(Duration::from_secs(2), task1)
            .await
            .expect("canceled coordinator exits while store is held")
            .expect("coordinator task join");
        assert!(
            !catalogs.native_epoch_active(old_epoch + 1),
            "old epoch ends on disconnect"
        );
        assert!(reports.borrow_and_update().go_native_catalog.is_none());

        // Новое согласованное соединение тоже не ждёт старую блокировку:
        // его эпоха и отсутствие снимка выданы сразу, второй blocking-проход не начат.
        let (guard2, task2) = start_native_catalog_mode(
            runtime.clone(),
            config.clone(),
            catalogs.clone(),
            prober.clone(),
            schedule.clone(),
        );
        let new_epoch_report = reports.borrow_and_update().clone();
        assert!(
            new_epoch_report.go_native_catalog.is_none(),
            "new epoch starts without native evidence while the old store operation is held"
        );
        assert_eq!(
            calls.load(Ordering::SeqCst),
            1,
            "one outstanding blocking store merge per store across reconnects"
        );

        // Отпускаем устаревшую запись: она не заменяет файл и не публикуется,
        // а разрешение освобождается для новой эпохи.
        release1_tx.send(()).unwrap();
        let live_id = entered2_rx
            .await
            .expect("second store merge starts after stale permit release");
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        let while_second_held = reports.borrow_and_update().clone();
        assert!(
            while_second_held.go_native_catalog.is_none(),
            "stale completion must not publish profiles into the new epoch"
        );
        assert!(
            !config.data_dir.join(go_native::STORE_FILE).exists(),
            "stale staged identity must not be committed before the live epoch"
        );
        release2_tx.send(()).unwrap();
        let published = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                let report = reports.borrow_and_update().clone();
                if let Some(catalog) = &report.go_native_catalog
                    && catalog
                        .entries
                        .iter()
                        .any(|entry| entry.native_profile_id == live_id)
                {
                    return catalog.clone();
                }
                reports.changed().await.unwrap();
            }
        })
        .await
        .expect("live epoch publishes its own reconciliation");
        assert_eq!(published.entries.len(), 1);
        assert_ne!(published.entries[0].native_profile_id, old_id);
        let on_disk = fs::read_to_string(config.data_dir.join(go_native::STORE_FILE)).unwrap();
        assert!(
            on_disk.contains(&live_id),
            "live identity was not committed"
        );
        assert!(!on_disk.contains(&old_id), "stale identity reached disk");
        assert!(
            !timeout(Duration::from_secs(2), completed1_rx)
                .await
                .unwrap()
                .unwrap(),
            "old staged merge lost its live epoch"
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
                    database: None,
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
        let (guard, task) = start_native_catalog_mode(
            Arc::new(NativeCatalogRuntime::new()),
            config.clone(),
            catalogs.clone(),
            prober,
            schedule,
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

    struct CallerPostProber {
        gate: bool,
        entered: Arc<Notify>,
        release: Arc<Notify>,
        calls: AtomicUsize,
    }

    impl NativeCatalogProber for CallerPostProber {
        fn probe(
            &self,
            _profile: NativeProfile,
            _config: WorkerConfig,
            _cancel: watch::Receiver<bool>,
        ) -> Pin<Box<dyn Future<Output = NativeProbeOutcome> + Send + 'static>> {
            let gate = self.gate;
            let entered = Arc::clone(&self.entered);
            let release = Arc::clone(&self.release);
            let call = self.calls.fetch_add(1, Ordering::SeqCst);
            Box::pin(async move {
                assert_eq!(call, 0, "probe ran more than once");
                if gate {
                    entered.notify_one();
                    release.notified().await;
                }
                NativeProbeOutcome {
                    evidence: CatalogEvidence::Ready(vec![GoLaunchModel {
                        model: "opencode-go/fixture".into(),
                        efforts: vec!["default".into()],
                        default_effort: "default".into(),
                    }]),
                    connection_witness: Some("caller-post".into()),
                    database: Some(go_native::PrimaryDatabaseIdentity::Absent),
                }
            })
        }
    }

    fn profile_for(root: &Path) -> NativeProfile {
        let metadata = fs::metadata(root).unwrap();
        NativeProfile {
            layout: Layout::Home,
            pin: None,
            profile_name: "main".into(),
            harness: "opencode".into(),
            root: root.to_path_buf(),
            revision: "00000000-0000-0000-0000-000000000011".into(),
            usage_source: "main".into(),
            native_profile_id: uuid::Uuid::now_v7().to_string(),
            root_identity: Some((metadata.dev(), metadata.ino())),
            usable: true,
        }
    }

    fn test_schedule() -> ProfileSchedule {
        ProfileSchedule {
            watch_interval: Duration::from_secs(60),
            refresh_interval: Duration::from_secs(60),
            retry_interval: Duration::from_secs(60),
        }
    }

    #[tokio::test]
    async fn caller_post_probe_root_reads_skip_after_closed_and_canceled() {
        for closed in [false, true] {
            let base = tempfile::tempdir().unwrap();
            private_dir(base.path());
            let data = base.path().join("data");
            private_dir(&data);
            let root = base.path().join("root");
            private_dir(&root);
            let config = config_for(&data, &root);
            let post_calls = Arc::new(AtomicUsize::new(0));
            let post_hook = Arc::clone(&post_calls);
            let mut runtime = NativeCatalogRuntime::new();
            runtime.root_observation_hook = Some(Arc::new(move |_profile, _root, kind| {
                if kind == RootObservationKind::Post {
                    post_hook.fetch_add(1, Ordering::SeqCst);
                }
            }));
            let runtime = Arc::new(runtime);
            let prober = Arc::new(CallerPostProber {
                gate: true,
                entered: Arc::new(Notify::new()),
                release: Arc::new(Notify::new()),
                calls: AtomicUsize::new(0),
            });
            let shared = Arc::new(Shared {
                runtime: runtime.clone(),
                config: config.clone(),
                catalogs: Arc::new(Catalogs::new()),
                prober: prober.clone(),
                schedule: test_schedule(),
                epoch: 0,
                alive: Arc::new(ConnectionAlive::new()),
            });
            let profile = profile_for(&root);
            let anchor = root.parent().unwrap().to_path_buf();
            let permit = runtime.root_slot(&root).acquire_owned().await.unwrap();
            let (cancel, receiver) = watch::channel(false);
            let sender = Mutex::new(Some(cancel));
            let task_prober = prober.clone();
            let task = tokio::spawn(async move {
                probe_cycle(
                    &shared,
                    profile,
                    anchor,
                    task_prober,
                    config,
                    receiver,
                    permit,
                )
                .await
            });
            timeout(Duration::from_secs(5), prober.entered.notified())
                .await
                .expect("prober entered");
            if closed {
                *sender.lock().unwrap() = None;
            } else {
                sender.lock().unwrap().as_ref().unwrap().send(true).unwrap();
            }
            prober.release.notify_one();
            let result = timeout(Duration::from_secs(5), task)
                .await
                .expect("probe_cycle finished after prober release")
                .unwrap();
            assert!(result.is_none());
            assert_eq!(
                post_calls.load(Ordering::SeqCst),
                0,
                "post-probe root read started after cancellation (closed={closed})"
            );
            let permit = timeout(
                Duration::from_secs(2),
                runtime.root_slot(&root).acquire_owned(),
            )
            .await
            .expect("root slot released after cancellation")
            .unwrap();
            drop(permit);
        }
    }

    #[tokio::test]
    async fn canceled_post_probe_root_read_holds_slot_until_blocking_work_returns() {
        let base = tempfile::tempdir().unwrap();
        private_dir(base.path());
        let data = base.path().join("data");
        private_dir(&data);
        let root = base.path().join("root");
        private_dir(&root);
        let config = config_for(&data, &root);
        let (entered_tx, entered_rx) = oneshot::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let entered_tx = Mutex::new(Some(entered_tx));
        let release_rx = Mutex::new(Some(release_rx));
        let post_calls = Arc::new(AtomicUsize::new(0));
        let post_hook = Arc::clone(&post_calls);
        let mut runtime = NativeCatalogRuntime::new();
        runtime.root_observation_hook = Some(Arc::new(move |_profile, _root, kind| {
            if kind != RootObservationKind::Post {
                return;
            }
            post_hook.fetch_add(1, Ordering::SeqCst);
            if let Some(tx) = entered_tx.lock().unwrap().take() {
                let _ = tx.send(());
            }
            if let Some(rx) = release_rx.lock().unwrap().take() {
                let _ = rx.recv();
            }
        }));
        let runtime = Arc::new(runtime);
        let prober = Arc::new(CallerPostProber {
            gate: false,
            entered: Arc::new(Notify::new()),
            release: Arc::new(Notify::new()),
            calls: AtomicUsize::new(0),
        });
        let shared = Arc::new(Shared {
            runtime: runtime.clone(),
            config: config.clone(),
            catalogs: Arc::new(Catalogs::new()),
            prober: prober.clone(),
            schedule: test_schedule(),
            epoch: 0,
            alive: Arc::new(ConnectionAlive::new()),
        });
        let profile = profile_for(&root);
        let anchor = root.parent().unwrap().to_path_buf();
        let permit = runtime.root_slot(&root).acquire_owned().await.unwrap();
        let (cancel, receiver) = watch::channel(false);
        let mut task = tokio::spawn(async move {
            probe_cycle(&shared, profile, anchor, prober, config, receiver, permit).await
        });
        timeout(Duration::from_secs(5), entered_rx)
            .await
            .expect("post-probe root read entered its gate")
            .unwrap();
        cancel.send(true).unwrap();
        assert!(
            timeout(Duration::from_millis(50), &mut task).await.is_err(),
            "probe_cycle returned before joining the blocking post read"
        );
        assert_eq!(post_calls.load(Ordering::SeqCst), 1);
        assert!(
            runtime.root_slot(&root).try_acquire().is_err(),
            "root slot released while the blocking post read was still held"
        );
        release_tx.send(()).unwrap();
        let result = timeout(Duration::from_secs(5), task)
            .await
            .expect("probe_cycle finished after post read release")
            .unwrap();
        assert!(result.is_none());
        assert_eq!(post_calls.load(Ordering::SeqCst), 1);
        let permit = runtime.root_slot(&root).try_acquire_owned().unwrap();
        drop(permit);
    }
}
