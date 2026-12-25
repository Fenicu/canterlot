//! Тёплый запуск и время жизни OpenCode для именованных профилей Go.
//!
//! Модуль отделён от обычного адаптера и от политики конфигурации. Он держит
//! проверенную аренду реестра, последовательно прогревает базу OpenCode для
//! одного поколения и публикует отметку готовности только после штатного
//! завершения прогрева. Все блокировки и отметка лежат в приватном каталоге
//! профиля, поэтому разные процессы видят одно состояние без глобального
//! замка реестра.

use crate::{
    containment::{Member, signal_member},
    go_profiles::{
        GoProfileError, GoProfiles, GuardHarness, GuardRole, GuardSpec, OpenCodeGuardState,
        ProfileProcessGuard, VerifiedGoProfile,
    },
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
    collections::HashMap,
    ffi::OsString,
    fs::File,
    io::{self, Read as _, Write as _},
    os::{fd::OwnedFd, unix::process::CommandExt as _},
    path::{Component, Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant},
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
const SOURCE_LOCK_RETRY_ATTEMPTS: usize = 50;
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
        Self::from_verified(verified)
    }

    /// Неблокирующая привязка фоновой пробы каталога: занятый замок профиля
    /// сообщается как `RotationBusy`, а не удерживает исполнитель.
    pub fn from_registry_nonblocking(
        profiles: &GoProfiles,
        account: &str,
        profile_id: &str,
        binding_revision: &str,
    ) -> Result<Self, GoOpenCodeError> {
        let verified = profiles
            .acquire_pinned_nonblocking(account, profile_id, binding_revision)
            .map_err(map_profile_error)?;
        Self::from_verified(verified)
    }

    fn from_verified(verified: VerifiedGoProfile) -> Result<Self, GoOpenCodeError> {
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

    pub fn try_read_key_bounded(&self) -> Result<Option<Vec<u8>>, GoProfileError> {
        match self.verified.read_key_bounded_nonblocking() {
            Ok(bytes) => Ok(Some(bytes)),
            Err(GoProfileError::RotationBusy) => Ok(None),
            Err(error) => Err(error),
        }
    }

    pub(crate) fn verified(&self) -> &VerifiedGoProfile {
        &self.verified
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
    #[serde(default)]
    database_file_identity: Option<String>,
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

    pub fn database_file_identity(&self) -> Option<&str> {
        self.database_file_identity.as_deref()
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

    /// Прогрев с durable guard: процесс прогрева обязан опубликовать свою
    /// проверенную идентичность перед работой, а до доказанного отсутствия
    /// запуска — явно подтвердить, что процесс не создавался. Старый шов без
    /// реального процесса считается не запускавшим CLI.
    fn warmup_with_guard(
        &self,
        request: &WarmupRequest,
        guard: &mut WarmupGuard<'_>,
    ) -> WarmupOutcome {
        guard.confirm_not_launched();
        self.warmup(request)
    }

    fn cancelled(&self) -> bool {
        false
    }
}

/// Контроллер guard-записи процесса прогрева, передаваемый исполнителю.
pub struct WarmupGuard<'a> {
    lease: &'a GoOpenCodeLease,
    guard: Option<ProfileProcessGuard>,
    pinned: bool,
    not_launched: bool,
}

impl<'a> WarmupGuard<'a> {
    fn new(lease: &'a GoOpenCodeLease, guard: ProfileProcessGuard) -> Self {
        Self {
            lease,
            guard: Some(guard),
            pinned: false,
            not_launched: false,
        }
    }

    /// Подтвердить дочерний процесс: без этого запись остаётся `prepared` и
    /// продолжает удерживать ротацию и пересоздание как неоднозначная.
    pub fn pin_process(&mut self, pid: u32, start_ticks: u64) -> Result<(), GoProfileError> {
        let guard = self.guard.as_mut().ok_or(GoProfileError::StateInvalid)?;
        guard.pin_process(self.lease.verified(), Member { pid, start_ticks })?;
        self.pinned = true;
        self.not_launched = false;
        Ok(())
    }

    /// Положительно доказано, что дочерний процесс ещё не создавался.
    pub fn confirm_not_launched(&mut self) {
        if !self.pinned {
            self.not_launched = true;
        }
    }

    fn finish(mut self, outcome: WarmupOutcome) -> Result<(), GoOpenCodeError> {
        if self.pinned {
            if let Some(guard) = self.guard.take() {
                match guard.remove_after_proven_exit(self.lease.verified()) {
                    Ok(()) => {}
                    Err(GoProfileError::RotationBusy) => {
                        if outcome == WarmupOutcome::Clean {
                            return Err(GoOpenCodeError::WarmupCrashed);
                        }
                    }
                    Err(error) => {
                        if outcome == WarmupOutcome::Clean {
                            return Err(GoOpenCodeError::Source(error));
                        }
                    }
                }
            }
            return Ok(());
        }
        if self.not_launched {
            if let Some(guard) = self.guard.take()
                && let Err(error) = guard.abort_before_spawn(self.lease.verified())
            {
                return Err(GoOpenCodeError::Source(error));
            }
            return Ok(());
        }
        // Запуск не подтверждён и не опровергнут: запись остаётся durable.
        drop(self.guard.take());
        if outcome == WarmupOutcome::Clean {
            return Err(GoOpenCodeError::WarmupCrashed);
        }
        Ok(())
    }
}

fn ensure_marker_accept_guards(lease: &GoOpenCodeLease) -> Result<(), GoOpenCodeError> {
    match lease
        .verified()
        .inspect_opencode_guards()
        .map_err(GoOpenCodeError::Source)?
    {
        OpenCodeGuardState::Clear | OpenCodeGuardState::SharedServersLive => Ok(()),
        OpenCodeGuardState::LiveWarmup | OpenCodeGuardState::Ambiguous => {
            Err(GoOpenCodeError::Source(GoProfileError::RotationBusy))
        }
    }
}

fn ensure_rewarm_guards_clear(lease: &GoOpenCodeLease) -> Result<(), GoOpenCodeError> {
    match lease
        .verified()
        .inspect_opencode_guards()
        .map_err(GoOpenCodeError::Source)?
    {
        OpenCodeGuardState::Clear => Ok(()),
        OpenCodeGuardState::SharedServersLive
        | OpenCodeGuardState::LiveWarmup
        | OpenCodeGuardState::Ambiguous => {
            Err(GoOpenCodeError::Source(GoProfileError::RotationBusy))
        }
    }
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

    pub(crate) fn lease(&self) -> &GoOpenCodeLease {
        &self._lease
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
        match self
            ._lease
            .verified()
            .inspect_opencode_guards()
            .map_err(GoOpenCodeError::Source)?
        {
            OpenCodeGuardState::Ambiguous => {
                return Err(GoOpenCodeError::Source(GoProfileError::RotationBusy));
            }
            OpenCodeGuardState::SharedServersLive | OpenCodeGuardState::LiveWarmup => {
                return Ok(false);
            }
            OpenCodeGuardState::Clear => {}
        }
        self.lifetime = None;
        self.drain_lock = None;
        Ok(true)
    }

    pub fn wait(mut self) -> Result<(), GoOpenCodeError> {
        if self.drain_lock.is_none() {
            return Ok(());
        }
        for attempt in 0..LOCK_WAIT_ATTEMPTS {
            if self.try_wait()? {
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
}

/// Координатор прогрева и времени жизни одного профиля.
pub struct GoOpenCodeLifecycle {
    profile_root: PathBuf,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct ValidatedDatabase {
    instance: String,
    file_identity: String,
}

struct ValidatedIdentity {
    executable_sha256: String,
    database: Option<ValidatedDatabase>,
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
        if executor.cancelled() {
            return Err(GoOpenCodeError::WarmupAborted);
        }
        self.validate_identity(lease, identity)?;
        let dir = LifecycleDir::open_or_create(&self.profile_root)?;

        let warmup_shared = open_lock_file(&dir, WARMUP_LOCK)?;
        flock_wait_cancelled(&warmup_shared, true, || executor.cancelled())?;
        let gate = open_lock_file(&dir, GATE_LOCK)?;
        flock_wait_cancelled(&gate, false, || executor.cancelled())?;
        let drain_guard = open_lock_file(&dir, DRAIN_LOCK)?;
        if !try_flock(&drain_guard, true)? {
            return Err(GoOpenCodeError::Draining);
        }
        let validated_under_shared = self.validate_identity(lease, identity)?;
        if let Some(marker) = read_marker(&dir, lease, identity, &validated_under_shared)? {
            ensure_marker_accept_guards(lease)?;
            let lifetime = open_lifetime_guard(&self.profile_root)?;
            flock_wait_cancelled(&lifetime, true, || executor.cancelled())?;
            if executor.cancelled() {
                return Err(GoOpenCodeError::WarmupAborted);
            }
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
        flock_wait_cancelled(&warmup_exclusive, false, || executor.cancelled())?;
        let gate = open_lock_file(&dir, GATE_LOCK)?;
        flock_wait_cancelled(&gate, false, || executor.cancelled())?;
        let drain_guard = open_lock_file(&dir, DRAIN_LOCK)?;
        if !try_flock(&drain_guard, true)? {
            return Err(GoOpenCodeError::Draining);
        }
        let validated_under_exclusive = self.validate_identity(lease, identity)?;
        if let Some(marker) = read_marker(&dir, lease, identity, &validated_under_exclusive)? {
            ensure_marker_accept_guards(lease)?;
            let lifetime = open_lifetime_guard(&self.profile_root)?;
            flock_wait_cancelled(&lifetime, true, || executor.cancelled())?;
            if executor.cancelled() {
                return Err(GoOpenCodeError::WarmupAborted);
            }
            return Ok(ReadyAdmission {
                marker,
                _lease: lease.clone(),
                _lifetime: lifetime,
            });
        }
        invalidate_marker(&dir)?;

        let before_warmup = self.validate_identity(lease, identity)?;
        if before_warmup.executable_sha256 != validated_under_exclusive.executable_sha256
            || before_warmup.database != validated_under_exclusive.database
        {
            return Err(GoOpenCodeError::WarmupChangedDuringRun);
        }
        let lifetime_exclusive = open_lifetime_guard(&self.profile_root)?;
        flock_wait_cancelled(&lifetime_exclusive, false, || executor.cancelled())?;

        let prepared = self.validate_identity(lease, identity)?;
        if prepared.executable_sha256 != before_warmup.executable_sha256
            || prepared.database != before_warmup.database
        {
            return Err(GoOpenCodeError::WarmupChangedDuringRun);
        }
        ensure_rewarm_guards_clear(lease)?;
        if executor.cancelled() {
            return Err(GoOpenCodeError::WarmupAborted);
        }
        let request = WarmupRequest {
            profile_id: lease.profile_id().to_owned(),
            binding_revision: lease.binding_revision().to_owned(),
            executable: identity.executable().to_path_buf(),
            executable_sha256: prepared.executable_sha256.clone(),
            version: identity.version().to_owned(),
            database: identity.database().to_path_buf(),
        };
        let spec = GuardSpec::new(
            GuardHarness::Opencode,
            Uuid::now_v7(),
            1,
            format!("warmup-{}", Uuid::now_v7()),
        )
        .map_err(GoOpenCodeError::Source)?
        .with_role(GuardRole::Warmup);
        let guard = lease
            .verified()
            .reserve_process_guard(spec)
            .map_err(GoOpenCodeError::Source)?;
        let mut warmup_guard = WarmupGuard::new(lease, guard);
        let outcome = executor.warmup_with_guard(&request, &mut warmup_guard);
        warmup_guard.finish(outcome)?;
        match outcome {
            WarmupOutcome::Clean => {}
            WarmupOutcome::Failed => return Err(GoOpenCodeError::WarmupFailed),
            WarmupOutcome::Aborted => return Err(GoOpenCodeError::WarmupAborted),
            WarmupOutcome::Crashed => return Err(GoOpenCodeError::WarmupCrashed),
        }
        if executor.cancelled() {
            return Err(GoOpenCodeError::WarmupAborted);
        }
        let after = self.validate_identity(lease, identity)?;
        if after.executable_sha256 != prepared.executable_sha256 {
            return Err(GoOpenCodeError::WarmupChangedDuringRun);
        }
        let Some(database) = after.database else {
            return Err(GoOpenCodeError::WarmupFailed);
        };
        if let Some(previous) = prepared.database.as_ref()
            && previous != &database
        {
            return Err(GoOpenCodeError::WarmupChangedDuringRun);
        }
        if executor.cancelled() {
            return Err(GoOpenCodeError::WarmupAborted);
        }
        let marker = ReadyMarker {
            profile_id: lease.profile_id().to_owned(),
            binding_revision: lease.binding_revision().to_owned(),
            database_instance: database.instance,
            database_file_identity: Some(database.file_identity),
            version: identity.version().to_owned(),
            executable_sha256: after.executable_sha256,
        };
        publish_marker(&dir, &marker)?;
        if executor.cancelled() {
            invalidate_marker(&dir)?;
            return Err(GoOpenCodeError::WarmupAborted);
        }
        drop(lifetime_exclusive);
        let lifetime = open_lifetime_guard(&self.profile_root)?;
        flock_wait_cancelled(&lifetime, true, || executor.cancelled())?;
        if executor.cancelled() {
            drop(lifetime);
            invalidate_marker(&dir)?;
            return Err(GoOpenCodeError::WarmupAborted);
        }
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
        revalidate_lease_sync(lease, SOURCE_LOCK_RETRY_ATTEMPTS, || false)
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
        let database = self.inspect_database(identity.database())?;
        Ok(ValidatedIdentity {
            executable_sha256,
            database,
        })
    }

    fn inspect_database(
        &self,
        database: &Path,
    ) -> Result<Option<ValidatedDatabase>, GoOpenCodeError> {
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
        let fd = match openat(
            &dir_fd,
            *file_name,
            OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK,
            Mode::empty(),
        ) {
            Ok(fd) => fd,
            Err(Errno::NOENT) => return Ok(None),
            Err(_) => return Err(GoOpenCodeError::InvalidIdentity),
        };
        let file = File::from(fd);
        let stat = fstat(&file).map_err(|_| GoOpenCodeError::InvalidIdentity)?;
        validate_database_stat(&stat)?;
        let flags = rustix::fs::StatxFlags::BTIME | rustix::fs::StatxFlags::MNT_ID;
        let statx = rustix::fs::statx(&file, "", AtFlags::EMPTY_PATH, flags)
            .map_err(|_| GoOpenCodeError::InvalidIdentity)?;
        if statx.stx_mask & rustix::fs::StatxFlags::BTIME.bits() == 0 {
            return Err(GoOpenCodeError::InvalidIdentity);
        }
        let instance = format!("{}:{}", stat.st_dev, stat.st_ino);
        let file_identity = format!(
            "{}:{}:{}:{}:{}",
            stat.st_dev,
            stat.st_ino,
            statx.stx_btime.tv_sec,
            statx.stx_btime.tv_nsec,
            statx.stx_mnt_id
        );
        Ok(Some(ValidatedDatabase {
            instance,
            file_identity,
        }))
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

fn flock_wait_cancelled(
    file: &File,
    shared: bool,
    cancelled: impl Fn() -> bool,
) -> Result<(), GoOpenCodeError> {
    for attempt in 0..LOCK_WAIT_ATTEMPTS {
        if cancelled() {
            return Err(GoOpenCodeError::WarmupAborted);
        }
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

fn flock_wait(file: &File, shared: bool) -> Result<(), GoOpenCodeError> {
    flock_wait_cancelled(file, shared, || false)
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct ExecutableFingerprint {
    dev: u64,
    ino: u64,
    size: i64,
    nlink: u64,
    mode: u32,
    uid: u32,
    mtime: i64,
    mtime_nsec: u64,
    ctime: i64,
    ctime_nsec: u64,
}

struct CachedExecutable {
    fingerprint: ExecutableFingerprint,
    digest: String,
}

static EXECUTABLE_DIGESTS: OnceLock<Mutex<HashMap<PathBuf, CachedExecutable>>> = OnceLock::new();

fn executable_fingerprint(stat: &rustix::fs::Stat) -> ExecutableFingerprint {
    ExecutableFingerprint {
        dev: stat.st_dev,
        ino: stat.st_ino,
        size: stat.st_size,
        nlink: stat.st_nlink,
        mode: stat.st_mode,
        uid: stat.st_uid,
        mtime: stat.st_mtime,
        mtime_nsec: stat.st_mtime_nsec,
        ctime: stat.st_ctime,
        ctime_nsec: stat.st_ctime_nsec,
    }
}

fn revalidate_lease_sync(
    lease: &GoOpenCodeLease,
    attempts: usize,
    cancelled: impl Fn() -> bool,
) -> Result<(), GoOpenCodeError> {
    for attempt in 0..attempts {
        if cancelled() {
            return Err(GoOpenCodeError::WarmupAborted);
        }
        match lease
            .try_read_key_bounded()
            .map_err(GoOpenCodeError::Source)?
        {
            Some(_) => return Ok(()),
            None if attempt + 1 == attempts => {
                return Err(GoOpenCodeError::Source(GoProfileError::RotationBusy));
            }
            None => {
                let _ = rustix::thread::nanosleep(&rustix::thread::Timespec {
                    tv_sec: 0,
                    tv_nsec: LOCK_RETRY_NANOS,
                });
            }
        }
    }
    Err(GoOpenCodeError::Source(GoProfileError::RotationBusy))
}

pub(crate) async fn revalidate_go_source(lease: &GoOpenCodeLease) -> Result<(), GoOpenCodeError> {
    for attempt in 0..SOURCE_LOCK_RETRY_ATTEMPTS {
        match lease
            .try_read_key_bounded()
            .map_err(GoOpenCodeError::Source)?
        {
            Some(_) => return Ok(()),
            None if attempt + 1 == SOURCE_LOCK_RETRY_ATTEMPTS => {
                return Err(GoOpenCodeError::Source(GoProfileError::RotationBusy));
            }
            None => {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        }
    }
    Err(GoOpenCodeError::Source(GoProfileError::RotationBusy))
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
    let fingerprint = executable_fingerprint(&before);
    let cache = EXECUTABLE_DIGESTS.get_or_init(|| Mutex::new(HashMap::new()));
    let mut cache = cache
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if let Some(entry) = cache.get(path)
        && entry.fingerprint == fingerprint
    {
        let after = fstat(&file).map_err(|_| GoOpenCodeError::InvalidIdentity)?;
        if executable_fingerprint(&after) == fingerprint {
            return Ok(entry.digest.clone());
        }
        return Err(GoOpenCodeError::InvalidIdentity);
    }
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
    if executable_fingerprint(&after) != fingerprint {
        return Err(GoOpenCodeError::InvalidIdentity);
    }
    let digest = hasher.finalize();
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut text = String::with_capacity(digest.len() * 2);
    for &byte in digest.iter() {
        text.push(HEX[(byte >> 4) as usize] as char);
        text.push(HEX[(byte & 0x0f) as usize] as char);
    }
    cache.insert(
        path.to_path_buf(),
        CachedExecutable {
            fingerprint,
            digest: text.clone(),
        },
    );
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
    let Some(database) = validated.database.as_ref() else {
        return false;
    };
    marker.profile_id.as_str() == lease.profile_id()
        && marker.binding_revision.as_str() == lease.binding_revision()
        && marker.database_instance.as_str() == database.instance.as_str()
        && marker.database_file_identity.as_deref() == Some(database.file_identity.as_str())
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

/// Конфликт двух способов включения именованного Go-профиля.
pub const REGISTRY_ADAPTER_CONFLICT: &str = "go_registry_adapter_conflict";

/// Удерживает точную аренду реестра до допуска, затем только `ReadyAdmission`.
/// После `release` адаптер не держит ни профильного, ни lifetime-замка.
pub(crate) struct GoRegistryRuntime {
    lease: Option<GoOpenCodeLease>,
    admission: Option<ReadyAdmission>,
}

impl GoRegistryRuntime {
    pub(crate) fn new(lease: GoOpenCodeLease) -> Self {
        Self {
            lease: Some(lease),
            admission: None,
        }
    }

    pub(crate) fn is_admitted(&self) -> bool {
        self.admission.is_some()
    }

    pub(crate) fn lease_clone(&self) -> Option<GoOpenCodeLease> {
        match (&self.admission, &self.lease) {
            (Some(admission), _) => Some(admission.lease().clone()),
            (None, Some(lease)) => Some(lease.clone()),
            (None, None) => None,
        }
    }

    pub(crate) fn release(&mut self) {
        self.admission = None;
        self.lease = None;
    }

    pub(crate) async fn admit(
        &mut self,
        identity: OpenCodeIdentity,
        env: Vec<(OsString, OsString)>,
        workdir: PathBuf,
    ) -> Result<(), &'static str> {
        if self.admission.is_some() {
            return Ok(());
        }
        let lease = self
            .lease
            .clone()
            .ok_or(GoOpenCodeError::StateInvalid.code())?;
        revalidate_go_source(&lease)
            .await
            .map_err(|error| error.code())?;
        let admission = admit_with_warmup(lease, identity, env, workdir)
            .await
            .map_err(|error| error.code())?;
        self.admission = Some(admission);
        self.lease = None;
        Ok(())
    }
}

/// Общий отменяемый прогрев под замками поколения. При отмене будущего
/// будильник `CancelWarmup` взводит флаг, и ожидающий замок или процесс
/// прогрева прекращается, не публикуя отметку готовности.
pub(crate) async fn admit_with_warmup(
    lease: GoOpenCodeLease,
    identity: OpenCodeIdentity,
    env: Vec<(OsString, OsString)>,
    workdir: PathBuf,
) -> Result<ReadyAdmission, GoOpenCodeError> {
    let lifecycle = GoOpenCodeLifecycle::new(lease.profile_root().to_path_buf())?;
    let cancel = Arc::new(AtomicBool::new(false));
    let guard = CancelWarmup(cancel.clone());
    let executor = RegistryWarmup {
        env,
        workdir,
        cancel,
    };
    let result =
        tokio::task::spawn_blocking(move || lifecycle.admit(&lease, &identity, &executor)).await;
    let admission = match result {
        Ok(Ok(admission)) => admission,
        Ok(Err(error)) => return Err(error),
        Err(_) => return Err(GoOpenCodeError::WarmupFailed),
    };
    drop(guard);
    Ok(admission)
}

struct CancelWarmup(Arc<AtomicBool>);

impl Drop for CancelWarmup {
    fn drop(&mut self) {
        self.0.store(true, Ordering::SeqCst);
    }
}

struct RegistryWarmup {
    env: Vec<(OsString, OsString)>,
    workdir: PathBuf,
    cancel: Arc<AtomicBool>,
}

#[cfg(test)]
fn read_warmup_ready<R: std::io::BufRead>(
    reader: &mut R,
) -> Option<Result<String, super::process::ReadyError>> {
    use super::process::ReadyError;
    let limit = usize::try_from(super::process::MAX_READY_LINE).unwrap_or(usize::MAX);
    let mut line = Vec::new();
    loop {
        let available = match reader.fill_buf() {
            Ok(buffer) => buffer,
            Err(_) => {
                return if line.is_empty() {
                    None
                } else {
                    Some(Err(ReadyError::Malformed))
                };
            }
        };
        if available.is_empty() {
            return if line.is_empty() {
                None
            } else {
                Some(Err(ReadyError::Malformed))
            };
        }
        let take = available
            .iter()
            .position(|byte| *byte == b'\n')
            .map_or(available.len(), |index| index + 1);
        if line.len() + take > limit {
            return Some(Err(ReadyError::Malformed));
        }
        line.extend_from_slice(&available[..take]);
        reader.consume(take);
        if line.last() == Some(&b'\n') {
            let text = String::from_utf8_lossy(&line);
            return Some(super::process::parse_ready(text.trim()));
        }
        if line.len() >= limit {
            return Some(Err(ReadyError::Malformed));
        }
    }
}

fn wait_child_bounded(child: &mut Child, limit: Duration) -> Option<std::process::ExitStatus> {
    let deadline = Instant::now() + limit;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return Some(status),
            Ok(None) => {}
            Err(_) => return None,
        }
        if Instant::now() >= deadline {
            return None;
        }
        thread::sleep(Duration::from_millis(10));
    }
}

impl RegistryWarmup {
    fn finish(
        mut child: Child,
        stdin: Option<std::process::ChildStdin>,
        stdout: Option<std::process::ChildStdout>,
        member: Option<Member>,
    ) -> Option<std::process::ExitStatus> {
        drop(stdin);
        drop(stdout);
        if let Some(status) = child.try_wait().ok().flatten() {
            return Some(status);
        }
        if let Some(member) = &member {
            let _ = signal_member(member, rustix::process::Signal::TERM);
        }
        if let Some(status) = wait_child_bounded(&mut child, Duration::from_secs(2)) {
            return Some(status);
        }
        if let Some(member) = &member {
            let _ = signal_member(member, rustix::process::Signal::KILL);
        }
        wait_child_bounded(&mut child, Duration::from_secs(2))
    }
}

#[cfg(any(test, feature = "test-seams"))]
static WARMUP_LAUNCHES: OnceLock<Mutex<HashMap<(String, String), usize>>> = OnceLock::new();

#[cfg(any(test, feature = "test-seams"))]
#[doc(hidden)]
pub fn reset_warmup_launches(profile_id: &str, binding_revision: &str) {
    if let Some(launches) = WARMUP_LAUNCHES.get() {
        launches
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .remove(&(profile_id.to_owned(), binding_revision.to_owned()));
    }
}

#[cfg(any(test, feature = "test-seams"))]
#[doc(hidden)]
pub fn warmup_launch_count(profile_id: &str, binding_revision: &str) -> usize {
    WARMUP_LAUNCHES
        .get()
        .and_then(|launches| {
            launches
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .get(&(profile_id.to_owned(), binding_revision.to_owned()))
                .copied()
        })
        .unwrap_or(0)
}

#[cfg(any(test, feature = "test-seams"))]
fn record_warmup_launch(profile_id: &str, binding_revision: &str) {
    let launches = WARMUP_LAUNCHES.get_or_init(|| Mutex::new(HashMap::new()));
    *launches
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .entry((profile_id.to_owned(), binding_revision.to_owned()))
        .or_insert(0) += 1;
}

#[cfg(not(any(test, feature = "test-seams")))]
fn record_warmup_launch(_profile_id: &str, _binding_revision: &str) {}

impl RegistryWarmup {
    fn execute(
        &self,
        request: &WarmupRequest,
        mut guard: Option<&mut WarmupGuard<'_>>,
    ) -> WarmupOutcome {
        if self.cancelled() {
            if let Some(guard) = guard.as_mut() {
                guard.confirm_not_launched();
            }
            return WarmupOutcome::Aborted;
        }
        let mut command = Command::new(request.executable());
        command
            .env_clear()
            .envs(self.env.iter().map(|(key, value)| (key, value)))
            .args(["serve", "--stdio", "--port", "0"])
            .current_dir(&self.workdir)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .process_group(0);
        let mut child = match command.spawn() {
            Ok(child) => {
                record_warmup_launch(request.profile_id(), request.binding_revision());
                child
            }
            // Ошибка spawn после возможного создания процесса оставляет prepared guard.
            Err(_) => return WarmupOutcome::Failed,
        };
        let pid = child.id();
        let member = crate::containment::start_ticks(pid)
            .ok()
            .filter(|ticks| *ticks != 0)
            .map(|ticks| Member {
                pid,
                start_ticks: ticks,
            });
        if let Some(guard) = guard.take() {
            let pinned = member
                .as_ref()
                .is_some_and(|member| guard.pin_process(member.pid, member.start_ticks).is_ok());
            if !pinned {
                let stdin = child.stdin.take();
                let stdout = child.stdout.take();
                let _ = Self::finish(child, stdin, stdout, member);
                return WarmupOutcome::Failed;
            }
        }
        let stdin = child.stdin.take();
        let mut stdout = child.stdout.take();
        let Some(data) = stdout.as_mut() else {
            let _ = Self::finish(child, stdin, stdout, member);
            return WarmupOutcome::Failed;
        };
        let flags = match rustix::fs::fcntl_getfl(&*data) {
            Ok(flags) => flags,
            Err(_) => {
                let _ = Self::finish(child, stdin, stdout, member);
                return WarmupOutcome::Failed;
            }
        };
        if rustix::fs::fcntl_setfl(&*data, flags | OFlags::NONBLOCK).is_err() {
            let _ = Self::finish(child, stdin, stdout, member);
            return WarmupOutcome::Failed;
        }
        let limit = usize::try_from(super::process::MAX_READY_LINE).unwrap_or(usize::MAX);
        let deadline = Instant::now() + Duration::from_secs(30);
        let mut line = Vec::new();
        let mut ready = false;
        let mut aborted = false;
        let mut chunk = [0u8; 4096];
        loop {
            if self.cancelled() {
                aborted = true;
                break;
            }
            match data.read(&mut chunk) {
                Ok(0) => break,
                Ok(count) => {
                    let bytes = &chunk[..count];
                    let (part, newline) = match bytes.iter().position(|byte| *byte == b'\n') {
                        Some(index) => (&bytes[..=index], true),
                        None => (bytes, false),
                    };
                    if line.len() + part.len() > limit {
                        break;
                    }
                    line.extend_from_slice(part);
                    if newline {
                        if super::process::parse_ready(String::from_utf8_lossy(&line).trim())
                            .is_ok()
                        {
                            ready = true;
                        }
                        break;
                    }
                    if line.len() >= limit {
                        break;
                    }
                }
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    if matches!(child.try_wait(), Ok(Some(_))) {
                        break;
                    }
                    if Instant::now() >= deadline {
                        break;
                    }
                    thread::sleep(Duration::from_millis(10));
                }
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(_) => break,
            }
        }
        if aborted || !ready {
            let _ = Self::finish(child, stdin, stdout, member.clone());
            return if aborted {
                WarmupOutcome::Aborted
            } else {
                WarmupOutcome::Failed
            };
        }
        drop(stdout);
        drop(stdin);
        let exit_deadline = Instant::now() + Duration::from_secs(10);
        let mut status = None;
        let mut cancelled = false;
        loop {
            if self.cancelled() {
                cancelled = true;
                break;
            }
            match child.try_wait() {
                Ok(Some(done)) => {
                    status = Some(done);
                    break;
                }
                Ok(None) => {}
                Err(_) => break,
            }
            if Instant::now() >= exit_deadline {
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }
        if status.is_none() {
            let status_after = Self::finish(child, None, None, member.clone());
            if cancelled {
                return WarmupOutcome::Aborted;
            }
            return if status_after.is_some() {
                WarmupOutcome::Failed
            } else {
                WarmupOutcome::Crashed
            };
        }
        if cancelled || self.cancelled() {
            return WarmupOutcome::Aborted;
        }
        if status.is_some_and(|done| done.success()) {
            WarmupOutcome::Clean
        } else {
            WarmupOutcome::Failed
        }
    }
}

impl WarmupExecutor for RegistryWarmup {
    fn cancelled(&self) -> bool {
        self.cancel.load(Ordering::SeqCst)
    }

    fn warmup(&self, request: &WarmupRequest) -> WarmupOutcome {
        self.execute(request, None)
    }

    fn warmup_with_guard(
        &self,
        request: &WarmupRequest,
        guard: &mut WarmupGuard<'_>,
    ) -> WarmupOutcome {
        self.execute(request, Some(guard))
    }
}

impl super::OpenCodeAdapter {
    /// Включает именованный Go-профиль из проверенной аренды реестра, а не из
    /// `StartSpec.profile`. Тестовый loopback задаётся отдельно существующим швом
    /// `with_go_profile_loopback`; численная ревизия старого пути не используется.
    pub fn with_go_registry_profile(
        mut self,
        lease: GoOpenCodeLease,
        allowed_models: Vec<String>,
    ) -> Result<Self, &'static str> {
        if self.go_profile.is_some()
            || self.go_registry.is_some()
            || self.native_go.is_some()
            || self.go_builder_conflict
        {
            return Err(REGISTRY_ADAPTER_CONFLICT);
        }
        let binding = super::go_profile::GoProfileBinding::from_registry(
            &lease,
            allowed_models,
            Vec::new(),
            Vec::new(),
        )?;
        revalidate_lease_sync(&lease, 1, || false).map_err(|error| error.code())?;
        self.go_profile = Some(binding);
        self.go_registry = Some(GoRegistryRuntime::new(lease));
        self.go_profile_config_dir = None;
        self.login_stamp = None;
        self.login_reprobe = None;
        self.login_identity = None;
        self.login_relaunch = false;
        self.needs_auth_check = false;
        Ok(self)
    }
}

#[cfg(test)]
mod tests {
    use super::super::OpenCodeAdapter;
    use super::*;
    use crate::config::OpenCodeConfig;
    use crate::go_profiles::{GoProfileError, GoProfiles};
    use rustix::fs::{FlockOperation, flock};
    use std::{
        fs,
        io::Cursor,
        os::unix::fs::PermissionsExt as _,
        path::{Path, PathBuf},
        sync::{Arc, atomic::AtomicBool, mpsc},
        time::Duration,
    };

    const BOUNDED_WAIT: Duration = Duration::from_secs(5);

    fn write_helper(dir: &Path, name: &str, body: &str) -> PathBuf {
        let path = dir.join(name);
        fs::write(&path, body).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
        path
    }

    fn warmup_request(dir: &Path, executable: &Path) -> WarmupRequest {
        WarmupRequest {
            profile_id: "profile-c1b".into(),
            binding_revision: "revision-c1b".into(),
            executable: executable.to_path_buf(),
            executable_sha256: "00".repeat(32),
            version: "2.6.0".into(),
            database: dir.join("data/opencode/opencode.db"),
        }
    }

    fn wait_for_files(paths: &[&Path]) -> bool {
        for _ in 0..1_000_000 {
            if paths.iter().all(|path| path.exists()) {
                return true;
            }
            std::thread::yield_now();
        }
        false
    }

    fn wait_for_file(path: &Path) -> bool {
        wait_for_files(&[path])
    }

    fn shared_lock_held(file: &fs::File) -> bool {
        match flock(file, FlockOperation::NonBlockingLockExclusive) {
            Ok(()) => {
                let _ = flock(file, FlockOperation::Unlock);
                false
            }
            Err(rustix::io::Errno::WOULDBLOCK) => true,
            Err(error) => panic!("lock probe failed: {error:?}"),
        }
    }

    #[test]
    fn legacy_default_adapter_does_not_opt_into_go_warmup() {
        let tmp = tempfile::tempdir().unwrap();
        let exec = tmp.path().join("exec");
        std::fs::create_dir_all(&exec).unwrap();
        let adapter = OpenCodeAdapter::new(OpenCodeConfig::default(), exec, Duration::from_secs(1));
        assert!(adapter.go_profile.is_none());
    }

    #[test]
    fn warmup_ready_reader_accepts_exact_terminated_line() {
        let payload = b"{\"url\":\"http://127.0.0.1:1\"}\n";
        assert_eq!(
            read_warmup_ready(&mut Cursor::new(&payload[..])),
            Some(Ok("http://127.0.0.1:1".to_owned()))
        );
    }

    #[test]
    fn warmup_ready_reader_refuses_oversized_parseable_line() {
        let mut payload = b"{\"url\":\"http://127.0.0.1:1\",\"pad\":\"".to_vec();
        payload.resize(payload.len() + 64 * 1024, b'a');
        payload.extend_from_slice(b"\"}\n");
        let result = read_warmup_ready(&mut Cursor::new(payload.as_slice()));
        assert!(
            matches!(result, None | Some(Err(_))),
            "oversized parseable ready line must be refused"
        );
    }

    #[test]
    fn warmup_ready_reader_refuses_eof_without_newline() {
        let payload = b"{\"url\":\"http://127.0.0.1:1\"}";
        let result = read_warmup_ready(&mut Cursor::new(&payload[..]));
        assert!(
            matches!(result, None | Some(Err(_))),
            "unterminated ready line must be refused"
        );
    }

    #[test]
    fn warmup_returns_without_waiting_for_inherited_stdout_writer() {
        let root = tempfile::tempdir().unwrap();
        fs::set_permissions(root.path(), fs::Permissions::from_mode(0o700)).unwrap();
        let release_fifo = root.path().join("release.fifo");
        rustix::fs::mknodat(
            rustix::fs::CWD,
            &release_fifo,
            rustix::fs::FileType::Fifo,
            rustix::fs::Mode::from_raw_mode(0o600),
            0,
        )
        .unwrap();
        let mut release = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&release_fifo)
            .unwrap();
        let holder_started = root.path().join("holder-started");
        let holder_done = root.path().join("holder-done");
        let direct_exited = root.path().join("direct-exited");
        let executable = write_helper(
            root.path(),
            "helper",
            &format!(
                r#"#!/bin/sh
printf '{{"url":"http://127.0.0.1:1"}}\n'
(
  printf 'holder\n' > '{}'
  read release < '{}'
  printf 'done\n' > '{}'
  exit 0
) &
cat >/dev/null
printf 'exited\n' > '{}'
exit 0
"#,
                holder_started.display(),
                release_fifo.display(),
                holder_done.display(),
                direct_exited.display()
            ),
        );
        let request = warmup_request(root.path(), &executable);
        let warmup = RegistryWarmup {
            env: vec![("PATH".into(), std::env::var_os("PATH").unwrap_or_default())],
            workdir: root.path().to_path_buf(),
            cancel: Arc::new(AtomicBool::new(false)),
        };
        let (tx, rx) = mpsc::channel();
        let worker = std::thread::spawn(move || {
            let outcome = warmup.warmup(&request);
            let _ = tx.send(outcome);
        });
        let handshake = wait_for_files(&[&holder_started, &direct_exited]);
        let early = rx.recv_timeout(BOUNDED_WAIT);
        let _ = release.write_all(b"release\n");
        let _ = release.flush();
        drop(release);
        let holder_closed = wait_for_file(&holder_done);
        let outcome = match early {
            Ok(outcome) => Some(outcome),
            Err(mpsc::RecvTimeoutError::Timeout) => rx.recv_timeout(BOUNDED_WAIT).ok(),
            Err(mpsc::RecvTimeoutError::Disconnected) => None,
        };
        let joined = worker.join();
        assert!(handshake, "helper handshakes did not complete");
        assert!(holder_closed, "stdout holder did not finish after release");
        assert!(
            early.is_ok(),
            "warmup must return without waiting for inherited stdout EOF"
        );
        assert!(outcome.is_some(), "warmup outcome missing after release");
        assert!(joined.is_ok(), "warmup worker panicked");
    }

    #[tokio::test]
    async fn cancel_during_lifecycle_lock_wait_releases_registry_lease() {
        let root = tempfile::tempdir().unwrap();
        fs::set_permissions(root.path(), fs::Permissions::from_mode(0o700)).unwrap();
        let store = root.path().join("store");
        fs::create_dir(&store).unwrap();
        fs::set_permissions(&store, fs::Permissions::from_mode(0o700)).unwrap();
        let profiles = GoProfiles::new(store);
        let profile = profiles
            .create(
                "cancel",
                &["opencode".to_owned()],
                true,
                true,
                b"SYNTHETIC-GO-KEY-C1B-CANCEL",
            )
            .unwrap_or_else(|error| panic!("create fixture profile: {}", error.code()));
        let lease = GoOpenCodeLease::from_registry(
            &profiles,
            &profile.account,
            &profile.profile_id,
            &profile.binding_revision,
        )
        .unwrap_or_else(|error| panic!("bind fixture profile: {}", error.code()));
        let profile_root = lease.profile_root().to_path_buf();
        let lifecycle_dir = profile_root.join(LIFECYCLE_DIR);
        fs::create_dir(&lifecycle_dir).unwrap();
        fs::set_permissions(&lifecycle_dir, fs::Permissions::from_mode(0o700)).unwrap();
        for name in [GATE_LOCK, WARMUP_LOCK] {
            let path = lifecycle_dir.join(name);
            fs::write(&path, b"").unwrap();
            fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        }
        let gate = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(lifecycle_dir.join(GATE_LOCK))
            .unwrap();
        flock(&gate, FlockOperation::NonBlockingLockExclusive).unwrap();
        let warmup_probe = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(lifecycle_dir.join(WARMUP_LOCK))
            .unwrap();
        let spawn_marker = root.path().join("cli-spawned");
        let executable = write_helper(
            root.path(),
            "fake-cli",
            &format!(
                "#!/bin/sh\nprintf 'spawned\\n' > '{}'\nexit 0\n",
                spawn_marker.display()
            ),
        );
        let identity = OpenCodeIdentity::new(
            executable.clone(),
            "2.6.0",
            DataLayout::for_profile(profile_root.clone())
                .data_home()
                .join("opencode")
                .join("opencode.db"),
        );
        let workdir = root.path().join("work");
        fs::create_dir(&workdir).unwrap();
        fs::set_permissions(&workdir, fs::Permissions::from_mode(0o700)).unwrap();
        let mut runtime = GoRegistryRuntime::new(lease);
        let task = tokio::spawn(async move { runtime.admit(identity, Vec::new(), workdir).await });
        let mut contended = false;
        for _ in 0..100_000 {
            if shared_lock_held(&warmup_probe) {
                contended = true;
                break;
            }
            if task.is_finished() {
                break;
            }
            tokio::task::yield_now().await;
        }
        task.abort();
        let _ = task.await;
        let profile_lock_probe = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(profile_root.join("lock"))
            .unwrap();
        let mut released_while_held = false;
        for _ in 0..100_000 {
            if !shared_lock_held(&profile_lock_probe) {
                released_while_held = true;
                break;
            }
            tokio::task::yield_now().await;
        }
        let key = b"SYNTHETIC-ROTATED-GO-KEY-C1B";
        let mut rotation_failure = None;
        let rotated_while_held = match profiles.rotate(
            &profile.account,
            &profile.binding_revision,
            true,
            true,
            true,
            key,
        ) {
            Ok(_) => true,
            Err(GoProfileError::RotationBusy) => false,
            Err(error) => {
                rotation_failure = Some(error.code());
                false
            }
        };
        drop(gate);
        let mut cleanup_rotated = rotated_while_held;
        if !cleanup_rotated && rotation_failure.is_none() {
            for _ in 0..100_000 {
                if !shared_lock_held(&profile_lock_probe) {
                    break;
                }
                tokio::task::yield_now().await;
            }
            match profiles.rotate(
                &profile.account,
                &profile.binding_revision,
                true,
                true,
                true,
                key,
            ) {
                Ok(_) => cleanup_rotated = true,
                Err(GoProfileError::RotationBusy) => {}
                Err(error) => rotation_failure = Some(error.code()),
            }
        }
        let marker_absent = !lifecycle_dir.join(MARKER_FILE).exists();
        let spawn_absent = !spawn_marker.exists();
        assert!(contended, "admission did not reach the contended gate");
        assert!(
            rotation_failure.is_none(),
            "unexpected rotation failure: {rotation_failure:?}"
        );
        assert!(
            released_while_held,
            "cancelled admission must release the registry lease while the gate is held"
        );
        assert!(
            rotated_while_held,
            "cancelled admission must permit rotation while the gate is held"
        );
        assert!(
            cleanup_rotated,
            "registry lease was not released after cancellation"
        );
        assert!(
            marker_absent,
            "cancellation must not publish a ready marker"
        );
        assert!(spawn_absent, "cancellation must not spawn the CLI");
    }
    #[test]
    fn held_registry_lock_fails_revalidation_admission_and_marker_probe_without_spawn() {
        let root = tempfile::tempdir().unwrap();
        fs::set_permissions(root.path(), fs::Permissions::from_mode(0o700)).unwrap();
        let store = root.path().join("store");
        fs::create_dir(&store).unwrap();
        fs::set_permissions(&store, fs::Permissions::from_mode(0o700)).unwrap();
        let profiles = GoProfiles::new(store.clone());
        let profile = profiles
            .create(
                "locked-registry",
                &["opencode".to_owned()],
                true,
                true,
                b"SYNTHETIC-GO-KEY-442-LOCKED",
            )
            .unwrap_or_else(|error| panic!("create locked profile: {}", error.code()));
        let profile_root = {
            let lease = GoOpenCodeLease::from_registry(
                &profiles,
                &profile.account,
                &profile.profile_id,
                &profile.binding_revision,
            )
            .expect("bind locked profile");
            lease.profile_root().to_path_buf()
        };
        let spawn_marker = root.path().join("cli-spawned");
        let executable = write_helper(
            root.path(),
            "fake-cli",
            &format!(
                "#!/bin/sh\nprintf 'spawned\\n' > '{}'\nexit 0\n",
                spawn_marker.display()
            ),
        );
        let identity = OpenCodeIdentity::new(
            executable.clone(),
            "2.6.0",
            DataLayout::for_profile(profile_root.clone())
                .data_home()
                .join("opencode")
                .join("opencode.db"),
        );
        let workdir = root.path().join("work");
        fs::create_dir(&workdir).unwrap();
        fs::set_permissions(&workdir, fs::Permissions::from_mode(0o700)).unwrap();
        let lease_revalidation = GoOpenCodeLease::from_registry(
            &profiles,
            &profile.account,
            &profile.profile_id,
            &profile.binding_revision,
        )
        .expect("bind revalidation lease");
        let lease_admission = GoOpenCodeLease::from_registry(
            &profiles,
            &profile.account,
            &profile.profile_id,
            &profile.binding_revision,
        )
        .expect("bind admission lease");
        let lease_marker = GoOpenCodeLease::from_registry(
            &profiles,
            &profile.account,
            &profile.profile_id,
            &profile.binding_revision,
        )
        .expect("bind marker lease");
        let lifecycle = GoOpenCodeLifecycle::new(profile_root.clone()).expect("lifecycle");
        let registry_lock_path = store.join("go-profiles").join("registry.lock");
        let registry_lock = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&registry_lock_path)
            .expect("open registry lock");
        flock(&registry_lock, FlockOperation::NonBlockingLockExclusive)
            .expect("hold registry lock");
        let mut runtime_admission = GoRegistryRuntime::new(lease_admission);
        let identity_marker = identity.clone();
        let (reval_tx, reval_rx) = mpsc::channel();
        let (admit_tx, admit_rx) = mpsc::channel();
        let (marker_tx, marker_rx) = mpsc::channel();
        let (started_tx, started_rx) = mpsc::channel();
        let started_reval = started_tx.clone();
        let revalidation = thread::spawn(move || {
            let _ = started_reval.send(());
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("runtime");
            let result = runtime.block_on(revalidate_go_source(&lease_revalidation));
            let _ = reval_tx.send(result);
        });
        let started_admit = started_tx.clone();
        let admission = thread::spawn(move || {
            let _ = started_admit.send(());
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("runtime");
            let result = runtime.block_on(async move {
                runtime_admission.admit(identity, Vec::new(), workdir).await
            });
            let _ = admit_tx.send(result);
        });
        let started_marker = started_tx;
        let marker_probe = thread::spawn(move || {
            let _ = started_marker.send(());
            let result = lifecycle.ready_marker(&lease_marker, &identity_marker);
            let _ = marker_tx.send(result.map(|marker| marker.is_some()));
        });
        for _ in 0..3 {
            started_rx
                .recv_timeout(BOUNDED_WAIT)
                .expect("worker thread started");
        }
        let reval_early = reval_rx.recv_timeout(Duration::from_secs(2));
        let admit_early = admit_rx.recv_timeout(Duration::from_secs(2));
        let marker_early = marker_rx.recv_timeout(Duration::from_secs(2));
        drop(registry_lock);
        if reval_early.is_err() {
            let _ = reval_rx.recv_timeout(BOUNDED_WAIT);
        }
        if admit_early.is_err() {
            let _ = admit_rx.recv_timeout(BOUNDED_WAIT);
        }
        if marker_early.is_err() {
            let _ = marker_rx.recv_timeout(BOUNDED_WAIT);
        }
        let revalidation_joined = revalidation.join();
        let admission_joined = admission.join();
        let marker_joined = marker_probe.join();
        let marker_absent = !profile_root.join(LIFECYCLE_DIR).join(MARKER_FILE).exists();
        let spawn_absent = !spawn_marker.exists();
        assert!(revalidation_joined.is_ok(), "revalidation worker panicked");
        assert!(admission_joined.is_ok(), "admission worker panicked");
        assert!(marker_joined.is_ok(), "marker worker panicked");
        assert!(
            matches!(
                reval_early,
                Ok(Err(GoOpenCodeError::Source(GoProfileError::RotationBusy)))
            ),
            "revalidation must fail promptly while registry lock is held: {reval_early:?}"
        );
        assert!(
            matches!(admit_early, Ok(Err(code)) if code == "go_profile_rotation_busy"),
            "admission must fail promptly while registry lock is held: {admit_early:?}"
        );
        assert!(
            matches!(
                marker_early,
                Ok(Err(GoOpenCodeError::Source(GoProfileError::RotationBusy)))
            ),
            "marker probe must not block on held registry lock: {marker_early:?}"
        );
        assert!(marker_absent, "failed admission must not publish a marker");
        assert!(spawn_absent, "failed admission must not spawn the CLI");
    }
}
