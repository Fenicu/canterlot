//! Устойчивый межпроцессный guard именованного профиля Go.
//!
//! Guard резервируется под проверенной разделяемой арендой профиля до запуска
//! CLI, фиксирует проверенную идентичность процесса и переживает смерть
//! сопровождения. Снять guard можно только явной отменой до запуска или после
//! доказанного выхода процесса; офлайн-ротация сама снимает только доказанно
//! мёртвые и пережившие перезагрузку записи, а неоднозначные и живые оставляет
//! и отказывает в ротации. Секретов в записи нет.

use std::{
    fs::File,
    io::{self, Read as _, Write as _},
    os::fd::OwnedFd,
};

use rustix::{
    fs::{AtFlags, Dir, FileType, Mode, OFlags, fstat, mkdirat, openat, statat, unlinkat},
    io::Errno,
};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::{
    DIR_FLAGS, GoProfileError, PROFILE_LOCK, VerifiedGoProfile, canonical_uuid, current_uid,
    private_regular_stat, validate_account,
};
use crate::{containment::Member, machine::nofollow};

const GUARDS_DIR: &str = "guards";
const GUARD_FILE_SUFFIX: &str = ".json";
const GUARD_TEMP_PREFIX: &str = ".guard.tmp-";
const MAX_GUARD_BYTES: u64 = 16 * 1024;
const BOOT_ID_PATH: &str = "/proc/sys/kernel/random/boot_id";

/// Версия формата записи guard.
pub const GUARD_VERSION: u32 = 1;

/// Харнесс, которому принадлежит процесс под guard.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GuardHarness {
    Pi,
    Opencode,
}

impl GuardHarness {
    fn as_str(self) -> &'static str {
        match self {
            Self::Pi => "pi",
            Self::Opencode => "opencode",
        }
    }

    fn parse(value: &str) -> Option<Self> {
        match value {
            "pi" => Some(Self::Pi),
            "opencode" => Some(Self::Opencode),
            _ => None,
        }
    }
}

/// Роль процесса под guard. `Process` — прежний/неизвестный процесс, который
/// нельзя считать безопасным соседом OpenCode; `Warmup` — одиночная
/// инициализация профиля; `Server` — рабочий сервер профиля.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GuardRole {
    #[default]
    Process,
    Warmup,
    Server,
}

/// Параметры нового guard. `generation_id` — непрозрачный стабильный
/// идентификатор поколения/проекции без путей и секретов.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GuardSpec {
    pub harness: GuardHarness,
    pub execution_id: Uuid,
    pub generation: u64,
    pub generation_id: String,
    pub role: GuardRole,
}

impl GuardSpec {
    pub fn new(
        harness: GuardHarness,
        execution_id: Uuid,
        generation: u64,
        generation_id: impl Into<String>,
    ) -> Result<Self, GoProfileError> {
        let generation_id = generation_id.into();
        if execution_id.is_nil() || generation == 0 || !valid_generation_id(&generation_id) {
            return Err(GoProfileError::StateInvalid);
        }
        Ok(Self {
            harness,
            execution_id,
            generation,
            generation_id,
            role: GuardRole::Process,
        })
    }

    pub fn with_role(mut self, role: GuardRole) -> Self {
        self.role = role;
        self
    }
}

/// Наблюдаемое состояние guard-записей OpenCode под удерживаемой проверенной
/// арендой профиля. Живые серверы можно разделять с готовым поколением;
/// живой прогрев и неоднозначная запись запрещают его принимать и пересоздавать.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum OpenCodeGuardState {
    Clear,
    SharedServersLive,
    LiveWarmup,
    Ambiguous,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct GuardRecord {
    version: u32,
    guard_id: String,
    boot_id: String,
    account: String,
    profile_id: String,
    binding_revision: String,
    harness: String,
    execution_id: String,
    generation: u64,
    generation_id: String,
    #[serde(default)]
    role: GuardRole,
    state: String,
    process_pid: u32,
    process_start_ticks: u64,
}

/// Устойчивая запись об одном запуске. Не удаляется в `Drop`: пока явно не
/// отменён до запуска или не снят после доказанного выхода, guard остаётся
/// в реестре профиля и удерживает офлайн-ротацию.
pub struct ProfileProcessGuard {
    profile_dev: u64,
    profile_ino: u64,
    lease_dev: u64,
    lease_ino: u64,
    guard_id: String,
    boot_id: String,
    account: String,
    profile_id: String,
    binding_revision: String,
    harness: GuardHarness,
    execution_id: Uuid,
    generation: u64,
    generation_id: String,
    role: GuardRole,
    published: Option<Member>,
}

impl ProfileProcessGuard {
    pub fn guard_id(&self) -> &str {
        &self.guard_id
    }

    pub fn harness(&self) -> GuardHarness {
        self.harness
    }

    pub fn generation_id(&self) -> &str {
        &self.generation_id
    }

    /// Идентичность опубликованного процесса, если он уже закреплён.
    pub fn published_process(&self) -> Option<(u32, u64)> {
        self.published
            .as_ref()
            .map(|member| (member.pid, member.start_ticks))
    }
}

impl VerifiedGoProfile {
    /// Зарезервировать guard под удерживаемой проверенной арендой до запуска
    /// процесса. Запись создаётся атомарно и сразу становится видимой ротации.
    pub fn reserve_process_guard(
        &self,
        spec: GuardSpec,
    ) -> Result<ProfileProcessGuard, GoProfileError> {
        if !self
            .harnesses
            .iter()
            .any(|harness| harness == spec.harness.as_str())
        {
            return Err(GoProfileError::HarnessInvalid);
        }
        let boot_id = current_boot_id()?;
        let profile_fd = verified_profile_fd(self)?;
        let guards_fd = ensure_guards_dir(&profile_fd)?;
        let guard_id = Uuid::now_v7().to_string();
        let record = GuardRecord {
            version: GUARD_VERSION,
            guard_id: guard_id.clone(),
            boot_id: boot_id.clone(),
            account: self.account.clone(),
            profile_id: self.profile_id.clone(),
            binding_revision: self.binding_revision.clone(),
            harness: spec.harness.as_str().to_owned(),
            execution_id: spec.execution_id.to_string(),
            generation: spec.generation,
            generation_id: spec.generation_id.clone(),
            role: spec.role,
            state: "prepared".to_owned(),
            process_pid: 0,
            process_start_ticks: 0,
        };
        let bytes = serde_json::to_vec(&record).map_err(|_| GoProfileError::StateInvalid)?;
        write_guard_record(&guards_fd, &record.guard_id, &bytes, false)?;
        Ok(ProfileProcessGuard {
            profile_dev: self.profile_dev,
            profile_ino: self.profile_ino,
            lease_dev: self.lease_dev,
            lease_ino: self.lease_ino,
            guard_id,
            boot_id,
            account: self.account.clone(),
            profile_id: self.profile_id.clone(),
            binding_revision: self.binding_revision.clone(),
            harness: spec.harness,
            execution_id: spec.execution_id,
            generation: spec.generation,
            generation_id: spec.generation_id,
            role: spec.role,
            published: None,
        })
    }
}

impl ProfileProcessGuard {
    /// Опубликовать проверенную идентичность уже запущенного процесса под
    /// удерживаемой арендой. Запись заменяется атомарно; ошибка оставляет
    /// прежнее состояние `prepared` неоднозначным и не даёт удалить guard.
    pub fn pin_process(
        &mut self,
        lease: &VerifiedGoProfile,
        process: Member,
    ) -> Result<(), GoProfileError> {
        if self.published.is_some() || !valid_guard_process(process.pid, process.start_ticks) {
            return Err(GoProfileError::StateInvalid);
        }
        self.verify_lease(lease)?;
        if current_boot_id()? != self.boot_id {
            return Err(GoProfileError::StateInvalid);
        }
        let profile_fd = verified_profile_fd(lease)?;
        let guards_fd = open_guards_dir(&profile_fd, false)?.ok_or(GoProfileError::StateInvalid)?;
        let name = guard_file_name(&self.guard_id);
        let current = read_guard_record(&guards_fd, &name)?.ok_or(GoProfileError::StateInvalid)?;
        validate_record_basic(&current, &self.guard_id)?;
        self.verify_record_matches(&current)?;
        if current.state != "prepared"
            || current.process_pid != 0
            || current.process_start_ticks != 0
        {
            return Err(GoProfileError::StateInvalid);
        }
        let next = GuardRecord {
            version: GUARD_VERSION,
            guard_id: self.guard_id.clone(),
            boot_id: self.boot_id.clone(),
            account: self.account.clone(),
            profile_id: self.profile_id.clone(),
            binding_revision: self.binding_revision.clone(),
            harness: self.harness.as_str().to_owned(),
            execution_id: self.execution_id.to_string(),
            generation: self.generation,
            generation_id: self.generation_id.clone(),
            role: self.role,
            state: "published".to_owned(),
            process_pid: process.pid,
            process_start_ticks: process.start_ticks,
        };
        let bytes = serde_json::to_vec(&next).map_err(|_| GoProfileError::StateInvalid)?;
        write_guard_record(&guards_fd, &self.guard_id, &bytes, true)?;
        self.published = Some(process);
        Ok(())
    }

    /// Отменить ещё не запущенный guard: допустимо только в состоянии
    /// `prepared` и если процесс действительно не запускался.
    pub fn abort_before_spawn(self, lease: &VerifiedGoProfile) -> Result<(), GoProfileError> {
        if self.published.is_some() {
            return Err(GoProfileError::StateInvalid);
        }
        self.verify_lease(lease)?;
        let profile_fd = verified_profile_fd(lease)?;
        let Some(guards_fd) = open_guards_dir(&profile_fd, false)? else {
            return Ok(());
        };
        let name = guard_file_name(&self.guard_id);
        let Some(current) = read_guard_record(&guards_fd, &name)? else {
            return Ok(());
        };
        validate_record_basic(&current, &self.guard_id)?;
        self.verify_record_matches(&current)?;
        if current.state != "prepared"
            || current.process_pid != 0
            || current.process_start_ticks != 0
        {
            return Err(GoProfileError::StateInvalid);
        }
        remove_guard_record(&guards_fd, &name)
    }

    /// Снять guard только после доказанного выхода опубликованного процесса.
    /// Живой или неоднозначный процесс оставляет запись и возвращает отказ.
    pub fn remove_after_proven_exit(self, lease: &VerifiedGoProfile) -> Result<(), GoProfileError> {
        let Some(process) = self.published.as_ref() else {
            return Err(GoProfileError::StateInvalid);
        };
        self.verify_lease(lease)?;
        let rebooted = current_boot_id().is_ok_and(|boot| boot != self.boot_id);
        if !rebooted && !guard_process_proven_dead(process.pid, process.start_ticks) {
            return Err(GoProfileError::RotationBusy);
        }
        let profile_fd = verified_profile_fd(lease)?;
        let Some(guards_fd) = open_guards_dir(&profile_fd, false)? else {
            return Ok(());
        };
        let name = guard_file_name(&self.guard_id);
        let Some(current) = read_guard_record(&guards_fd, &name)? else {
            return Ok(());
        };
        validate_record_basic(&current, &self.guard_id)?;
        self.verify_record_matches(&current)?;
        if current.state != "published"
            || current.process_pid != process.pid
            || current.process_start_ticks != process.start_ticks
        {
            return Err(GoProfileError::StateInvalid);
        }
        remove_guard_record(&guards_fd, &name)
    }

    fn verify_lease(&self, lease: &VerifiedGoProfile) -> Result<(), GoProfileError> {
        if lease.account != self.account
            || lease.profile_id != self.profile_id
            || lease.binding_revision != self.binding_revision
            || lease.profile_dev != self.profile_dev
            || lease.profile_ino != self.profile_ino
            || lease.lease_dev != self.lease_dev
            || lease.lease_ino != self.lease_ino
        {
            return Err(GoProfileError::StateInvalid);
        }
        Ok(())
    }

    fn verify_record_matches(&self, record: &GuardRecord) -> Result<(), GoProfileError> {
        if record.guard_id != self.guard_id
            || record.boot_id != self.boot_id
            || record.account != self.account
            || record.profile_id != self.profile_id
            || record.binding_revision != self.binding_revision
            || record.harness != self.harness.as_str()
            || record.execution_id != self.execution_id.to_string()
            || record.generation != self.generation
            || record.generation_id != self.generation_id
            || record.role != self.role
        {
            return Err(GoProfileError::StateInvalid);
        }
        Ok(())
    }
}

impl VerifiedGoProfile {
    /// Проверить guard-записи OpenCode под удерживаемой проверенной арендой.
    /// Доказанно мёртвые и пережившие перезагрузку записи убираются; серверы
    /// с явной ролью `Server` (включая ещё не опубликованный старт) можно
    /// разделять с готовым поколением, а живой прогрев и неоднозначная/чужая
    /// запись остаются и блокируют операцию.
    pub(crate) fn inspect_opencode_guards(&self) -> Result<OpenCodeGuardState, GoProfileError> {
        let profile_fd = verified_profile_fd(self)?;
        let Some(guards_fd) =
            open_guards_dir(&profile_fd, false).map_err(|_| GoProfileError::RotationBusy)?
        else {
            return Ok(OpenCodeGuardState::Clear);
        };
        let boot_id = current_boot_id().map_err(|_| GoProfileError::RotationBusy)?;
        let names = list_guard_names(&guards_fd).map_err(|_| GoProfileError::RotationBusy)?;
        let mut removed = false;
        let mut servers_live = false;
        let mut warmup_live = false;
        let mut ambiguous = false;
        for name in names {
            if managed_guard_temp_name(&name) {
                // Другой процесс может писать временный файл под общей арендой:
                // процесс ещё не запущен до rename, поэтому запись не трогаем.
                continue;
            }
            let Some(guard_id) = valid_guard_file_name(&name) else {
                return Err(GoProfileError::RotationBusy);
            };
            let Some(record) =
                read_guard_record(&guards_fd, &name).map_err(|_| GoProfileError::RotationBusy)?
            else {
                continue;
            };
            validate_record_basic(&record, &guard_id).map_err(|_| GoProfileError::RotationBusy)?;
            if record.account != self.account
                || record.profile_id != self.profile_id
                || record.binding_revision != self.binding_revision
            {
                return Err(GoProfileError::RotationBusy);
            }
            let Some(harness) = GuardHarness::parse(&record.harness) else {
                return Err(GoProfileError::RotationBusy);
            };
            if harness == GuardHarness::Pi {
                continue;
            }
            if record.boot_id != boot_id {
                remove_guard_record(&guards_fd, &name).map_err(|_| GoProfileError::RotationBusy)?;
                removed = true;
                continue;
            }
            match record.state.as_str() {
                "prepared" => match record.role {
                    GuardRole::Server => servers_live = true,
                    GuardRole::Warmup | GuardRole::Process => ambiguous = true,
                },
                "published"
                    if guard_process_proven_dead(
                        record.process_pid,
                        record.process_start_ticks,
                    ) =>
                {
                    remove_guard_record(&guards_fd, &name)
                        .map_err(|_| GoProfileError::RotationBusy)?;
                    removed = true;
                }
                "published" => match record.role {
                    GuardRole::Server => servers_live = true,
                    GuardRole::Warmup => warmup_live = true,
                    GuardRole::Process => ambiguous = true,
                },
                _ => return Err(GoProfileError::RotationBusy),
            }
        }
        if removed && nofollow::sync_dir(&guards_fd).is_err() {
            return Err(GoProfileError::RotationBusy);
        }
        Ok(if ambiguous {
            OpenCodeGuardState::Ambiguous
        } else if warmup_live {
            OpenCodeGuardState::LiveWarmup
        } else if servers_live {
            OpenCodeGuardState::SharedServersLive
        } else {
            OpenCodeGuardState::Clear
        })
    }
}

/// Проверить и почистить guard-записи профиля под эксклюзивным замком ротации.
/// Доказанно мёртвые и пережившие перезагрузку записи удаляются; живые,
/// неопубликованные и неоднозначные защищают ротацию отказом `RotationBusy`.
pub(super) fn recover_rotation_guards(
    profile_fd: &OwnedFd,
    account: &str,
    profile_id: &str,
    binding_revision: &str,
) -> Result<(), GoProfileError> {
    let guards_fd = match open_guards_dir(profile_fd, false) {
        Ok(Some(fd)) => fd,
        Ok(None) => return Ok(()),
        Err(_) => return Err(GoProfileError::RotationBusy),
    };
    let boot_id = current_boot_id().map_err(|_| GoProfileError::RotationBusy)?;
    let names = list_guard_names(&guards_fd).map_err(|_| GoProfileError::RotationBusy)?;
    let mut removed = false;
    for name in names {
        if managed_guard_temp_name(&name) {
            remove_guard_record(&guards_fd, &name).map_err(|_| GoProfileError::RotationBusy)?;
            removed = true;
            continue;
        }
        let Some(guard_id) = valid_guard_file_name(&name) else {
            return Err(GoProfileError::RotationBusy);
        };
        let record = read_guard_record(&guards_fd, &name)
            .map_err(|_| GoProfileError::RotationBusy)?
            .ok_or(GoProfileError::RotationBusy)?;
        validate_record_basic(&record, &guard_id).map_err(|_| GoProfileError::RotationBusy)?;
        if record.account != account
            || record.profile_id != profile_id
            || record.binding_revision != binding_revision
        {
            return Err(GoProfileError::RotationBusy);
        }
        if record.boot_id != boot_id {
            remove_guard_record(&guards_fd, &name).map_err(|_| GoProfileError::RotationBusy)?;
            removed = true;
            continue;
        }
        match record.state.as_str() {
            "prepared" => return Err(GoProfileError::RotationBusy),
            "published"
                if guard_process_proven_dead(record.process_pid, record.process_start_ticks) =>
            {
                remove_guard_record(&guards_fd, &name).map_err(|_| GoProfileError::RotationBusy)?;
                removed = true;
            }
            "published" => return Err(GoProfileError::RotationBusy),
            _ => return Err(GoProfileError::RotationBusy),
        }
    }
    if removed && nofollow::sync_dir(&guards_fd).is_err() {
        return Err(GoProfileError::RotationBusy);
    }
    Ok(())
}

pub(crate) fn current_boot_id() -> Result<String, GoProfileError> {
    let raw = std::fs::read_to_string(BOOT_ID_PATH).map_err(|_| GoProfileError::StateInvalid)?;
    let value = raw.trim();
    if !canonical_uuid(value) {
        return Err(GoProfileError::StateInvalid);
    }
    Ok(value.to_owned())
}

fn verified_profile_fd(lease: &VerifiedGoProfile) -> Result<OwnedFd, GoProfileError> {
    let profile_fd =
        nofollow::open_dir(&lease.profile_root).map_err(|_| GoProfileError::StateInvalid)?;
    let stat = fstat(&profile_fd).map_err(|_| GoProfileError::StateInvalid)?;
    if FileType::from_raw_mode(stat.st_mode) != FileType::Directory
        || stat.st_uid != current_uid()
        || (stat.st_mode & 0o077) != 0
        || stat.st_dev != lease.profile_dev
        || stat.st_ino != lease.profile_ino
    {
        return Err(GoProfileError::StateInvalid);
    }
    let lock_stat = statat(&profile_fd, PROFILE_LOCK, AtFlags::SYMLINK_NOFOLLOW)
        .map_err(|_| GoProfileError::StateInvalid)?;
    if !private_regular_stat(&lock_stat)
        || lock_stat.st_dev != lease.lease_dev
        || lock_stat.st_ino != lease.lease_ino
    {
        return Err(GoProfileError::StateInvalid);
    }
    Ok(profile_fd)
}

fn open_guards_dir(profile_fd: &OwnedFd, create: bool) -> Result<Option<OwnedFd>, GoProfileError> {
    let fd = match openat(profile_fd, GUARDS_DIR, DIR_FLAGS, Mode::empty()) {
        Ok(fd) => fd,
        Err(Errno::NOENT) if create => {
            match mkdirat(profile_fd, GUARDS_DIR, Mode::from_bits_truncate(0o700)) {
                Ok(()) | Err(Errno::EXIST) => {}
                Err(_) => return Err(GoProfileError::StateInvalid),
            }
            if nofollow::sync_dir(profile_fd).is_err() {
                return Err(GoProfileError::StateInvalid);
            }
            openat(profile_fd, GUARDS_DIR, DIR_FLAGS, Mode::empty())
                .map_err(|_| GoProfileError::StateInvalid)?
        }
        Err(Errno::NOENT) => return Ok(None),
        Err(_) => return Err(GoProfileError::StateInvalid),
    };
    let stat = fstat(&fd).map_err(|_| GoProfileError::StateInvalid)?;
    if FileType::from_raw_mode(stat.st_mode) != FileType::Directory
        || stat.st_uid != current_uid()
        || (stat.st_mode & 0o077) != 0
    {
        return Err(GoProfileError::StateInvalid);
    }
    Ok(Some(fd))
}

fn ensure_guards_dir(profile_fd: &OwnedFd) -> Result<OwnedFd, GoProfileError> {
    open_guards_dir(profile_fd, true)?.ok_or(GoProfileError::StateInvalid)
}

fn guard_file_name(guard_id: &str) -> String {
    format!("{guard_id}{GUARD_FILE_SUFFIX}")
}

fn valid_guard_file_name(name: &str) -> Option<String> {
    let stem = name.strip_suffix(GUARD_FILE_SUFFIX)?;
    canonical_uuid(stem).then(|| stem.to_owned())
}

fn managed_guard_temp_name(name: &str) -> bool {
    name.strip_prefix(GUARD_TEMP_PREFIX)
        .is_some_and(canonical_uuid)
}

fn valid_generation_id(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 128
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b':'))
}

fn valid_guard_process(pid: u32, start_ticks: u64) -> bool {
    let Ok(pid) = i32::try_from(pid) else {
        return false;
    };
    pid > 0 && start_ticks != 0
}

fn validate_record_basic(record: &GuardRecord, guard_id: &str) -> Result<(), GoProfileError> {
    let boot_ok = canonical_uuid(&record.boot_id);
    let state_ok = match record.state.as_str() {
        "prepared" => record.process_pid == 0 && record.process_start_ticks == 0,
        "published" => valid_guard_process(record.process_pid, record.process_start_ticks),
        _ => false,
    };
    if record.version != GUARD_VERSION
        || record.guard_id != guard_id
        || !canonical_uuid(&record.guard_id)
        || !boot_ok
        || validate_account(&record.account).is_err()
        || !canonical_uuid(&record.profile_id)
        || !canonical_uuid(&record.binding_revision)
        || GuardHarness::parse(&record.harness).is_none()
        || !canonical_uuid(&record.execution_id)
        || record.generation == 0
        || !valid_generation_id(&record.generation_id)
        || !state_ok
    {
        return Err(GoProfileError::StateInvalid);
    }
    Ok(())
}

fn write_guard_record(
    guards_fd: &OwnedFd,
    guard_id: &str,
    bytes: &[u8],
    replace: bool,
) -> Result<(), GoProfileError> {
    if bytes.len() as u64 > MAX_GUARD_BYTES {
        return Err(GoProfileError::StateInvalid);
    }
    let temp = format!("{GUARD_TEMP_PREFIX}{}", Uuid::now_v7());
    let mut file = create_guard_file(guards_fd, &temp)?;
    let written = (|| -> Result<(), GoProfileError> {
        file.write_all(bytes)
            .map_err(|_| GoProfileError::StateInvalid)?;
        file.sync_all().map_err(|_| GoProfileError::StateInvalid)?;
        Ok(())
    })();
    if let Err(error) = written {
        drop(file);
        let _ = unlinkat(guards_fd, temp.as_str(), AtFlags::empty());
        return Err(error);
    }
    drop(file);
    let final_name = guard_file_name(guard_id);
    let renamed = if replace {
        nofollow::rename_at(guards_fd, &temp, &final_name)
    } else {
        nofollow::rename_noreplace(guards_fd, &temp, &final_name)
    };
    if renamed.is_err() {
        let _ = unlinkat(guards_fd, temp.as_str(), AtFlags::empty());
        return Err(GoProfileError::StateInvalid);
    }
    if nofollow::sync_dir(guards_fd).is_err() {
        return Err(GoProfileError::StateInvalid);
    }
    Ok(())
}

fn create_guard_file(guards_fd: &OwnedFd, name: &str) -> Result<File, GoProfileError> {
    if name.is_empty() || name == "." || name == ".." || name.contains('/') {
        return Err(GoProfileError::StateInvalid);
    }
    let fd = openat(
        guards_fd,
        name,
        OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::from_bits_truncate(0o600),
    )
    .map_err(|_| GoProfileError::StateInvalid)?;
    let file = File::from(fd);
    nofollow::set_mode(&file, 0o600).map_err(|_| GoProfileError::StateInvalid)?;
    Ok(file)
}

fn read_guard_record(
    guards_fd: &OwnedFd,
    name: &str,
) -> Result<Option<GuardRecord>, GoProfileError> {
    let mut file = match nofollow::open_file(guards_fd, name) {
        Ok(file) => file,
        Err(Errno::NOENT) => return Ok(None),
        Err(_) => return Err(GoProfileError::StateInvalid),
    };
    let before = fstat(&file).map_err(|_| GoProfileError::StateInvalid)?;
    if !private_regular_stat(&before)
        || before.st_size <= 0
        || before.st_size as u64 > MAX_GUARD_BYTES
    {
        return Err(GoProfileError::StateInvalid);
    }
    let mut bytes = Vec::new();
    std::io::Read::by_ref(&mut file)
        .take(MAX_GUARD_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| GoProfileError::StateInvalid)?;
    let after = fstat(&file).map_err(|_| GoProfileError::StateInvalid)?;
    if after.st_dev != before.st_dev
        || after.st_ino != before.st_ino
        || after.st_size != before.st_size
        || bytes.len() as u64 > MAX_GUARD_BYTES
    {
        return Err(GoProfileError::StateInvalid);
    }
    let record: GuardRecord =
        serde_json::from_slice(&bytes).map_err(|_| GoProfileError::StateInvalid)?;
    Ok(Some(record))
}

fn remove_guard_record(guards_fd: &OwnedFd, name: &str) -> Result<(), GoProfileError> {
    let stat = match statat(guards_fd, name, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(stat) => stat,
        Err(Errno::NOENT) => return Ok(()),
        Err(_) => return Err(GoProfileError::StateInvalid),
    };
    if !private_regular_stat(&stat) {
        return Err(GoProfileError::StateInvalid);
    }
    match unlinkat(guards_fd, name, AtFlags::empty()) {
        Ok(()) => Ok(()),
        Err(Errno::NOENT) => Ok(()),
        Err(_) => Err(GoProfileError::StateInvalid),
    }
}

fn list_guard_names(guards_fd: &OwnedFd) -> Result<Vec<String>, GoProfileError> {
    let mut reader = Dir::read_from(guards_fd).map_err(|_| GoProfileError::StateInvalid)?;
    let mut names = Vec::new();
    while let Some(entry) = reader.read() {
        let entry = entry.map_err(|_| GoProfileError::StateInvalid)?;
        let name = entry.file_name().to_string_lossy().into_owned();
        if !name.is_empty() && name != "." && name != ".." {
            names.push(name);
        }
    }
    names.sort();
    Ok(names)
}

pub(crate) fn guard_process_proven_dead(pid: u32, start_ticks: u64) -> bool {
    if !valid_guard_process(pid, start_ticks) {
        return false;
    }
    match crate::containment::stat(pid) {
        Ok(info) => info.member.start_ticks != start_ticks || info.zombie,
        Err(crate::containment::ContainmentError::Io(error)) => {
            error.kind() == io::ErrorKind::NotFound
                || error.raw_os_error() == Some(Errno::SRCH.raw_os_error())
        }
        Err(_) => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::go_profiles::GoProfiles;
    use std::{os::unix::fs::PermissionsExt as _, path::PathBuf, process::Command};
    use tempfile::{TempDir, tempdir};

    fn fixture() -> (TempDir, GoProfiles) {
        let root = tempdir().expect("fixture root");
        std::fs::set_permissions(root.path(), std::fs::Permissions::from_mode(0o700))
            .expect("fixture root mode");
        let data = root.path().join("data");
        std::fs::create_dir(&data).expect("fixture data");
        std::fs::set_permissions(&data, std::fs::Permissions::from_mode(0o700))
            .expect("fixture data mode");
        (root, GoProfiles::new(data))
    }

    fn create(profiles: &GoProfiles, account: &str, harnesses: &[&str], key: &str) {
        let harnesses: Vec<String> = harnesses.iter().map(|name| (*name).to_owned()).collect();
        profiles
            .create(account, &harnesses, true, true, key.as_bytes())
            .expect("create synthetic profile");
    }

    fn spec(harness: GuardHarness, generation_id: &str) -> GuardSpec {
        GuardSpec::new(harness, Uuid::now_v7(), 1, generation_id).expect("guard spec")
    }

    fn self_member() -> Member {
        let pid = std::process::id();
        let start_ticks = crate::containment::start_ticks(pid).expect("self start ticks");
        Member { pid, start_ticks }
    }

    fn exited_member() -> Member {
        let mut child = Command::new("/bin/sh")
            .arg("-c")
            .arg("exit 0")
            .spawn()
            .expect("spawn short child");
        let pid = child.id();
        let start_ticks = crate::containment::start_ticks(pid).expect("child start ticks");
        let status = child.wait().expect("wait short child");
        assert!(status.success(), "short child exit");
        Member { pid, start_ticks }
    }

    fn rotate(
        profiles: &GoProfiles,
        account: &str,
        revision: &str,
        key: &str,
    ) -> Result<(), GoProfileError> {
        profiles
            .rotate(account, revision, true, true, true, key.as_bytes())
            .map(|_| ())
    }

    fn guard_path(lease: &VerifiedGoProfile, guard_id: &str) -> PathBuf {
        lease
            .profile_root
            .join(GUARDS_DIR)
            .join(format!("{guard_id}{GUARD_FILE_SUFFIX}"))
    }

    #[test]
    fn abort_before_spawn_removes_guard_and_allows_rotation() {
        let (_root, profiles) = fixture();
        create(&profiles, "alpha", &["pi"], "synthetic-guard-abort-key");
        let lease = profiles.acquire("alpha").expect("lease");
        let guard = lease
            .reserve_process_guard(spec(GuardHarness::Pi, "gen-alpha"))
            .expect("reserve guard");
        let id = guard.guard_id().to_owned();
        let path = guard_path(&lease, &id);
        assert!(path.is_file(), "reserved guard record must exist");
        guard
            .abort_before_spawn(&lease)
            .expect("abort before spawn");
        assert!(!path.exists(), "aborted guard must be removed");
        let revision = lease.binding_revision().to_owned();
        drop(lease);
        rotate(&profiles, "alpha", &revision, "synthetic-guard-abort-next")
            .expect("rotation after aborted guard");
    }

    #[test]
    fn prepared_crash_gap_blocks_same_boot_and_reboot_removes_it() {
        let (_root, profiles) = fixture();
        create(&profiles, "alpha", &["pi"], "synthetic-guard-prepared-key");
        let lease = profiles.acquire("alpha").expect("lease");
        let guard = lease
            .reserve_process_guard(spec(GuardHarness::Pi, "gen-prepared"))
            .expect("reserve guard");
        let id = guard.guard_id().to_owned();
        let path = guard_path(&lease, &id);
        let revision = lease.binding_revision().to_owned();
        drop(guard);
        drop(lease);
        rotate(
            &profiles,
            "alpha",
            &revision,
            "synthetic-guard-prepared-next",
        )
        .expect_err("prepared guard must block rotation on the same boot");
        assert!(path.is_file(), "ambiguous prepared guard must be preserved");

        let mut record: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).expect("read guard"))
                .expect("parse guard");
        record["boot_id"] = serde_json::json!("019a0000-0000-4000-8000-000000000001");
        let bytes = serde_json::to_vec(&record).expect("encode guard");
        std::fs::write(&path, bytes).expect("rewrite guard boot");
        rotate(&profiles, "alpha", &revision, "synthetic-guard-reboot-next")
            .expect("rebooted prepared guard must be recoverable");
        assert!(!path.exists(), "recovered guard must be removed");
    }

    #[test]
    fn live_orphan_blocks_rotation_without_supervisor_fd_then_dead_exit_recovers() {
        let (_root, profiles) = fixture();
        create(&profiles, "alpha", &["pi"], "synthetic-guard-live-key");
        let lease = profiles.acquire("alpha").expect("lease");
        let mut live = lease
            .reserve_process_guard(spec(GuardHarness::Pi, "gen-live"))
            .expect("reserve live guard");
        live.pin_process(&lease, self_member())
            .expect("pin live process");
        let live_id = live.guard_id().to_owned();
        let live_path = guard_path(&lease, &live_id);
        let revision = lease.binding_revision().to_owned();
        drop(live);
        drop(lease);
        rotate(&profiles, "alpha", &revision, "synthetic-guard-live-next")
            .expect_err("live orphan must block rotation without lease fd");
        assert!(live_path.is_file(), "live guard must be preserved");

        let (_root, profiles) = fixture();
        create(&profiles, "beta", &["pi"], "synthetic-guard-dead-key");
        let lease = profiles.acquire("beta").expect("lease");
        let mut dead = lease
            .reserve_process_guard(spec(GuardHarness::Pi, "gen-dead"))
            .expect("reserve dead guard");
        dead.pin_process(&lease, exited_member())
            .expect("pin exited process");
        let dead_id = dead.guard_id().to_owned();
        let dead_path = guard_path(&lease, &dead_id);
        let revision = lease.binding_revision().to_owned();
        drop(dead);
        drop(lease);
        rotate(&profiles, "beta", &revision, "synthetic-guard-dead-next")
            .expect("proven dead guard must recover");
        assert!(!dead_path.exists(), "dead guard must be removed");
    }

    #[test]
    fn warmup_and_relaunch_guards_recover_after_proven_exit() {
        let (_root, profiles) = fixture();
        create(
            &profiles,
            "alpha",
            &["opencode", "pi"],
            "synthetic-guard-warmup-key",
        );
        let lease = profiles.acquire("alpha").expect("lease");
        let warmup = lease
            .reserve_process_guard(spec(GuardHarness::Opencode, "gen-warmup"))
            .expect("reserve warmup guard");
        let warmup_id = warmup.guard_id().to_owned();
        warmup
            .abort_before_spawn(&lease)
            .expect("cancel warmup guard");
        let mut first = lease
            .reserve_process_guard(spec(GuardHarness::Opencode, "gen-relaunch"))
            .expect("reserve first relaunch guard");
        let first_id = first.guard_id().to_owned();
        first
            .pin_process(&lease, exited_member())
            .expect("pin exited first relaunch");
        drop(first);
        let mut relaunch = lease
            .reserve_process_guard(spec(GuardHarness::Opencode, "gen-relaunch"))
            .expect("reserve relaunch guard");
        let relaunch_id = relaunch.guard_id().to_owned();
        relaunch
            .pin_process(&lease, exited_member())
            .expect("pin exited relaunch");
        drop(relaunch);
        let revision = lease.binding_revision().to_owned();
        let first_path = guard_path(&lease, &first_id);
        let warmup_path = guard_path(&lease, &warmup_id);
        let relaunch_path = guard_path(&lease, &relaunch_id);
        drop(lease);
        rotate(&profiles, "alpha", &revision, "synthetic-guard-warmup-next")
            .expect("proven dead warmup and relaunch guards recover");
        assert!(
            !warmup_path.exists(),
            "cancelled warmup guard stays removed"
        );
        assert!(
            !first_path.exists(),
            "dead first relaunch guard is recovered"
        );
        assert!(!relaunch_path.exists(), "dead relaunch guard is recovered");
    }

    #[test]
    fn corrupt_and_foreign_guard_entries_fail_closed_and_are_preserved() {
        let (_root, profiles) = fixture();
        create(&profiles, "gamma", &["pi"], "synthetic-guard-ambiguous-key");
        let lease = profiles.acquire("gamma").expect("lease");
        let guard = lease
            .reserve_process_guard(spec(GuardHarness::Pi, "gen-ambiguous"))
            .expect("reserve guard");
        let id = guard.guard_id().to_owned();
        let path = guard_path(&lease, &id);
        let revision = lease.binding_revision().to_owned();
        drop(guard);
        drop(lease);
        std::fs::write(&path, b"{not-json").expect("corrupt guard");
        rotate(
            &profiles,
            "gamma",
            &revision,
            "synthetic-guard-ambiguous-next",
        )
        .expect_err("corrupt guard must fail closed");
        assert!(path.is_file(), "ambiguous corrupt guard must be preserved");
        let foreign = path.parent().expect("guards dir").join("foreign");
        std::fs::write(&foreign, b"keep").expect("write foreign guard entry");
        rotate(
            &profiles,
            "gamma",
            &revision,
            "synthetic-guard-foreign-next",
        )
        .expect_err("foreign guard entry must fail closed");
        assert!(
            foreign.is_file(),
            "foreign guard evidence must be preserved"
        );
    }

    fn rewrite_guard(path: &PathBuf, update: impl FnOnce(&mut serde_json::Value)) {
        let mut record: serde_json::Value =
            serde_json::from_slice(&std::fs::read(path).expect("read guard")).expect("parse guard");
        update(&mut record);
        let bytes = serde_json::to_vec(&record).expect("encode guard");
        std::fs::write(path, bytes).expect("rewrite guard");
    }

    #[test]
    fn malformed_boot_or_process_identity_preserves_guard_and_real_reboot_recovers() {
        assert!(
            canonical_uuid(&current_boot_id().expect("current boot id")),
            "current boot id must be a canonical UUID"
        );
        let (_root, profiles) = fixture();
        create(&profiles, "alpha", &["pi"], "synthetic-guard-boot-key");
        let lease = profiles.acquire("alpha").expect("lease");
        let guard = lease
            .reserve_process_guard(spec(GuardHarness::Pi, "gen-boot-prepared"))
            .expect("reserve prepared guard");
        let id = guard.guard_id().to_owned();
        let path = guard_path(&lease, &id);
        let revision = lease.binding_revision().to_owned();
        drop(guard);
        drop(lease);
        let nil_boot = Uuid::nil().to_string();
        for boot in ["bad", nil_boot.as_str()] {
            rewrite_guard(&path, |record| {
                record["boot_id"] = serde_json::json!(boot);
            });
            rotate(&profiles, "alpha", &revision, "synthetic-guard-bad-boot")
                .expect_err("malformed boot id must fail closed");
            assert!(path.is_file(), "prepared malformed guard must be preserved");
        }
        rewrite_guard(&path, |record| {
            record["boot_id"] = serde_json::json!("019a0000-0000-4000-8000-000000000001");
        });
        rotate(&profiles, "alpha", &revision, "synthetic-guard-boot-next")
            .expect("genuine previous boot recovers prepared guard");
        assert!(!path.exists(), "previous boot guard must be removed");

        let (_root, profiles) = fixture();
        create(&profiles, "beta", &["pi"], "synthetic-guard-boot-live-key");
        let lease = profiles.acquire("beta").expect("lease");
        let live = self_member();
        let mut guard = lease
            .reserve_process_guard(spec(GuardHarness::Pi, "gen-boot-live"))
            .expect("reserve live guard");
        guard.pin_process(&lease, live.clone()).expect("pin live");
        let id = guard.guard_id().to_owned();
        let path = guard_path(&lease, &id);
        let revision = lease.binding_revision().to_owned();
        drop(guard);
        drop(lease);
        for boot in ["bad", nil_boot.as_str()] {
            rewrite_guard(&path, |record| {
                record["boot_id"] = serde_json::json!(boot);
            });
            rotate(
                &profiles,
                "beta",
                &revision,
                "synthetic-guard-bad-live-boot",
            )
            .expect_err("live malformed boot id must fail closed");
            assert!(
                path.is_file(),
                "live malformed boot guard must be preserved"
            );
        }
        rewrite_guard(&path, |record| {
            record["boot_id"] = serde_json::json!(&current_boot_id().expect("current boot"));
        });
        rewrite_guard(&path, |record| {
            record["process_pid"] = serde_json::json!(u32::MAX);
        });
        rotate(&profiles, "beta", &revision, "synthetic-guard-bad-process")
            .expect_err("ambiguous process identity must fail closed");
        assert!(path.is_file(), "ambiguous live guard must be preserved");
        rewrite_guard(&path, |record| {
            record["process_pid"] = serde_json::json!(live.pid);
            record["process_start_ticks"] = serde_json::json!(live.start_ticks);
            record["boot_id"] = serde_json::json!("019a0000-0000-4000-8000-000000000001");
        });
        rotate(
            &profiles,
            "beta",
            &revision,
            "synthetic-guard-live-boot-next",
        )
        .expect("genuine previous boot recovers live guard");
        assert!(!path.exists(), "previous boot live guard must be removed");
    }

    #[test]
    fn guard_is_scoped_to_its_profile() {
        let (_root, profiles) = fixture();
        create(&profiles, "alpha", &["pi"], "synthetic-guard-alpha-key");
        create(&profiles, "beta", &["opencode"], "synthetic-guard-beta-key");
        let alpha = profiles.acquire("alpha").expect("alpha lease");
        let beta = profiles.acquire("beta").expect("beta lease");
        let mut guard = alpha
            .reserve_process_guard(spec(GuardHarness::Pi, "gen-alpha-live"))
            .expect("reserve alpha guard");
        guard
            .pin_process(&alpha, self_member())
            .expect("pin alpha guard");
        let alpha_revision = alpha.binding_revision().to_owned();
        let beta_revision = beta.binding_revision().to_owned();
        drop(beta);
        drop(guard);
        drop(alpha);
        rotate(
            &profiles,
            "alpha",
            &alpha_revision,
            "synthetic-guard-alpha-next",
        )
        .expect_err("alpha live guard blocks alpha rotation");
        rotate(
            &profiles,
            "beta",
            &beta_revision,
            "synthetic-guard-beta-next",
        )
        .expect("unrelated beta profile remains rotatable");
    }
}
