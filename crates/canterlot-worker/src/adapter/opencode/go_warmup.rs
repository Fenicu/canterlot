//! Тёплый запуск и время жизни OpenCode для именованных профилей Go.
//!
//! Модуль отделён от обычного адаптера и от политики конфигурации. Он держит
//! проверенную аренду реестра, последовательно прогревает базу OpenCode для
//! одного поколения и публикует отметку готовности только после штатного
//! завершения прогрева. Все блокировки и отметка лежат в приватном каталоге
//! профиля, поэтому разные процессы видят одно состояние без глобального
//! замка реестра.

use crate::{
    go_profiles::{GoProfileError, GoProfiles, VerifiedGoProfile},
    machine::nofollow,
};
use rustix::{
    fs::{
        AtFlags, FileType, FlockOperation, Mode, OFlags, flock, fstat, mkdirat, openat, statat,
        unlinkat,
    },
    io::Errno,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    fs::File,
    io::{self, Read as _, Write as _},
    os::fd::OwnedFd,
    path::{Component, Path, PathBuf},
    sync::Arc,
};
use uuid::Uuid;

use super::process::DataLayout;

const LIFECYCLE_DIR: &str = ".opencode-lifecycle";
const MARKER_FILE: &str = "marker.json";
const GATE_LOCK: &str = "gate.lock";
const WARMUP_LOCK: &str = "warmup.lock";
const LIFETIME_LOCK: &str = "lifetime.lock";
const DRAIN_LOCK: &str = "drain.lock";
const MARKER_TEMP_PREFIX: &str = ".marker.tmp-";
const MAX_MARKER_BYTES: u64 = 64 * 1024;
const MAX_EXECUTABLE_BYTES: u64 = 512 * 1024 * 1024;
const MAX_VERSION_BYTES: usize = 128;
const LOCK_WAIT_ATTEMPTS: usize = 3000;
const LOCK_RETRY_NANOS: i64 = 10_000_000;

const DIR_FLAGS: OFlags = OFlags::RDONLY
    .union(OFlags::DIRECTORY)
    .union(OFlags::NOFOLLOW)
    .union(OFlags::CLOEXEC);

/// Ошибки локального жизненного цикла OpenCode для именованного Go-профиля.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum GoOpenCodeError {
    HarnessDisabled,
    ProfileMissing,
    RevisionStale,
    ProfileMismatch,
    Source(GoProfileError),
    InvalidIdentity,
    StateInvalid,
    LockTimeout,
    WarmupFailed,
    WarmupAborted,
    WarmupCrashed,
    WarmupChangedDuringRun,
    Draining,
}

impl GoOpenCodeError {
    pub fn code(&self) -> &'static str {
        match self {
            Self::HarnessDisabled => "go_opencode_harness_disabled",
            Self::ProfileMissing => "go_profile_not_found",
            Self::RevisionStale => "go_profile_revision_stale",
            Self::ProfileMismatch => "go_opencode_profile_mismatch",
            Self::Source(error) => (*error).code(),
            Self::InvalidIdentity => "go_opencode_identity_invalid",
            Self::StateInvalid => "go_opencode_state_invalid",
            Self::LockTimeout => "go_opencode_lock_timeout",
            Self::WarmupFailed => "go_opencode_warmup_failed",
            Self::WarmupAborted => "go_opencode_warmup_aborted",
            Self::WarmupCrashed => "go_opencode_warmup_crashed",
            Self::WarmupChangedDuringRun => "go_opencode_warmup_identity_changed",
            Self::Draining => "go_opencode_draining",
        }
    }
}

/// Проверенная аренда реестра, явно привязанная к OpenCode-профилю.
/// Держит точную непрозрачную ревизию реестра и не сводит её к u64.
#[derive(Clone)]
pub struct GoOpenCodeLease {
    verified: Arc<VerifiedGoProfile>,
}

impl GoOpenCodeLease {
    pub fn from_registry(
        profiles: &GoProfiles,
        account: &str,
        profile_id: &str,
        binding_revision: &str,
    ) -> Result<Self, GoOpenCodeError> {
        let verified = profiles
            .acquire_pinned(account, profile_id, binding_revision)
            .map_err(map_profile_error)?;
        if !verified.harnesses().iter().any(|name| name == "opencode") {
            return Err(GoOpenCodeError::HarnessDisabled);
        }
        Ok(Self {
            verified: Arc::new(verified),
        })
    }

    pub fn account(&self) -> &str {
        self.verified.account()
    }

    pub fn profile_id(&self) -> &str {
        self.verified.profile_id()
    }

    pub fn binding_revision(&self) -> &str {
        self.verified.binding_revision()
    }

    pub fn harnesses(&self) -> &[String] {
        self.verified.harnesses()
    }

    pub fn profile_root(&self) -> &Path {
        self.verified.profile_root()
    }

    pub fn key_file(&self) -> &Path {
        self.verified.key_file()
    }

    pub fn read_key_bounded(&self) -> Result<Vec<u8>, GoProfileError> {
        self.verified.read_key_bounded()
    }
}

fn map_profile_error(error: GoProfileError) -> GoOpenCodeError {
    match error {
        GoProfileError::NotFound => GoOpenCodeError::ProfileMissing,
        GoProfileError::RevisionStale => GoOpenCodeError::RevisionStale,
        other => GoOpenCodeError::Source(other),
    }
}

/// Идентичность окружения OpenCode, которую должна подтверждать отметка готовности.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OpenCodeIdentity {
    executable: PathBuf,
    version: String,
    database: PathBuf,
}

impl OpenCodeIdentity {
    pub fn new(
        executable: impl Into<PathBuf>,
        version: impl Into<String>,
        database: impl Into<PathBuf>,
    ) -> Self {
        Self {
            executable: executable.into(),
            version: version.into(),
            database: database.into(),
        }
    }

    pub fn executable(&self) -> &Path {
        &self.executable
    }

    pub fn version(&self) -> &str {
        &self.version
    }

    pub fn database(&self) -> &Path {
        &self.database
    }
}

/// Отметка завершённого прогрева. Не удостоверяет готовность каталога.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReadyMarker {
    profile_id: String,
    binding_revision: String,
    database_instance: String,
    version: String,
    executable_sha256: String,
}

impl ReadyMarker {
    pub fn profile_id(&self) -> &str {
        &self.profile_id
    }

    pub fn binding_revision(&self) -> &str {
        &self.binding_revision
    }

    pub fn database_instance(&self) -> &str {
        &self.database_instance
    }

    pub fn version(&self) -> &str {
        &self.version
    }

    pub fn executable_sha256(&self) -> &str {
        &self.executable_sha256
    }
}

/// Запрос одиночного прогрева; SHA-256 снят с фактического файла бинарника.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WarmupRequest {
    profile_id: String,
    binding_revision: String,
    executable: PathBuf,
    executable_sha256: String,
    version: String,
    database: PathBuf,
}

impl WarmupRequest {
    pub fn profile_id(&self) -> &str {
        &self.profile_id
    }

    pub fn binding_revision(&self) -> &str {
        &self.binding_revision
    }

    pub fn executable(&self) -> &Path {
        &self.executable
    }

    pub fn executable_sha256(&self) -> &str {
        &self.executable_sha256
    }

    pub fn version(&self) -> &str {
        &self.version
    }

    pub fn database(&self) -> &Path {
        &self.database
    }
}

/// Итог одного прогрева. Отметка публикуется только для `Clean`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WarmupOutcome {
    Clean,
    Failed,
    Aborted,
    Crashed,
}

/// Детерминированный шов запуска прогрева для тестов и будущего адаптера.
pub trait WarmupExecutor: Send + Sync {
    fn warmup(&self, request: &WarmupRequest) -> WarmupOutcome;
}

/// Допущенный к работе экземпляр; удерживает аренду реестра и общую
/// lifetime-аренду поколения, пока жив процесс.
pub struct ReadyAdmission {
    marker: ReadyMarker,
    _lifetime: File,
    _lease: GoOpenCodeLease,
}

impl ReadyAdmission {
    pub fn marker(&self) -> &ReadyMarker {
        let _ = (&self._lifetime, &self._lease);
        &self.marker
    }
}

/// Начатый drain: новые старты закрыты, старые держатели завершаются штатно.
pub struct Drain {
    _lease: GoOpenCodeLease,
    lifetime: Option<File>,
    drain_lock: Option<File>,
}

impl Drain {
    pub fn try_wait(&mut self) -> Result<bool, GoOpenCodeError> {
        if self.drain_lock.is_none() {
            return Ok(true);
        }
        let Some(lifetime) = self.lifetime.as_ref() else {
            self.drain_lock = None;
            return Ok(true);
        };
        if !try_flock(lifetime, false)? {
            return Ok(false);
        }
        self.lifetime = None;
        self.drain_lock = None;
        Ok(true)
    }

    pub fn wait(mut self) -> Result<(), GoOpenCodeError> {
        if self.drain_lock.is_none() {
            return Ok(());
        }
        if let Some(lifetime) = self.lifetime.as_ref() {
            flock_wait(lifetime, false)?;
        }
        self.lifetime = None;
        self.drain_lock = None;
        Ok(())
    }
}

/// Координатор прогрева и времени жизни одного профиля.
pub struct GoOpenCodeLifecycle {
    profile_root: PathBuf,
}

struct ValidatedIdentity {
    executable_sha256: String,
    database_instance: Option<String>,
}

struct LifecycleDir {
    fd: OwnedFd,
}

impl LifecycleDir {
    fn open_existing(profile_root: &Path) -> Result<Option<Self>, GoOpenCodeError> {
        let root = open_profile_root(profile_root)?;
        match openat(&root, LIFECYCLE_DIR, DIR_FLAGS, Mode::empty()) {
            Ok(fd) => {
                verify_lifecycle_dir(&fd)?;
                let dir = Self { fd };
                dir.validate_known_entries()?;
                Ok(Some(dir))
            }
            Err(Errno::NOENT) => Ok(None),
            Err(_) => Err(GoOpenCodeError::StateInvalid),
        }
    }

    fn open_or_create(profile_root: &Path) -> Result<Self, GoOpenCodeError> {
        let root = open_profile_root(profile_root)?;
        match openat(&root, LIFECYCLE_DIR, DIR_FLAGS, Mode::empty()) {
            Ok(fd) => {
                verify_lifecycle_dir(&fd)?;
                let dir = Self { fd };
                dir.validate_known_entries()?;
                Ok(dir)
            }
            Err(Errno::NOENT) => {
                match mkdirat(&root, LIFECYCLE_DIR, Mode::from_bits_truncate(0o700)) {
                    Ok(()) | Err(Errno::EXIST) => {}
                    Err(_) => return Err(GoOpenCodeError::StateInvalid),
                }
                nofollow::sync_dir(&root).map_err(|_| GoOpenCodeError::StateInvalid)?;
                let fd = openat(&root, LIFECYCLE_DIR, DIR_FLAGS, Mode::empty())
                    .map_err(|_| GoOpenCodeError::StateInvalid)?;
                verify_lifecycle_dir(&fd)?;
                let dir = Self { fd };
                dir.validate_known_entries()?;
                Ok(dir)
            }
            Err(_) => Err(GoOpenCodeError::StateInvalid),
        }
    }

    fn validate_known_entries(&self) -> Result<(), GoOpenCodeError> {
        for name in [
            MARKER_FILE,
            GATE_LOCK,
            WARMUP_LOCK,
            LIFETIME_LOCK,
            DRAIN_LOCK,
        ] {
            match statat(&self.fd, name, AtFlags::SYMLINK_NOFOLLOW) {
                Ok(stat) if private_regular_stat(&stat) => {}
                Ok(_) => return Err(GoOpenCodeError::StateInvalid),
                Err(Errno::NOENT) => {}
                Err(_) => return Err(GoOpenCodeError::StateInvalid),
            }
        }
        Ok(())
    }
}

impl GoOpenCodeLifecycle {
    pub fn new(profile_root: impl Into<PathBuf>) -> Result<Self, GoOpenCodeError> {
        let profile_root = profile_root.into();
        let root = open_profile_root(&profile_root)?;
        drop(root);
        Ok(Self { profile_root })
    }

    pub fn profile_root(&self) -> &Path {
        &self.profile_root
    }

    pub fn ready_marker(
        &self,
        lease: &GoOpenCodeLease,
        identity: &OpenCodeIdentity,
    ) -> Result<Option<ReadyMarker>, GoOpenCodeError> {
        let validated = self.validate_identity(lease, identity)?;
        let Some(dir) = LifecycleDir::open_existing(&self.profile_root)? else {
            return Ok(None);
        };
        read_marker(&dir, lease, identity, &validated)
    }

    pub fn admit(
        &self,
        lease: &GoOpenCodeLease,
        identity: &OpenCodeIdentity,
        executor: &dyn WarmupExecutor,
    ) -> Result<ReadyAdmission, GoOpenCodeError> {
        self.validate_identity(lease, identity)?;
        let dir = LifecycleDir::open_or_create(&self.profile_root)?;

        let warmup_shared = open_lock_file(&dir, WARMUP_LOCK)?;
        flock_wait(&warmup_shared, true)?;
        let gate = open_lock_file(&dir, GATE_LOCK)?;
        flock_wait(&gate, false)?;
        let drain_guard = open_lock_file(&dir, DRAIN_LOCK)?;
        if !try_flock(&drain_guard, true)? {
            return Err(GoOpenCodeError::Draining);
        }
        let validated_under_shared = self.validate_identity(lease, identity)?;
        if let Some(marker) = read_marker(&dir, lease, identity, &validated_under_shared)? {
            let lifetime = open_lifetime_guard(&self.profile_root)?;
            flock_wait(&lifetime, true)?;
            return Ok(ReadyAdmission {
                marker,
                _lease: lease.clone(),
                _lifetime: lifetime,
            });
        }
        drop(drain_guard);
        drop(gate);
        drop(warmup_shared);

        let warmup_exclusive = open_lock_file(&dir, WARMUP_LOCK)?;
        flock_wait(&warmup_exclusive, false)?;
        let gate = open_lock_file(&dir, GATE_LOCK)?;
        flock_wait(&gate, false)?;
        let drain_guard = open_lock_file(&dir, DRAIN_LOCK)?;
        if !try_flock(&drain_guard, true)? {
            return Err(GoOpenCodeError::Draining);
        }
        let validated_under_exclusive = self.validate_identity(lease, identity)?;
        if let Some(marker) = read_marker(&dir, lease, identity, &validated_under_exclusive)? {
            let lifetime = open_lifetime_guard(&self.profile_root)?;
            flock_wait(&lifetime, true)?;
            return Ok(ReadyAdmission {
                marker,
                _lease: lease.clone(),
                _lifetime: lifetime,
            });
        }
        invalidate_marker(&dir)?;

        let before_warmup = self.validate_identity(lease, identity)?;
        if before_warmup.executable_sha256 != validated_under_exclusive.executable_sha256
            || before_warmup.database_instance != validated_under_exclusive.database_instance
        {
            return Err(GoOpenCodeError::WarmupChangedDuringRun);
        }
        let lifetime_exclusive = open_lifetime_guard(&self.profile_root)?;
        flock_wait(&lifetime_exclusive, false)?;

        let prepared = self.validate_identity(lease, identity)?;
        if prepared.executable_sha256 != before_warmup.executable_sha256
            || prepared.database_instance != before_warmup.database_instance
        {
            return Err(GoOpenCodeError::WarmupChangedDuringRun);
        }
        let request = WarmupRequest {
            profile_id: lease.profile_id().to_owned(),
            binding_revision: lease.binding_revision().to_owned(),
            executable: identity.executable().to_path_buf(),
            executable_sha256: prepared.executable_sha256.clone(),
            version: identity.version().to_owned(),
            database: identity.database().to_path_buf(),
        };
        match executor.warmup(&request) {
            WarmupOutcome::Clean => {}
            WarmupOutcome::Failed => return Err(GoOpenCodeError::WarmupFailed),
            WarmupOutcome::Aborted => return Err(GoOpenCodeError::WarmupAborted),
            WarmupOutcome::Crashed => return Err(GoOpenCodeError::WarmupCrashed),
        }
        let after = self.validate_identity(lease, identity)?;
        if after.executable_sha256 != prepared.executable_sha256 {
            return Err(GoOpenCodeError::WarmupChangedDuringRun);
        }
        let Some(database_instance) = after.database_instance else {
            return Err(GoOpenCodeError::WarmupFailed);
        };
        if let Some(previous) = prepared.database_instance.as_deref()
            && previous != database_instance.as_str()
        {
            return Err(GoOpenCodeError::WarmupChangedDuringRun);
        }
        let marker = ReadyMarker {
            profile_id: lease.profile_id().to_owned(),
            binding_revision: lease.binding_revision().to_owned(),
            database_instance,
            version: identity.version().to_owned(),
            executable_sha256: after.executable_sha256,
        };
        publish_marker(&dir, &marker)?;
        drop(lifetime_exclusive);
        let lifetime = open_lifetime_guard(&self.profile_root)?;
        flock_wait(&lifetime, true)?;
        Ok(ReadyAdmission {
            marker,
            _lease: lease.clone(),
            _lifetime: lifetime,
        })
    }

    pub fn begin_drain(&self, lease: &GoOpenCodeLease) -> Result<Drain, GoOpenCodeError> {
        self.validate_lease_only(lease)?;
        let dir = LifecycleDir::open_or_create(&self.profile_root)?;
        let gate = open_lock_file(&dir, GATE_LOCK)?;
        flock_wait(&gate, false)?;
        let drain_lock = open_lock_file(&dir, DRAIN_LOCK)?;
        if !try_flock(&drain_lock, false)? {
            return Err(GoOpenCodeError::Draining);
        }
        let lifetime = open_lifetime_guard(&self.profile_root)?;
        drop(gate);
        Ok(Drain {
            _lease: lease.clone(),
            lifetime: Some(lifetime),
            drain_lock: Some(drain_lock),
        })
    }

    fn validate_lease_only(&self, lease: &GoOpenCodeLease) -> Result<(), GoOpenCodeError> {
        if lease.profile_root() != self.profile_root.as_path() {
            return Err(GoOpenCodeError::ProfileMismatch);
        }
        if !lease.harnesses().iter().any(|name| name == "opencode") {
            return Err(GoOpenCodeError::HarnessDisabled);
        }
        drop(lease.read_key_bounded().map_err(GoOpenCodeError::Source)?);
        Ok(())
    }

    fn validate_identity(
        &self,
        lease: &GoOpenCodeLease,
        identity: &OpenCodeIdentity,
    ) -> Result<ValidatedIdentity, GoOpenCodeError> {
        self.validate_lease_only(lease)?;
        if !valid_version(identity.version()) {
            return Err(GoOpenCodeError::InvalidIdentity);
        }
        let executable_sha256 = hash_executable(identity.executable())?;
        let database_instance = self.inspect_database(identity.database())?;
        Ok(ValidatedIdentity {
            executable_sha256,
            database_instance,
        })
    }

    fn inspect_database(&self, database: &Path) -> Result<Option<String>, GoOpenCodeError> {
        if !valid_absolute_path(database) {
            return Err(GoOpenCodeError::InvalidIdentity);
        }
        let layout = DataLayout::for_profile(self.profile_root.clone());
        let expected = layout.data_home().join("opencode").join("opencode.db");
        if database != expected.as_path() {
            return Err(GoOpenCodeError::InvalidIdentity);
        }
        let relative = expected
            .strip_prefix(&self.profile_root)
            .map_err(|_| GoOpenCodeError::InvalidIdentity)?;
        let mut names = Vec::new();
        for component in relative.components() {
            let Component::Normal(name) = component else {
                return Err(GoOpenCodeError::InvalidIdentity);
            };
            let Some(name) = name.to_str() else {
                return Err(GoOpenCodeError::InvalidIdentity);
            };
            if name.is_empty() || name.contains('/') {
                return Err(GoOpenCodeError::InvalidIdentity);
            }
            names.push(name);
        }
        let Some((file_name, directories)) = names.split_last() else {
            return Err(GoOpenCodeError::InvalidIdentity);
        };
        let root = open_profile_root(&self.profile_root)?;
        let mut dir_fd = root;
        for directory in directories {
            match openat(&dir_fd, *directory, DIR_FLAGS, Mode::empty()) {
                Ok(fd) => {
                    validate_private_subdir(&fd)?;
                    dir_fd = fd;
                }
                Err(Errno::NOENT) => return Ok(None),
                Err(_) => return Err(GoOpenCodeError::InvalidIdentity),
            }
        }
        let stat = match statat(&dir_fd, *file_name, AtFlags::SYMLINK_NOFOLLOW) {
            Ok(stat) => stat,
            Err(Errno::NOENT) => return Ok(None),
            Err(_) => return Err(GoOpenCodeError::InvalidIdentity),
        };
        validate_database_stat(&stat)?;
        Ok(Some(format!("{}:{}", stat.st_dev, stat.st_ino)))
    }
}

fn open_profile_root(profile_root: &Path) -> Result<OwnedFd, GoOpenCodeError> {
    if !valid_absolute_path(profile_root) {
        return Err(GoOpenCodeError::InvalidIdentity);
    }
    let fd = nofollow::open_dir(profile_root).map_err(|_| GoOpenCodeError::InvalidIdentity)?;
    let stat = fstat(&fd).map_err(|_| GoOpenCodeError::InvalidIdentity)?;
    if FileType::from_raw_mode(stat.st_mode) != FileType::Directory
        || stat.st_uid != current_uid()
        || (stat.st_mode & 0o077) != 0
    {
        return Err(GoOpenCodeError::InvalidIdentity);
    }
    Ok(fd)
}

fn open_lifetime_guard(profile_root: &Path) -> Result<File, GoOpenCodeError> {
    let root = open_profile_root(profile_root)?;
    let root_stat = fstat(&root).map_err(|_| GoOpenCodeError::InvalidIdentity)?;
    let fd = openat(
        &root,
        ".",
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .map_err(|_| GoOpenCodeError::StateInvalid)?;
    let file = File::from(fd);
    let stat = fstat(&file).map_err(|_| GoOpenCodeError::StateInvalid)?;
    if FileType::from_raw_mode(stat.st_mode) != FileType::Directory
        || stat.st_uid != current_uid()
        || (stat.st_mode & 0o077) != 0
        || stat.st_dev != root_stat.st_dev
        || stat.st_ino != root_stat.st_ino
    {
        return Err(GoOpenCodeError::StateInvalid);
    }
    Ok(file)
}

fn verify_lifecycle_dir(fd: &OwnedFd) -> Result<(), GoOpenCodeError> {
    let stat = fstat(fd).map_err(|_| GoOpenCodeError::StateInvalid)?;
    if FileType::from_raw_mode(stat.st_mode) != FileType::Directory
        || stat.st_uid != current_uid()
        || (stat.st_mode & 0o077) != 0
    {
        return Err(GoOpenCodeError::StateInvalid);
    }
    Ok(())
}

fn validate_private_subdir(fd: &OwnedFd) -> Result<(), GoOpenCodeError> {
    let stat = fstat(fd).map_err(|_| GoOpenCodeError::InvalidIdentity)?;
    if FileType::from_raw_mode(stat.st_mode) != FileType::Directory
        || stat.st_uid != current_uid()
        || (stat.st_mode & 0o077) != 0
    {
        return Err(GoOpenCodeError::InvalidIdentity);
    }
    Ok(())
}

fn validate_database_stat(stat: &rustix::fs::Stat) -> Result<(), GoOpenCodeError> {
    if FileType::from_raw_mode(stat.st_mode) != FileType::RegularFile
        || stat.st_uid != current_uid()
        || stat.st_nlink != 1
        || (stat.st_mode & 0o022) != 0
        || (stat.st_mode & 0o600) == 0
    {
        return Err(GoOpenCodeError::InvalidIdentity);
    }
    Ok(())
}

fn current_uid() -> u32 {
    rustix::process::geteuid().as_raw()
}

fn valid_absolute_path(path: &Path) -> bool {
    path.is_absolute()
        && path.file_name().is_some()
        && !path
            .components()
            .any(|part| matches!(part, Component::CurDir | Component::ParentDir))
}

fn valid_version(version: &str) -> bool {
    !version.is_empty()
        && version.len() <= MAX_VERSION_BYTES
        && !version
            .chars()
            .any(|character| character.is_control() || character.is_whitespace())
}

fn private_regular_stat(stat: &rustix::fs::Stat) -> bool {
    let mode = stat.st_mode & 0o777;
    FileType::from_raw_mode(stat.st_mode) == FileType::RegularFile
        && stat.st_uid == current_uid()
        && stat.st_nlink == 1
        && (mode & 0o077) == 0
        && (mode & 0o600) != 0
        && (mode & 0o100) == 0
}

fn open_lock_file(dir: &LifecycleDir, name: &str) -> Result<File, GoOpenCodeError> {
    let base_flags = OFlags::RDWR | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK;
    let file = match openat(
        &dir.fd,
        name,
        base_flags | OFlags::CREATE | OFlags::EXCL,
        Mode::from_bits_truncate(0o600),
    ) {
        Ok(fd) => {
            let file = File::from(fd);
            nofollow::set_mode(&file, 0o600).map_err(|_| GoOpenCodeError::StateInvalid)?;
            file.sync_all().map_err(|_| GoOpenCodeError::StateInvalid)?;
            nofollow::sync_dir(&dir.fd).map_err(|_| GoOpenCodeError::StateInvalid)?;
            file
        }
        Err(Errno::EXIST) => {
            let fd = openat(&dir.fd, name, base_flags, Mode::empty())
                .map_err(|_| GoOpenCodeError::StateInvalid)?;
            File::from(fd)
        }
        Err(_) => return Err(GoOpenCodeError::StateInvalid),
    };
    let stat = fstat(&file).map_err(|_| GoOpenCodeError::StateInvalid)?;
    if !private_regular_stat(&stat) {
        return Err(GoOpenCodeError::StateInvalid);
    }
    Ok(file)
}

fn try_flock(file: &File, shared: bool) -> Result<bool, GoOpenCodeError> {
    let operation = if shared {
        FlockOperation::NonBlockingLockShared
    } else {
        FlockOperation::NonBlockingLockExclusive
    };
    match flock(file, operation) {
        Ok(()) => Ok(true),
        Err(Errno::WOULDBLOCK) => Ok(false),
        Err(_) => Err(GoOpenCodeError::StateInvalid),
    }
}

fn flock_wait(file: &File, shared: bool) -> Result<(), GoOpenCodeError> {
    for attempt in 0..LOCK_WAIT_ATTEMPTS {
        if try_flock(file, shared)? {
            return Ok(());
        }
        if attempt + 1 == LOCK_WAIT_ATTEMPTS {
            return Err(GoOpenCodeError::LockTimeout);
        }
        let _ = rustix::thread::nanosleep(&rustix::thread::Timespec {
            tv_sec: 0,
            tv_nsec: LOCK_RETRY_NANOS,
        });
    }
    Err(GoOpenCodeError::LockTimeout)
}

fn hash_executable(path: &Path) -> Result<String, GoOpenCodeError> {
    if !valid_absolute_path(path) {
        return Err(GoOpenCodeError::InvalidIdentity);
    }
    let parent = path.parent().ok_or(GoOpenCodeError::InvalidIdentity)?;
    let name = path
        .file_name()
        .and_then(|value| value.to_str())
        .ok_or(GoOpenCodeError::InvalidIdentity)?;
    let parent_fd = nofollow::open_dir(parent).map_err(|_| GoOpenCodeError::InvalidIdentity)?;
    let fd = openat(
        &parent_fd,
        name,
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK,
        Mode::empty(),
    )
    .map_err(|_| GoOpenCodeError::InvalidIdentity)?;
    let mut file = File::from(fd);
    let before = fstat(&file).map_err(|_| GoOpenCodeError::InvalidIdentity)?;
    validate_executable_stat(&before)?;
    let mut hasher = Sha256::new();
    let mut buffer = vec![0u8; 64 * 1024];
    let mut total = 0u64;
    loop {
        let count = file
            .read(&mut buffer)
            .map_err(|_| GoOpenCodeError::InvalidIdentity)?;
        if count == 0 {
            break;
        }
        total += count as u64;
        if total > MAX_EXECUTABLE_BYTES {
            return Err(GoOpenCodeError::InvalidIdentity);
        }
        hasher.update(&buffer[..count]);
    }
    let after = fstat(&file).map_err(|_| GoOpenCodeError::InvalidIdentity)?;
    if after.st_dev != before.st_dev
        || after.st_ino != before.st_ino
        || after.st_size != before.st_size
        || after.st_nlink != before.st_nlink
        || after.st_mode != before.st_mode
        || after.st_uid != before.st_uid
    {
        return Err(GoOpenCodeError::InvalidIdentity);
    }
    let digest = hasher.finalize();
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut text = String::with_capacity(digest.len() * 2);
    for &byte in digest.iter() {
        text.push(HEX[(byte >> 4) as usize] as char);
        text.push(HEX[(byte & 0x0f) as usize] as char);
    }
    Ok(text)
}

fn validate_executable_stat(stat: &rustix::fs::Stat) -> Result<(), GoOpenCodeError> {
    if FileType::from_raw_mode(stat.st_mode) != FileType::RegularFile
        || stat.st_nlink != 1
        || (stat.st_uid != current_uid() && stat.st_uid != 0)
        || (stat.st_mode & 0o022) != 0
        || (stat.st_mode & 0o100) == 0
        || stat.st_size <= 0
        || stat.st_size as u64 > MAX_EXECUTABLE_BYTES
    {
        return Err(GoOpenCodeError::InvalidIdentity);
    }
    Ok(())
}

fn marker_matches(
    marker: &ReadyMarker,
    lease: &GoOpenCodeLease,
    identity: &OpenCodeIdentity,
    validated: &ValidatedIdentity,
) -> bool {
    let Some(database_instance) = validated.database_instance.as_deref() else {
        return false;
    };
    marker.profile_id.as_str() == lease.profile_id()
        && marker.binding_revision.as_str() == lease.binding_revision()
        && marker.database_instance.as_str() == database_instance
        && marker.version.as_str() == identity.version()
        && marker.executable_sha256.as_str() == validated.executable_sha256.as_str()
}

fn read_marker(
    dir: &LifecycleDir,
    lease: &GoOpenCodeLease,
    identity: &OpenCodeIdentity,
    validated: &ValidatedIdentity,
) -> Result<Option<ReadyMarker>, GoOpenCodeError> {
    let before = match statat(&dir.fd, MARKER_FILE, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(stat) => stat,
        Err(Errno::NOENT) => return Ok(None),
        Err(_) => return Err(GoOpenCodeError::StateInvalid),
    };
    if !private_regular_stat(&before)
        || before.st_size <= 0
        || before.st_size as u64 > MAX_MARKER_BYTES
    {
        return Err(GoOpenCodeError::StateInvalid);
    }
    let fd = match openat(
        &dir.fd,
        MARKER_FILE,
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK,
        Mode::empty(),
    ) {
        Ok(fd) => fd,
        Err(Errno::NOENT) => return Ok(None),
        Err(_) => return Err(GoOpenCodeError::StateInvalid),
    };
    let mut file = File::from(fd);
    let after = fstat(&file).map_err(|_| GoOpenCodeError::StateInvalid)?;
    if !private_regular_stat(&after)
        || after.st_dev != before.st_dev
        || after.st_ino != before.st_ino
        || after.st_size != before.st_size
    {
        return Err(GoOpenCodeError::StateInvalid);
    }
    let mut bytes = Vec::new();
    if io::Read::by_ref(&mut file)
        .take(MAX_MARKER_BYTES + 1)
        .read_to_end(&mut bytes)
        .is_err()
        || bytes.is_empty()
        || bytes.len() as u64 > MAX_MARKER_BYTES
    {
        return Err(GoOpenCodeError::StateInvalid);
    }
    let marker: ReadyMarker =
        serde_json::from_slice(&bytes).map_err(|_| GoOpenCodeError::StateInvalid)?;
    if marker_matches(&marker, lease, identity, validated) {
        Ok(Some(marker))
    } else {
        Ok(None)
    }
}

fn invalidate_marker(dir: &LifecycleDir) -> Result<(), GoOpenCodeError> {
    match statat(&dir.fd, MARKER_FILE, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(stat) if private_regular_stat(&stat) => {
            unlinkat(&dir.fd, MARKER_FILE, AtFlags::empty())
                .map_err(|_| GoOpenCodeError::StateInvalid)?;
            nofollow::sync_dir(&dir.fd).map_err(|_| GoOpenCodeError::StateInvalid)?;
        }
        Ok(_) => return Err(GoOpenCodeError::StateInvalid),
        Err(Errno::NOENT) => {}
        Err(_) => return Err(GoOpenCodeError::StateInvalid),
    }
    Ok(())
}

fn publish_marker(dir: &LifecycleDir, marker: &ReadyMarker) -> Result<(), GoOpenCodeError> {
    let bytes = serde_json::to_vec(marker).map_err(|_| GoOpenCodeError::StateInvalid)?;
    if bytes.len() as u64 > MAX_MARKER_BYTES {
        return Err(GoOpenCodeError::StateInvalid);
    }
    let temp = format!("{MARKER_TEMP_PREFIX}{}", Uuid::now_v7());
    let fd = openat(
        &dir.fd,
        &temp,
        OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::from_bits_truncate(0o600),
    )
    .map_err(|_| GoOpenCodeError::StateInvalid)?;
    let mut file = File::from(fd);
    let written = (|| -> Result<(), GoOpenCodeError> {
        nofollow::set_mode(&file, 0o600).map_err(|_| GoOpenCodeError::StateInvalid)?;
        file.write_all(&bytes)
            .map_err(|_| GoOpenCodeError::StateInvalid)?;
        file.sync_all().map_err(|_| GoOpenCodeError::StateInvalid)?;
        Ok(())
    })();
    if let Err(error) = written {
        drop(file);
        let _ = remove_private_regular(&dir.fd, &temp);
        return Err(error);
    }
    drop(file);
    if nofollow::rename_at(&dir.fd, &temp, MARKER_FILE).is_err() {
        let _ = remove_private_regular(&dir.fd, &temp);
        return Err(GoOpenCodeError::StateInvalid);
    }
    if nofollow::sync_dir(&dir.fd).is_err() {
        let _ = remove_private_regular(&dir.fd, MARKER_FILE);
        let _ = nofollow::sync_dir(&dir.fd);
        return Err(GoOpenCodeError::StateInvalid);
    }
    Ok(())
}

fn remove_private_regular(dir: &OwnedFd, name: &str) -> bool {
    match statat(dir, name, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(stat) if private_regular_stat(&stat) => unlinkat(dir, name, AtFlags::empty()).is_ok(),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::super::OpenCodeAdapter;
    use crate::config::OpenCodeConfig;
    use std::time::Duration;

    #[test]
    fn legacy_default_adapter_does_not_opt_into_go_warmup() {
        let tmp = tempfile::tempdir().unwrap();
        let exec = tmp.path().join("exec");
        std::fs::create_dir_all(&exec).unwrap();
        let adapter = OpenCodeAdapter::new(OpenCodeConfig::default(), exec, Duration::from_secs(1));
        assert!(adapter.go_profile.is_none());
    }
}
