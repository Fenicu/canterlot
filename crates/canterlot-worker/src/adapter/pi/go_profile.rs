//! Явная привязка Pi к проверенной ревизии именованного профиля Go.
//!
//! Секрет берётся только из локального реестра по закреплённой личности и
//! ревизии. Привязка не выводится из `StartSpec.profile` и путей запроса.
//! Каждый запуск получает отдельную проекцию на приватном tmpfs службы,
//! а история сессии остаётся в долговечном каталоге данных.

use std::{
    collections::HashSet,
    ffi::OsString,
    fs::{self, File, OpenOptions},
    io::{Read as _, Write as _},
    os::unix::fs::{OpenOptionsExt as _, PermissionsExt as _, symlink},
    path::{Component, Path, PathBuf},
};

use canterlot_proto::limits::valid_account;
use rustix::{
    fs::{
        AtFlags, Dir, FileType, FlockOperation, Mode, OFlags, Stat, fchmod, flock, fstat, fstatfs,
        fsync, mkdirat, openat, renameat, statat, unlinkat,
    },
    io::Errno,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::{
    adapter::{
        InstructionMode, InstructionSpec,
        pi::{
            agentdir::{self, SETTINGS_ALLOWLIST},
            mcp::{self, McpPlan, McpReport},
        },
    },
    containment::{Member, start_ticks},
    go_profiles::{GoProfiles, GuardHarness, GuardSpec, VerifiedGoProfile},
    machine::nofollow,
};

/// Поставщик Go в моделях Pi.
pub const GO_PROVIDER: &str = "opencode-go";
/// Каталог проекций внутри каталога времени выполнения службы.
pub const PROJECTION_DIR: &str = "canterlot-pi-go";
/// Версия формата манифеста проекции.
pub const PROJECTION_FORMAT: u32 = 1;
/// Стабильный код отказа без пригодного приватного tmpfs службы.
/// Отображается интерфейсом в «Настройте приватный временный каталог службы на tmpfs».
pub const PRIVATE_TMPFS_REQUIRED: &str = "go_profile_private_tmpfs_required";
/// Модель вне подтверждённого каталога пары.
pub const MODEL_DISALLOWED: &str = "go_profile_model_disallowed";
/// Закреплённая ревизия больше не является текущей.
pub const REVISION_STALE: &str = "go_profile_revision_stale";
/// История относится к другой привязке профиля.
pub const SESSION_MISMATCH: &str = "go_profile_session_mismatch";
/// Проекция не построена или не проверена.
pub const PROJECTION_FAILED: &str = "go_profile_projection_failed";
/// Некорректная привязка адаптера.
pub const BINDING_INVALID: &str = "go_profile_binding_invalid";
/// Профиль не разрешён для харнесса Pi.
pub const HARNESS_DISALLOWED: &str = "go_profile_harness_disallowed";

const LOCK_FILE: &str = "projection.lock";
const MANIFEST_FILE: &str = "projection.json";
const AGENT_DIR: &str = "agent";
const TMPFS_MAGIC: i64 = 0x0102_1994;
const MAX_MANIFEST_BYTES: u64 = 64 * 1024;
const RESOURCES: [&str; 5] = ["extensions", "skills", "prompts", "themes", "packages"];
const CONTEXT_FILES: [&str; 4] = ["AGENTS.md", "CLAUDE.md", "SYSTEM.md", "APPEND_SYSTEM.md"];
const BASE_FLAGS: OFlags = OFlags::RDONLY
    .union(OFlags::DIRECTORY)
    .union(OFlags::NOFOLLOW)
    .union(OFlags::CLOEXEC);

#[cfg(any(test, feature = "test-seams"))]
type MarkCliPublishHook = Box<dyn FnOnce(u32, u64)>;

#[cfg(any(test, feature = "test-seams"))]
thread_local! {
    static BEFORE_MARK_CLI_PUBLISH_HOOK: std::cell::RefCell<Option<MarkCliPublishHook>> =
        const { std::cell::RefCell::new(None) };
    static MARK_CLI_PUBLISH_FAILURE: std::cell::Cell<bool> =
        const { std::cell::Cell::new(false) };
}

#[cfg(any(test, feature = "test-seams"))]
fn run_before_mark_cli_publish_hook(pid: u32, ticks: u64) {
    BEFORE_MARK_CLI_PUBLISH_HOOK.with(|slot| {
        if let Some(hook) = slot.borrow_mut().take() {
            hook(pid, ticks);
        }
    });
}

#[cfg(not(any(test, feature = "test-seams")))]
fn run_before_mark_cli_publish_hook(_pid: u32, _ticks: u64) {}

#[cfg(any(test, feature = "test-seams"))]
fn take_mark_cli_publish_failure() -> bool {
    MARK_CLI_PUBLISH_FAILURE.with(|slot| {
        if slot.get() {
            slot.set(false);
            true
        } else {
            false
        }
    })
}

#[cfg(not(any(test, feature = "test-seams")))]
fn take_mark_cli_publish_failure() -> bool {
    false
}

/// Тестовый шов: действие перед публикацией идентичности CLI с его pid и временем старта.
#[cfg(any(test, feature = "test-seams"))]
#[doc(hidden)]
pub fn set_before_mark_cli_publish_hook(hook: impl FnOnce(u32, u64) + 'static) {
    BEFORE_MARK_CLI_PUBLISH_HOOK.with(|slot| *slot.borrow_mut() = Some(Box::new(hook)));
}

/// Тестовый шов: следующая публикация идентичности CLI завершается ошибкой.
#[cfg(any(test, feature = "test-seams"))]
#[doc(hidden)]
pub fn fail_next_mark_cli_publish() {
    MARK_CLI_PUBLISH_FAILURE.with(|slot| slot.set(true));
}

/// Сбросить неиспользованные тестовые швы публикации идентичности CLI.
#[cfg(any(test, feature = "test-seams"))]
#[doc(hidden)]
pub fn clear_mark_cli_test_hooks() {
    BEFORE_MARK_CLI_PUBLISH_HOOK.with(|slot| *slot.borrow_mut() = None);
    MARK_CLI_PUBLISH_FAILURE.with(|slot| slot.set(false));
}

/// Явная машинно-локальная привязка к именованному профилю реестра Go.
/// Не содержит секрета: аренда и чтение ключа выполняются реестром при запуске.
#[derive(Clone, Debug)]
pub struct GoProfileBinding {
    registry_data_dir: PathBuf,
    account: String,
    profile_id: String,
    binding_revision: String,
    allowed_models: Vec<String>,
}

impl GoProfileBinding {
    pub fn new(
        registry_data_dir: impl Into<PathBuf>,
        account: impl Into<String>,
        profile_id: impl Into<String>,
        binding_revision: impl Into<String>,
        allowed_models: Vec<String>,
    ) -> Result<Self, &'static str> {
        let registry_data_dir = registry_data_dir.into();
        let account = account.into();
        let profile_id = profile_id.into();
        let binding_revision = binding_revision.into();
        if !safe_absolute(&registry_data_dir)
            || !safe_text(&account)
            || !safe_text(&profile_id)
            || !safe_text(&binding_revision)
        {
            return Err(BINDING_INVALID);
        }
        let mut seen = HashSet::new();
        if allowed_models.is_empty()
            || allowed_models
                .iter()
                .any(|model| !valid_go_model(model) || !seen.insert(model.as_str()))
        {
            return Err(MODEL_DISALLOWED);
        }
        Ok(Self {
            registry_data_dir,
            account,
            profile_id,
            binding_revision,
            allowed_models,
        })
    }

    pub fn registry_data_dir(&self) -> &Path {
        &self.registry_data_dir
    }

    pub fn account(&self) -> &str {
        &self.account
    }

    pub fn profile_id(&self) -> &str {
        &self.profile_id
    }

    pub fn binding_revision(&self) -> &str {
        &self.binding_revision
    }

    pub fn allowed_models(&self) -> &[String] {
        &self.allowed_models
    }

    pub fn allows_model(&self, model: &str) -> bool {
        self.allowed_models.iter().any(|allowed| allowed == model)
    }

    pub(crate) fn allow_model(&mut self, model: &str) -> Result<(), &'static str> {
        if !valid_go_model(model) {
            return Err(MODEL_DISALLOWED);
        }
        if !self.allows_model(model) {
            self.allowed_models.push(model.to_owned());
        }
        Ok(())
    }

    pub fn acquire_verified(&self) -> Result<VerifiedGoProfile, &'static str> {
        let lease = GoProfiles::new(&self.registry_data_dir)
            .acquire_pinned(&self.account, &self.profile_id, &self.binding_revision)
            .map_err(|error| error.code())?;
        if !lease.harnesses().iter().any(|harness| harness == "pi") {
            return Err(HARNESS_DISALLOWED);
        }
        if lease.account() != self.account
            || lease.profile_id() != self.profile_id
            || lease.binding_revision() != self.binding_revision
        {
            return Err(BINDING_INVALID);
        }
        Ok(lease)
    }
}

/// Корень приватного tmpfs и устойчивое пространство истории на профиль.
pub fn named_session_base(data_dir: &Path, profile_id: &str) -> PathBuf {
    data_dir
        .join("pi-sessions")
        .join(format!("named-{profile_id}"))
}

/// Отдельное пространство нативных сессий именованной привязки.
pub fn named_execution_session_root(
    data_dir: &Path,
    profile_id: &str,
    execution_id: Uuid,
) -> Result<PathBuf, &'static str> {
    if !canonical_uuid(profile_id) || execution_id.is_nil() {
        return Err(PROJECTION_FAILED);
    }
    let data_fd = open_checked_dir(data_dir, PROJECTION_FAILED)?;
    let sessions_fd = ensure_session_dir_at(&data_fd, "pi-sessions", false)?;
    let base_name = format!("named-{profile_id}");
    let base_fd = ensure_session_dir_at(&sessions_fd, &base_name, true)?;
    let execution_name = execution_id.to_string();
    let execution_fd = ensure_session_dir_at(&base_fd, &execution_name, true)?;
    drop(execution_fd);
    drop(base_fd);
    drop(sessions_fd);
    drop(data_fd);
    let root = named_session_base(data_dir, profile_id).join(&execution_name);
    drop(open_checked_dir(&root, PROJECTION_FAILED)?);
    Ok(root)
}

/// Проверить, что продолжение остаётся в пространстве той же привязки.
pub fn resume_allowed(session: &Path, data_dir: &Path, profile_id: &str) -> bool {
    validate_resume_path(session, data_dir, profile_id).is_ok()
}

fn validate_resume_path(
    session: &Path,
    data_dir: &Path,
    profile_id: &str,
) -> Result<bool, &'static str> {
    if !canonical_uuid(profile_id) {
        return Err(SESSION_MISMATCH);
    }
    let base = named_session_base(data_dir, profile_id);
    if !safe_absolute(session) || !safe_absolute(&base) || !session.starts_with(&base) {
        return Err(SESSION_MISMATCH);
    }
    let relative = session.strip_prefix(&base).map_err(|_| SESSION_MISMATCH)?;
    let mut parts = relative.components();
    if parts.next().is_none()
        || parts
            .clone()
            .any(|part| !matches!(part, Component::Normal(_)))
    {
        return Err(SESSION_MISMATCH);
    }
    let _base_path_fd = nofollow::open_dir(&base).map_err(|_| SESSION_MISMATCH)?;
    let parent = session.parent().ok_or(SESSION_MISMATCH)?;
    let parent_path_fd = nofollow::open_dir(parent).map_err(|_| SESSION_MISMATCH)?;
    let parent_fd = openat(
        &parent_path_fd,
        ".",
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .map_err(|_| SESSION_MISMATCH)?;
    let name = session
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or(SESSION_MISMATCH)?;
    if name.is_empty() || name == "." || name == ".." || name.contains('/') {
        return Err(SESSION_MISMATCH);
    }
    let file = match nofollow::open_file(&parent_fd, name) {
        Ok(file) => file,
        Err(Errno::NOENT) => return Ok(false),
        Err(_) => return Err(SESSION_MISMATCH),
    };
    let stat = fstat(&file).map_err(|_| SESSION_MISMATCH)?;
    if FileType::from_raw_mode(stat.st_mode) != FileType::RegularFile
        || stat.st_uid != current_uid()
        || stat.st_nlink != 1
    {
        return Err(SESSION_MISMATCH);
    }
    Ok(true)
}

/// Нативный файл сессии принадлежит лексическому пространству этой привязки.
pub fn session_in_base(session: &Path, data_dir: &Path, profile_id: &str) -> bool {
    if !canonical_uuid(profile_id) {
        return false;
    }
    let base = named_session_base(data_dir, profile_id);
    safe_absolute(session) && safe_absolute(&base) && session.starts_with(&base)
}

/// Приватный каталог tmpfs службы из окружения.
pub fn runtime_root_from_env(
    env: &dyn Fn(&str) -> Option<OsString>,
) -> Result<PathBuf, &'static str> {
    let value = match env("XDG_RUNTIME_DIR") {
        Some(value) => {
            if value.is_empty() {
                return Err(PRIVATE_TMPFS_REQUIRED);
            }
            PathBuf::from(value)
        }
        None => env("RUNTIME_DIRECTORY")
            .filter(|value| !value.is_empty())
            .and_then(|value| {
                let path = PathBuf::from(value);
                if path.is_absolute() {
                    Some(path)
                } else {
                    path.to_str()
                        .filter(|name| {
                            !name.is_empty() && !name.contains('/') && !name.contains(':')
                        })
                        .map(|name| PathBuf::from("/run").join(name))
                }
            })
            .ok_or(PRIVATE_TMPFS_REQUIRED)?,
    };
    if !safe_absolute(&value) {
        return Err(PRIVATE_TMPFS_REQUIRED);
    }
    Ok(value)
}

/// Итог уборки проекций при запуске воркера и ротации.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SweepReport {
    pub removed: usize,
    pub live: usize,
    pub foreign: usize,
    pub ambiguous: usize,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ProjectionManifest {
    format: u32,
    projection_id: String,
    account: String,
    profile_id: String,
    binding_revision: String,
    execution_id: String,
    generation: u64,
    supervisor_pid: u32,
    supervisor_start_ticks: u64,
    cli_pid: u32,
    cli_start_ticks: u64,
}

struct ProjectionBase {
    fd: std::os::fd::OwnedFd,
    path: PathBuf,
}

/// Проекция именованной версии: аренда реестра, замок поколения, приватный
/// agent_dir на tmpfs и манифест для проверки сирот. Живёт ровно с адаптером.
pub struct GoProfileProjection {
    base_fd: std::os::fd::OwnedFd,
    dir_fd: std::os::fd::OwnedFd,
    name: String,
    dir_path: PathBuf,
    agent_dir: PathBuf,
    home: PathBuf,
    xdg_config: PathBuf,
    xdg_data: PathBuf,
    xdg_state: PathBuf,
    xdg_cache: PathBuf,
    tmp: PathBuf,
    session_env_dir: PathBuf,
    _lock: File,
    lease: VerifiedGoProfile,
    guard: Option<crate::go_profiles::ProfileProcessGuard>,
    spawn_started: bool,
    manifest: ProjectionManifest,
}

impl GoProfileProjection {
    pub fn create(
        runtime_root: &Path,
        binding: &GoProfileBinding,
        lease: VerifiedGoProfile,
        key: &[u8],
        execution_id: Uuid,
        generation: u64,
        session_env_dir: PathBuf,
    ) -> Result<Self, &'static str> {
        if lease.account() != binding.account()
            || lease.profile_id() != binding.profile_id()
            || lease.binding_revision() != binding.binding_revision()
        {
            return Err(BINDING_INVALID);
        }
        Self::create_inner(
            runtime_root,
            lease,
            key,
            execution_id,
            generation,
            session_env_dir,
        )
    }

    /// Проекция короткой пробы каталога: та же приватная tmpfs-оболочка и
    /// durable guard, но без выбранной модели и разрешённого списка запуска.
    pub fn create_for_probe(
        runtime_root: &Path,
        lease: VerifiedGoProfile,
        key: &[u8],
        execution_id: Uuid,
        generation: u64,
        session_env_dir: PathBuf,
    ) -> Result<Self, &'static str> {
        Self::create_inner(
            runtime_root,
            lease,
            key,
            execution_id,
            generation,
            session_env_dir,
        )
    }

    fn create_inner(
        runtime_root: &Path,
        lease: VerifiedGoProfile,
        key: &[u8],
        execution_id: Uuid,
        generation: u64,
        session_env_dir: PathBuf,
    ) -> Result<Self, &'static str> {
        let binding_account = lease.account().to_owned();
        let binding_profile_id = lease.profile_id().to_owned();
        let binding_revision = lease.binding_revision().to_owned();
        let base = open_projection_base(runtime_root)?;
        let mut created = None;
        for _ in 0..1024 {
            let projection_id = Uuid::now_v7().simple().to_string();
            let name = format!("gen-{projection_id}");
            match mkdirat(&base.fd, &name, Mode::from_bits_truncate(0o700)) {
                Ok(()) => {
                    created = Some((name, projection_id));
                    break;
                }
                Err(Errno::EXIST) => continue,
                Err(_) => return Err(PROJECTION_FAILED),
            }
        }
        let (name, projection_id) = created.ok_or(PROJECTION_FAILED)?;
        let dir_fd = match openat(&base.fd, &name, BASE_FLAGS, Mode::empty()) {
            Ok(fd) => fd,
            Err(_) => {
                let _ = unlinkat(&base.fd, &name, AtFlags::REMOVEDIR);
                return Err(PROJECTION_FAILED);
            }
        };
        let dir_ok = fstat(&dir_fd).is_ok_and(|stat| {
            FileType::from_raw_mode(stat.st_mode) == FileType::Directory
                && stat.st_uid == current_uid()
                && stat.st_mode & 0o777 == 0o700
        });
        if !dir_ok {
            drop(dir_fd);
            let _ = unlinkat(&base.fd, &name, AtFlags::REMOVEDIR);
            return Err(PROJECTION_FAILED);
        }
        let lock = match openat(
            &dir_fd,
            LOCK_FILE,
            OFlags::CREATE
                .union(OFlags::EXCL)
                .union(OFlags::RDWR)
                .union(OFlags::NOFOLLOW)
                .union(OFlags::CLOEXEC),
            Mode::from_bits_truncate(0o600),
        ) {
            Ok(fd) => File::from(fd),
            Err(_) => {
                drop(dir_fd);
                let _ = unlinkat(&base.fd, &name, AtFlags::REMOVEDIR);
                return Err(PROJECTION_FAILED);
            }
        };
        if fchmod(&lock, Mode::from_raw_mode(0o600)).is_err()
            || flock(&lock, FlockOperation::LockExclusive).is_err()
        {
            discard_generation(&base.fd, &dir_fd, &name);
            return Err(PROJECTION_FAILED);
        }
        let supervisor_pid = std::process::id();
        let supervisor_start_ticks = match start_ticks(supervisor_pid) {
            Ok(ticks) if ticks != 0 => ticks,
            _ => {
                discard_generation(&base.fd, &dir_fd, &name);
                return Err(PROJECTION_FAILED);
            }
        };
        let dir_path = base.path.join(&name);
        let mut projection = Self {
            base_fd: base.fd,
            dir_fd,
            name,
            dir_path: dir_path.clone(),
            agent_dir: dir_path.join(AGENT_DIR),
            home: dir_path.join("home"),
            xdg_config: dir_path.join("xdg/config"),
            xdg_data: dir_path.join("xdg/data"),
            xdg_state: dir_path.join("xdg/state"),
            xdg_cache: dir_path.join("xdg/cache"),
            tmp: dir_path.join("tmp"),
            session_env_dir,
            _lock: lock,
            lease,
            guard: None,
            spawn_started: false,
            manifest: ProjectionManifest {
                format: PROJECTION_FORMAT,
                projection_id: projection_id.clone(),
                account: binding_account,
                profile_id: binding_profile_id,
                binding_revision,
                execution_id: execution_id.to_string(),
                generation,
                supervisor_pid,
                supervisor_start_ticks,
                cli_pid: 0,
                cli_start_ticks: 0,
            },
        };
        projection.prepare_layout()?;
        projection.write_identity_files(key)?;
        let spec = GuardSpec::new(
            GuardHarness::Pi,
            execution_id,
            generation,
            format!("gen-{projection_id}"),
        )
        .map_err(|_| PROJECTION_FAILED)?;
        let guard = projection
            .lease
            .reserve_process_guard(spec)
            .map_err(|_| PROJECTION_FAILED)?;
        projection.guard = Some(guard);
        Ok(projection)
    }

    pub fn agent_dir(&self) -> &Path {
        &self.agent_dir
    }

    pub fn dir_path(&self) -> &Path {
        &self.dir_path
    }

    pub fn write_agent_files(
        &self,
        owner: &Path,
        owner_trust: bool,
        instructions: &InstructionSpec,
        plan: McpPlan,
    ) -> Result<McpReport, &'static str> {
        for name in RESOURCES {
            link_owner_item(owner, &self.agent_dir, name)?;
        }
        if instructions.mode == InstructionMode::Owner {
            for name in CONTEXT_FILES {
                link_owner_item(owner, &self.agent_dir, name)?;
            }
        }
        if owner_trust {
            link_owner_item(owner, &self.agent_dir, "trust.json")?;
        }
        let owner_settings = match fs::read(owner.join("settings.json")) {
            Ok(bytes) => serde_json::from_slice::<Value>(&bytes).ok(),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(_) => return Err(PROJECTION_FAILED),
        };
        let settings = agentdir::filter_settings(owner_settings.as_ref(), SETTINGS_ALLOWLIST);
        let bytes = serde_json::to_vec(&settings).map_err(|_| PROJECTION_FAILED)?;
        write_new_private(&self.agent_dir.join("settings.json"), &bytes, 0o600)?;
        mcp::write(owner, &self.agent_dir, &plan).map_err(|_| PROJECTION_FAILED)
    }

    /// Каталог короткой пробы: доверенные расширения и разрешённые настройки
    /// владельца, но без его входа, моделей, инструкций, доверия и MCP.
    pub fn write_probe_agent_files(&self, owner: &Path) -> Result<(), &'static str> {
        for name in RESOURCES {
            link_owner_item(owner, &self.agent_dir, name)?;
        }
        let owner_settings = match fs::read(owner.join("settings.json")) {
            Ok(bytes) => serde_json::from_slice::<Value>(&bytes).ok(),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(_) => return Err(PROJECTION_FAILED),
        };
        let settings = agentdir::filter_settings(owner_settings.as_ref(), SETTINGS_ALLOWLIST);
        let bytes = serde_json::to_vec(&settings).map_err(|_| PROJECTION_FAILED)?;
        write_new_private(&self.agent_dir.join("settings.json"), &bytes, 0o600)
    }

    /// Отметить попытку запуска до вызова spawn: после неё очистка проекции
    /// допустима только по доказанному выходу опубликованного процесса.
    pub fn mark_spawn_started(&mut self) {
        self.spawn_started = true;
    }

    /// Снять признак попытки запуска только по положительному доказательству,
    /// что дочерний процесс ещё не создавался (ошибка до `spawn`).
    pub fn mark_spawn_not_started(&mut self) {
        self.spawn_started = false;
    }

    pub fn mark_cli(&mut self, pid: u32, ticks: u64) -> Result<(), &'static str> {
        if pid == 0 || ticks == 0 {
            return Err(PROJECTION_FAILED);
        }
        self.manifest.cli_pid = pid;
        self.manifest.cli_start_ticks = ticks;
        let guard = self.guard.as_mut().ok_or(PROJECTION_FAILED)?;
        guard
            .pin_process(
                &self.lease,
                Member {
                    pid,
                    start_ticks: ticks,
                },
            )
            .map_err(|_| PROJECTION_FAILED)?;
        run_before_mark_cli_publish_hook(pid, ticks);
        if take_mark_cli_publish_failure() {
            return Err(PROJECTION_FAILED);
        }
        self.write_manifest()
    }

    pub fn clean_env(&self, parent: &[(OsString, OsString)]) -> Vec<(OsString, OsString)> {
        let mut env = Vec::new();
        for (name, value) in parent {
            let text = name.to_string_lossy();
            if (matches!(
                text.as_ref(),
                "PATH"
                    | "USER"
                    | "LOGNAME"
                    | "LANG"
                    | "LANGUAGE"
                    | "TERM"
                    | "TZ"
                    | "CARGO_BUILD_JOBS"
            ) || text.starts_with("LC_"))
                && !value.is_empty()
            {
                env.push((name.clone(), value.clone()));
            }
        }
        let push = |env: &mut Vec<(OsString, OsString)>, name: &str, value: &Path| {
            env.push((OsString::from(name), value.as_os_str().to_owned()));
        };
        push(&mut env, "HOME", &self.home);
        push(&mut env, "XDG_CONFIG_HOME", &self.xdg_config);
        push(&mut env, "XDG_DATA_HOME", &self.xdg_data);
        push(&mut env, "XDG_STATE_HOME", &self.xdg_state);
        push(&mut env, "XDG_CACHE_HOME", &self.xdg_cache);
        push(&mut env, "TMPDIR", &self.tmp);
        push(&mut env, "PI_CODING_AGENT_DIR", &self.agent_dir);
        push(
            &mut env,
            "PI_CODING_AGENT_SESSION_DIR",
            &self.session_env_dir,
        );
        env.push(("PI_OFFLINE".into(), "1".into()));
        env
    }

    fn prepare_layout(&self) -> Result<(), &'static str> {
        for name in [AGENT_DIR, "home", "tmp"] {
            drop(create_private_subdir(&self.dir_fd, name)?);
        }
        let xdg = create_private_subdir(&self.dir_fd, "xdg")?;
        for name in ["config", "data", "state", "cache"] {
            drop(create_private_subdir(&xdg, name)?);
        }
        Ok(())
    }

    fn write_identity_files(&self, key: &[u8]) -> Result<(), &'static str> {
        let key_text = std::str::from_utf8(key).map_err(|_| PROJECTION_FAILED)?;
        let auth = serde_json::to_vec(&json!({
            GO_PROVIDER: {"type": "api_key", "key": key_text}
        }))
        .map_err(|_| PROJECTION_FAILED)?;
        write_new_private(&self.agent_dir.join("auth.json"), &auth, 0o400)?;
        let config =
            test_loopback_models().unwrap_or_else(|| json!({"providers": {GO_PROVIDER: {}}}));
        let models = serde_json::to_vec(&config).map_err(|_| PROJECTION_FAILED)?;
        write_new_private(&self.agent_dir.join("models.json"), &models, 0o600)?;
        Ok(())
    }

    fn write_manifest(&self) -> Result<(), &'static str> {
        let bytes = serde_json::to_vec(&self.manifest).map_err(|_| PROJECTION_FAILED)?;
        if bytes.len() as u64 > MAX_MANIFEST_BYTES {
            return Err(PROJECTION_FAILED);
        }
        let temp = format!(".projection-{}.tmp", Uuid::now_v7().simple());
        if write_manifest_file(&self.dir_fd, &temp, &bytes).is_err() {
            let _ = unlinkat(&self.dir_fd, temp.as_str(), AtFlags::empty());
            return Err(PROJECTION_FAILED);
        }
        Ok(())
    }
}

#[cfg(feature = "pi-live")]
fn test_loopback_models() -> Option<Value> {
    if std::env::var("CANTERLOT_GO_L2_ISOLATED").ok().as_deref() != Some("1") {
        return None;
    }
    let url = std::env::var("CANTERLOT_PI_GO_LOOPBACK").ok()?;
    let parsed = url::Url::parse(&url).ok()?;
    let loopback = match parsed.host() {
        Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
        Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
        _ => false,
    };
    if parsed.scheme() != "http"
        || !loopback
        || !parsed.username().is_empty()
        || parsed.password().is_some()
        || parsed.query().is_some()
        || parsed.fragment().is_some()
    {
        return None;
    }
    let base = format!("{}/v1", url.trim_end_matches('/'));
    Some(json!({
        "providers": {
            GO_PROVIDER: {
                "name": "OpenCode Go",
                "baseUrl": base,
                "api": "openai-completions",
                "models": [
                    {
                        "id": "deepseek-v4.1-flash",
                        "name": "DeepSeek",
                        "reasoning": true,
                        "input": ["text"],
                        "contextWindow": 200000,
                        "maxTokens": 8192,
                    },
                    {
                        "id": "subq-savant-1.4-free",
                        "name": "Savant",
                        "reasoning": false,
                        "input": ["text"],
                        "contextWindow": 200000,
                        "maxTokens": 8192,
                    },
                ],
            },
        },
    }))
}

#[cfg(not(feature = "pi-live"))]
fn test_loopback_models() -> Option<Value> {
    None
}

fn write_manifest_file(
    dir_fd: &std::os::fd::OwnedFd,
    temp: &str,
    bytes: &[u8],
) -> Result<(), &'static str> {
    let fd = openat(
        dir_fd,
        temp,
        OFlags::CREATE
            .union(OFlags::EXCL)
            .union(OFlags::WRONLY)
            .union(OFlags::NOFOLLOW)
            .union(OFlags::CLOEXEC),
        Mode::from_bits_truncate(0o600),
    )
    .map_err(|_| PROJECTION_FAILED)?;
    let mut file = File::from(fd);
    fchmod(&file, Mode::from_raw_mode(0o600)).map_err(|_| PROJECTION_FAILED)?;
    file.write_all(bytes).map_err(|_| PROJECTION_FAILED)?;
    file.sync_all().map_err(|_| PROJECTION_FAILED)?;
    drop(file);
    renameat(dir_fd, temp, dir_fd, MANIFEST_FILE).map_err(|_| PROJECTION_FAILED)?;
    fsync(dir_fd).map_err(|_| PROJECTION_FAILED)
}

impl Drop for GoProfileProjection {
    fn drop(&mut self) {
        let cleanup = if self.spawn_started {
            match self.guard.take() {
                Some(guard) => guard.remove_after_proven_exit(&self.lease).is_ok(),
                None => false,
            }
        } else {
            match self.guard.take() {
                Some(guard) => guard.abort_before_spawn(&self.lease).is_ok(),
                None => true,
            }
        };
        if cleanup {
            let _ = remove_tree_fd(&self.dir_fd);
            let _ = unlinkat(&self.base_fd, self.name.as_str(), AtFlags::REMOVEDIR);
        }
    }
}

fn open_projection_base(runtime_root: &Path) -> Result<ProjectionBase, &'static str> {
    if !safe_absolute(runtime_root) {
        return Err(PRIVATE_TMPFS_REQUIRED);
    }
    let root_fd = open_checked_dir(runtime_root, PRIVATE_TMPFS_REQUIRED)?;
    let root_stat = fstat(&root_fd).map_err(|_| PRIVATE_TMPFS_REQUIRED)?;
    if !is_private_tmpfs_dir(&root_fd, &root_stat) {
        return Err(PRIVATE_TMPFS_REQUIRED);
    }
    match mkdirat(&root_fd, PROJECTION_DIR, Mode::from_bits_truncate(0o700)) {
        Ok(()) | Err(Errno::EXIST) => {}
        Err(_) => return Err(PRIVATE_TMPFS_REQUIRED),
    }
    let base_fd = openat(&root_fd, PROJECTION_DIR, BASE_FLAGS, Mode::empty())
        .map_err(|_| PRIVATE_TMPFS_REQUIRED)?;
    let base_stat = fstat(&base_fd).map_err(|_| PRIVATE_TMPFS_REQUIRED)?;
    if !is_private_tmpfs_dir(&base_fd, &base_stat) {
        return Err(PRIVATE_TMPFS_REQUIRED);
    }
    Ok(ProjectionBase {
        fd: base_fd,
        path: runtime_root.join(PROJECTION_DIR),
    })
}

fn is_private_tmpfs_dir(fd: &std::os::fd::OwnedFd, stat: &Stat) -> bool {
    FileType::from_raw_mode(stat.st_mode) == FileType::Directory
        && stat.st_uid == current_uid()
        && stat.st_mode & 0o777 == 0o700
        && fstatfs(fd).is_ok_and(|fs| fs.f_type == TMPFS_MAGIC)
}

fn create_private_subdir(
    parent: &std::os::fd::OwnedFd,
    name: &str,
) -> Result<std::os::fd::OwnedFd, &'static str> {
    match mkdirat(parent, name, Mode::from_bits_truncate(0o700)) {
        Ok(()) | Err(Errno::EXIST) => {}
        Err(_) => return Err(PROJECTION_FAILED),
    }
    let fd = openat(parent, name, BASE_FLAGS, Mode::empty()).map_err(|_| PROJECTION_FAILED)?;
    fchmod(&fd, Mode::from_raw_mode(0o700)).map_err(|_| PROJECTION_FAILED)?;
    let stat = fstat(&fd).map_err(|_| PROJECTION_FAILED)?;
    if FileType::from_raw_mode(stat.st_mode) != FileType::Directory
        || stat.st_uid != current_uid()
        || stat.st_mode & 0o777 != 0o700
    {
        return Err(PROJECTION_FAILED);
    }
    Ok(fd)
}

fn open_checked_dir(
    path: &Path,
    error: &'static str,
) -> Result<std::os::fd::OwnedFd, &'static str> {
    if !safe_absolute(path) {
        return Err(error);
    }
    let path_fd = nofollow::open_dir(path).map_err(|_| error)?;
    let fd = openat(
        &path_fd,
        ".",
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .map_err(|_| error)?;
    let stat = fstat(&fd).map_err(|_| error)?;
    if FileType::from_raw_mode(stat.st_mode) != FileType::Directory || stat.st_uid != current_uid()
    {
        return Err(error);
    }
    Ok(fd)
}

fn open_nofollow_dir_at(
    parent: &std::os::fd::OwnedFd,
    name: &str,
    error: &'static str,
) -> Result<std::os::fd::OwnedFd, &'static str> {
    if name.is_empty() || name == "." || name == ".." || name.contains('/') {
        return Err(error);
    }
    let before = match statat(parent, name, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(stat) => stat,
        Err(_) => return Err(error),
    };
    if FileType::from_raw_mode(before.st_mode) != FileType::Directory
        || before.st_uid != current_uid()
    {
        return Err(error);
    }
    let fd = openat(parent, name, BASE_FLAGS, Mode::empty()).map_err(|_| error)?;
    let after = fstat(&fd).map_err(|_| error)?;
    if FileType::from_raw_mode(after.st_mode) != FileType::Directory
        || after.st_uid != current_uid()
        || after.st_dev != before.st_dev
        || after.st_ino != before.st_ino
    {
        return Err(error);
    }
    Ok(fd)
}

fn ensure_session_dir_at(
    parent: &std::os::fd::OwnedFd,
    name: &str,
    private_existing: bool,
) -> Result<std::os::fd::OwnedFd, &'static str> {
    let created = match mkdirat(parent, name, Mode::from_bits_truncate(0o700)) {
        Ok(()) => true,
        Err(Errno::EXIST) => false,
        Err(_) => return Err(PROJECTION_FAILED),
    };
    let fd = open_nofollow_dir_at(parent, name, PROJECTION_FAILED)?;
    if created {
        fchmod(&fd, Mode::from_raw_mode(0o700)).map_err(|_| PROJECTION_FAILED)?;
    }
    let stat = fstat(&fd).map_err(|_| PROJECTION_FAILED)?;
    if private_existing && stat.st_mode & 0o777 != 0o700 {
        return Err(PROJECTION_FAILED);
    }
    Ok(fd)
}

fn write_new_private(path: &Path, bytes: &[u8], mode: u32) -> Result<(), &'static str> {
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(mode)
        .open(path)
        .map_err(|_| PROJECTION_FAILED)?;
    file.write_all(bytes).map_err(|_| PROJECTION_FAILED)?;
    file.set_permissions(fs::Permissions::from_mode(mode))
        .map_err(|_| PROJECTION_FAILED)?;
    Ok(())
}

fn link_owner_item(owner: &Path, agent: &Path, name: &str) -> Result<(), &'static str> {
    let target = owner.join(name);
    if !target.exists() {
        return Ok(());
    }
    symlink(&target, agent.join(name)).map_err(|_| PROJECTION_FAILED)
}

fn discard_generation(base_fd: &std::os::fd::OwnedFd, dir_fd: &std::os::fd::OwnedFd, name: &str) {
    let _ = remove_tree_fd(dir_fd);
    let _ = unlinkat(base_fd, name, AtFlags::REMOVEDIR);
}

fn remove_tree_fd(dir: &std::os::fd::OwnedFd) -> Result<(), ()> {
    let mut reader = Dir::read_from(dir).map_err(|_| ())?;
    let mut names = Vec::new();
    while let Some(entry) = reader.read() {
        let entry = entry.map_err(|_| ())?;
        let name = entry.file_name().to_str().map_err(|_| ())?;
        if name.is_empty() || name == "." || name == ".." {
            continue;
        }
        names.push(name.to_owned());
    }
    drop(reader);
    for name in names {
        let stat = statat(dir, name.as_str(), AtFlags::SYMLINK_NOFOLLOW).map_err(|_| ())?;
        match FileType::from_raw_mode(stat.st_mode) {
            FileType::Directory => {
                let child =
                    openat(dir, name.as_str(), BASE_FLAGS, Mode::empty()).map_err(|_| ())?;
                remove_tree_fd(&child)?;
                drop(child);
                unlinkat(dir, name.as_str(), AtFlags::REMOVEDIR).map_err(|_| ())?;
            }
            _ => {
                unlinkat(dir, name.as_str(), AtFlags::empty()).map_err(|_| ())?;
            }
        }
    }
    Ok(())
}

/// Удалить только однозначно доказанные сироты собственной версии формата.
/// Живые поколения, чужие и неоднозначные записи не затрагиваются.
pub fn sweep_orphans(runtime_root: &Path) -> Result<SweepReport, &'static str> {
    let base = open_projection_base(runtime_root)?;
    let mut report = SweepReport::default();
    let mut reader = Dir::read_from(&base.fd).map_err(|_| PRIVATE_TMPFS_REQUIRED)?;
    let mut names = Vec::new();
    while let Some(entry) = reader.read() {
        let entry = entry.map_err(|_| PRIVATE_TMPFS_REQUIRED)?;
        let name = entry.file_name().to_string_lossy().into_owned();
        if !name.is_empty() && name != "." && name != ".." {
            names.push(name);
        }
    }
    drop(reader);
    for name in names {
        let Some(projection_id) = valid_projection_name(&name) else {
            report.foreign += 1;
            continue;
        };
        let before = match statat(&base.fd, name.as_str(), AtFlags::SYMLINK_NOFOLLOW) {
            Ok(stat) => stat,
            Err(Errno::NOENT) => continue,
            Err(_) => {
                report.ambiguous += 1;
                continue;
            }
        };
        if FileType::from_raw_mode(before.st_mode) != FileType::Directory
            || before.st_uid != current_uid()
            || before.st_mode & 0o777 != 0o700
        {
            report.ambiguous += 1;
            continue;
        }
        let dir_fd = match openat(&base.fd, name.as_str(), BASE_FLAGS, Mode::empty()) {
            Ok(fd) => fd,
            Err(Errno::NOENT) => continue,
            Err(_) => {
                report.ambiguous += 1;
                continue;
            }
        };
        let after = match fstat(&dir_fd) {
            Ok(stat) => stat,
            Err(_) => {
                report.ambiguous += 1;
                continue;
            }
        };
        if after.st_dev != before.st_dev || after.st_ino != before.st_ino {
            report.ambiguous += 1;
            continue;
        }
        let lock_fd = match openat(
            &dir_fd,
            LOCK_FILE,
            OFlags::RDWR
                .union(OFlags::NOFOLLOW)
                .union(OFlags::NONBLOCK)
                .union(OFlags::CLOEXEC),
            Mode::empty(),
        ) {
            Ok(fd) => fd,
            Err(_) => {
                report.ambiguous += 1;
                continue;
            }
        };
        let lock = File::from(lock_fd);
        let Ok(lock_stat) = fstat(&lock) else {
            report.ambiguous += 1;
            continue;
        };
        if !is_private_regular(&lock_stat) {
            report.ambiguous += 1;
            continue;
        }
        match flock(&lock, FlockOperation::NonBlockingLockExclusive) {
            Ok(()) => {}
            Err(Errno::WOULDBLOCK) => {
                report.live += 1;
                continue;
            }
            Err(_) => {
                report.ambiguous += 1;
                continue;
            }
        }
        let manifest = match read_manifest(&dir_fd) {
            Ok(Some(manifest)) => manifest,
            _ => {
                report.ambiguous += 1;
                continue;
            }
        };
        if manifest.projection_id != projection_id
            || manifest.format != PROJECTION_FORMAT
            || manifest.generation == 0
            || !valid_account(&manifest.account)
            || !canonical_uuid(&manifest.profile_id)
            || !canonical_uuid(&manifest.binding_revision)
            || !canonical_uuid(&manifest.execution_id)
            || !valid_identity(manifest.supervisor_pid, manifest.supervisor_start_ticks)
            || !valid_identity(manifest.cli_pid, manifest.cli_start_ticks)
        {
            report.ambiguous += 1;
            continue;
        }
        if member_maybe_running(manifest.supervisor_pid, manifest.supervisor_start_ticks)
            || member_maybe_running(manifest.cli_pid, manifest.cli_start_ticks)
        {
            report.live += 1;
            continue;
        }
        if remove_tree_fd(&dir_fd).is_err() {
            report.ambiguous += 1;
            continue;
        }
        let current = match statat(&base.fd, name.as_str(), AtFlags::SYMLINK_NOFOLLOW) {
            Ok(stat) => stat,
            Err(_) => {
                report.ambiguous += 1;
                continue;
            }
        };
        if FileType::from_raw_mode(current.st_mode) != FileType::Directory
            || current.st_uid != current_uid()
            || current.st_dev != before.st_dev
            || current.st_ino != before.st_ino
            || unlinkat(&base.fd, name.as_str(), AtFlags::REMOVEDIR).is_err()
        {
            report.ambiguous += 1;
            continue;
        }
        report.removed += 1;
        drop(lock);
    }
    Ok(report)
}

fn valid_projection_name(name: &str) -> Option<String> {
    let id = name.strip_prefix("gen-")?;
    if id.len() == 32
        && id
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    {
        Some(id.to_owned())
    } else {
        None
    }
}

fn read_manifest(
    dir_fd: &std::os::fd::OwnedFd,
) -> Result<Option<ProjectionManifest>, &'static str> {
    let fd = match openat(
        dir_fd,
        MANIFEST_FILE,
        OFlags::RDONLY
            .union(OFlags::NOFOLLOW)
            .union(OFlags::NONBLOCK)
            .union(OFlags::CLOEXEC),
        Mode::empty(),
    ) {
        Ok(fd) => fd,
        Err(Errno::NOENT) => return Ok(None),
        Err(_) => return Err(PROJECTION_FAILED),
    };
    let mut file = File::from(fd);
    let before = fstat(&file).map_err(|_| PROJECTION_FAILED)?;
    if !is_private_regular(&before)
        || before.st_size <= 0
        || before.st_size as u64 > MAX_MANIFEST_BYTES
    {
        return Err(PROJECTION_FAILED);
    }
    let mut bytes = Vec::new();
    std::io::Read::by_ref(&mut file)
        .take(MAX_MANIFEST_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| PROJECTION_FAILED)?;
    let after = fstat(&file).map_err(|_| PROJECTION_FAILED)?;
    if before.st_dev != after.st_dev
        || before.st_ino != after.st_ino
        || before.st_size != after.st_size
        || bytes.len() as u64 > MAX_MANIFEST_BYTES
    {
        return Err(PROJECTION_FAILED);
    }
    let manifest: ProjectionManifest =
        serde_json::from_slice(&bytes).map_err(|_| PROJECTION_FAILED)?;
    Ok(Some(manifest))
}

fn is_private_regular(stat: &Stat) -> bool {
    FileType::from_raw_mode(stat.st_mode) == FileType::RegularFile
        && stat.st_uid == current_uid()
        && stat.st_nlink == 1
        && stat.st_mode & 0o077 == 0
        && stat.st_mode & 0o111 == 0
        && stat.st_mode & 0o400 != 0
}

fn valid_identity(pid: u32, ticks: u64) -> bool {
    pid != 0 && ticks != 0
}

fn member_maybe_running(pid: u32, ticks: u64) -> bool {
    if pid == 0 {
        return false;
    }
    let text = match fs::read_to_string(format!("/proc/{pid}/stat")) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return false,
        Err(_) => return true,
    };
    if text.trim().is_empty() {
        return true;
    }
    let Some((_, rest)) = text.rsplit_once(')') else {
        return true;
    };
    let fields: Vec<&str> = rest.split_whitespace().collect();
    if matches!(fields.first(), Some(&"Z") | Some(&"X")) {
        return false;
    }
    let Some(start) = fields.get(19).and_then(|value| value.parse::<u64>().ok()) else {
        return true;
    };
    start == ticks
}

fn current_uid() -> u32 {
    rustix::process::geteuid().as_raw()
}

fn safe_absolute(path: &Path) -> bool {
    path.is_absolute()
        && !path
            .components()
            .any(|part| matches!(part, Component::ParentDir | Component::CurDir))
}

fn canonical_uuid(value: &str) -> bool {
    match Uuid::parse_str(value) {
        Ok(uuid) => !uuid.is_nil() && uuid.hyphenated().to_string() == value,
        Err(_) => false,
    }
}

fn safe_text(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 512
        && !value
            .chars()
            .any(|ch| ch.is_control() || ch == '/' || ch == '\\')
}

fn valid_go_model(model: &str) -> bool {
    let Some(id) = model.strip_prefix("opencode-go/") else {
        return false;
    };
    !id.is_empty()
        && !id.contains('/')
        && !id
            .chars()
            .any(|ch| ch.is_whitespace() || ch.is_control() || ch == '*')
}
