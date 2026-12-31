//! Долговечный локальный запрет допуска воркера: закрывает новые запуски заданий и
//! выдачу аренды на время операции обслуживания, сохраняет прежние выданные попытки
//! для слива и не даёт таймеру или устаревшему подтверждению снять более новый запрет.
//!
//! Запись лежит вне базы хаба в `<data_dir>/admission-fence.json` рядом с отметкой
//! `admission-fence.managed`; обе записи пишутся атомарно с `fsync`. Без файла и отметки
//! неуправляемый клиент ведёт себя как прежде. Повреждённый или неоднозначный
//! управляемый файл закрывает допуск, а не открывает его.

use std::{
    collections::{HashMap, HashSet},
    fs,
    io::{self, Write},
    os::unix::fs::OpenOptionsExt,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, MutexGuard, OnceLock, Weak},
};

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::jobs::state::{self, Spec};

pub const FENCE_FILE: &str = "admission-fence.json";
pub const FENCE_ENV: &str = "CANTERLOT_ADMISSION_FENCE";
const FENCE_VERSION: u32 = 1;
const MAX_ISSUED: usize = 4096;
const MAX_EVIDENCE_ENTRIES: usize = 8192;
const MAX_EVIDENCE_ATTEMPTS: usize = MAX_ISSUED;

pub fn fence_path(data_dir: &Path) -> PathBuf {
    data_dir.join(FENCE_FILE)
}

fn marker_path(path: &Path) -> PathBuf {
    path.with_extension("managed")
}

fn lock_path(path: &Path) -> PathBuf {
    path.with_extension("lock")
}

fn fallback_path(path: &Path) -> PathBuf {
    path.with_extension("fallbacks.json")
}

fn fence_present(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok() || fs::symlink_metadata(marker_path(path)).is_ok()
}

/// Межпроцессный замок допуска: атомарно упорядочивает begin/release и регистрацию
/// запасного запуска. Замок берётся только на время проверки и записи, не на жизнь команды.
struct FileLock {
    _file: fs::File,
}

impl FileLock {
    fn acquire(path: &Path, exclusive: bool) -> Result<Option<Self>, FenceError> {
        if !fence_present(path) {
            return Ok(None);
        }
        let lock = fs::File::options()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .open(lock_path(path))?;
        if exclusive {
            lock.lock()?;
        } else {
            lock.lock_shared()?;
        }
        Ok(Some(Self { _file: lock }))
    }
}

/// Корень данных из каталога попытки `<data_dir>/jobs/<job>/<attempt>` для оболочки,
/// запущенной отдельным процессом.
pub fn fence_path_from_attempt_dir(dir: &Path) -> Option<PathBuf> {
    let data_dir = dir.parent()?.parent()?.parent()?;
    Some(fence_path(data_dir))
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FenceIdentity {
    pub installation_id: Uuid,
    pub participant_id: Uuid,
    pub operation_id: Uuid,
    pub round: u64,
}

impl FenceIdentity {
    pub fn new(
        installation_id: Uuid,
        participant_id: Uuid,
        operation_id: Uuid,
        round: u64,
    ) -> Self {
        Self {
            installation_id,
            participant_id,
            operation_id,
            round,
        }
    }
}

/// Привязка обслуживания, которую воркер сохраняет при BEGIN и сверяет при
/// STATUS/RELEASE, включая переподключение. Локальный путь без wire-полей
/// оставляет привязку пустой и не выдаёт доказательство тишины.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FenceBinding {
    pub restore_generation: Uuid,
    pub admission_generation: i64,
    pub scope_digest: String,
}

fn validate_binding(binding: &FenceBinding) -> Result<(), FenceError> {
    if binding.restore_generation.is_nil()
        || binding.admission_generation < 0
        || !canterlot_proto::job_quiet::valid_scope_digest(&binding.scope_digest)
    {
        return Err(FenceError::BindingMismatch);
    }
    Ok(())
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FenceRelease {
    pub identity: FenceIdentity,
    pub process_generation: Uuid,
    pub lease_generation: Uuid,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FenceState {
    Open,
    Closed,
    Corrupt,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DrainState {
    Open,
    Drained,
    Pending,
    Unknown,
    Corrupt,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct IssuedAttempt {
    pub job_id: Uuid,
    pub attempt: u32,
    pub command_id: Uuid,
    pub dispatch_attempt: u32,
    pub lease: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct IssuedLease {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lease_id: Option<String>,
    pub wrapper_pid: u32,
    pub start_ticks: u64,
    pub kind: String,
    pub requested_at_ms: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FenceStatus {
    pub state: FenceState,
    pub drain: DrainState,
    pub identity: Option<FenceIdentity>,
    pub last_round: u64,
    pub process_generation: Uuid,
    pub lease_generation: Uuid,
    pub bound_process_generation: Option<Uuid>,
    pub bound_lease_generation: Option<Uuid>,
    /// Операция последнего раунда, в том числе уже снятого: нужна для идемпотентного
    /// повтора точного освобождения после переподключения.
    pub last_operation_id: Option<Uuid>,
    pub binding: Option<FenceBinding>,
    pub pending_jobs: Vec<IssuedAttempt>,
    pub unknown_jobs: usize,
    pub pending_leases: usize,
    pub pending_fallbacks: usize,
}

#[derive(Debug, thiserror::Error)]
pub enum FenceError {
    #[error("admission fence state is corrupt or ambiguous")]
    Corrupt,
    #[error("admission is closed")]
    Closed,
    #[error("admission fence belongs to another installation or participant")]
    WrongOwner,
    #[error("admission fence round is stale or conflicts with the current one")]
    Stale,
    #[error("admission fence binding does not match the current one")]
    BindingMismatch,
    #[error("admission fence release proof does not match the bound scope")]
    ProofMismatch,
    #[error("release generations do not match the current worker")]
    GenerationMismatch,
    #[error("issued attempts are not drained yet")]
    NotDrained,
    #[error("admission fence I/O failed: {0}")]
    Io(#[from] io::Error),
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FallbackRecord {
    pub fallback_id: Uuid,
    pub pid: u32,
    pub start_ticks: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct FallbackFile {
    version: u32,
    fallbacks: Vec<FallbackRecord>,
}

impl FallbackFile {
    fn empty() -> Self {
        Self {
            version: 1,
            fallbacks: Vec::new(),
        }
    }

    fn validate(&self) -> Result<(), FenceError> {
        if self.version != 1 || self.fallbacks.len() > MAX_ISSUED {
            return Err(FenceError::Corrupt);
        }
        let mut ids = HashSet::new();
        let mut processes = HashSet::new();
        for record in &self.fallbacks {
            if record.fallback_id.is_nil()
                || record.pid == 0
                || record.start_ticks == 0
                || !ids.insert(record.fallback_id)
                || !processes.insert((record.pid, record.start_ticks))
            {
                return Err(FenceError::Corrupt);
            }
        }
        Ok(())
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct IssuedUnknown {
    job_id: Uuid,
    attempt: u32,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct FenceFile {
    version: u32,
    installation_id: Uuid,
    participant_id: Uuid,
    active: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    aborted_without_begin: bool,
    last_operation_id: Option<Uuid>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    binding: Option<FenceBinding>,
    last_round: u64,
    process_generation: Option<Uuid>,
    lease_generation: Option<Uuid>,
    issued: Vec<IssuedAttempt>,
    unknown_jobs: Vec<IssuedUnknown>,
    issued_leases: Vec<IssuedLease>,
    #[serde(default)]
    issued_fallbacks: Vec<FallbackRecord>,
    #[serde(default)]
    lease_observer_expected: bool,
    #[serde(default)]
    lease_observation_lost: bool,
}

impl FenceFile {
    fn pristine(installation_id: Uuid, participant_id: Uuid) -> Self {
        Self {
            version: FENCE_VERSION,
            installation_id,
            participant_id,
            active: false,
            aborted_without_begin: false,
            last_operation_id: None,
            binding: None,
            last_round: 0,
            process_generation: None,
            lease_generation: None,
            issued: Vec::new(),
            unknown_jobs: Vec::new(),
            issued_leases: Vec::new(),
            issued_fallbacks: Vec::new(),
            lease_observer_expected: false,
            lease_observation_lost: false,
        }
    }

    fn validate(&self) -> Result<(), FenceError> {
        if self.version != FENCE_VERSION
            || self.installation_id.is_nil()
            || self.participant_id.is_nil()
        {
            return Err(FenceError::Corrupt);
        }
        if self.issued.len() > MAX_ISSUED
            || self.unknown_jobs.len() > MAX_ISSUED
            || self.issued_leases.len() > MAX_ISSUED
            || self.issued_fallbacks.len() > MAX_ISSUED
        {
            return Err(FenceError::Corrupt);
        }
        if let Some(binding) = &self.binding {
            validate_binding(binding).map_err(|_| FenceError::Corrupt)?;
        }
        if (self.last_round == 0 && self.binding.is_some())
            || (self.aborted_without_begin && (self.active || self.binding.is_none()))
        {
            return Err(FenceError::Corrupt);
        }
        FallbackFile {
            version: 1,
            fallbacks: self.issued_fallbacks.clone(),
        }
        .validate()?;
        if self.lease_observation_lost && !self.lease_observer_expected {
            return Err(FenceError::Corrupt);
        }
        let mut jobs = HashSet::new();
        for attempt in &self.issued {
            if attempt.job_id.is_nil()
                || attempt.command_id.is_nil()
                || attempt.attempt == 0
                || !["none", "build", "gate"].contains(&attempt.lease.as_str())
                || !jobs.insert((attempt.job_id, attempt.attempt))
            {
                return Err(FenceError::Corrupt);
            }
        }
        let mut unknown = HashSet::new();
        for item in &self.unknown_jobs {
            if item.job_id.is_nil()
                || item.attempt == 0
                || !unknown.insert((item.job_id, item.attempt))
            {
                return Err(FenceError::Corrupt);
            }
        }
        for lease in &self.issued_leases {
            if lease.wrapper_pid == 0
                || !matches!(lease.kind.as_str(), "build" | "gate")
                || lease.lease_id.as_deref().is_some_and(|id| id.is_empty())
            {
                return Err(FenceError::Corrupt);
            }
        }
        if self.active {
            if self.last_operation_id.is_none_or(|id| id.is_nil())
                || self.last_round == 0
                || self.process_generation.is_none_or(|id| id.is_nil())
                || self.lease_generation.is_none_or(|id| id.is_nil())
            {
                return Err(FenceError::Corrupt);
            }
        } else if self.last_round == 0 {
            if self.last_operation_id.is_some()
                || self.process_generation.is_some()
                || self.lease_generation.is_some()
                || !self.issued.is_empty()
                || !self.unknown_jobs.is_empty()
                || !self.issued_leases.is_empty()
                || !self.issued_fallbacks.is_empty()
                || self.lease_observer_expected
                || self.lease_observation_lost
            {
                return Err(FenceError::Corrupt);
            }
        } else if self.last_operation_id.is_none_or(|id| id.is_nil())
            || self.process_generation.is_some()
            || self.lease_generation.is_some()
            || !self.issued.is_empty()
            || !self.unknown_jobs.is_empty()
            || !self.issued_leases.is_empty()
            || !self.issued_fallbacks.is_empty()
            || self.lease_observer_expected
            || self.lease_observation_lost
        {
            return Err(FenceError::Corrupt);
        }
        Ok(())
    }
}

type LeaseObserver = Arc<dyn Fn() -> Option<Vec<IssuedLease>> + Send + Sync>;

struct ObserverSlot {
    id: Uuid,
    callback: LeaseObserver,
}

#[derive(Default)]
struct ObserverState {
    seen: bool,
    slot: Option<ObserverSlot>,
}

struct Inner {
    data_dir: PathBuf,
    path: PathBuf,
    installation_id: Uuid,
    participant_id: Uuid,
    managed: bool,
    process_generation: Uuid,
    lease_generation: Mutex<Uuid>,
    lease_observer: Mutex<ObserverState>,
    lock: Arc<Mutex<()>>,
}

#[derive(Clone)]
pub struct AdmissionFence {
    inner: Arc<Inner>,
}

impl std::fmt::Debug for AdmissionFence {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AdmissionFence")
            .field("managed", &self.inner.managed)
            .finish_non_exhaustive()
    }
}

fn path_lock(path: &Path) -> Arc<Mutex<()>> {
    static LOCKS: OnceLock<Mutex<HashMap<PathBuf, Weak<Mutex<()>>>>> = OnceLock::new();
    let map = LOCKS.get_or_init(|| Mutex::new(HashMap::new()));
    let mut map = map.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    if let Some(lock) = map.get(path).and_then(Weak::upgrade) {
        return lock;
    }
    let lock = Arc::new(Mutex::new(()));
    map.insert(path.to_path_buf(), Arc::downgrade(&lock));
    lock
}

impl AdmissionFence {
    /// Управляемый запрет этого воркера: привязан к установке и участнику (`machine_id`).
    pub fn managed(data_dir: &Path, installation_id: Uuid, participant_id: Uuid) -> Self {
        let path = fence_path(data_dir);
        let lock = path_lock(&path);
        Self {
            inner: Arc::new(Inner {
                data_dir: data_dir.to_path_buf(),
                path,
                installation_id,
                participant_id,
                managed: true,
                process_generation: Uuid::now_v7(),
                lease_generation: Mutex::new(Uuid::now_v7()),
                lease_observer: Mutex::new(ObserverState::default()),
                lock,
            }),
        }
    }

    /// Обработчик существующего файла без права создавать управляемую отметку.
    /// Нужен старым тестам и неуправляемым путям: без файла и отметки допуск открыт.
    pub(crate) fn unmanaged(data_dir: &Path) -> Self {
        let path = fence_path(data_dir);
        let lock = path_lock(&path);
        Self {
            inner: Arc::new(Inner {
                data_dir: data_dir.to_path_buf(),
                path,
                installation_id: Uuid::nil(),
                participant_id: Uuid::nil(),
                managed: false,
                process_generation: Uuid::now_v7(),
                lease_generation: Mutex::new(Uuid::now_v7()),
                lease_observer: Mutex::new(ObserverState::default()),
                lock,
            }),
        }
    }

    pub fn path(&self) -> &Path {
        &self.inner.path
    }

    /// Путь для дочерних процессов задачи: управляемый воркер всегда передаёт свой файл,
    /// неуправляемый — только когда файл или маркер уже есть. Иначе отсутствие файла
    /// оставалось бы прежним поведением и не превращалось в явный отказ.
    pub fn env_path(&self) -> Option<PathBuf> {
        if self.inner.managed || fence_present(&self.inner.path) {
            Some(self.inner.path.clone())
        } else {
            None
        }
    }

    pub fn process_generation(&self) -> Uuid {
        self.inner.process_generation
    }

    pub fn lease_generation(&self) -> Uuid {
        *self
            .inner
            .lease_generation
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    pub(crate) fn rotate_lease_generation(&self) -> Uuid {
        let mut generation = self
            .inner
            .lease_generation
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *generation = Uuid::now_v7();
        *generation
    }

    pub(crate) fn attach_lease_observer(&self, observer: LeaseObserver) -> Uuid {
        let id = Uuid::now_v7();
        let mut guard = self
            .inner
            .lease_observer
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.seen = true;
        guard.slot = Some(ObserverSlot {
            id,
            callback: observer,
        });
        id
    }

    pub(crate) fn detach_lease_observer(&self, id: Uuid) {
        let mut guard = self
            .inner
            .lease_observer
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if guard.slot.as_ref().is_some_and(|slot| slot.id == id) {
            guard.slot = None;
        }
    }

    fn observer_configured(&self) -> bool {
        self.inner
            .lease_observer
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .seen
    }

    /// Создаёт начальную неактивную запись на чистом каталоге; существующую проверяет и
    /// при необходимости восстанавливает только отметку managed. Повреждённый файл не
    /// перезаписывается.
    pub fn initialize(&self) -> Result<(), FenceError> {
        let _guard = self.inner.lock.lock().unwrap_or_else(|p| p.into_inner());
        let _file_lock = FileLock::acquire(&self.inner.path, true)?;
        match fs::symlink_metadata(&self.inner.path) {
            Ok(meta) => {
                if !meta.file_type().is_file() || meta.file_type().is_symlink() {
                    return Err(FenceError::Corrupt);
                }
                let file = read_file_unchecked(&self.inner.path)?;
                if self.inner.managed
                    && (file.installation_id != self.inner.installation_id
                        || file.participant_id != self.inner.participant_id)
                {
                    return Err(FenceError::WrongOwner);
                }
                let marker = marker_path(&self.inner.path);
                match fs::symlink_metadata(&marker) {
                    Ok(meta) if meta.file_type().is_file() && !meta.file_type().is_symlink() => {
                        if fs::read(&marker).map_err(|_| FenceError::Corrupt)? != b"1\n" {
                            return Err(FenceError::Corrupt);
                        }
                    }
                    Ok(_) => return Err(FenceError::Corrupt),
                    Err(error) if error.kind() == io::ErrorKind::NotFound => {
                        write_atomic(&marker, b"1\n")?;
                    }
                    Err(error) => return Err(FenceError::Io(error)),
                }
                Ok(())
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                let marker = marker_path(&self.inner.path);
                match fs::symlink_metadata(&marker) {
                    Ok(_) => return Err(FenceError::Corrupt),
                    Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                    Err(error) => return Err(FenceError::Io(error)),
                }
                if !self.inner.managed {
                    return Ok(());
                }
                fs::create_dir_all(&self.inner.data_dir)?;
                let file =
                    FenceFile::pristine(self.inner.installation_id, self.inner.participant_id);
                write_atomic(
                    &self.inner.path,
                    &serde_json::to_vec_pretty(&file).map_err(|_| FenceError::Corrupt)?,
                )?;
                write_atomic(&marker, b"1\n")?;
                Ok(())
            }
            Err(error) => Err(FenceError::Io(error)),
        }
    }

    pub fn begin(&self, identity: &FenceIdentity) -> Result<FenceStatus, FenceError> {
        self.begin_inner(identity, None)
    }

    pub fn begin_with_binding(
        &self,
        identity: &FenceIdentity,
        binding: &FenceBinding,
    ) -> Result<FenceStatus, FenceError> {
        validate_binding(binding)?;
        self.begin_inner(identity, Some(binding.clone()))
    }

    fn begin_inner(
        &self,
        identity: &FenceIdentity,
        binding: Option<FenceBinding>,
    ) -> Result<FenceStatus, FenceError> {
        if identity.installation_id.is_nil()
            || identity.participant_id.is_nil()
            || identity.operation_id.is_nil()
            || identity.round == 0
        {
            return Err(FenceError::WrongOwner);
        }
        if !self.inner.managed
            || identity.installation_id != self.inner.installation_id
            || identity.participant_id != self.inner.participant_id
        {
            return Err(FenceError::WrongOwner);
        }
        if let Some(binding) = &binding {
            validate_binding(binding)?;
        }
        let _guard = self.inner.lock.lock().unwrap_or_else(|p| p.into_inner());
        let _file_lock = FileLock::acquire(&self.inner.path, true)?;
        let mut file = self.read_scoped_locked()?.ok_or(FenceError::Corrupt)?;
        if file.last_round > 0 && identity.round < file.last_round {
            return Err(FenceError::Stale);
        }
        if identity.round == file.last_round {
            if file.active && file.last_operation_id == Some(identity.operation_id) {
                if file.binding.as_ref() != binding.as_ref() {
                    return Err(FenceError::BindingMismatch);
                }
                return Ok(self.status_for(Some(&file)));
            }
            return Err(FenceError::Stale);
        }
        // Непривязанный локальный путь не заменяет уже привязанный запрет:
        // иначе активный bound-запрет можно было бы перекрыть и снять старым API.
        if binding.is_none() && file.binding.is_some() {
            return Err(FenceError::BindingMismatch);
        }
        let (mut issued, mut unknown_jobs) = capture_jobs(&self.inner.data_dir)?;
        let previous_active = file.active;
        if previous_active {
            merge_previous_evidence(&self.inner.data_dir, &file, &mut issued, &mut unknown_jobs)?;
        }
        let expected = self.observer_configured() || (file.active && file.lease_observer_expected);
        let observed = if file.active && file.lease_observer_expected && !self.observer_configured()
        {
            None
        } else {
            self.current_leases()
        };
        let lost = (file.active && file.lease_observation_lost) || (expected && observed.is_none());
        let mut issued_leases = observed.unwrap_or_default();
        if previous_active {
            issued_leases.extend(file.issued_leases.iter().cloned());
        }
        normalize_leases(&mut issued_leases)?;
        let mut issued_fallbacks = live_fallbacks(&self.inner.path)?;
        if previous_active {
            for record in &file.issued_fallbacks {
                if process_alive(record.pid, record.start_ticks)
                    && !issued_fallbacks.iter().any(|known| {
                        known.pid == record.pid && known.start_ticks == record.start_ticks
                    })
                {
                    issued_fallbacks.push(record.clone());
                }
            }
        }
        issued_fallbacks.sort_by_key(|record| (record.pid, record.start_ticks));
        if issued_fallbacks.len() > MAX_ISSUED {
            return Err(FenceError::Corrupt);
        }
        file.aborted_without_begin = false;
        file.active = true;
        file.last_operation_id = Some(identity.operation_id);
        file.binding = binding;
        file.last_round = identity.round;
        file.process_generation = Some(self.inner.process_generation);
        file.lease_generation = Some(self.lease_generation());
        file.issued = issued;
        file.unknown_jobs = unknown_jobs;
        file.issued_leases = issued_leases;
        file.issued_fallbacks = issued_fallbacks;
        file.lease_observer_expected = expected;
        file.lease_observation_lost = lost;
        self.write_locked(&file)?;
        Ok(self.status_for(Some(&file)))
    }

    pub fn drain(&self) -> Result<FenceStatus, FenceError> {
        let _guard = self.inner.lock.lock().unwrap_or_else(|p| p.into_inner());
        let _file_lock = FileLock::acquire(&self.inner.path, false)?;
        let file = self.read_scoped_locked()?;
        match file {
            None => Ok(FenceStatus {
                state: FenceState::Open,
                drain: DrainState::Open,
                identity: None,
                last_round: 0,
                process_generation: self.inner.process_generation,
                lease_generation: self.lease_generation(),
                bound_process_generation: None,
                bound_lease_generation: None,
                last_operation_id: None,
                binding: None,
                pending_jobs: Vec::new(),
                unknown_jobs: 0,
                pending_leases: 0,
                pending_fallbacks: 0,
            }),
            Some(file) => {
                let status = self.status_for(Some(&file));
                if status.state == FenceState::Corrupt {
                    Err(FenceError::Corrupt)
                } else {
                    Ok(status)
                }
            }
        }
    }

    pub fn status(&self) -> FenceStatus {
        let _guard = self.inner.lock.lock().unwrap_or_else(|p| p.into_inner());
        if FileLock::acquire(&self.inner.path, false).is_err() {
            return self.corrupt_status();
        }
        match self.read_scoped_locked() {
            Ok(file) => self.status_for(file.as_ref()),
            Err(_) => self.corrupt_status(),
        }
    }

    pub fn status_bound(
        &self,
        identity: &FenceIdentity,
        binding: &FenceBinding,
    ) -> Result<FenceStatus, FenceError> {
        if identity.installation_id.is_nil()
            || identity.participant_id.is_nil()
            || identity.operation_id.is_nil()
            || identity.round == 0
            || !self.inner.managed
            || identity.installation_id != self.inner.installation_id
            || identity.participant_id != self.inner.participant_id
        {
            return Err(FenceError::WrongOwner);
        }
        validate_binding(binding)?;
        let _guard = self.inner.lock.lock().unwrap_or_else(|p| p.into_inner());
        let file = self.read_scoped_locked()?.ok_or(FenceError::Corrupt)?;
        if file.aborted_without_begin
            || file.last_round != identity.round
            || file.last_operation_id != Some(identity.operation_id)
        {
            return Err(FenceError::Stale);
        }
        if file.binding.as_ref() != Some(binding) {
            return Err(FenceError::BindingMismatch);
        }
        Ok(self.status_for(Some(&file)))
    }

    pub fn release_bound(
        &self,
        release: &FenceRelease,
        binding: &FenceBinding,
        proof: &str,
    ) -> Result<FenceStatus, FenceError> {
        let identity = &release.identity;
        if identity.installation_id.is_nil()
            || identity.participant_id.is_nil()
            || identity.operation_id.is_nil()
            || identity.round == 0
        {
            return Err(FenceError::WrongOwner);
        }
        if !self.inner.managed
            || identity.installation_id != self.inner.installation_id
            || identity.participant_id != self.inner.participant_id
        {
            return Err(FenceError::WrongOwner);
        }
        validate_binding(binding)?;
        if !canterlot_proto::job_quiet::any_release_proof_matches_scope(
            proof,
            &binding.scope_digest,
        ) {
            return Err(FenceError::ProofMismatch);
        }
        let _guard = self.inner.lock.lock().unwrap_or_else(|p| p.into_inner());
        let _file_lock = FileLock::acquire(&self.inner.path, true)?;
        let mut file = self.read_scoped_locked()?.ok_or(FenceError::Corrupt)?;
        if release.process_generation != self.inner.process_generation
            || release.lease_generation != self.lease_generation()
        {
            return Err(FenceError::GenerationMismatch);
        }
        let abort =
            canterlot_proto::job_quiet::release_proof_matches_scope(proof, &binding.scope_digest);
        // Отмена могла обогнать первый BEGIN. Под тем же замком сохраняем
        // верхнюю границу раунда до ответа, не затрагивая чужой активный запрет.
        if !file.active && identity.round > file.last_round && abort {
            file.last_round = identity.round;
            file.last_operation_id = Some(identity.operation_id);
            file.binding = Some(binding.clone());
            file.aborted_without_begin = true;
            self.write_locked(&file)?;
            return Ok(self.status_for(Some(&file)));
        }
        if file.aborted_without_begin && !abort {
            return Err(FenceError::ProofMismatch);
        }
        if file.last_operation_id != Some(identity.operation_id)
            || file.last_round != identity.round
        {
            return Err(FenceError::Stale);
        }
        let Some(stored) = &file.binding else {
            return Err(FenceError::BindingMismatch);
        };
        if stored != binding {
            return Err(FenceError::BindingMismatch);
        }
        if !canterlot_proto::job_quiet::any_release_proof_matches_scope(proof, &stored.scope_digest)
        {
            return Err(FenceError::ProofMismatch);
        }
        if !file.active {
            return Ok(self.status_for(Some(&file)));
        }
        let current = self.status_for(Some(&file));
        if current.drain == DrainState::Unknown {
            return Err(FenceError::Corrupt);
        }
        if current.drain != DrainState::Drained {
            return Err(FenceError::NotDrained);
        }
        file.active = false;
        file.process_generation = None;
        file.lease_generation = None;
        file.issued.clear();
        file.unknown_jobs.clear();
        file.issued_leases.clear();
        file.issued_fallbacks.clear();
        file.lease_observer_expected = false;
        file.lease_observation_lost = false;
        self.write_locked(&file)?;
        Ok(self.status_for(Some(&file)))
    }

    pub fn release(&self, release: &FenceRelease) -> Result<FenceStatus, FenceError> {
        let identity = &release.identity;
        if identity.installation_id.is_nil()
            || identity.participant_id.is_nil()
            || identity.operation_id.is_nil()
            || identity.round == 0
        {
            return Err(FenceError::WrongOwner);
        }
        if !self.inner.managed
            || identity.installation_id != self.inner.installation_id
            || identity.participant_id != self.inner.participant_id
        {
            return Err(FenceError::WrongOwner);
        }
        let _guard = self.inner.lock.lock().unwrap_or_else(|p| p.into_inner());
        let _file_lock = FileLock::acquire(&self.inner.path, true)?;
        let mut file = self.read_scoped_locked()?.ok_or(FenceError::Corrupt)?;
        if file.binding.is_some() {
            return Err(FenceError::BindingMismatch);
        }
        if !file.active {
            return Err(FenceError::Stale);
        }
        if file.last_operation_id != Some(identity.operation_id)
            || file.last_round != identity.round
        {
            return Err(FenceError::Stale);
        }
        if release.process_generation != self.inner.process_generation
            || release.lease_generation != self.lease_generation()
        {
            return Err(FenceError::GenerationMismatch);
        }
        let current = self.status_for(Some(&file));
        if current.drain == DrainState::Unknown {
            return Err(FenceError::Corrupt);
        }
        if current.drain != DrainState::Drained {
            return Err(FenceError::NotDrained);
        }
        file.active = false;
        file.process_generation = None;
        file.lease_generation = None;
        file.issued.clear();
        file.unknown_jobs.clear();
        file.issued_leases.clear();
        file.issued_fallbacks.clear();
        file.lease_observer_expected = false;
        file.lease_observation_lost = false;
        self.write_locked(&file)?;
        Ok(self.status_for(Some(&file)))
    }

    fn read_scoped_locked(&self) -> Result<Option<FenceFile>, FenceError> {
        let file = load_at(&self.inner.path)?;
        if self.inner.managed && file.is_none() {
            return Err(FenceError::Corrupt);
        }
        if self.inner.managed
            && let Some(file) = &file
            && (file.installation_id != self.inner.installation_id
                || file.participant_id != self.inner.participant_id)
        {
            return Err(FenceError::Corrupt);
        }
        Ok(file)
    }

    fn write_locked(&self, file: &FenceFile) -> Result<(), FenceError> {
        file.validate()?;
        let bytes = serde_json::to_vec_pretty(file).map_err(|_| FenceError::Corrupt)?;
        write_atomic(&self.inner.path, &bytes)?;
        Ok(())
    }

    /// `Some` — положительное наблюдение (пустой список, если сервер аренды не настроен);
    /// `None` — настроенный наблюдатель пропал, тишина по нему не доказывается.
    fn current_leases(&self) -> Option<Vec<IssuedLease>> {
        let observer = self
            .inner
            .lease_observer
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        match &observer.slot {
            Some(slot) => (slot.callback)(),
            None if observer.seen => None,
            None => Some(Vec::new()),
        }
    }

    fn corrupt_status(&self) -> FenceStatus {
        FenceStatus {
            state: FenceState::Corrupt,
            drain: DrainState::Corrupt,
            identity: None,
            last_round: 0,
            process_generation: self.inner.process_generation,
            lease_generation: self.lease_generation(),
            bound_process_generation: None,
            bound_lease_generation: None,
            last_operation_id: None,
            binding: None,
            pending_jobs: Vec::new(),
            unknown_jobs: 0,
            pending_leases: 0,
            pending_fallbacks: 0,
        }
    }

    fn status_for(&self, file: Option<&FenceFile>) -> FenceStatus {
        let process_generation = self.inner.process_generation;
        let lease_generation = self.lease_generation();
        let Some(file) = file else {
            return FenceStatus {
                state: FenceState::Open,
                drain: DrainState::Open,
                identity: None,
                last_round: 0,
                process_generation,
                lease_generation,
                bound_process_generation: None,
                bound_lease_generation: None,
                last_operation_id: None,
                binding: None,
                pending_jobs: Vec::new(),
                unknown_jobs: 0,
                pending_leases: 0,
                pending_fallbacks: 0,
            };
        };
        if !file.active {
            return FenceStatus {
                state: FenceState::Open,
                drain: DrainState::Open,
                identity: None,
                last_round: file.last_round,
                process_generation,
                lease_generation,
                bound_process_generation: None,
                bound_lease_generation: None,
                last_operation_id: file.last_operation_id,
                binding: file.binding.clone(),
                pending_jobs: Vec::new(),
                unknown_jobs: 0,
                pending_leases: 0,
                pending_fallbacks: 0,
            };
        }
        let mut pending_jobs = Vec::new();
        let mut unknown = 0usize;
        let mut done_lease_pids = HashSet::new();
        for attempt in &file.issued {
            match attempt_status(&self.inner.data_dir, attempt) {
                AttemptStatus::Done => {
                    let dir = state::attempt_dir(
                        &self.inner.data_dir,
                        &attempt.job_id.to_string(),
                        attempt.attempt,
                    );
                    if let Ok(Some(leader)) = state::read_leader_bounded(&dir) {
                        done_lease_pids.insert((leader.pid, leader.start_ticks));
                    }
                }
                AttemptStatus::Pending => pending_jobs.push(attempt.clone()),
                AttemptStatus::Unknown => unknown += 1,
            }
        }
        for item in &file.unknown_jobs {
            if !unknown_resolved(
                file.binding.is_some(),
                &self.inner.data_dir,
                item.job_id,
                item.attempt,
            ) {
                unknown += 1;
            }
        }
        let observation = if file.lease_observer_expected && !self.observer_configured() {
            None
        } else {
            self.current_leases()
        };
        let observer_lost = file.lease_observation_lost || observation.is_none();
        let mut lease_keys = HashSet::new();
        if let Some(leases) = observation {
            for lease in leases {
                lease_keys.insert((
                    lease.wrapper_pid,
                    lease.start_ticks,
                    lease.kind,
                    lease.requested_at_ms,
                ));
            }
        }
        for lease in &file.issued_leases {
            if process_alive(lease.wrapper_pid, lease.start_ticks)
                && !done_lease_pids.contains(&(lease.wrapper_pid, lease.start_ticks))
            {
                lease_keys.insert((
                    lease.wrapper_pid,
                    lease.start_ticks,
                    lease.kind.clone(),
                    lease.requested_at_ms,
                ));
            }
        }
        let pending_leases = lease_keys.len();
        let pending_fallbacks = file
            .issued_fallbacks
            .iter()
            .filter(|record| process_alive(record.pid, record.start_ticks))
            .count();
        let drain = if unknown > 0 || observer_lost {
            DrainState::Unknown
        } else if !pending_jobs.is_empty() || pending_leases > 0 || pending_fallbacks > 0 {
            DrainState::Pending
        } else {
            DrainState::Drained
        };
        FenceStatus {
            state: FenceState::Closed,
            drain,
            identity: Some(FenceIdentity {
                installation_id: file.installation_id,
                participant_id: file.participant_id,
                operation_id: file.last_operation_id.unwrap_or(Uuid::nil()),
                round: file.last_round,
            }),
            last_round: file.last_round,
            process_generation,
            lease_generation,
            bound_process_generation: file.process_generation,
            bound_lease_generation: file.lease_generation,
            last_operation_id: file.last_operation_id,
            binding: file.binding.clone(),
            pending_jobs,
            unknown_jobs: unknown,
            pending_leases,
            pending_fallbacks,
        }
    }

    pub(crate) fn lock_admission(&self) -> Result<FenceGuard<'_>, FenceError> {
        let guard = self
            .inner
            .lock
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let file_lock = FileLock::acquire(&self.inner.path, false)?;
        Ok(FenceGuard {
            fence: self,
            _guard: guard,
            _file_lock: file_lock,
        })
    }
}

pub(crate) struct FenceGuard<'a> {
    fence: &'a AdmissionFence,
    _guard: MutexGuard<'a, ()>,
    _file_lock: Option<FileLock>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum JobAdmission {
    Open,
    Prior,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct LeaseRequest {
    pub wrapper_pid: u32,
    pub start_ticks: u64,
    pub kind: String,
    pub requested_at_ms: u64,
}

impl FenceGuard<'_> {
    pub(crate) fn job_start(
        &self,
        attempt: Option<&IssuedAttempt>,
    ) -> Result<JobAdmission, FenceError> {
        match self.fence.read_scoped_locked()? {
            None => Ok(JobAdmission::Open),
            Some(file) if !file.active => Ok(JobAdmission::Open),
            Some(file) => match attempt {
                Some(attempt) if file.issued.iter().any(|known| known == attempt) => {
                    Ok(JobAdmission::Prior)
                }
                _ => Err(FenceError::Closed),
            },
        }
    }

    pub(crate) fn admit_lease_request(&self, request: &LeaseRequest) -> Result<(), FenceError> {
        match self.fence.read_scoped_locked()? {
            None => Ok(()),
            Some(file) if !file.active => Ok(()),
            Some(file) => {
                if file.issued_leases.iter().any(|lease| {
                    lease.wrapper_pid == request.wrapper_pid
                        && lease.start_ticks == request.start_ticks
                        && lease.kind == request.kind
                        && lease.requested_at_ms == request.requested_at_ms
                }) {
                    return Ok(());
                }
                for attempt in file
                    .issued
                    .iter()
                    .filter(|attempt| attempt.lease == request.kind)
                {
                    let dir = state::attempt_dir(
                        &self.fence.inner.data_dir,
                        &attempt.job_id.to_string(),
                        attempt.attempt,
                    );
                    let Ok(Some(spec)) = state::read_json_bounded::<Spec>(
                        &dir.join(state::SPEC),
                        state::MAX_SPEC_EVIDENCE_BYTES,
                    ) else {
                        continue;
                    };
                    if issued_from_spec(&spec).as_ref() != Some(attempt) {
                        continue;
                    }
                    if let Ok(Some(leader)) = state::read_leader_bounded(&dir)
                        && leader.pid == request.wrapper_pid
                        && leader.start_ticks == request.start_ticks
                    {
                        return Ok(());
                    }
                }
                Err(FenceError::Closed)
            }
        }
    }
}

pub(crate) fn issued_from_spec(spec: &Spec) -> Option<IssuedAttempt> {
    let job_id = Uuid::parse_str(&spec.job_id).ok()?;
    let command_id = Uuid::parse_str(&spec.command_id).ok()?;
    if job_id.is_nil()
        || command_id.is_nil()
        || spec.attempt == 0
        || !["none", "build", "gate"].contains(&spec.lease.as_str())
    {
        return None;
    }
    Some(IssuedAttempt {
        job_id,
        attempt: spec.attempt,
        command_id,
        dispatch_attempt: spec.dispatch_attempt,
        lease: spec.lease.clone(),
    })
}

pub(crate) fn issued_attempt_from_spec(spec: &Spec) -> Option<IssuedAttempt> {
    issued_from_spec(spec)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum AttemptAdmission {
    Open,
    Prior,
}

/// Разрешение оболочке отдельного процесса: файл читается атомарно; отсутствие файла и
/// отметки — неуправляемый старый путь, повреждение — отказ.
pub(crate) fn attempt_admission_at(
    path: &Path,
    attempt: &IssuedAttempt,
) -> Result<AttemptAdmission, FenceError> {
    let _lock = FileLock::acquire(path, false)?;
    match load_at(path)? {
        None => Ok(AttemptAdmission::Open),
        Some(file) if !file.active => Ok(AttemptAdmission::Open),
        Some(file) if file.issued.iter().any(|known| known == attempt) => {
            Ok(AttemptAdmission::Prior)
        }
        Some(_) => Err(FenceError::Closed),
    }
}

fn load_at(path: &Path) -> Result<Option<FenceFile>, FenceError> {
    let marker = marker_path(path);
    match fs::symlink_metadata(path) {
        Ok(meta) => {
            if !meta.file_type().is_file() || meta.file_type().is_symlink() {
                return Err(FenceError::Corrupt);
            }
            let marker_meta = match fs::symlink_metadata(&marker) {
                Ok(meta) => meta,
                Err(_) => return Err(FenceError::Corrupt),
            };
            if !marker_meta.file_type().is_file() || marker_meta.file_type().is_symlink() {
                return Err(FenceError::Corrupt);
            }
            if fs::read(&marker).map_err(|_| FenceError::Corrupt)? != b"1\n" {
                return Err(FenceError::Corrupt);
            }
            let bytes = fs::read(path).map_err(|_| FenceError::Corrupt)?;
            let file: FenceFile =
                serde_json::from_slice(&bytes).map_err(|_| FenceError::Corrupt)?;
            file.validate()?;
            Ok(Some(file))
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            match fs::symlink_metadata(&marker) {
                Ok(_) => Err(FenceError::Corrupt),
                Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
                Err(error) => Err(FenceError::Io(error)),
            }
        }
        Err(error) => Err(FenceError::Io(error)),
    }
}

fn read_file_unchecked(path: &Path) -> Result<FenceFile, FenceError> {
    let meta = fs::symlink_metadata(path).map_err(|_| FenceError::Corrupt)?;
    if !meta.file_type().is_file() || meta.file_type().is_symlink() {
        return Err(FenceError::Corrupt);
    }
    let bytes = fs::read(path).map_err(|_| FenceError::Corrupt)?;
    let file: FenceFile = serde_json::from_slice(&bytes).map_err(|_| FenceError::Corrupt)?;
    file.validate()?;
    Ok(file)
}

fn write_atomic(path: &Path, bytes: &[u8]) -> Result<(), FenceError> {
    let parent = path.parent().ok_or(FenceError::Corrupt)?;
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or(FenceError::Corrupt)?;
    let temporary = parent.join(format!(".{name}.{}.tmp", Uuid::now_v7()));
    let result = (|| -> io::Result<()> {
        let mut file = fs::File::options()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&temporary)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        drop(file);
        fs::rename(&temporary, path)?;
        fs::File::open(parent)?.sync_all()?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    result.map_err(FenceError::Io)
}

fn spec_matches_directory(dir: &Path, job_id: Uuid, attempt: u32) -> bool {
    matches!(
        state::read_json_bounded::<Spec>(
            &dir.join(state::SPEC),
            state::MAX_SPEC_EVIDENCE_BYTES,
        ),
        Ok(Some(spec))
            if issued_from_spec(&spec)
                .is_some_and(|item| item.job_id == job_id && item.attempt == attempt)
    )
}

#[cfg(test)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CaptureIoFault {
    JobEntry,
    JobFileType,
    AttemptEntry,
    AttemptFileType,
}

#[cfg(test)]
thread_local! {
    static CAPTURE_IO_FAULT: std::cell::RefCell<Option<CaptureIoFault>> =
        const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
fn arm_capture_io_fault(site: CaptureIoFault) {
    CAPTURE_IO_FAULT.with(|slot| *slot.borrow_mut() = Some(site));
}

#[cfg(test)]
fn clear_capture_io_fault() {
    CAPTURE_IO_FAULT.with(|slot| *slot.borrow_mut() = None);
}

#[cfg(test)]
fn faulted_capture_io<T>(site: CaptureIoFault, result: io::Result<T>) -> io::Result<T> {
    let armed = CAPTURE_IO_FAULT.with(|slot| {
        let mut slot = slot.borrow_mut();
        if *slot == Some(site) {
            *slot = None;
            true
        } else {
            false
        }
    });
    if armed {
        Err(io::Error::other("injected capture io fault"))
    } else {
        result
    }
}

fn capture_jobs(data_dir: &Path) -> Result<(Vec<IssuedAttempt>, Vec<IssuedUnknown>), FenceError> {
    let root = state::jobs_root(data_dir);
    let mut issued = Vec::new();
    let mut unknown = Vec::new();
    let mut issued_keys = HashSet::new();
    let mut unknown_keys = HashSet::new();
    match fs::symlink_metadata(&root) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok((issued, unknown)),
        Err(error) => return Err(FenceError::Io(error)),
        Ok(meta) if !meta.file_type().is_dir() => return Ok((issued, unknown)),
        Ok(_) => {}
    }
    let entries = fs::read_dir(&root).map_err(FenceError::Io)?;
    let mut entries_seen = 0usize;
    let mut attempts_seen = 0usize;
    for entry in entries {
        entries_seen += 1;
        if entries_seen > MAX_EVIDENCE_ENTRIES {
            return Err(FenceError::Corrupt);
        }
        #[cfg(test)]
        let entry = faulted_capture_io(CaptureIoFault::JobEntry, entry);
        let entry = entry?;
        let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        let Some(job_id) = state::canonical_job_id(&name) else {
            continue;
        };
        if name != job_id {
            continue;
        }
        let kind = entry.file_type();
        #[cfg(test)]
        let kind = faulted_capture_io(CaptureIoFault::JobFileType, kind);
        let kind = kind?;
        if !kind.is_dir() {
            continue;
        }
        let parsed_job = Uuid::parse_str(&job_id).map_err(|_| FenceError::Corrupt)?;
        let attempts = fs::read_dir(entry.path()).map_err(FenceError::Io)?;
        for attempt in attempts {
            entries_seen += 1;
            if entries_seen > MAX_EVIDENCE_ENTRIES {
                return Err(FenceError::Corrupt);
            }
            #[cfg(test)]
            let attempt = faulted_capture_io(CaptureIoFault::AttemptEntry, attempt);
            let attempt = attempt?;
            let Some(name) = attempt.file_name().to_str().map(str::to_owned) else {
                continue;
            };
            let kind = attempt.file_type();
            #[cfg(test)]
            let kind = faulted_capture_io(CaptureIoFault::AttemptFileType, kind);
            let kind = kind?;
            if !kind.is_dir() {
                continue;
            }
            let Ok(number) = name.parse::<u32>() else {
                continue;
            };
            if number == 0 || number.to_string() != name {
                continue;
            }
            attempts_seen += 1;
            if attempts_seen > MAX_EVIDENCE_ATTEMPTS {
                return Err(FenceError::Corrupt);
            }
            let dir = attempt.path();
            let result = dir.join(state::RESULT);
            let result_present = match fs::symlink_metadata(&result) {
                Ok(meta) => Some(meta),
                Err(error) if error.kind() == io::ErrorKind::NotFound => None,
                Err(_) => return Err(FenceError::Corrupt),
            };
            let completed = result_present.as_ref().is_some_and(|meta| {
                meta.file_type().is_file()
                    && matches!(
                        state::read_json_bounded::<state::Finished>(
                            &result,
                            state::MAX_RESULT_EVIDENCE_BYTES,
                        ),
                        Ok(Some(_))
                    )
                    && spec_matches_directory(&dir, parsed_job, number)
            });
            if completed {
                continue;
            }
            let key = (parsed_job, number);
            if result_present.is_some() {
                if unknown_keys.insert(key) {
                    if unknown.len() >= MAX_ISSUED {
                        return Err(FenceError::Corrupt);
                    }
                    unknown.push(IssuedUnknown {
                        job_id: parsed_job,
                        attempt: number,
                    });
                }
                continue;
            }
            match state::read_json_bounded::<Spec>(
                &dir.join(state::SPEC),
                state::MAX_SPEC_EVIDENCE_BYTES,
            ) {
                Ok(Some(spec)) => match issued_from_spec(&spec) {
                    Some(item) if item.job_id == parsed_job && item.attempt == number => {
                        if issued_keys.insert(key) {
                            if issued.len() >= MAX_ISSUED {
                                return Err(FenceError::Corrupt);
                            }
                            issued.push(item);
                        }
                    }
                    _ => {
                        if unknown_keys.insert(key) {
                            if unknown.len() >= MAX_ISSUED {
                                return Err(FenceError::Corrupt);
                            }
                            unknown.push(IssuedUnknown {
                                job_id: parsed_job,
                                attempt: number,
                            });
                        }
                    }
                },
                _ => {
                    if unknown_keys.insert(key) {
                        if unknown.len() >= MAX_ISSUED {
                            return Err(FenceError::Corrupt);
                        }
                        unknown.push(IssuedUnknown {
                            job_id: parsed_job,
                            attempt: number,
                        });
                    }
                }
            }
        }
    }
    issued.sort_by_key(|item| (item.job_id, item.attempt));
    unknown.sort_by_key(|item| (item.job_id, item.attempt));
    Ok((issued, unknown))
}
fn merge_previous_evidence(
    data_dir: &Path,
    previous: &FenceFile,
    issued: &mut Vec<IssuedAttempt>,
    unknown: &mut Vec<IssuedUnknown>,
) -> Result<(), FenceError> {
    let previous_bound = previous.binding.is_some();
    let mut retained_issued = HashSet::new();
    for attempt in &previous.issued {
        let key = (attempt.job_id, attempt.attempt);
        match attempt_status(data_dir, attempt) {
            AttemptStatus::Done => {
                issued.retain(|item| (item.job_id, item.attempt) != key);
                unknown.retain(|item| (item.job_id, item.attempt) != key);
            }
            AttemptStatus::Pending | AttemptStatus::Unknown => {
                // Исходная личность выданной попытки важнее любой новой записи под тем же
                // ключом; она остаётся блокером до точного завершения или восстановления.
                if let Some(existing) = issued
                    .iter_mut()
                    .find(|item| (item.job_id, item.attempt) == key)
                {
                    *existing = attempt.clone();
                } else {
                    if issued.len() >= MAX_ISSUED {
                        return Err(FenceError::Corrupt);
                    }
                    issued.push(attempt.clone());
                }
                unknown.retain(|item| (item.job_id, item.attempt) != key);
                retained_issued.insert(key);
            }
        }
    }
    for item in &previous.unknown_jobs {
        let key = (item.job_id, item.attempt);
        if retained_issued.contains(&key) {
            continue;
        }
        if unknown_resolved(previous_bound, data_dir, item.job_id, item.attempt) {
            continue;
        }
        // Прежняя неизвестность не даёт новой записи под тем же ключом стать
        // авторизованной ранее выданной попыткой.
        issued.retain(|candidate| (candidate.job_id, candidate.attempt) != key);
        if !unknown
            .iter()
            .any(|candidate| (candidate.job_id, candidate.attempt) == key)
        {
            if unknown.len() >= MAX_ISSUED {
                return Err(FenceError::Corrupt);
            }
            unknown.push(item.clone());
        }
    }
    issued.sort_by_key(|item| (item.job_id, item.attempt));
    unknown.sort_by_key(|item| (item.job_id, item.attempt));
    Ok(())
}
fn normalize_leases(leases: &mut Vec<IssuedLease>) -> Result<(), FenceError> {
    leases.sort_by_key(|lease| {
        (
            lease.wrapper_pid,
            lease.start_ticks,
            lease.kind.clone(),
            lease.requested_at_ms,
            lease.lease_id.is_none(),
        )
    });
    leases.dedup_by(|left, right| {
        left.wrapper_pid == right.wrapper_pid
            && left.start_ticks == right.start_ticks
            && left.kind == right.kind
            && left.requested_at_ms == right.requested_at_ms
    });
    if leases.len() > MAX_ISSUED {
        return Err(FenceError::Corrupt);
    }
    Ok(())
}

fn read_fallback_file(path: &Path) -> Result<Option<FallbackFile>, FenceError> {
    let path = fallback_path(path);
    match fs::symlink_metadata(&path) {
        Ok(meta) => {
            if !meta.file_type().is_file() || meta.file_type().is_symlink() {
                return Err(FenceError::Corrupt);
            }
            let bytes = fs::read(&path).map_err(|_| FenceError::Corrupt)?;
            let file: FallbackFile =
                serde_json::from_slice(&bytes).map_err(|_| FenceError::Corrupt)?;
            file.validate()?;
            Ok(Some(file))
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(FenceError::Io(error)),
    }
}

fn live_fallbacks(path: &Path) -> Result<Vec<FallbackRecord>, FenceError> {
    let Some(file) = read_fallback_file(path)? else {
        return Ok(Vec::new());
    };
    let mut live: Vec<_> = file
        .fallbacks
        .into_iter()
        .filter(|record| process_alive(record.pid, record.start_ticks))
        .collect();
    live.sort_by_key(|record| (record.pid, record.start_ticks));
    if live.len() > MAX_ISSUED {
        return Err(FenceError::Corrupt);
    }
    Ok(live)
}

enum AttemptStatus {
    Done,
    Pending,
    Unknown,
}

fn unknown_resolved(bound: bool, data_dir: &Path, job_id: Uuid, attempt: u32) -> bool {
    let dir = state::attempt_dir(data_dir, &job_id.to_string(), attempt);
    let result_ok = matches!(
        state::read_json_bounded::<state::Finished>(
            &dir.join(state::RESULT),
            state::MAX_RESULT_EVIDENCE_BYTES,
        ),
        Ok(Some(_))
    );
    result_ok && (!bound || spec_matches_directory(&dir, job_id, attempt))
}

fn spec_matches_attempt(dir: &Path, attempt: &IssuedAttempt) -> bool {
    matches!(
        state::read_json_bounded::<Spec>(
            &dir.join(state::SPEC),
            state::MAX_SPEC_EVIDENCE_BYTES,
        ),
        Ok(Some(spec)) if issued_from_spec(&spec).as_ref() == Some(attempt)
    )
}

fn attempt_status(data_dir: &Path, attempt: &IssuedAttempt) -> AttemptStatus {
    let dir = state::attempt_dir(data_dir, &attempt.job_id.to_string(), attempt.attempt);
    match fs::symlink_metadata(&dir) {
        Ok(meta) if meta.file_type().is_dir() && !meta.file_type().is_symlink() => {}
        _ => return AttemptStatus::Unknown,
    }
    let result = dir.join(state::RESULT);
    let result_present = match state::read_json_bounded::<state::Finished>(
        &result,
        state::MAX_RESULT_EVIDENCE_BYTES,
    ) {
        Ok(Some(_)) => true,
        Ok(None) => false,
        Err(_) => return AttemptStatus::Unknown,
    };
    if result_present {
        return if spec_matches_attempt(&dir, attempt) {
            AttemptStatus::Done
        } else {
            AttemptStatus::Unknown
        };
    }
    if spec_matches_attempt(&dir, attempt) {
        AttemptStatus::Pending
    } else {
        AttemptStatus::Unknown
    }
}

fn process_alive(pid: u32, start_ticks: u64) -> bool {
    match crate::containment::stat(pid) {
        Ok(stat) => !stat.zombie && stat.member.start_ticks == start_ticks,
        Err(crate::containment::ContainmentError::Io(error))
            if error.kind() == io::ErrorKind::NotFound =>
        {
            false
        }
        Err(_) => true,
    }
}

fn fence_error_text(error: FenceError) -> &'static str {
    match error {
        FenceError::Corrupt => "admission fence is corrupt or unavailable",
        FenceError::Io(_) => "admission fence is unavailable",
        _ => "admission is closed for maintenance",
    }
}

enum ResolvedFence {
    Absent,
    Present(PathBuf),
}

fn resolve_fence() -> Result<ResolvedFence, &'static str> {
    let explicit = std::env::var_os(FENCE_ENV).filter(|value| !value.is_empty());
    if let Some(path) = explicit {
        return Ok(ResolvedFence::Present(PathBuf::from(path)));
    }
    let Some(home) = std::env::var_os("HOME").filter(|value| !value.is_empty()) else {
        return Ok(ResolvedFence::Absent);
    };
    let path = PathBuf::from(home)
        .join(".local/state/canterlot-worker")
        .join(FENCE_FILE);
    if fence_present(&path) {
        Ok(ResolvedFence::Present(path))
    } else {
        Ok(ResolvedFence::Absent)
    }
}

fn process_ancestors(pid: u32) -> Option<Vec<(u32, u64)>> {
    let mut chain = Vec::new();
    let mut seen = HashSet::new();
    let mut current = pid;
    while current > 0 && seen.insert(current) && chain.len() < 256 {
        let info = crate::containment::stat(current).ok()?;
        chain.push((info.member.pid, info.member.start_ticks));
        if info.parent == 0 || info.parent == current {
            return Some(chain);
        }
        current = info.parent;
    }
    None
}

fn prior_work_evidence(path: &Path, file: &FenceFile, pid: u32) -> bool {
    let Some(ancestors) = process_ancestors(pid) else {
        return false;
    };
    let Some(data_dir) = path.parent() else {
        return false;
    };
    let holds = |member_pid: u32, start_ticks: u64| {
        ancestors
            .iter()
            .any(|&(pid, ticks)| pid == member_pid && ticks == start_ticks)
            && process_alive(member_pid, start_ticks)
    };
    for attempt in &file.issued {
        let dir = state::attempt_dir(data_dir, &attempt.job_id.to_string(), attempt.attempt);
        if matches!(
            state::read_json_bounded::<state::Finished>(
                &dir.join(state::RESULT),
                state::MAX_RESULT_EVIDENCE_BYTES,
            ),
            Ok(Some(_))
        ) {
            continue;
        }
        let Ok(Some(spec)) = state::read_json_bounded::<Spec>(
            &dir.join(state::SPEC),
            state::MAX_SPEC_EVIDENCE_BYTES,
        ) else {
            continue;
        };
        if issued_from_spec(&spec).as_ref() != Some(attempt) {
            continue;
        }
        let Ok(Some(leader)) = state::read_leader_bounded(&dir) else {
            continue;
        };
        if holds(leader.pid, leader.start_ticks) {
            return true;
        }
    }
    for lease in &file.issued_leases {
        if holds(lease.wrapper_pid, lease.start_ticks) {
            return true;
        }
    }
    for record in &file.issued_fallbacks {
        if holds(record.pid, record.start_ticks) {
            return true;
        }
    }
    false
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CurrentAdmission {
    Open,
    PriorWork,
}

pub(crate) fn current_process_admission() -> Result<CurrentAdmission, &'static str> {
    let path = match resolve_fence()? {
        ResolvedFence::Absent => return Ok(CurrentAdmission::Open),
        ResolvedFence::Present(path) => path,
    };
    if !fence_present(&path) {
        return Err("admission fence is missing");
    }
    let _lock = FileLock::acquire(&path, false).map_err(fence_error_text)?;
    let file = match load_at(&path) {
        Ok(Some(file)) => file,
        Ok(None) => return Err("admission fence is missing"),
        Err(error) => return Err(fence_error_text(error)),
    };
    if !file.active {
        return Ok(CurrentAdmission::Open);
    }
    let held = std::env::var_os(crate::lease::HELD_ENV).is_some_and(|value| !value.is_empty());
    if held && prior_work_evidence(&path, &file, std::process::id()) {
        return Ok(CurrentAdmission::PriorWork);
    }
    Err("admission is closed for maintenance")
}

/// Состояние запрета для клиента без менеджера (обёртка аренды): путь из окружения
/// управляем, отсутствие явного файла или повреждение — отказ; без переменной и
/// стандартного файла — прежний неуправляемый путь.
pub(crate) fn client_fence_check() -> Result<(), &'static str> {
    match current_process_admission() {
        Ok(_) => Ok(()),
        Err(reason) => Err(reason),
    }
}

fn register_fallback_for(pid: u32, start_ticks: u64) -> Result<(), &'static str> {
    let path = match resolve_fence()? {
        ResolvedFence::Absent => return Ok(()),
        ResolvedFence::Present(path) => path,
    };
    if !fence_present(&path) {
        return Err("admission fence is missing");
    }
    let Some(_lock) = FileLock::acquire(&path, true).map_err(fence_error_text)? else {
        return Err("admission fence is missing");
    };
    let file = match load_at(&path) {
        Ok(Some(file)) => file,
        Ok(None) => return Err("admission fence is missing"),
        Err(error) => return Err(fence_error_text(error)),
    };
    if file.active {
        // Гонка open→begin: продолжить можно только уже выданной работе, подтверждённой
        // живым происхождением; новый запуск под закрытым запретом отказывает.
        if prior_work_evidence(&path, &file, pid) {
            return Ok(());
        }
        return Err("admission is closed for maintenance");
    }
    let mut registry = match read_fallback_file(&path).map_err(fence_error_text)? {
        Some(file) => file,
        None => FallbackFile::empty(),
    };
    registry.validate().map_err(fence_error_text)?;
    registry
        .fallbacks
        .retain(|record| process_alive(record.pid, record.start_ticks));
    if registry
        .fallbacks
        .iter()
        .any(|record| record.pid == pid && record.start_ticks == start_ticks)
    {
        return Ok(());
    }
    if registry.fallbacks.len() >= MAX_ISSUED {
        return Err("admission fence is full");
    }
    registry.fallbacks.push(FallbackRecord {
        fallback_id: Uuid::now_v7(),
        pid,
        start_ticks,
    });
    registry.validate().map_err(fence_error_text)?;
    let bytes =
        serde_json::to_vec_pretty(&registry).map_err(|_| "admission fence is unavailable")?;
    write_atomic(&fallback_path(&path), &bytes).map_err(fence_error_text)?;
    Ok(())
}

pub(crate) fn register_fallback_self() -> Result<(), &'static str> {
    let pid = std::process::id();
    let start_ticks =
        crate::containment::start_ticks(pid).map_err(|_| "admission fence is unavailable")?;
    register_fallback_for(pid, start_ticks)
}

fn register_fallback_ancestor(ancestor_pid: u32) -> Result<(), &'static str> {
    if ancestor_pid == 0 {
        return Err("admission fence is unavailable");
    }
    let chain = process_ancestors(std::process::id()).ok_or("admission fence is unavailable")?;
    let Some(&(pid, start_ticks)) = chain.iter().find(|(pid, _)| *pid == ancestor_pid) else {
        return Err("admission fence is unavailable");
    };
    register_fallback_for(pid, start_ticks)
}

/// Скрытая команда для оболочки аренды: единая проверка состояния и регистрация
/// запасного запуска без дублирования схемы в shell/Python.
#[doc(hidden)]
pub fn cli_admission_status() -> Result<&'static str, &'static str> {
    match current_process_admission()? {
        CurrentAdmission::Open => Ok("open"),
        CurrentAdmission::PriorWork => Ok("prior"),
    }
}

#[doc(hidden)]
pub fn cli_admission_register_fallback(pid: Option<u32>) -> Result<(), &'static str> {
    match pid {
        Some(pid) => register_fallback_ancestor(pid),
        None => register_fallback_self(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ids() -> (Uuid, Uuid) {
        (
            Uuid::parse_str("00000000-0000-7000-8000-000000000101").unwrap(),
            Uuid::parse_str("00000000-0000-7000-8000-000000000102").unwrap(),
        )
    }

    #[test]
    fn missing_unmanaged_fence_is_open_but_missing_marker_file_is_corrupt() {
        let dir = tempfile::tempdir().unwrap();
        let fence = AdmissionFence::unmanaged(dir.path());
        assert_eq!(fence.status().state, FenceState::Open);
        assert_eq!(fence.env_path(), None);
        assert!(fence.initialize().is_ok());
        fs::write(marker_path(fence.path()), b"1\n").unwrap();
        assert_eq!(fence.status().state, FenceState::Corrupt);
        assert_eq!(fence.env_path(), Some(fence.path().to_path_buf()));

        let managed_dir = tempfile::tempdir().unwrap();
        let (installation, participant) = ids();
        let managed = AdmissionFence::managed(managed_dir.path(), installation, participant);
        assert_eq!(managed.env_path(), Some(managed.path().to_path_buf()));
        fs::write(managed.path(), b"{broken").unwrap();
        assert_eq!(managed.status().state, FenceState::Corrupt);
        assert_eq!(managed.env_path(), Some(managed.path().to_path_buf()));
    }

    #[test]
    fn corrupted_state_fails_closed_without_overwrite() {
        let dir = tempfile::tempdir().unwrap();
        let (installation, participant) = ids();
        let fence = AdmissionFence::managed(dir.path(), installation, participant);
        fence.initialize().unwrap();
        let garbage = b"{not json";
        fs::write(fence.path(), garbage).unwrap();
        assert!(matches!(fence.initialize(), Err(FenceError::Corrupt)));
        assert_eq!(fs::read(fence.path()).unwrap(), garbage);
        assert_eq!(fence.status().state, FenceState::Corrupt);
        let identity = FenceIdentity::new(
            installation,
            participant,
            Uuid::parse_str("00000000-0000-7000-8000-000000000103").unwrap(),
            1,
        );
        assert!(matches!(fence.begin(&identity), Err(FenceError::Corrupt)));
    }

    fn test_identity(round: u64) -> FenceIdentity {
        let (installation, participant) = ids();
        FenceIdentity::new(
            installation,
            participant,
            Uuid::from_u128(0x1830_0000_0000_7000_8000_0000_0000_1000 + round as u128),
            round,
        )
    }

    fn test_binding(byte: u8) -> FenceBinding {
        FenceBinding {
            restore_generation: Uuid::now_v7(),
            admission_generation: 3,
            scope_digest: canterlot_proto::job_quiet::scope_digest_hex(&[byte; 32]),
        }
    }

    fn managed_at(data: &Path) -> AdmissionFence {
        let (installation, participant) = ids();
        let fence = AdmissionFence::managed(data, installation, participant);
        fence.initialize().unwrap();
        fence
    }

    fn write_pending_attempt(
        data: &Path,
        job_id: Uuid,
        attempt: u32,
        command_id: Uuid,
        dispatch_attempt: u32,
    ) {
        let work = data.parent().unwrap().join("work");
        fs::create_dir_all(&work).unwrap();
        let dir = state::attempt_dir(data, &job_id.to_string(), attempt);
        fs::create_dir_all(&dir).unwrap();
        let spec = Spec {
            job_id: job_id.to_string(),
            attempt,
            command_id: command_id.to_string(),
            dispatch_attempt,
            workdir: work.display().to_string(),
            allowed_roots: vec![work],
            shell: "true".into(),
            env: Vec::new(),
            timeout_seconds: 60,
            lease: "none".into(),
            lease_socket: None,
            log_max_bytes: 1024,
            label: "issued".into(),
        };
        state::write_json(&dir.join(state::SPEC), &spec).unwrap();
    }

    const CAPTURE_IO_SITES: [CaptureIoFault; 4] = [
        CaptureIoFault::JobEntry,
        CaptureIoFault::JobFileType,
        CaptureIoFault::AttemptEntry,
        CaptureIoFault::AttemptFileType,
    ];

    #[test]
    fn capture_begin_propagates_directory_io_errors_and_recovers() {
        for site in CAPTURE_IO_SITES {
            clear_capture_io_fault();
            let dir = tempfile::tempdir().unwrap();
            let data = dir.path().join("data");
            fs::create_dir(&data).unwrap();
            let fence = managed_at(&data);
            let before = fs::read(fence.path()).unwrap();
            let job_id = Uuid::now_v7();
            let command_id = Uuid::now_v7();
            write_pending_attempt(&data, job_id, 1, command_id, 2);
            let identity = test_identity(1);
            let binding = test_binding(0x11);

            arm_capture_io_fault(site);
            let error = fence.begin_with_binding(&identity, &binding).unwrap_err();
            assert!(
                matches!(&error, FenceError::Io(_)),
                "site {site:?} must fail with Io, got {error:?}"
            );
            clear_capture_io_fault();
            assert_eq!(fs::read(fence.path()).unwrap(), before);
            let failed = fence.status();
            assert_eq!(failed.state, FenceState::Open, "site {site:?}");
            assert!(failed.binding.is_none(), "site {site:?}");
            assert_eq!(failed.last_round, 0, "site {site:?}");

            let retried = fence.begin_with_binding(&identity, &binding).unwrap();
            assert_eq!(retried.state, FenceState::Closed, "site {site:?}");
            assert_eq!(retried.drain, DrainState::Pending, "site {site:?}");
            assert!(
                retried.pending_jobs.iter().any(|attempt| {
                    attempt.job_id == job_id
                        && attempt.attempt == 1
                        && attempt.command_id == command_id
                        && attempt.dispatch_attempt == 2
                }),
                "site {site:?} retry must capture valid pending attempt: {:?}",
                retried.pending_jobs
            );
        }
        clear_capture_io_fault();
    }

    #[test]
    fn capture_round_io_error_preserves_active_fence_and_retries_independent_job() {
        for site in CAPTURE_IO_SITES {
            clear_capture_io_fault();
            let dir = tempfile::tempdir().unwrap();
            let data = dir.path().join("data");
            fs::create_dir(&data).unwrap();
            let fence = managed_at(&data);
            let job_a = Uuid::now_v7();
            let command_a = Uuid::now_v7();
            write_pending_attempt(&data, job_a, 1, command_a, 1);
            let round_one = test_identity(1);
            let binding_one = test_binding(0x21);
            let first = fence.begin_with_binding(&round_one, &binding_one).unwrap();
            assert_eq!(first.pending_jobs.len(), 1, "site {site:?}");

            let job_b = Uuid::now_v7();
            let command_b = Uuid::now_v7();
            write_pending_attempt(&data, job_b, 1, command_b, 2);
            let round_two = test_identity(2);
            let binding_two = test_binding(0x22);
            let before = fs::read(fence.path()).unwrap();

            arm_capture_io_fault(site);
            let error = fence
                .begin_with_binding(&round_two, &binding_two)
                .unwrap_err();
            assert!(
                matches!(&error, FenceError::Io(_)),
                "site {site:?} must fail with Io, got {error:?}"
            );
            clear_capture_io_fault();
            assert_eq!(fs::read(fence.path()).unwrap(), before, "site {site:?}");

            let reopened = managed_at(&data);
            let status = reopened.status();
            assert_eq!(status.state, FenceState::Closed, "site {site:?}");
            assert_eq!(status.last_round, 1, "site {site:?}");
            assert_eq!(status.binding.as_ref(), Some(&binding_one), "site {site:?}");
            assert_eq!(status.drain, DrainState::Pending, "site {site:?}");
            assert!(
                status.pending_jobs.iter().any(|attempt| {
                    attempt.job_id == job_a
                        && attempt.attempt == 1
                        && attempt.command_id == command_a
                        && attempt.dispatch_attempt == 1
                }),
                "site {site:?} original evidence must survive: {:?}",
                status.pending_jobs
            );
            assert!(
                status
                    .pending_jobs
                    .iter()
                    .all(|attempt| attempt.job_id != job_b),
                "site {site:?} failed round must not authorize new job: {:?}",
                status.pending_jobs
            );
            let proof_two = canterlot_proto::job_quiet::release_proof(&[0x22; 32]);
            let release_two = FenceRelease {
                identity: round_two.clone(),
                process_generation: reopened.process_generation(),
                lease_generation: reopened.lease_generation(),
            };
            let error = reopened
                .release_bound(&release_two, &binding_two, &proof_two)
                .unwrap_err();
            assert!(
                matches!(&error, FenceError::Stale),
                "site {site:?} failed round must be rejected as stale, got {error:?}"
            );

            let retried = reopened
                .begin_with_binding(&round_two, &binding_two)
                .unwrap();
            assert_eq!(retried.state, FenceState::Closed, "site {site:?}");
            assert_eq!(retried.last_round, 2, "site {site:?}");
            assert_eq!(
                retried.binding.as_ref(),
                Some(&binding_two),
                "site {site:?}"
            );
            assert_eq!(retried.drain, DrainState::Pending, "site {site:?}");
            assert!(
                retried
                    .pending_jobs
                    .iter()
                    .any(|attempt| { attempt.job_id == job_a && attempt.command_id == command_a }),
                "site {site:?} original job must remain captured: {:?}",
                retried.pending_jobs
            );
            assert!(
                retried.pending_jobs.iter().any(|attempt| {
                    attempt.job_id == job_b
                        && attempt.attempt == 1
                        && attempt.command_id == command_b
                        && attempt.dispatch_attempt == 2
                }),
                "site {site:?} independent pending job must be captured on retry: {:?}",
                retried.pending_jobs
            );
        }
        clear_capture_io_fault();
    }
}
