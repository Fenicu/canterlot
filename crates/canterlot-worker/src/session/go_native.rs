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
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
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
            self, METADATA_WATCH_INTERVAL, NativeProfile, PI_PROBE_DIR, RootPolicy, WORK_DIR,
            acquire_profile_lease, common_root_anchor, idle_login_evidence, initial_catalog,
            lexical_root_conflicts, set_entry_evidence, stable_login_evidence,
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
}

#[cfg(test)]
pub(super) type RootObservationHook = Arc<dyn Fn(&str, &Path, RootObservationKind) + Send + Sync>;

pub(super) struct NativeCatalogRuntime {
    root_slots: std::sync::Mutex<BTreeMap<PathBuf, Arc<Semaphore>>>,
    store_lock: Arc<tokio::sync::Mutex<()>>,
    #[cfg(test)]
    pub(super) reconcile_override: Option<ReconcileProfiles>,
    #[cfg(test)]
    pub(super) prober_override: Option<Arc<dyn NativeCatalogProber>>,
    #[cfg(test)]
    pub(super) root_observation_hook: Option<RootObservationHook>,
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
            reconcile_override: None,
            #[cfg(test)]
            prober_override: None,
            #[cfg(test)]
            root_observation_hook: None,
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

type ReconcileProfiles = Arc<
    dyn Fn(WorkerConfig, Arc<dyn Fn() -> bool + Send + Sync>) -> Vec<NativeProfile> + Send + Sync,
>;

#[cfg(test)]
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
            let pre_profile = profile.clone();
            let pre_config = config.clone();
            let prepared = tokio::task::spawn_blocking(move || {
                if !go_native::profile_root_valid(&pre_profile) {
                    return Err(NativeProbeOutcome::evidence(CatalogEvidence::Stale));
                }
                let Some(lease) =
                    acquire_profile_lease(&pre_config.data_dir, &pre_profile.native_profile_id)
                else {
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
            let check_profile = profile.clone();
            let ready = matches!(&outcome.evidence, CatalogEvidence::Ready(_));
            let root_valid = tokio::task::spawn_blocking(move || {
                let _lease = lease;
                let _work = work;
                go_native::profile_root_valid(&check_profile)
            })
            .await
            .unwrap_or(false);
            if ready && !root_valid {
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
    live: AtomicBool,
}

impl ConnectionAlive {
    fn new() -> Self {
        Self {
            live: AtomicBool::new(true),
        }
    }

    fn live(&self) -> bool {
        self.live.load(Ordering::SeqCst)
    }

    fn stop(&self) {
        self.live.store(false, Ordering::SeqCst);
    }
}

struct ProfileSpec {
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
        schema_version: SCHEMA_VERSION,
        entries: vec![row],
    };
    let changed = set_entry_evidence(&mut one, profile_name, evidence);
    if let Some(updated) = one.entries.pop() {
        rows.insert(profile_name.to_owned(), updated);
    }
    changed
}

fn publish_rows(shared: &Shared, rows: &BTreeMap<String, GoNativeCatalogEntry>) {
    let snapshot = GoNativeCatalog {
        schema_version: SCHEMA_VERSION,
        entries: rows.values().cloned().collect(),
    };
    shared
        .catalogs
        .publish_native_catalog(&shared.config, shared.epoch, snapshot);
}

enum CoordinatorEvent {
    Resolved {
        profile: NativeProfile,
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

struct ProbePrep {
    valid: bool,
    watch: Option<OwnedFd>,
    before_stable: go_native::LoginEvidence,
}

struct ProbeCycle {
    valid_after: bool,
    evidence: CatalogEvidence,
    witness: Option<String>,
    stable: bool,
    retry_soon: bool,
    watch: AsyncFd<OwnedFd>,
    idle_baseline: go_native::LoginEvidence,
}

struct IdleCheck {
    valid: bool,
    evidence: go_native::LoginEvidence,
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
    let pre_runtime = shared.runtime.clone();
    let pre_name = profile.profile_name.clone();
    let pre_root = profile.root.clone();
    let pre_harness = profile.harness.clone();
    let pre_anchor = anchor.clone();
    let expected = profile.root_dev.zip(profile.root_ino);
    let prep = tokio::task::spawn_blocking(move || {
        #[cfg(test)]
        if let Some(hook) = pre_runtime.root_observation_hook.clone() {
            hook(&pre_name, &pre_root, RootObservationKind::Validate);
        }
        #[cfg(not(test))]
        let _ = (&pre_runtime, &pre_name);
        let policy: RootPolicy =
            go_native::check_root_policy(&pre_harness, &pre_root, &pre_anchor, expected);
        if !policy.valid {
            return ProbePrep {
                valid: false,
                watch: None,
                before_stable: stable_login_evidence(&pre_harness, &pre_root),
            };
        }
        let Some(fd) = arm_root_watch(&pre_root) else {
            return ProbePrep {
                valid: false,
                watch: None,
                before_stable: stable_login_evidence(&pre_harness, &pre_root),
            };
        };
        let before_stable = stable_login_evidence(&pre_harness, &pre_root);
        ProbePrep {
            valid: true,
            watch: Some(fd),
            before_stable,
        }
    })
    .await
    .ok()?;
    if !prep.valid {
        return None;
    }
    let fd = prep.watch?;
    let watch = register_watch(fd).ok()?;
    if *cancel.borrow() {
        return None;
    }
    let outcome = prober.probe(profile.clone(), config, cancel).await;
    let drain = drain_watch(&watch).await;
    let post_root = profile.root.clone();
    let post_harness = profile.harness.clone();
    let post_anchor = anchor.clone();
    let post = tokio::task::spawn_blocking(move || {
        let policy =
            go_native::check_root_policy(&post_harness, &post_root, &post_anchor, expected);
        let after_stable = stable_login_evidence(&post_harness, &post_root);
        let after_idle = idle_login_evidence(&post_harness, &post_root);
        (policy.valid, after_stable, after_idle)
    })
    .await
    .unwrap_or_else(|_| {
        (
            false,
            stable_login_evidence(&profile.harness, &profile.root),
            idle_login_evidence(&profile.harness, &profile.root),
        )
    });
    let late_drain = drain_watch(&watch).await;
    let event_changed = drain.relevant() || late_drain.relevant();
    let stable = post.0 && !event_changed && prep.before_stable == post.1;
    let retry_soon = event_changed || prep.before_stable != post.1;
    Some(ProbeCycle {
        valid_after: post.0,
        evidence: outcome.evidence,
        witness: outcome.connection_witness,
        stable,
        retry_soon,
        watch,
        idle_baseline: post.2,
    })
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
            let ready = matches!(&cycle.evidence, CatalogEvidence::Ready(_)) && cycle.stable;
            let witness_changed = ready
                && cycle.witness.as_ref().is_some_and(|observed| {
                    shared
                        .runtime
                        .accepted_witness(&profile)
                        .is_some_and(|accepted| accepted != *observed)
                });
            let valid_after = cycle.valid_after;
            let retry_soon = cycle.retry_soon;
            watch = Some(cycle.watch);
            baseline = Some(cycle.idle_baseline);
            let _ = events
                .send(CoordinatorEvent::Evidence {
                    profile_name: profile.profile_name.clone(),
                    attempt,
                    evidence: cycle.evidence,
                    witness: cycle.witness,
                    stable: cycle.stable,
                })
                .await;
            let delay = if !valid_after {
                shared.schedule.watch_interval
            } else if ready && !witness_changed {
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
            let expected = profile.root_dev.zip(profile.root_ino);
            let check = run_root_blocking(
                &shared,
                &profile.profile_name,
                &profile.root,
                RootObservationKind::Idle,
                Some(decision.clone()),
                move || {
                    let policy = go_native::check_root_policy(&harness, &root, &anchor, expected);
                    IdleCheck {
                        valid: policy.valid,
                        evidence: idle_login_evidence(&harness, &root),
                    }
                },
            )
            .await;
            match check {
                RootBlocking::Done(check) => {
                    if !check.valid || baseline.as_ref() != Some(&check.evidence) {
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
        let anchor_for_check = anchor.clone();
        let result = run_root_blocking(
            &shared,
            &spec.name,
            &spec.root,
            RootObservationKind::Validate,
            None,
            move || go_native::check_root_policy(&harness, &root, &anchor_for_check, None),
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
    let merged = tokio::task::spawn_blocking(move || {
        let _guard = guard;
        if !live() {
            return Ok(None);
        }
        let input = go_native::ProfileIdentityInput {
            data_dir: &data_dir,
            profile_name: &name,
            harness: &harness,
            root: &root,
            revision: &revision,
            usage_source: &usage_source,
            binding,
        };
        go_native::merge_profile_identity(&input, &|| live())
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
    profile.usable = policy.valid && binding.is_some() && !lexical_conflict;
    let policy_valid = profile.usable;
    let _ = events
        .send(CoordinatorEvent::Resolved {
            profile: profile.clone(),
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
    let mut specs = Vec::new();
    for (name, cfg) in &shared.config.go_profiles {
        let Some(harness) = cfg.harness() else {
            continue;
        };
        let Some(root) = cfg.root_path() else {
            continue;
        };
        specs.push(ProfileSpec {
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
    let root_pairs: Vec<(String, PathBuf)> = specs
        .iter()
        .map(|spec| (spec.name.clone(), spec.root.clone()))
        .collect();
    let lexical_conflicts = lexical_root_conflicts(&root_pairs);
    let roots: Vec<PathBuf> = specs.iter().map(|spec| spec.root.clone()).collect();
    let Some(anchor) = common_root_anchor(&roots) else {
        shared.catalogs.publish_native_catalog(
            &shared.config,
            shared.epoch,
            empty_native_catalog(),
        );
        return;
    };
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
                            publish_rows(&shared, &rows);
                        }
                    }
                    CoordinatorEvent::StoreFailed => {
                        tracing::warn!(
                            kind = "go_native_profiles_store_failed",
                            "cannot persist local native profile identities; withholding native catalog"
                        );
                        shared.alive.stop();
                        shared.catalogs.publish_native_catalog(
                            &shared.config,
                            shared.epoch,
                            empty_native_catalog(),
                        );
                        break;
                    }
                    CoordinatorEvent::Evidence { profile_name, attempt, evidence, witness, stable } => {
                        let Some(profile) = profiles.get(&profile_name).cloned() else { continue; };
                        let last = attempts.entry(profile_name.clone()).or_insert(0);
                        if attempt < *last {
                            continue;
                        }
                        *last = attempt;
                        if conflicted.contains(&profile_name) {
                            continue;
                        }
                        let effective = if matches!(evidence, CatalogEvidence::Ready(_)) {
                            if !stable {
                                CatalogEvidence::Stale
                            } else if let Some(observed) = witness.as_ref() {
                                match shared.runtime.accepted_witness(&profile) {
                                    Some(accepted) if accepted != *observed => CatalogEvidence::Stale,
                                    None => {
                                        if shared.live() {
                                            shared.runtime.remember_witness(&profile, observed);
                                        }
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
                            publish_rows(&shared, &rows);
                        }
                    }
                    CoordinatorEvent::Invalidate { profile_name, attempt } => {
                        let last = attempts.entry(profile_name.clone()).or_insert(0);
                        if attempt < *last {
                            continue;
                        }
                        *last = attempt;
                        if conflicted.contains(&profile_name) {
                            continue;
                        }
                        if update_row(&mut rows, &profile_name, &CatalogEvidence::Stale) {
                            publish_rows(&shared, &rows);
                        }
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

async fn run_legacy_coordinator(
    shared: Arc<Shared>,
    mut cancel: watch::Receiver<bool>,
    reconcile: ReconcileProfiles,
) {
    let store_guard = tokio::select! {
        _ = wait_cancel(&mut cancel) => return,
        guard = shared.runtime.store_lock.clone().lock_owned() => guard,
    };
    let live = shared.live_check();
    let config = shared.config.clone();
    let live_for_reconcile = live.clone();
    let blocking = tokio::task::spawn_blocking(move || {
        let _store_guard = store_guard;
        reconcile(config, live_for_reconcile)
    });
    let profiles = tokio::select! {
        _ = wait_cancel(&mut cancel) => return,
        result = blocking => result.unwrap_or_default(),
    };
    if !shared.live() {
        return;
    }
    if profiles.len() > MAX_ENTRIES {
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
    let snapshot = initial_catalog(&profiles).unwrap_or_else(empty_native_catalog);
    let mut rows: BTreeMap<String, GoNativeCatalogEntry> = snapshot
        .entries
        .iter()
        .cloned()
        .map(|entry| (entry.profile_name.clone(), entry))
        .collect();
    shared
        .catalogs
        .publish_native_catalog(&shared.config, shared.epoch, snapshot);
    if profiles.is_empty() {
        return;
    }
    let mut roots = Vec::new();
    for profile in profiles.iter().filter(|profile| profile.usable) {
        roots.push(profile.root.clone());
    }
    let anchor = common_root_anchor(&roots).unwrap_or_else(|| {
        profiles
            .first()
            .and_then(|profile| profile.root.parent().map(Path::to_path_buf))
            .unwrap_or_else(|| PathBuf::from("/"))
    });
    let (events_tx, mut events_rx) = mpsc::channel::<CoordinatorEvent>(128);
    let mut tasks = JoinSet::new();
    let mut profile_map: BTreeMap<String, NativeProfile> = BTreeMap::new();
    let mut decisions: BTreeMap<String, watch::Sender<ProfileDecision>> = BTreeMap::new();
    let mut attempts: BTreeMap<String, u64> = BTreeMap::new();
    for profile in profiles.into_iter().filter(|profile| profile.usable) {
        let name = profile.profile_name.clone();
        let (decision_tx, decision_rx) = watch::channel(ProfileDecision::Proceed);
        decisions.insert(name.clone(), decision_tx);
        profile_map.insert(name, profile.clone());
        let shared_for_task = shared.clone();
        let events = events_tx.clone();
        let anchor = anchor.clone();
        tasks.spawn(async move {
            run_probe_loop(shared_for_task, profile, anchor, decision_rx, events).await;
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
                    CoordinatorEvent::Evidence { profile_name, attempt, evidence, witness, stable } => {
                        let Some(profile) = profile_map.get(&profile_name).cloned() else { continue; };
                        let last = attempts.entry(profile_name.clone()).or_insert(0);
                        if attempt < *last {
                            continue;
                        }
                        *last = attempt;
                        let effective = if matches!(evidence, CatalogEvidence::Ready(_)) {
                            if !stable {
                                CatalogEvidence::Stale
                            } else if let Some(observed) = witness.as_ref() {
                                match shared.runtime.accepted_witness(&profile) {
                                    Some(accepted) if accepted != *observed => CatalogEvidence::Stale,
                                    None => {
                                        if shared.live() {
                                            shared.runtime.remember_witness(&profile, observed);
                                        }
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
                            publish_rows(&shared, &rows);
                        }
                    }
                    CoordinatorEvent::Invalidate { profile_name, attempt } => {
                        let last = attempts.entry(profile_name.clone()).or_insert(0);
                        if attempt < *last {
                            continue;
                        }
                        *last = attempt;
                        if update_row(&mut rows, &profile_name, &CatalogEvidence::Stale) {
                            publish_rows(&shared, &rows);
                        }
                    }
                    CoordinatorEvent::Resolved { .. } | CoordinatorEvent::StoreFailed => {}
                }
            }
            joined = tasks.join_next(), if !tasks.is_empty() => {
                let _ = joined;
            }
        }
    }
    tasks.abort_all();
}

async fn run_coordinator(
    shared: Arc<Shared>,
    cancel: watch::Receiver<bool>,
    legacy: Option<ReconcileProfiles>,
) {
    match legacy {
        Some(reconcile) => run_legacy_coordinator(shared, cancel, reconcile).await,
        None => run_observer_coordinator(shared, cancel).await,
    }
}

/// Запустить нативный каталог для текущего согласованного соединения: поле
/// отсутствует до первого устойчивого результата; задачи идут независимо по
/// корням и не задерживают обычные отчёты.
pub(super) fn start_native_catalog(
    runtime: Arc<NativeCatalogRuntime>,
    config: WorkerConfig,
    catalogs: Arc<Catalogs>,
    prober: Arc<dyn NativeCatalogProber>,
) -> (NativeCatalogGuard, tokio::task::JoinHandle<()>) {
    let schedule = ProfileSchedule::from_config(&config);
    #[cfg(test)]
    if let Some(reconcile) = runtime.reconcile_override.clone() {
        return start_native_catalog_inner(runtime, config, catalogs, prober, schedule, reconcile);
    }
    start_native_catalog_mode(runtime, config, catalogs, prober, schedule, None)
}

#[cfg(test)]
fn start_native_catalog_inner(
    runtime: Arc<NativeCatalogRuntime>,
    config: WorkerConfig,
    catalogs: Arc<Catalogs>,
    prober: Arc<dyn NativeCatalogProber>,
    schedule: ProfileSchedule,
    reconcile: ReconcileProfiles,
) -> (NativeCatalogGuard, tokio::task::JoinHandle<()>) {
    start_native_catalog_mode(runtime, config, catalogs, prober, schedule, Some(reconcile))
}

fn start_native_catalog_mode(
    runtime: Arc<NativeCatalogRuntime>,
    config: WorkerConfig,
    catalogs: Arc<Catalogs>,
    prober: Arc<dyn NativeCatalogProber>,
    schedule: ProfileSchedule,
    legacy: Option<ReconcileProfiles>,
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
    let task = tokio::spawn(run_coordinator(shared, cancel_rx, legacy));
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
        assert!(
            immediate.go_native_catalog.is_none(),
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
            progressed.go_native_catalog.is_none(),
            "native view stays absent until the identity store resolves"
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
        assert!(
            new_epoch_report.go_native_catalog.is_none(),
            "new epoch starts without native evidence while the old store operation is held"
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
        assert!(
            while_second_held.go_native_catalog.is_none(),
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
