//! Локальный реестр именованных профилей OpenCode Go.
//!
//! Профиль называет владелец на машине: одна запись на допустимое имя аккаунта,
//! один неизменяемый файл ключа на ревизию и стабильный замок профиля. Ключ
//! принимается только из ограниченного неинтерактивного stdin и не попадает в
//! argv, окружение, статус, журналы или сообщения об ошибках. Манифест реестра
//! заменяется атомарно, а читатели удерживают разделяемую аренду версии, пока
//! используют проверенный источник.

use std::{
    collections::{BTreeMap, BTreeSet},
    fmt,
    fs::File,
    io::{self, Read as _, Write as _},
    os::fd::OwnedFd,
    os::unix::fs::FileExt as _,
    path::{Component, Path, PathBuf},
    process::ExitCode,
};

use canterlot_proto::limits::valid_account;
use rustix::{
    fs::{
        AtFlags, Dir, FileType, FlockOperation, Mode, OFlags, flock, fstat, mkdirat, openat,
        statat, unlinkat,
    },
    io::Errno,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::{config, machine::nofollow};

mod guard;
pub use guard::{GUARD_VERSION, GuardHarness, GuardRole, GuardSpec, ProfileProcessGuard};
pub(crate) use guard::{OpenCodeGuardState, current_boot_id, guard_process_proven_dead};

/// Наибольшая длина самого ключа без завершающего перевода строки.
pub const MAX_KEY_BYTES: usize = 4096;
const MAX_KEY_INPUT_BYTES: usize = MAX_KEY_BYTES + 2;
const MAX_MANIFEST_BYTES: u64 = 4 * 1024 * 1024;
const REGISTRY_DIR: &str = "go-profiles";
const MANIFEST_FILE: &str = "manifest.json";
const REGISTRY_LOCK: &str = "registry.lock";
const PROFILES_DIR: &str = "profiles";
const PROFILE_LOCK: &str = "lock";
const KEYS_DIR: &str = "keys";
const MANIFEST_TEMP_PREFIX: &str = ".manifest.tmp-";
const KEY_TEMP_PREFIX: &str = ".tmp-key-";
const MANIFEST_VERSION: u32 = 1;

const DIR_FLAGS: OFlags = OFlags::RDONLY
    .union(OFlags::DIRECTORY)
    .union(OFlags::NOFOLLOW)
    .union(OFlags::CLOEXEC);

#[cfg(any(test, feature = "test-seams"))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[doc(hidden)]
pub enum ManifestFault {
    BeforeRename,
    AfterRenameBeforeRootSync,
}

#[cfg(any(test, feature = "test-seams"))]
thread_local! {
    static MANIFEST_FAULT: std::cell::Cell<Option<ManifestFault>> =
        const { std::cell::Cell::new(None) };
    static BEFORE_MANIFEST_PUBLISH_HOOK: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
        const { std::cell::RefCell::new(None) };
    static BEFORE_MANIFEST_READ_FSTAT_HOOK: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
        const { std::cell::RefCell::new(None) };
}

#[cfg(any(test, feature = "test-seams"))]
#[doc(hidden)]
pub fn set_manifest_fault(fault: Option<ManifestFault>) {
    MANIFEST_FAULT.with(|slot| slot.set(fault));
}

#[cfg(any(test, feature = "test-seams"))]
#[doc(hidden)]
pub fn set_before_manifest_publish_hook(hook: impl FnOnce() + 'static) {
    BEFORE_MANIFEST_PUBLISH_HOOK.with(|slot| *slot.borrow_mut() = Some(Box::new(hook)));
}

#[cfg(any(test, feature = "test-seams"))]
#[doc(hidden)]
pub fn set_before_manifest_read_fstat_hook(hook: impl FnOnce() + 'static) {
    BEFORE_MANIFEST_READ_FSTAT_HOOK.with(|slot| *slot.borrow_mut() = Some(Box::new(hook)));
}

#[cfg(any(test, feature = "test-seams"))]
fn take_manifest_fault_before_rename() -> bool {
    MANIFEST_FAULT.with(|slot| {
        if slot.get() == Some(ManifestFault::BeforeRename) {
            slot.set(None);
            true
        } else {
            false
        }
    })
}

#[cfg(not(any(test, feature = "test-seams")))]
fn take_manifest_fault_before_rename() -> bool {
    false
}

#[cfg(any(test, feature = "test-seams"))]
fn take_manifest_fault_after_rename() -> bool {
    MANIFEST_FAULT.with(|slot| {
        if slot.get() == Some(ManifestFault::AfterRenameBeforeRootSync) {
            slot.set(None);
            true
        } else {
            false
        }
    })
}

#[cfg(not(any(test, feature = "test-seams")))]
fn take_manifest_fault_after_rename() -> bool {
    false
}

#[cfg(any(test, feature = "test-seams"))]
fn run_before_manifest_publish_hook() {
    BEFORE_MANIFEST_PUBLISH_HOOK.with(|slot| {
        if let Some(hook) = slot.borrow_mut().take() {
            hook();
        }
    });
}

#[cfg(not(any(test, feature = "test-seams")))]
fn run_before_manifest_publish_hook() {}

#[cfg(any(test, feature = "test-seams"))]
fn run_before_manifest_read_fstat_hook() {
    BEFORE_MANIFEST_READ_FSTAT_HOOK.with(|slot| {
        if let Some(hook) = slot.borrow_mut().take() {
            hook();
        }
    });
}

#[cfg(not(any(test, feature = "test-seams")))]
fn run_before_manifest_read_fstat_hook() {}

/// Устойчивые машинные диагностики подкоманды `go`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GoProfileError {
    AccountInvalid,
    HarnessInvalid,
    ConfirmationRequired,
    KeyMissing,
    KeyTooLarge,
    KeyInvalid,
    KeyInteractive,
    AlreadyExists,
    SourceDuplicate,
    NotFound,
    RevisionStale,
    RotationBusy,
    CommitUncertain,
    StateInvalid,
    ConfigInvalid,
    SourceMissing,
    SourceChanged,
    SourceLinked,
    SourceOverpermissive,
}

impl GoProfileError {
    pub fn code(self) -> &'static str {
        match self {
            Self::AccountInvalid => "go_profile_account_invalid",
            Self::HarnessInvalid => "go_profile_harness_invalid",
            Self::ConfirmationRequired => "go_profile_confirmation_required",
            Self::KeyMissing => "go_profile_key_missing",
            Self::KeyTooLarge => "go_profile_key_too_large",
            Self::KeyInvalid => "go_profile_key_invalid",
            Self::KeyInteractive => "go_profile_key_interactive",
            Self::AlreadyExists => "go_profile_already_exists",
            Self::SourceDuplicate => "go_profile_source_duplicate",
            Self::NotFound => "go_profile_not_found",
            Self::RevisionStale => "go_profile_revision_stale",
            Self::RotationBusy => "go_profile_rotation_busy",
            Self::CommitUncertain => "go_profile_commit_uncertain",
            Self::StateInvalid => "go_profile_state_invalid",
            Self::ConfigInvalid => "go_profile_config_invalid",
            Self::SourceMissing => "go_profile_source_missing",
            Self::SourceChanged => "go_profile_source_changed",
            Self::SourceLinked => "go_profile_source_linked",
            Self::SourceOverpermissive => "go_profile_source_overpermissive",
        }
    }
}

impl fmt::Display for GoProfileError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.code())
    }
}

impl std::error::Error for GoProfileError {}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SourceState {
    Ok,
    Missing,
    Changed,
    Linked,
    Overpermissive,
}

impl SourceState {
    fn as_str(self) -> &'static str {
        match self {
            Self::Ok => "ok",
            Self::Missing => "missing",
            Self::Changed => "changed",
            Self::Linked => "linked",
            Self::Overpermissive => "overpermissive",
        }
    }

    fn error(self) -> GoProfileError {
        match self {
            Self::Ok => GoProfileError::StateInvalid,
            Self::Missing => GoProfileError::SourceMissing,
            Self::Changed => GoProfileError::SourceChanged,
            Self::Linked => GoProfileError::SourceLinked,
            Self::Overpermissive => GoProfileError::SourceOverpermissive,
        }
    }
}

/// Публичное описание профиля: без ключа, отпечатка, путей и сырых ошибок.
#[derive(Clone, Serialize)]
pub struct PublicProfile {
    pub account: String,
    pub profile_id: String,
    pub binding_revision: String,
    pub harnesses: Vec<String>,
    pub extra_usage_off_confirmed: bool,
    pub distinct_quota_confirmed: bool,
    pub source_state: String,
    pub provider_access: String,
    pub activation: String,
}

#[derive(Clone, Serialize)]
pub struct PublicStatus {
    pub profiles: Vec<PublicProfile>,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct StoredProfile {
    account: String,
    profile_id: String,
    binding_revision: String,
    harnesses: Vec<String>,
    extra_usage_off_confirmed: bool,
    distinct_quota_confirmed: bool,
    key_sha256: String,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct StoredManifest {
    version: u32,
    profiles: BTreeMap<String, StoredProfile>,
}

impl StoredManifest {
    fn empty() -> Self {
        Self {
            version: MANIFEST_VERSION,
            profiles: BTreeMap::new(),
        }
    }
}

impl StoredProfile {
    fn to_public(&self, source_state: SourceState) -> PublicProfile {
        PublicProfile {
            account: self.account.clone(),
            profile_id: self.profile_id.clone(),
            binding_revision: self.binding_revision.clone(),
            harnesses: self.harnesses.clone(),
            extra_usage_off_confirmed: self.extra_usage_off_confirmed,
            distinct_quota_confirmed: self.distinct_quota_confirmed,
            source_state: source_state.as_str().to_owned(),
            provider_access: "unverified".to_owned(),
            activation: "disabled".to_owned(),
        }
    }
}

/// Команды CLI без ключа: ключ читает только [`run_cli`] из stdin.
pub enum CliCommand {
    Create {
        config: PathBuf,
        account: String,
        harnesses: Vec<String>,
        confirm_extra_usage_off: bool,
        confirm_distinct_quota: bool,
    },
    Rotate {
        config: PathBuf,
        account: String,
        expected_revision: String,
        confirm_same_subscription: bool,
        confirm_extra_usage_off: bool,
        confirm_distinct_quota: bool,
    },
    Status {
        config: PathBuf,
        json: bool,
    },
}

/// Локальный реестр в каталоге данных воркера.
#[derive(Clone)]
pub struct GoProfiles {
    data_dir: PathBuf,
}

/// Проверенная версия под разделяемой арендой профиля. Аренда и открытый файл
/// ключа живут столько же, сколько значение: ротация не может вытеснить версию,
/// пока её удерживает читатель.
pub struct VerifiedGoProfile {
    data_dir: PathBuf,
    account: String,
    profile_id: String,
    binding_revision: String,
    harnesses: Vec<String>,
    profile_root: PathBuf,
    key_file: PathBuf,
    expected_sha256: String,
    profile_dev: u64,
    profile_ino: u64,
    lease_dev: u64,
    lease_ino: u64,
    _key: File,
    _lease: File,
}

impl VerifiedGoProfile {
    pub fn account(&self) -> &str {
        &self.account
    }

    pub fn profile_id(&self) -> &str {
        &self.profile_id
    }

    pub fn binding_revision(&self) -> &str {
        &self.binding_revision
    }

    pub fn harnesses(&self) -> &[String] {
        &self.harnesses
    }

    pub fn profile_root(&self) -> &Path {
        &self.profile_root
    }

    pub fn key_file(&self) -> &Path {
        &self.key_file
    }

    pub fn public_profile(&self) -> PublicProfile {
        PublicProfile {
            account: self.account.clone(),
            profile_id: self.profile_id.clone(),
            binding_revision: self.binding_revision.clone(),
            harnesses: self.harnesses.clone(),
            extra_usage_off_confirmed: true,
            distinct_quota_confirmed: true,
            source_state: SourceState::Ok.as_str().to_owned(),
            provider_access: "unverified".to_owned(),
            activation: "disabled".to_owned(),
        }
    }

    /// Повторно читает ограниченный ключ с того же проверенного дескриптора
    /// под удержанной разделяемой арендой. Содержимое, путь и текущая запись
    /// манифеста сверяются заново; замена источника даёт ошибку без данных.
    pub fn read_key_bounded(&self) -> Result<Vec<u8>, GoProfileError> {
        self.read_key_bounded_mode(FlockMode::Blocking)
    }

    /// Неблокирующее повторное чтение для опроса: явная занятость замка
    /// манифеста сообщается как [`GoProfileError::RotationBusy`].
    pub(crate) fn read_key_bounded_nonblocking(&self) -> Result<Vec<u8>, GoProfileError> {
        self.read_key_bounded_mode(FlockMode::NonBlocking)
    }

    fn read_key_bounded_mode(&self, mode: FlockMode) -> Result<Vec<u8>, GoProfileError> {
        let before = fstat(&self._key).map_err(|_| GoProfileError::StateInvalid)?;
        if validate_read_key_stat(&before).map_err(SourceState::error)? {
            return Err(self.classify_detached_source(&before));
        }
        let size = usize::try_from(before.st_size).map_err(|_| GoProfileError::SourceChanged)?;
        if size == 0 || size > MAX_KEY_BYTES {
            return Err(GoProfileError::SourceChanged);
        }
        let mut bytes = vec![0u8; size];
        let mut offset = 0usize;
        while offset < size {
            match self._key.read_at(&mut bytes[offset..], offset as u64) {
                Ok(0) => return Err(GoProfileError::SourceChanged),
                Ok(read) => offset += read,
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(_) => return Err(GoProfileError::StateInvalid),
            }
        }
        let after = fstat(&self._key).map_err(|_| GoProfileError::StateInvalid)?;
        if validate_read_key_stat(&after).map_err(SourceState::error)? {
            return Err(self.classify_detached_source(&after));
        }
        if after.st_dev != before.st_dev
            || after.st_ino != before.st_ino
            || after.st_size != before.st_size
            || sha256_hex(&bytes) != self.expected_sha256
        {
            return Err(GoProfileError::SourceChanged);
        }
        self.verify_current_source_path(&before)?;
        let registry = GoProfiles {
            data_dir: self.data_dir.clone(),
        }
        .open_registry(false)?
        .ok_or(GoProfileError::SourceChanged)?;
        let manifest = registry.load_snapshot_mode(mode)?;
        let record = manifest
            .profiles
            .get(&self.account)
            .ok_or(GoProfileError::SourceChanged)?;
        if record.profile_id != self.profile_id
            || record.binding_revision != self.binding_revision
            || record.key_sha256 != self.expected_sha256
            || record.harnesses != self.harnesses
        {
            return Err(GoProfileError::SourceChanged);
        }
        Ok(bytes)
    }

    fn classify_detached_source(&self, opened: &rustix::fs::Stat) -> GoProfileError {
        match self.verify_current_source_path(opened) {
            Ok(()) => GoProfileError::SourceChanged,
            Err(error) => error,
        }
    }

    fn verify_current_source_path(&self, opened: &rustix::fs::Stat) -> Result<(), GoProfileError> {
        let profile_fd = nofollow::open_dir(&self.profile_root).map_err(|error| {
            if error == Errno::NOENT {
                GoProfileError::SourceMissing
            } else if nofollow::is_link_error(error) {
                GoProfileError::SourceLinked
            } else {
                GoProfileError::StateInvalid
            }
        })?;
        let profile_stat = fstat(&profile_fd).map_err(|_| GoProfileError::StateInvalid)?;
        if FileType::from_raw_mode(profile_stat.st_mode) != FileType::Directory
            || profile_stat.st_uid != current_uid()
            || (profile_stat.st_mode & 0o077) != 0
        {
            return Err(GoProfileError::SourceOverpermissive);
        }
        if profile_stat.st_dev != self.profile_dev || profile_stat.st_ino != self.profile_ino {
            return Err(GoProfileError::SourceChanged);
        }
        let lock_stat = match statat(&profile_fd, PROFILE_LOCK, AtFlags::SYMLINK_NOFOLLOW) {
            Ok(stat) => stat,
            Err(_) => return Err(GoProfileError::StateInvalid),
        };
        if !private_regular_stat(&lock_stat)
            || lock_stat.st_dev != self.lease_dev
            || lock_stat.st_ino != self.lease_ino
        {
            return Err(GoProfileError::StateInvalid);
        }
        let keys_fd = open_source_dir(&profile_fd, KEYS_DIR).map_err(SourceState::error)?;
        let key_name = format!("{}.key", self.binding_revision);
        let path_stat = match statat(&keys_fd, &key_name, AtFlags::SYMLINK_NOFOLLOW) {
            Ok(stat) => stat,
            Err(Errno::NOENT) => return Err(GoProfileError::SourceMissing),
            Err(_) => return Err(GoProfileError::SourceOverpermissive),
        };
        validate_key_stat(&path_stat).map_err(SourceState::error)?;
        if path_stat.st_dev != opened.st_dev
            || path_stat.st_ino != opened.st_ino
            || path_stat.st_size != opened.st_size
        {
            return Err(GoProfileError::SourceChanged);
        }
        let fd = openat(
            &keys_fd,
            &key_name,
            OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK,
            Mode::empty(),
        )
        .map_err(|error| {
            if error == Errno::NOENT {
                GoProfileError::SourceMissing
            } else {
                GoProfileError::SourceChanged
            }
        })?;
        let path_file = File::from(fd);
        let current = fstat(&path_file).map_err(|_| GoProfileError::StateInvalid)?;
        validate_key_stat(&current).map_err(SourceState::error)?;
        if current.st_dev != opened.st_dev || current.st_ino != opened.st_ino {
            return Err(GoProfileError::SourceChanged);
        }
        Ok(())
    }
}

impl fmt::Debug for VerifiedGoProfile {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("VerifiedGoProfile")
            .field("account", &self.account)
            .field("profile_id", &self.profile_id)
            .field("binding_revision", &self.binding_revision)
            .finish_non_exhaustive()
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum FlockMode {
    Blocking,
    NonBlocking,
}

/// Неблокирующий разделяемый захват сообщает только явную занятость
/// существующим [`GoProfileError::RotationBusy`], не смешивая её с ошибками состояния.
fn lock_shared_flock(lock: &File, mode: FlockMode) -> Result<(), GoProfileError> {
    match mode {
        FlockMode::Blocking => {
            flock(lock, FlockOperation::LockShared).map_err(|_| GoProfileError::StateInvalid)
        }
        FlockMode::NonBlocking => match flock(lock, FlockOperation::NonBlockingLockShared) {
            Ok(()) => Ok(()),
            Err(Errno::WOULDBLOCK) => Err(GoProfileError::RotationBusy),
            Err(_) => Err(GoProfileError::StateInvalid),
        },
    }
}

struct Registry {
    data_dir: PathBuf,
    root: OwnedFd,
}

impl Registry {
    fn root_path(&self) -> PathBuf {
        self.data_dir.join(REGISTRY_DIR)
    }

    fn profile_root_path(&self, profile_id: &str) -> PathBuf {
        self.root_path().join(PROFILES_DIR).join(profile_id)
    }

    fn key_file_path(&self, profile_id: &str, revision: &str) -> PathBuf {
        self.profile_root_path(profile_id)
            .join(KEYS_DIR)
            .join(format!("{revision}.key"))
    }

    fn open_profiles(&self, create: bool) -> Result<Option<OwnedFd>, GoProfileError> {
        match openat(&self.root, PROFILES_DIR, DIR_FLAGS, Mode::empty()) {
            Ok(fd) => {
                verify_private_dir_fd(&fd)?;
                Ok(Some(fd))
            }
            Err(Errno::NOENT) if create => {
                match mkdirat(&self.root, PROFILES_DIR, Mode::from_bits_truncate(0o700)) {
                    Ok(()) | Err(Errno::EXIST) => {}
                    Err(_) => return Err(GoProfileError::StateInvalid),
                }
                if nofollow::sync_dir(&self.root).is_err() {
                    return Err(GoProfileError::StateInvalid);
                }
                let fd = openat(&self.root, PROFILES_DIR, DIR_FLAGS, Mode::empty())
                    .map_err(|_| GoProfileError::StateInvalid)?;
                verify_private_dir_fd(&fd)?;
                Ok(Some(fd))
            }
            Err(Errno::NOENT) => Ok(None),
            Err(_) => Err(GoProfileError::StateInvalid),
        }
    }

    fn lock_exclusive(&self) -> Result<File, GoProfileError> {
        let lock = open_lock_file(&self.root, REGISTRY_LOCK, true)?;
        flock(&lock, FlockOperation::LockExclusive).map_err(|_| GoProfileError::StateInvalid)?;
        Ok(lock)
    }

    fn lock_shared(&self) -> Result<File, GoProfileError> {
        self.lock_shared_mode(FlockMode::Blocking)
    }

    fn lock_shared_mode(&self, mode: FlockMode) -> Result<File, GoProfileError> {
        let lock = open_lock_file(&self.root, REGISTRY_LOCK, false)?;
        lock_shared_flock(&lock, mode)?;
        Ok(lock)
    }

    fn cleanup_registry_temps(&self) -> Result<(), GoProfileError> {
        for name in list_entries(&self.root)? {
            if managed_manifest_temp_name(&name) {
                let _ = remove_managed_regular(&self.root, &name);
            }
        }
        Ok(())
    }

    fn read_manifest_file(&self) -> Result<Option<StoredManifest>, GoProfileError> {
        let fd = match openat(
            &self.root,
            MANIFEST_FILE,
            OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK,
            Mode::empty(),
        ) {
            Ok(fd) => fd,
            Err(Errno::NOENT) => return Ok(None),
            Err(_) => return Err(GoProfileError::StateInvalid),
        };
        let mut file = File::from(fd);
        run_before_manifest_read_fstat_hook();
        let stat = fstat(&file).map_err(|_| GoProfileError::StateInvalid)?;
        if !private_regular_stat(&stat)
            || stat.st_size <= 0
            || stat.st_size as u64 > MAX_MANIFEST_BYTES
        {
            return Err(GoProfileError::StateInvalid);
        }
        let mut bytes = Vec::new();
        if std::io::Read::by_ref(&mut file)
            .take(MAX_MANIFEST_BYTES + 1)
            .read_to_end(&mut bytes)
            .is_err()
            || bytes.is_empty()
            || bytes.len() as u64 > MAX_MANIFEST_BYTES
        {
            return Err(GoProfileError::StateInvalid);
        }
        let manifest: StoredManifest =
            serde_json::from_slice(&bytes).map_err(|_| GoProfileError::StateInvalid)?;
        validate_manifest(&manifest)?;
        Ok(Some(manifest))
    }

    fn state_exists_without_manifest(&self) -> Result<bool, GoProfileError> {
        for name in list_entries(&self.root)? {
            if name == REGISTRY_LOCK || managed_manifest_temp_name(&name) {
                continue;
            }
            if name == PROFILES_DIR {
                match openat(&self.root, PROFILES_DIR, DIR_FLAGS, Mode::empty()) {
                    Ok(fd) => {
                        verify_private_dir_fd(&fd)?;
                        if !list_entries(&fd)?.is_empty() {
                            return Ok(true);
                        }
                    }
                    Err(_) => return Err(GoProfileError::StateInvalid),
                }
                continue;
            }
            return Ok(true);
        }
        Ok(false)
    }

    fn load_snapshot(&self) -> Result<StoredManifest, GoProfileError> {
        self.load_snapshot_mode(FlockMode::Blocking)
    }

    fn load_snapshot_mode(&self, mode: FlockMode) -> Result<StoredManifest, GoProfileError> {
        let _shared = self.lock_shared_mode(mode)?;
        self.load_manifest_locked()
    }

    fn load_manifest_locked(&self) -> Result<StoredManifest, GoProfileError> {
        let manifest = match self.read_manifest_file()? {
            Some(manifest) => manifest,
            None => {
                if self.state_exists_without_manifest()? {
                    return Err(GoProfileError::StateInvalid);
                }
                return Ok(StoredManifest::empty());
            }
        };
        if manifest.profiles.is_empty()
            && let Some(profiles_fd) = self.open_profiles(false)?
            && !list_entries(&profiles_fd)?.is_empty()
        {
            return Err(GoProfileError::StateInvalid);
        }
        Ok(manifest)
    }

    fn write_manifest(&self, manifest: &StoredManifest) -> Result<(), GoProfileError> {
        let bytes = serde_json::to_vec(manifest).map_err(|_| GoProfileError::StateInvalid)?;
        if bytes.len() as u64 > MAX_MANIFEST_BYTES {
            return Err(GoProfileError::StateInvalid);
        }
        let temp = format!("{MANIFEST_TEMP_PREFIX}{}", Uuid::now_v7());
        let mut file = create_private_file(&self.root, &temp, 0o600)?;
        let written = (|| -> Result<(), GoProfileError> {
            file.write_all(&bytes)
                .map_err(|_| GoProfileError::StateInvalid)?;
            file.sync_all().map_err(|_| GoProfileError::StateInvalid)?;
            Ok(())
        })();
        if let Err(error) = written {
            drop(file);
            let _ = remove_managed_regular(&self.root, &temp);
            return Err(error);
        }
        if take_manifest_fault_before_rename() {
            drop(file);
            let _ = remove_managed_regular(&self.root, &temp);
            return Err(GoProfileError::StateInvalid);
        }
        if nofollow::rename_at(&self.root, &temp, MANIFEST_FILE).is_err() {
            drop(file);
            let _ = remove_managed_regular(&self.root, &temp);
            return Err(GoProfileError::StateInvalid);
        }
        if take_manifest_fault_after_rename() || nofollow::sync_dir(&self.root).is_err() {
            return Err(GoProfileError::CommitUncertain);
        }
        Ok(())
    }
}

impl GoProfiles {
    pub fn new(data_dir: impl Into<PathBuf>) -> Self {
        Self {
            data_dir: data_dir.into(),
        }
    }

    /// Создаёт именованный профиль. Ключ уже прочитан из stdin или передан
    /// вызывающим кодом; глобальный замок берётся только после проверки ключа.
    pub fn create(
        &self,
        account: &str,
        harnesses: &[String],
        confirm_extra_usage_off: bool,
        confirm_distinct_quota: bool,
        key: &[u8],
    ) -> Result<PublicProfile, GoProfileError> {
        validate_account(account)?;
        let harnesses = validate_harnesses(harnesses)?;
        if !confirm_extra_usage_off || !confirm_distinct_quota {
            return Err(GoProfileError::ConfirmationRequired);
        }
        let key = validate_key_input(key)?;
        let digest = sha256_hex(&key);
        let registry = self
            .open_registry(true)?
            .ok_or(GoProfileError::StateInvalid)?;
        let _global = registry.lock_exclusive()?;
        registry.cleanup_registry_temps()?;
        let mut manifest = registry.load_manifest_locked()?;
        if manifest.profiles.contains_key(account) {
            return Err(GoProfileError::AlreadyExists);
        }
        if manifest
            .profiles
            .values()
            .any(|record| record.key_sha256 == digest)
        {
            return Err(GoProfileError::SourceDuplicate);
        }
        let profile_id = Uuid::now_v7().to_string();
        let revision = Uuid::now_v7().to_string();
        let profiles_fd = registry
            .open_profiles(true)?
            .ok_or(GoProfileError::StateInvalid)?;
        match mkdirat(&profiles_fd, &profile_id, Mode::from_bits_truncate(0o700)) {
            Ok(()) => {}
            Err(_) => return Err(GoProfileError::StateInvalid),
        }
        let profile_fd = open_private_dir(&profiles_fd, &profile_id)?;
        let _profile_lock = open_lock_file(&profile_fd, PROFILE_LOCK, true)?;
        match mkdirat(&profile_fd, KEYS_DIR, Mode::from_bits_truncate(0o700)) {
            Ok(()) => {}
            Err(_) => {
                cleanup_profile_created(&profiles_fd, &profile_fd, &profile_id, None);
                return Err(GoProfileError::StateInvalid);
            }
        }
        let keys_fd = match open_private_dir(&profile_fd, KEYS_DIR) {
            Ok(fd) => fd,
            Err(error) => {
                cleanup_profile_created(&profiles_fd, &profile_fd, &profile_id, None);
                return Err(error);
            }
        };
        let key_name = format!("{revision}.key");
        if let Err(error) = write_key_file(&keys_fd, &key_name, &key) {
            cleanup_profile_created(
                &profiles_fd,
                &profile_fd,
                &profile_id,
                Some((&keys_fd, key_name.as_str())),
            );
            return Err(error);
        }
        let record = StoredProfile {
            account: account.to_owned(),
            profile_id: profile_id.clone(),
            binding_revision: revision.clone(),
            harnesses,
            extra_usage_off_confirmed: true,
            distinct_quota_confirmed: true,
            key_sha256: digest,
        };
        manifest.profiles.insert(account.to_owned(), record.clone());
        if nofollow::sync_dir(&profile_fd).is_err() || nofollow::sync_dir(&profiles_fd).is_err() {
            cleanup_profile_created(
                &profiles_fd,
                &profile_fd,
                &profile_id,
                Some((&keys_fd, key_name.as_str())),
            );
            return Err(GoProfileError::StateInvalid);
        }
        run_before_manifest_publish_hook();
        match registry.write_manifest(&manifest) {
            Ok(()) => {}
            Err(GoProfileError::CommitUncertain) => return Err(GoProfileError::CommitUncertain),
            Err(error) => {
                cleanup_profile_created(
                    &profiles_fd,
                    &profile_fd,
                    &profile_id,
                    Some((&keys_fd, key_name.as_str())),
                );
                return Err(error);
            }
        }
        Ok(record.to_public(SourceState::Ok))
    }

    /// Ротирует ключ того же аккаунта, сохраняя профиль и историю личности.
    pub fn rotate(
        &self,
        account: &str,
        expected_revision: &str,
        confirm_same_subscription: bool,
        confirm_extra_usage_off: bool,
        confirm_distinct_quota: bool,
        key: &[u8],
    ) -> Result<PublicProfile, GoProfileError> {
        validate_account(account)?;
        if !confirm_same_subscription || !confirm_extra_usage_off || !confirm_distinct_quota {
            return Err(GoProfileError::ConfirmationRequired);
        }
        let key = validate_key_input(key)?;
        let digest = sha256_hex(&key);
        let registry = self.open_registry(false)?.ok_or(GoProfileError::NotFound)?;
        let initial_manifest = registry.load_snapshot()?;
        let initial = initial_manifest
            .profiles
            .get(account)
            .cloned()
            .ok_or(GoProfileError::NotFound)?;
        let profiles_fd = match registry.open_profiles(false)? {
            Some(fd) => fd,
            None => return Err(GoProfileError::SourceMissing),
        };
        let profile_fd =
            open_source_dir(&profiles_fd, &initial.profile_id).map_err(SourceState::error)?;
        let profile_lock = open_lock_file(&profile_fd, PROFILE_LOCK, false)?;
        match flock(&profile_lock, FlockOperation::NonBlockingLockExclusive) {
            Ok(()) => {}
            Err(Errno::WOULDBLOCK) => return Err(GoProfileError::RotationBusy),
            Err(_) => return Err(GoProfileError::StateInvalid),
        }
        let _global = registry.lock_exclusive()?;
        registry.cleanup_registry_temps()?;
        let mut manifest = registry.load_manifest_locked()?;
        let current = manifest
            .profiles
            .get(account)
            .cloned()
            .ok_or(GoProfileError::NotFound)?;
        if current.profile_id != initial.profile_id {
            return Err(GoProfileError::StateInvalid);
        }
        if current.binding_revision != expected_revision {
            return Err(GoProfileError::RevisionStale);
        }
        let (state, _) = inspect_source_in_profile(&profile_fd, &current, false);
        if state != SourceState::Ok {
            return Err(state.error());
        }
        if manifest
            .profiles
            .values()
            .any(|record| record.key_sha256 == digest)
        {
            return Err(GoProfileError::SourceDuplicate);
        }
        guard::recover_rotation_guards(
            &profile_fd,
            &current.account,
            &current.profile_id,
            &current.binding_revision,
        )?;
        let keys_fd = open_source_dir(&profile_fd, KEYS_DIR).map_err(SourceState::error)?;
        cleanup_keys(&keys_fd, &current.binding_revision);
        let revision = Uuid::now_v7().to_string();
        let key_name = format!("{revision}.key");
        write_key_file(&keys_fd, &key_name, &key)?;
        let record = StoredProfile {
            account: current.account.clone(),
            profile_id: current.profile_id.clone(),
            binding_revision: revision.clone(),
            harnesses: current.harnesses.clone(),
            extra_usage_off_confirmed: true,
            distinct_quota_confirmed: true,
            key_sha256: digest,
        };
        manifest.profiles.insert(account.to_owned(), record.clone());
        run_before_manifest_publish_hook();
        match registry.write_manifest(&manifest) {
            Ok(()) => {}
            Err(GoProfileError::CommitUncertain) => return Err(GoProfileError::CommitUncertain),
            Err(error) => {
                let _ = remove_managed_regular(&keys_fd, &key_name);
                let _ = nofollow::sync_dir(&keys_fd);
                return Err(error);
            }
        }
        cleanup_keys(&keys_fd, &revision);
        let _ = nofollow::sync_dir(&keys_fd);
        Ok(record.to_public(SourceState::Ok))
    }

    pub fn status(&self) -> Result<PublicStatus, GoProfileError> {
        self.status_mode(FlockMode::Blocking, &BTreeSet::new())
    }

    /// Статус с учётом секций `[go_profiles.*]`: назначенные только для опроса
    /// источники проверяются по метаданным без открытия ключа, остальные
    /// сохраняют полную проверку содержимого.
    pub(crate) fn status_with_usage_only(
        &self,
        usage_only: &BTreeSet<String>,
    ) -> Result<PublicStatus, GoProfileError> {
        self.status_mode(FlockMode::Blocking, usage_only)
    }

    /// Неблокирующий снимок для фонового обновления объявлений: занятый замок
    /// реестра или профиля не должен задерживать пульт и отчёт машины.
    /// Метаданные используются только для назначенных usage-only источников;
    /// полная проверка содержимого остаётся для остальных.
    pub(crate) fn status_nonblocking(
        &self,
        usage_only: &BTreeSet<String>,
    ) -> Result<PublicStatus, GoProfileError> {
        self.status_mode(FlockMode::NonBlocking, usage_only)
    }

    fn status_mode(
        &self,
        mode: FlockMode,
        usage_only: &BTreeSet<String>,
    ) -> Result<PublicStatus, GoProfileError> {
        let Some(registry) = self.open_registry(false)? else {
            return Ok(PublicStatus {
                profiles: Vec::new(),
            });
        };
        let _snapshot = match mode {
            FlockMode::Blocking => registry.lock_shared()?,
            FlockMode::NonBlocking => registry.lock_shared_mode(mode)?,
        };
        let manifest = registry.load_manifest_locked()?;
        let profiles_fd = registry.open_profiles(false)?;
        let mut profiles = Vec::with_capacity(manifest.profiles.len());
        for record in manifest.profiles.values() {
            let state = match &profiles_fd {
                Some(profiles_fd) => match open_source_dir(profiles_fd, &record.profile_id) {
                    Ok(profile_fd) => inspect_source_selective(&profile_fd, record, usage_only),
                    Err(state) => state,
                },
                None => SourceState::Missing,
            };
            profiles.push(record.to_public(state));
        }
        Ok(PublicStatus { profiles })
    }

    /// Текущая проверенная версия под разделяемой арендой профиля.
    pub fn acquire(&self, account: &str) -> Result<VerifiedGoProfile, GoProfileError> {
        self.acquire_inner(account, None)
    }

    /// Проверенная версия, закреплённая за конкретной личностью и ревизией.
    /// После ротации старая ревизия не оживает и даёт `RevisionStale`.
    pub fn acquire_pinned(
        &self,
        account: &str,
        profile_id: &str,
        binding_revision: &str,
    ) -> Result<VerifiedGoProfile, GoProfileError> {
        self.acquire_inner(account, Some((profile_id, binding_revision)))
    }

    /// Неблокирующая проверенная версия для опроса: явная занятость замка
    /// реестра или профиля сообщается как [`GoProfileError::RotationBusy`].
    pub(crate) fn acquire_pinned_nonblocking(
        &self,
        account: &str,
        profile_id: &str,
        binding_revision: &str,
    ) -> Result<VerifiedGoProfile, GoProfileError> {
        self.acquire_inner_mode(
            account,
            Some((profile_id, binding_revision)),
            FlockMode::NonBlocking,
        )
    }

    /// Неблокирующая сверка точной закреплённой записи источника только по
    /// метаданным. Ключ не открывается и не читается; реестр только читается,
    /// не создаётся и не исправляется. Общий замок реестра удерживается лишь
    /// на короткий снимок и проверку метаданных, поэтому ротация и опрос
    /// продолжают работу после возврата.
    pub(crate) fn verify_pinned_source_metadata_nonblocking(
        &self,
        account: &str,
        profile_id: &str,
        binding_revision: &str,
    ) -> Result<(), GoProfileError> {
        validate_account(account)?;
        if !canonical_uuid(profile_id) || !canonical_uuid(binding_revision) {
            return Err(GoProfileError::StateInvalid);
        }
        let Some(registry) = self.open_registry(false)? else {
            return Err(GoProfileError::SourceMissing);
        };
        let _shared = registry.lock_shared_mode(FlockMode::NonBlocking)?;
        let manifest = registry.load_manifest_locked()?;
        let record = manifest
            .profiles
            .get(account)
            .ok_or(GoProfileError::NotFound)?;
        if record.profile_id != profile_id || record.binding_revision != binding_revision {
            return Err(GoProfileError::RevisionStale);
        }
        let profiles_fd = registry
            .open_profiles(false)?
            .ok_or(GoProfileError::SourceMissing)?;
        let profile_fd =
            open_source_dir(&profiles_fd, &record.profile_id).map_err(SourceState::error)?;
        match inspect_source_metadata_in_profile(&profile_fd, record) {
            SourceState::Ok => Ok(()),
            state => Err(state.error()),
        }
    }

    /// Один действующий профиль под удерживаемой разделяемой арендой, если реестр
    /// существует и содержит хотя бы одну проверенную запись с подтверждениями,
    /// не назначенную только для опроса. Только чтение и неблокирующие замки:
    /// пустой, отсутствующий или полностью исключённый реестр даёт `Ok(None)`,
    /// занятый, повреждённый или непроверенный — ошибку. Реестр не создаётся.
    pub(crate) fn verified_local_profile_nonblocking(
        &self,
        usage_only: &BTreeSet<String>,
    ) -> Result<Option<VerifiedGoProfile>, GoProfileError> {
        let Some(registry) = self.open_registry(false)? else {
            return Ok(None);
        };
        let manifest = registry.load_snapshot_mode(FlockMode::NonBlocking)?;
        let mut last_error = None;
        let mut found = false;
        for (account, record) in &manifest.profiles {
            if usage_only.contains(account) {
                continue;
            }
            found = true;
            match self.acquire_pinned_nonblocking(
                account,
                &record.profile_id,
                &record.binding_revision,
            ) {
                Ok(profile) => return Ok(Some(profile)),
                Err(error) => last_error = Some(error),
            }
        }
        if !found {
            return Ok(None);
        }
        Err(last_error.unwrap_or(GoProfileError::NotFound))
    }

    fn acquire_inner(
        &self,
        account: &str,
        pinned: Option<(&str, &str)>,
    ) -> Result<VerifiedGoProfile, GoProfileError> {
        self.acquire_inner_mode(account, pinned, FlockMode::Blocking)
    }

    fn acquire_inner_mode(
        &self,
        account: &str,
        pinned: Option<(&str, &str)>,
        mode: FlockMode,
    ) -> Result<VerifiedGoProfile, GoProfileError> {
        validate_account(account)?;
        let registry = self.open_registry(false)?.ok_or(GoProfileError::NotFound)?;
        let initial_manifest = registry.load_snapshot_mode(mode)?;
        let initial = initial_manifest
            .profiles
            .get(account)
            .cloned()
            .ok_or(GoProfileError::NotFound)?;
        let profiles_fd = match registry.open_profiles(false)? {
            Some(fd) => fd,
            None => return Err(GoProfileError::SourceMissing),
        };
        let profile_fd =
            open_source_dir(&profiles_fd, &initial.profile_id).map_err(SourceState::error)?;
        let profile_lock = open_lock_file(&profile_fd, PROFILE_LOCK, false)?;
        lock_shared_flock(&profile_lock, mode)?;
        let manifest = registry.load_snapshot_mode(mode)?;
        let record = manifest
            .profiles
            .get(account)
            .ok_or(GoProfileError::NotFound)?;
        if record.profile_id != initial.profile_id {
            return Err(GoProfileError::StateInvalid);
        }
        if let Some((profile_id, binding_revision)) = pinned
            && (record.profile_id != profile_id || record.binding_revision != binding_revision)
        {
            return Err(GoProfileError::RevisionStale);
        }
        let (state, key) = inspect_source_in_profile(&profile_fd, record, true);
        let key = match (state, key) {
            (SourceState::Ok, Some(key)) => key,
            (SourceState::Ok, None) => return Err(GoProfileError::StateInvalid),
            (state, _) => return Err(state.error()),
        };
        let profile_stat = fstat(&profile_fd).map_err(|_| GoProfileError::StateInvalid)?;
        let lease_stat = fstat(&profile_lock).map_err(|_| GoProfileError::StateInvalid)?;
        Ok(VerifiedGoProfile {
            data_dir: registry.data_dir.clone(),
            account: record.account.clone(),
            profile_id: record.profile_id.clone(),
            binding_revision: record.binding_revision.clone(),
            harnesses: record.harnesses.clone(),
            profile_root: registry.profile_root_path(&record.profile_id),
            key_file: registry.key_file_path(&record.profile_id, &record.binding_revision),
            expected_sha256: record.key_sha256.clone(),
            profile_dev: profile_stat.st_dev,
            profile_ino: profile_stat.st_ino,
            lease_dev: lease_stat.st_dev,
            lease_ino: lease_stat.st_ino,
            _key: key,
            _lease: profile_lock,
        })
    }

    fn open_registry(&self, create: bool) -> Result<Option<Registry>, GoProfileError> {
        if !self.data_dir.is_absolute()
            || self.data_dir.file_name().is_none()
            || self
                .data_dir
                .components()
                .any(|part| matches!(part, Component::ParentDir | Component::CurDir))
        {
            return Err(GoProfileError::StateInvalid);
        }
        let data_fd =
            nofollow::open_dir(&self.data_dir).map_err(|_| GoProfileError::StateInvalid)?;
        let stat = fstat(&data_fd).map_err(|_| GoProfileError::StateInvalid)?;
        if FileType::from_raw_mode(stat.st_mode) != FileType::Directory
            || stat.st_uid != current_uid()
            || (stat.st_mode & 0o022) != 0
        {
            return Err(GoProfileError::StateInvalid);
        }
        let parent_fd = openat(&data_fd, "..", DIR_FLAGS, Mode::empty())
            .map_err(|_| GoProfileError::StateInvalid)?;
        let parent_stat = fstat(&parent_fd).map_err(|_| GoProfileError::StateInvalid)?;
        if FileType::from_raw_mode(parent_stat.st_mode) != FileType::Directory
            || (parent_stat.st_uid != current_uid() && parent_stat.st_uid != 0)
            || (parent_stat.st_mode & 0o022) != 0
        {
            return Err(GoProfileError::StateInvalid);
        }
        let root = match openat(&data_fd, REGISTRY_DIR, DIR_FLAGS, Mode::empty()) {
            Ok(fd) => {
                verify_private_dir_fd(&fd)?;
                fd
            }
            Err(Errno::NOENT) if create => {
                match mkdirat(&data_fd, REGISTRY_DIR, Mode::from_bits_truncate(0o700)) {
                    Ok(()) | Err(Errno::EXIST) => {}
                    Err(_) => return Err(GoProfileError::StateInvalid),
                }
                if nofollow::sync_dir(&data_fd).is_err() {
                    return Err(GoProfileError::StateInvalid);
                }
                let fd = openat(&data_fd, REGISTRY_DIR, DIR_FLAGS, Mode::empty())
                    .map_err(|_| GoProfileError::StateInvalid)?;
                verify_private_dir_fd(&fd)?;
                fd
            }
            Err(Errno::NOENT) => return Ok(None),
            Err(_) => return Err(GoProfileError::StateInvalid),
        };
        Ok(Some(Registry {
            data_dir: self.data_dir.clone(),
            root,
        }))
    }
}

fn current_uid() -> u32 {
    rustix::process::geteuid().as_raw()
}

fn validate_account(account: &str) -> Result<(), GoProfileError> {
    if valid_account(account) {
        Ok(())
    } else {
        Err(GoProfileError::AccountInvalid)
    }
}

fn validate_harnesses(harnesses: &[String]) -> Result<Vec<String>, GoProfileError> {
    if harnesses.is_empty() {
        return Err(GoProfileError::HarnessInvalid);
    }
    let mut names = BTreeSet::new();
    for harness in harnesses {
        if (harness != "pi" && harness != "opencode") || !names.insert(harness.as_str()) {
            return Err(GoProfileError::HarnessInvalid);
        }
    }
    Ok(names.into_iter().map(str::to_owned).collect())
}

fn validate_key_input(raw: &[u8]) -> Result<Vec<u8>, GoProfileError> {
    if raw.len() > MAX_KEY_INPUT_BYTES {
        return Err(GoProfileError::KeyTooLarge);
    }
    let mut end = raw.len();
    if end > 0 && raw[end - 1] == b'\n' {
        end -= 1;
        if end > 0 && raw[end - 1] == b'\r' {
            end -= 1;
        }
    }
    let key = &raw[..end];
    if key.len() > MAX_KEY_BYTES {
        return Err(GoProfileError::KeyTooLarge);
    }
    if key.iter().all(|byte| byte.is_ascii_whitespace()) {
        return Err(GoProfileError::KeyMissing);
    }
    if key.iter().any(|byte| !byte.is_ascii_graphic()) {
        return Err(GoProfileError::KeyInvalid);
    }
    Ok(key.to_vec())
}

fn read_stdin_key() -> Result<Vec<u8>, GoProfileError> {
    let stdin = io::stdin();
    if rustix::termios::isatty(&stdin) {
        return Err(GoProfileError::KeyInteractive);
    }
    let mut input = stdin.lock();
    let mut raw = Vec::new();
    if input
        .by_ref()
        .take((MAX_KEY_INPUT_BYTES + 1) as u64)
        .read_to_end(&mut raw)
        .is_err()
    {
        return Err(GoProfileError::KeyInvalid);
    }
    if raw.len() > MAX_KEY_INPUT_BYTES {
        return Err(GoProfileError::KeyTooLarge);
    }
    validate_key_input(&raw)
}

fn sha256_hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let digest = Sha256::digest(bytes);
    let mut text = String::with_capacity(digest.len() * 2);
    for &byte in digest.iter() {
        text.push(HEX[(byte >> 4) as usize] as char);
        text.push(HEX[(byte & 0x0f) as usize] as char);
    }
    text
}

fn validate_manifest(manifest: &StoredManifest) -> Result<(), GoProfileError> {
    if manifest.version != MANIFEST_VERSION {
        return Err(GoProfileError::StateInvalid);
    }
    let mut identities = BTreeSet::new();
    let mut revisions = BTreeSet::new();
    let mut digests = BTreeSet::new();
    for (account, record) in &manifest.profiles {
        if !valid_account(account)
            || record.account.as_str() != account.as_str()
            || !canonical_uuid(&record.profile_id)
            || !canonical_uuid(&record.binding_revision)
            || !valid_harnesses_stored(&record.harnesses)
            || !record.extra_usage_off_confirmed
            || !record.distinct_quota_confirmed
            || !valid_sha256(&record.key_sha256)
        {
            return Err(GoProfileError::StateInvalid);
        }
        if !identities.insert(record.profile_id.as_str())
            || !revisions.insert(record.binding_revision.as_str())
            || !digests.insert(record.key_sha256.as_str())
        {
            return Err(GoProfileError::StateInvalid);
        }
    }
    Ok(())
}

fn valid_harnesses_stored(harnesses: &[String]) -> bool {
    if harnesses.is_empty() {
        return false;
    }
    let mut sorted = harnesses.to_vec();
    sorted.sort();
    sorted.dedup();
    if sorted.as_slice() != harnesses {
        return false;
    }
    harnesses
        .iter()
        .all(|harness| harness == "pi" || harness == "opencode")
}

pub(crate) fn canonical_uuid(value: &str) -> bool {
    match Uuid::parse_str(value) {
        Ok(uuid) => !uuid.is_nil() && uuid.hyphenated().to_string() == value,
        Err(_) => false,
    }
}

fn valid_sha256(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

fn verify_private_dir_fd(fd: &OwnedFd) -> Result<(), GoProfileError> {
    let stat = fstat(fd).map_err(|_| GoProfileError::StateInvalid)?;
    if FileType::from_raw_mode(stat.st_mode) != FileType::Directory
        || stat.st_uid != current_uid()
        || (stat.st_mode & 0o077) != 0
    {
        return Err(GoProfileError::StateInvalid);
    }
    Ok(())
}

fn open_private_dir(parent: &OwnedFd, name: &str) -> Result<OwnedFd, GoProfileError> {
    let fd = match openat(parent, name, DIR_FLAGS, Mode::empty()) {
        Ok(fd) => fd,
        Err(Errno::NOENT) => return Err(GoProfileError::SourceMissing),
        Err(_) => return Err(GoProfileError::StateInvalid),
    };
    verify_private_dir_fd(&fd)?;
    Ok(fd)
}

fn open_source_dir(parent: &OwnedFd, name: &str) -> Result<OwnedFd, SourceState> {
    let before = match statat(parent, name, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(stat) => stat,
        Err(Errno::NOENT) => return Err(SourceState::Missing),
        Err(_) => return Err(SourceState::Overpermissive),
    };
    let kind = FileType::from_raw_mode(before.st_mode);
    if kind == FileType::Symlink {
        return Err(SourceState::Linked);
    }
    if kind != FileType::Directory
        || before.st_uid != current_uid()
        || (before.st_mode & 0o077) != 0
    {
        return Err(SourceState::Overpermissive);
    }
    let fd = match openat(parent, name, DIR_FLAGS, Mode::empty()) {
        Ok(fd) => fd,
        Err(Errno::NOENT) => return Err(SourceState::Missing),
        Err(_) => return Err(SourceState::Overpermissive),
    };
    let after = match fstat(&fd) {
        Ok(stat) => stat,
        Err(_) => return Err(SourceState::Overpermissive),
    };
    if FileType::from_raw_mode(after.st_mode) != FileType::Directory
        || after.st_uid != current_uid()
        || (after.st_mode & 0o077) != 0
        || after.st_dev != before.st_dev
        || after.st_ino != before.st_ino
    {
        return Err(SourceState::Overpermissive);
    }
    Ok(fd)
}

fn inspect_source_in_profile(
    profile_fd: &OwnedFd,
    record: &StoredProfile,
    keep_file: bool,
) -> (SourceState, Option<File>) {
    let keys_fd = match open_source_dir(profile_fd, KEYS_DIR) {
        Ok(fd) => fd,
        Err(state) => return (state, None),
    };
    inspect_key_file(
        &keys_fd,
        &format!("{}.key", record.binding_revision),
        &record.key_sha256,
        keep_file,
    )
}

/// Единая выборочная проверка статуса: только назначенные usage-only источники
/// не открывают ключ при обнаружении и статусе; остальные проверяются полностью.
fn inspect_source_selective(
    profile_fd: &OwnedFd,
    record: &StoredProfile,
    usage_only: &BTreeSet<String>,
) -> SourceState {
    if usage_only.contains(&record.account) {
        inspect_source_metadata_in_profile(profile_fd, record)
    } else {
        inspect_source_in_profile(profile_fd, record, false).0
    }
}

/// Проверка источника для объявлений и фонового обнаружения: только метаданные
/// каталога и файла, без открытия и чтения ключа. Полная сверка содержимого
/// остаётся в проверенной аренде и каждом фактическом опросе.
fn inspect_source_metadata_in_profile(profile_fd: &OwnedFd, record: &StoredProfile) -> SourceState {
    let keys_fd = match open_source_dir(profile_fd, KEYS_DIR) {
        Ok(fd) => fd,
        Err(state) => return state,
    };
    let name = format!("{}.key", record.binding_revision);
    match statat(&keys_fd, &name, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(stat) => match validate_key_stat(&stat) {
            // Без открытия ключа метаданные должны давать тот же исход, что и
            // опрос непривилегированным воркером: без права чтения владельцем
            // прочитать ключ нельзя.
            Ok(()) if (stat.st_mode & 0o400) != 0 => SourceState::Ok,
            Ok(()) => SourceState::Changed,
            Err(state) => state,
        },
        Err(Errno::NOENT) => SourceState::Missing,
        Err(_) => SourceState::Overpermissive,
    }
}

fn inspect_key_file(
    keys_fd: &OwnedFd,
    name: &str,
    expected_sha256: &str,
    keep_file: bool,
) -> (SourceState, Option<File>) {
    let before = match statat(keys_fd, name, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(stat) => stat,
        Err(Errno::NOENT) => return (SourceState::Missing, None),
        Err(_) => return (SourceState::Overpermissive, None),
    };
    if let Err(state) = validate_key_stat(&before) {
        return (state, None);
    }
    let fd = match openat(
        keys_fd,
        name,
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK,
        Mode::empty(),
    ) {
        Ok(fd) => fd,
        Err(Errno::NOENT) => return (SourceState::Missing, None),
        Err(_) => return (SourceState::Changed, None),
    };
    let mut file = File::from(fd);
    let after = match fstat(&file) {
        Ok(stat) => stat,
        Err(_) => return (SourceState::Changed, None),
    };
    if let Err(state) = validate_key_stat(&after) {
        return (state, None);
    }
    if after.st_dev != before.st_dev
        || after.st_ino != before.st_ino
        || after.st_size != before.st_size
    {
        return (SourceState::Changed, None);
    }
    let mut bytes = Vec::new();
    if std::io::Read::by_ref(&mut file)
        .take(MAX_KEY_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .is_err()
        || bytes.len() > MAX_KEY_BYTES
        || bytes.is_empty()
    {
        return (SourceState::Changed, None);
    }
    if sha256_hex(&bytes) != expected_sha256 {
        return (SourceState::Changed, None);
    }
    (SourceState::Ok, keep_file.then_some(file))
}

fn validate_key_stat(stat: &rustix::fs::Stat) -> Result<(), SourceState> {
    let kind = FileType::from_raw_mode(stat.st_mode);
    if kind == FileType::Symlink || stat.st_nlink != 1 {
        return Err(SourceState::Linked);
    }
    if kind != FileType::RegularFile {
        return Err(SourceState::Changed);
    }
    validate_key_metadata(stat)
}

fn validate_read_key_stat(stat: &rustix::fs::Stat) -> Result<bool, SourceState> {
    let kind = FileType::from_raw_mode(stat.st_mode);
    if kind == FileType::Symlink || stat.st_nlink > 1 {
        return Err(SourceState::Linked);
    }
    if kind != FileType::RegularFile {
        return Err(SourceState::Changed);
    }
    validate_key_metadata(stat)?;
    Ok(stat.st_nlink == 0)
}

fn validate_key_metadata(stat: &rustix::fs::Stat) -> Result<(), SourceState> {
    if stat.st_uid != current_uid() || (stat.st_mode & 0o077) != 0 || (stat.st_mode & 0o600) == 0 {
        return Err(SourceState::Overpermissive);
    }
    if stat.st_size <= 0 || stat.st_size as u64 > MAX_KEY_BYTES as u64 {
        return Err(SourceState::Changed);
    }
    Ok(())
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

fn managed_manifest_temp_name(name: &str) -> bool {
    name.strip_prefix(MANIFEST_TEMP_PREFIX)
        .is_some_and(canonical_uuid)
}

fn managed_key_temp_name(name: &str) -> bool {
    name.strip_prefix(KEY_TEMP_PREFIX)
        .is_some_and(canonical_uuid)
}

fn managed_key_file_name(name: &str) -> Option<&str> {
    let stem = name.strip_suffix(".key")?;
    canonical_uuid(stem).then_some(stem)
}

fn remove_managed_regular(dir: &OwnedFd, name: &str) -> bool {
    match statat(dir, name, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(stat) if private_regular_stat(&stat) => unlinkat(dir, name, AtFlags::empty()).is_ok(),
        _ => false,
    }
}

fn create_private_file(dir: &OwnedFd, name: &str, mode: u32) -> Result<File, GoProfileError> {
    let fd = openat(
        dir,
        name,
        OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::from_bits_truncate(0o600),
    )
    .map_err(|_| GoProfileError::StateInvalid)?;
    let file = File::from(fd);
    nofollow::set_mode(&file, mode).map_err(|_| GoProfileError::StateInvalid)?;
    Ok(file)
}

fn open_lock_file(dir: &OwnedFd, name: &str, create: bool) -> Result<File, GoProfileError> {
    let base_flags = OFlags::RDWR | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK;
    let file = if create {
        match openat(
            dir,
            name,
            base_flags | OFlags::CREATE | OFlags::EXCL,
            Mode::from_bits_truncate(0o600),
        ) {
            Ok(fd) => {
                let file = File::from(fd);
                nofollow::set_mode(&file, 0o600).map_err(|_| GoProfileError::StateInvalid)?;
                file.sync_all().map_err(|_| GoProfileError::StateInvalid)?;
                nofollow::sync_dir(dir).map_err(|_| GoProfileError::StateInvalid)?;
                file
            }
            Err(Errno::EXIST) => {
                let fd = openat(dir, name, base_flags, Mode::empty())
                    .map_err(|_| GoProfileError::StateInvalid)?;
                File::from(fd)
            }
            Err(_) => return Err(GoProfileError::StateInvalid),
        }
    } else {
        let fd = openat(dir, name, base_flags, Mode::empty())
            .map_err(|_| GoProfileError::StateInvalid)?;
        File::from(fd)
    };
    validate_private_regular_file(&file)?;
    Ok(file)
}

fn validate_private_regular_file(file: &File) -> Result<(), GoProfileError> {
    let stat = fstat(file).map_err(|_| GoProfileError::StateInvalid)?;
    if !private_regular_stat(&stat) {
        return Err(GoProfileError::StateInvalid);
    }
    Ok(())
}

fn write_key_file(keys_fd: &OwnedFd, final_name: &str, key: &[u8]) -> Result<(), GoProfileError> {
    let temp = format!("{KEY_TEMP_PREFIX}{}", Uuid::now_v7());
    let mut file = create_private_file(keys_fd, &temp, 0o600)?;
    let written = (|| -> Result<(), GoProfileError> {
        file.write_all(key)
            .map_err(|_| GoProfileError::StateInvalid)?;
        file.sync_all().map_err(|_| GoProfileError::StateInvalid)?;
        nofollow::set_mode(&file, 0o400).map_err(|_| GoProfileError::StateInvalid)?;
        Ok(())
    })();
    if let Err(error) = written {
        drop(file);
        let _ = remove_managed_regular(keys_fd, &temp);
        return Err(error);
    }
    drop(file);
    if nofollow::rename_noreplace(keys_fd, &temp, final_name).is_err() {
        let _ = remove_managed_regular(keys_fd, &temp);
        return Err(GoProfileError::StateInvalid);
    }
    if nofollow::sync_dir(keys_fd).is_err() {
        let _ = remove_managed_regular(keys_fd, final_name);
        return Err(GoProfileError::StateInvalid);
    }
    Ok(())
}

fn cleanup_keys(keys_fd: &OwnedFd, keep_revision: &str) {
    let Ok(names) = list_entries(keys_fd) else {
        return;
    };
    for name in names {
        let remove = if managed_key_temp_name(&name) {
            true
        } else if let Some(stem) = managed_key_file_name(&name) {
            stem != keep_revision
        } else {
            false
        };
        if remove {
            let _ = remove_managed_regular(keys_fd, &name);
        }
    }
}

fn cleanup_profile_created(
    profiles_fd: &OwnedFd,
    profile_fd: &OwnedFd,
    profile_id: &str,
    key: Option<(&OwnedFd, &str)>,
) {
    if let Some((keys_fd, key_name)) = key {
        let _ = remove_managed_regular(keys_fd, key_name);
        cleanup_keys(keys_fd, "");
    }
    let _ = unlinkat(profile_fd, KEYS_DIR, AtFlags::REMOVEDIR);
    let _ = remove_managed_regular(profile_fd, PROFILE_LOCK);
    let _ = unlinkat(profiles_fd, profile_id, AtFlags::REMOVEDIR);
}

fn list_entries(dir: &OwnedFd) -> Result<Vec<String>, GoProfileError> {
    let mut reader = Dir::read_from(dir).map_err(|_| GoProfileError::StateInvalid)?;
    let mut names = Vec::new();
    while let Some(entry) = reader.read() {
        let entry = entry.map_err(|_| GoProfileError::StateInvalid)?;
        let name = entry.file_name().to_string_lossy().into_owned();
        if !name.is_empty() && name != "." && name != ".." {
            names.push(name);
        }
    }
    Ok(names)
}

fn run_cli_inner(command: CliCommand) -> Result<String, GoProfileError> {
    match command {
        CliCommand::Create {
            config,
            account,
            harnesses,
            confirm_extra_usage_off,
            confirm_distinct_quota,
        } => {
            validate_account(&account)?;
            let harnesses = validate_harnesses(&harnesses)?;
            if !confirm_extra_usage_off || !confirm_distinct_quota {
                return Err(GoProfileError::ConfirmationRequired);
            }
            let worker = config::load(&config).map_err(|_| GoProfileError::ConfigInvalid)?;
            let key = read_stdin_key()?;
            let profile = GoProfiles::new(worker.data_dir).create(
                &account,
                &harnesses,
                confirm_extra_usage_off,
                confirm_distinct_quota,
                &key,
            )?;
            serde_json::to_string(&profile).map_err(|_| GoProfileError::StateInvalid)
        }
        CliCommand::Rotate {
            config,
            account,
            expected_revision,
            confirm_same_subscription,
            confirm_extra_usage_off,
            confirm_distinct_quota,
        } => {
            validate_account(&account)?;
            if !confirm_same_subscription || !confirm_extra_usage_off || !confirm_distinct_quota {
                return Err(GoProfileError::ConfirmationRequired);
            }
            let worker = config::load(&config).map_err(|_| GoProfileError::ConfigInvalid)?;
            let key = read_stdin_key()?;
            let profile = GoProfiles::new(worker.data_dir).rotate(
                &account,
                &expected_revision,
                confirm_same_subscription,
                confirm_extra_usage_off,
                confirm_distinct_quota,
                &key,
            )?;
            serde_json::to_string(&profile).map_err(|_| GoProfileError::StateInvalid)
        }
        CliCommand::Status { config, json } => {
            let worker = config::load(&config).map_err(|_| GoProfileError::ConfigInvalid)?;
            let usage_only = worker.usage_only_sources();
            let status = GoProfiles::new(worker.data_dir).status_with_usage_only(&usage_only)?;
            if json {
                serde_json::to_string(&status).map_err(|_| GoProfileError::StateInvalid)
            } else {
                let mut lines = Vec::new();
                for profile in &status.profiles {
                    lines.push(format!(
                        "account {} profile {} revision {} harnesses {} source {} provider_access {} activation {}",
                        profile.account,
                        profile.profile_id,
                        profile.binding_revision,
                        profile.harnesses.join(","),
                        profile.source_state,
                        profile.provider_access,
                        profile.activation
                    ));
                }
                Ok(lines.join("\n"))
            }
        }
    }
}

/// Точка входа подкоманды `go`: stdout — только результат, ошибки — стабильный
/// код строкой `go: <code>`.
pub fn run_cli(command: CliCommand) -> ExitCode {
    match run_cli_inner(command) {
        Ok(output) => {
            let mut stdout = io::stdout().lock();
            if !output.is_empty()
                && stdout
                    .write_all(output.as_bytes())
                    .and_then(|()| stdout.write_all(b"\n"))
                    .and_then(|()| stdout.flush())
                    .is_err()
            {
                return ExitCode::FAILURE;
            }
            ExitCode::SUCCESS
        }
        Err(error) => {
            eprintln!("go: {}", error.code());
            ExitCode::FAILURE
        }
    }
}
