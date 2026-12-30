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

pub fn fence_path(data_dir: &Path) -> PathBuf {
    data_dir.join(FENCE_FILE)
}

fn marker_path(path: &Path) -> PathBuf {
    path.with_extension("managed")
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
    pub pending_jobs: Vec<IssuedAttempt>,
    pub unknown_jobs: usize,
    pub pending_leases: usize,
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
    #[error("release generations do not match the current worker")]
    GenerationMismatch,
    #[error("issued attempts are not drained yet")]
    NotDrained,
    #[error("admission fence I/O failed: {0}")]
    Io(#[from] io::Error),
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
    last_operation_id: Option<Uuid>,
    last_round: u64,
    process_generation: Option<Uuid>,
    lease_generation: Option<Uuid>,
    issued: Vec<IssuedAttempt>,
    unknown_jobs: Vec<IssuedUnknown>,
    issued_leases: Vec<IssuedLease>,
}

impl FenceFile {
    fn pristine(installation_id: Uuid, participant_id: Uuid) -> Self {
        Self {
            version: FENCE_VERSION,
            installation_id,
            participant_id,
            active: false,
            last_operation_id: None,
            last_round: 0,
            process_generation: None,
            lease_generation: None,
            issued: Vec::new(),
            unknown_jobs: Vec::new(),
            issued_leases: Vec::new(),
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
        {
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
            {
                return Err(FenceError::Corrupt);
            }
        } else if self.last_operation_id.is_none_or(|id| id.is_nil())
            || self.process_generation.is_some()
            || self.lease_generation.is_some()
            || !self.issued.is_empty()
            || !self.unknown_jobs.is_empty()
            || !self.issued_leases.is_empty()
        {
            return Err(FenceError::Corrupt);
        }
        Ok(())
    }
}

type LeaseObserver = Arc<dyn Fn() -> Option<Vec<IssuedLease>> + Send + Sync>;

struct Inner {
    data_dir: PathBuf,
    path: PathBuf,
    installation_id: Uuid,
    participant_id: Uuid,
    managed: bool,
    process_generation: Uuid,
    lease_generation: Mutex<Uuid>,
    lease_observer: Mutex<Option<LeaseObserver>>,
    lock: Arc<Mutex<()>>,
}

#[derive(Clone)]
pub struct AdmissionFence {
    inner: Arc<Inner>,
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
                lease_observer: Mutex::new(None),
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
                lease_observer: Mutex::new(None),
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
        if self.inner.managed || self.inner.path.exists() || self.inner.marker.exists() {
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

    pub(crate) fn attach_lease_observer(&self, observer: LeaseObserver) {
        *self
            .inner
            .lease_observer
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(observer);
    }

    /// Создаёт начальную неактивную запись на чистом каталоге; существующую проверяет и
    /// при необходимости восстанавливает только отметку managed. Повреждённый файл не
    /// перезаписывается.
    pub fn initialize(&self) -> Result<(), FenceError> {
        let _guard = self.inner.lock.lock().unwrap_or_else(|p| p.into_inner());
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
        let mut file = self.read_scoped_locked()?.ok_or(FenceError::Corrupt)?;
        if file.last_round > 0 && identity.round < file.last_round {
            return Err(FenceError::Stale);
        }
        if identity.round == file.last_round {
            if file.active && file.last_operation_id == Some(identity.operation_id) {
                return Ok(self.status_for(Some(&file)));
            }
            return Err(FenceError::Stale);
        }
        let (issued, unknown_jobs) = capture_jobs(&self.inner.data_dir)?;
        let issued_leases = self.lease_snapshot();
        file.active = true;
        file.last_operation_id = Some(identity.operation_id);
        file.last_round = identity.round;
        file.process_generation = Some(self.inner.process_generation);
        file.lease_generation = Some(self.lease_generation());
        file.issued = issued;
        file.unknown_jobs = unknown_jobs;
        file.issued_leases = issued_leases;
        self.write_locked(&file)?;
        Ok(self.status_for(Some(&file)))
    }

    pub fn drain(&self) -> Result<FenceStatus, FenceError> {
        let _guard = self.inner.lock.lock().unwrap_or_else(|p| p.into_inner());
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
                pending_jobs: Vec::new(),
                unknown_jobs: 0,
                pending_leases: 0,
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
        match self.read_scoped_locked() {
            Ok(file) => self.status_for(file.as_ref()),
            Err(_) => self.corrupt_status(),
        }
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
        let mut file = self.read_scoped_locked()?.ok_or(FenceError::Corrupt)?;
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
        let bytes = serde_json::to_vec_pretty(file).map_err(|_| FenceError::Corrupt)?;
        write_atomic(&self.inner.path, &bytes)?;
        Ok(())
    }

    fn lease_snapshot(&self) -> Vec<IssuedLease> {
        self.inner
            .lease_observer
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .as_ref()
            .and_then(|observer| observer())
            .unwrap_or_default()
    }

    fn current_leases(&self) -> Option<Vec<IssuedLease>> {
        self.inner
            .lease_observer
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .as_ref()
            .and_then(|observer| observer())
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
            pending_jobs: Vec::new(),
            unknown_jobs: 0,
            pending_leases: 0,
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
                pending_jobs: Vec::new(),
                unknown_jobs: 0,
                pending_leases: 0,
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
                pending_jobs: Vec::new(),
                unknown_jobs: 0,
                pending_leases: 0,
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
                    if let Some(leader) = state::read_leader(&dir) {
                        done_lease_pids.insert((leader.pid, leader.start_ticks));
                    }
                }
                AttemptStatus::Pending => pending_jobs.push(attempt.clone()),
                AttemptStatus::Unknown => unknown += 1,
            }
        }
        for item in &file.unknown_jobs {
            let dir =
                state::attempt_dir(&self.inner.data_dir, &item.job_id.to_string(), item.attempt);
            if state::read_json::<state::Finished>(&dir.join(state::RESULT)).is_none() {
                unknown += 1;
            }
        }
        let mut lease_keys = HashSet::new();
        if let Some(leases) = self.current_leases() {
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
        let drain = if unknown > 0 {
            DrainState::Unknown
        } else if !pending_jobs.is_empty() || pending_leases > 0 {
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
            pending_jobs,
            unknown_jobs: unknown,
            pending_leases,
        }
    }

    pub(crate) fn lock_admission(&self) -> FenceGuard<'_> {
        let guard = self
            .inner
            .lock
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        FenceGuard {
            fence: self,
            _guard: guard,
        }
    }
}

pub(crate) struct FenceGuard<'a> {
    fence: &'a AdmissionFence,
    _guard: MutexGuard<'a, ()>,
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
                    let Some(spec) = state::read_json::<Spec>(&dir.join(state::SPEC)) else {
                        continue;
                    };
                    if issued_from_spec(&spec).as_ref() != Some(attempt) {
                        continue;
                    }
                    if let Some(leader) = state::read_leader(&dir)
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

fn capture_jobs(data_dir: &Path) -> Result<(Vec<IssuedAttempt>, Vec<IssuedUnknown>), FenceError> {
    let root = state::jobs_root(data_dir);
    let mut issued = Vec::new();
    let mut unknown = Vec::new();
    let entries = match fs::read_dir(&root) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok((issued, unknown)),
        Err(error) => return Err(FenceError::Io(error)),
    };
    for entry in entries {
        let entry = entry.map_err(FenceError::Io)?;
        let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        let Some(job_id) = state::canonical_job_id(&name) else {
            continue;
        };
        if name != job_id || !entry.file_type().map(|kind| kind.is_dir()).unwrap_or(false) {
            continue;
        }
        let attempts = match fs::read_dir(entry.path()) {
            Ok(attempts) => attempts,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(FenceError::Io(error)),
        };
        for attempt in attempts {
            let attempt = attempt.map_err(FenceError::Io)?;
            let Some(number) = attempt
                .file_name()
                .to_str()
                .and_then(|value| value.parse::<u32>().ok())
                .filter(|value| *value > 0)
            else {
                continue;
            };
            if !attempt
                .file_type()
                .map(|kind| kind.is_dir())
                .unwrap_or(false)
            {
                continue;
            }
            let dir = attempt.path();
            if dir.join(state::RESULT).is_file() {
                continue;
            }
            let parsed_job = Uuid::parse_str(&job_id).map_err(|_| FenceError::Corrupt)?;
            match state::read_json::<Spec>(&dir.join(state::SPEC)) {
                Some(spec) => match issued_from_spec(&spec) {
                    Some(item) if item.job_id == parsed_job && item.attempt == number => {
                        issued.push(item)
                    }
                    _ => unknown.push(IssuedUnknown {
                        job_id: parsed_job,
                        attempt: number,
                    }),
                },
                None => unknown.push(IssuedUnknown {
                    job_id: parsed_job,
                    attempt: number,
                }),
            }
        }
    }
    issued.sort_by_key(|item| (item.job_id, item.attempt));
    unknown.sort_by_key(|item| (item.job_id, item.attempt));
    Ok((issued, unknown))
}

enum AttemptStatus {
    Done,
    Pending,
    Unknown,
}

fn attempt_status(data_dir: &Path, attempt: &IssuedAttempt) -> AttemptStatus {
    let dir = state::attempt_dir(data_dir, &attempt.job_id.to_string(), attempt.attempt);
    let result = dir.join(state::RESULT);
    if result.is_file() {
        return if state::read_json::<state::Finished>(&result).is_some() {
            AttemptStatus::Done
        } else {
            AttemptStatus::Unknown
        };
    }
    if !dir.is_dir() {
        return AttemptStatus::Unknown;
    }
    match state::read_json::<Spec>(&dir.join(state::SPEC)) {
        Some(spec) if issued_from_spec(&spec).as_ref() == Some(attempt) => AttemptStatus::Pending,
        _ => AttemptStatus::Unknown,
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

/// Состояние запрета для клиента без менеджера (обёртка аренды): путь из окружения
/// управляем, отсутствие явного файла или повреждение — отказ; без переменной и
/// стандартного файла — прежний неуправляемый путь.
pub(crate) fn client_fence_check() -> Result<(), &'static str> {
    let explicit = std::env::var_os(FENCE_ENV).filter(|value| !value.is_empty());
    let (path, required) = if let Some(path) = explicit {
        (PathBuf::from(path), true)
    } else {
        let Some(home) = std::env::var_os("HOME").filter(|value| !value.is_empty()) else {
            return Ok(());
        };
        (
            PathBuf::from(home)
                .join(".local/state/canterlot-worker")
                .join(FENCE_FILE),
            false,
        )
    };
    match load_at(&path) {
        Ok(Some(file)) if file.active => Err("admission is closed for maintenance"),
        Ok(Some(_)) => Ok(()),
        Ok(None) if required => Err("admission fence is missing"),
        Ok(None) => Ok(()),
        Err(FenceError::Corrupt) => Err("admission fence is corrupt or unavailable"),
        Err(_) => Err("admission fence is unavailable"),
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
        assert!(fence.initialize().is_ok());
        fs::write(marker_path(fence.path()), b"1\n").unwrap();
        assert_eq!(fence.status().state, FenceState::Corrupt);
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
}
