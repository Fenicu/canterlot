//! Нативный профиль OpenCode Go: подготовленный корень входа, чистое
//! окружение и наблюдение входа без управляемого ключа и без проекции.

use std::{
    ffi::OsString,
    fs::{self, DirBuilder, OpenOptions},
    io::{self, Write as _},
    os::unix::fs::{
        DirBuilderExt as _, MetadataExt as _, OpenOptionsExt as _, PermissionsExt as _,
    },
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
};

use canterlot_proto::worker::v1::GoNativeExecutionBinding;
use rustix::fs::OFlags;

use crate::{
    adapter::opencode::{
        auth_cli::STAMP,
        process::{self, DataLayout, LayoutError},
    },
    adapter::{InstructionMode, InstructionSpec},
    config::{OpenCodeConfig, WorkerConfig},
    go_execution::{
        LocalNativeBindingError, LocalNativeExecutionProfile,
        acquire_local_native_execution_profile,
    },
    machine::go_native::{LoginEvidence, stable_login_evidence},
};

pub(super) const LOGIN_MISSING: &str = "native_go_login_missing";
pub(super) const LOGIN_CHANGED: &str = "native_go_login_changed";
pub(super) const CONNECTIONS_UNAVAILABLE: &str = "native_go_connections_unavailable";
pub(super) const CONNECTIONS_CHANGED: &str = "native_go_connections_changed";
pub(super) const RESUME_OWNER_MISMATCH: &str = "native_go_resume_owner_mismatch";
pub(super) const SESSION_OWNERSHIP_FAILED: &str = "native_go_session_ownership_failed";
pub(super) const LAYOUT_FAILED: &str = "native_go_layout_failed";
pub(super) const UNAVAILABLE: &str = "native_go_unavailable";

const SESSION_STORE_DIR: &str = "go-native-opencode-sessions";
static TMP_GENERATION: AtomicU64 = AtomicU64::new(0);

/// Снимок положительного входа и подключений, снятый при запуске.
#[derive(Clone)]
pub(super) struct NativeLoginBaseline {
    stamp: Option<Vec<u8>>,
    evidence: LoginEvidence,
    connection_witness: Option<String>,
}

impl NativeLoginBaseline {
    pub(super) fn stamp(&self) -> Option<Vec<u8>> {
        self.stamp.clone()
    }

    pub(super) fn evidence(&self) -> LoginEvidence {
        self.evidence.clone()
    }

    pub(super) fn connection_witness(&self) -> Option<&str> {
        self.connection_witness.as_deref()
    }
}

pub(super) struct NativeGoProfile {
    config: Arc<WorkerConfig>,
    binding: GoNativeExecutionBinding,
    inherited_env: Option<Vec<(OsString, OsString)>>,
    root: Option<PathBuf>,
    baseline: Option<NativeLoginBaseline>,
    invalidated: Option<&'static str>,
}

impl NativeGoProfile {
    pub(super) fn new(
        config: Arc<WorkerConfig>,
        binding: GoNativeExecutionBinding,
        inherited_env: Option<Vec<(OsString, OsString)>>,
    ) -> Self {
        Self {
            config,
            binding,
            inherited_env,
            root: None,
            baseline: None,
            invalidated: None,
        }
    }

    pub(super) fn config(&self) -> Arc<WorkerConfig> {
        self.config.clone()
    }

    pub(super) fn binding(&self) -> &GoNativeExecutionBinding {
        &self.binding
    }

    pub(super) fn binding_clone(&self) -> GoNativeExecutionBinding {
        self.binding.clone()
    }

    pub(super) fn model(&self) -> &str {
        &self.binding.model
    }

    pub(super) fn root(&self) -> Option<&Path> {
        self.root.as_deref()
    }

    pub(super) fn root_path(&self) -> Result<&Path, &'static str> {
        self.root.as_deref().ok_or(LAYOUT_FAILED)
    }

    pub(super) fn baseline(&self) -> Option<&NativeLoginBaseline> {
        self.baseline.as_ref()
    }

    pub(super) fn invalidation(&self) -> Option<&'static str> {
        self.invalidated
    }

    pub(super) fn set_start_context(
        &mut self,
        root: PathBuf,
        stamp: Option<Vec<u8>>,
        evidence: LoginEvidence,
    ) {
        self.root = Some(root);
        self.baseline = Some(NativeLoginBaseline {
            stamp,
            evidence,
            connection_witness: None,
        });
        self.invalidated = None;
    }

    pub(super) fn set_connection_witness(&mut self, witness: String) -> Result<(), &'static str> {
        let baseline = self.baseline.as_mut().ok_or(LOGIN_MISSING)?;
        match &baseline.connection_witness {
            Some(current) if current != &witness => Err(CONNECTIONS_CHANGED),
            Some(_) => Ok(()),
            None => {
                baseline.connection_witness = Some(witness);
                Ok(())
            }
        }
    }

    pub(super) fn invalidate(&mut self, reason: &'static str) {
        self.invalidated = Some(reason);
    }

    /// Родительское окружение: настоящее для продукта и синтетическое из шва
    /// тестов. Оно фильтруется до вычисления путей и запуска процесса.
    pub(super) fn parent_env(&self) -> Vec<(OsString, OsString)> {
        match &self.inherited_env {
            Some(env) => env.clone(),
            None => std::env::vars_os().collect(),
        }
    }
}

fn binding_error(error: LocalNativeBindingError) -> &'static str {
    match error {
        LocalNativeBindingError::InvalidBinding => "local_native_binding_invalid",
        LocalNativeBindingError::MachineMismatch => "local_native_machine_mismatch",
        LocalNativeBindingError::RestoreMismatch => "local_native_restore_mismatch",
        LocalNativeBindingError::ConfigMismatch => "local_native_config_mismatch",
        LocalNativeBindingError::IdentityUnavailable => "local_native_identity_unavailable",
        LocalNativeBindingError::IdentityMismatch => "local_native_identity_mismatch",
        LocalNativeBindingError::RootInvalid => "local_native_root_invalid",
        LocalNativeBindingError::SourceUnavailable => "local_native_source_unavailable",
        LocalNativeBindingError::SourceChanged => "local_native_source_changed",
        LocalNativeBindingError::SourceRejected => "local_native_source_rejected",
        LocalNativeBindingError::Busy => "local_native_busy",
        LocalNativeBindingError::LockUnavailable => "local_native_lock_unavailable",
    }
}

/// Взять и сверить точное локальное закрепление вне исполнителя.
pub(super) async fn acquire_binding(
    config: Arc<WorkerConfig>,
    binding: GoNativeExecutionBinding,
) -> Result<LocalNativeExecutionProfile, &'static str> {
    tokio::task::spawn_blocking(move || {
        acquire_local_native_execution_profile(&config, &binding).map_err(binding_error)
    })
    .await
    .map_err(|_| "local_native_lock_unavailable")?
}

fn require_auth_file(root: &Path) -> Result<(), &'static str> {
    let auth = root.join(".local/share/opencode/auth.json");
    match fs::symlink_metadata(&auth) {
        Ok(meta) if !meta.file_type().is_symlink() && meta.is_file() && meta.len() > 0 => Ok(()),
        _ => Err(LOGIN_MISSING),
    }
}

fn snapshot_login_sync(root: &Path) -> Result<(Option<Vec<u8>>, LoginEvidence), &'static str> {
    require_auth_file(root)?;
    let stamp = fs::read(root.join(STAMP)).ok();
    let evidence = stable_login_evidence("opencode", root);
    Ok((stamp, evidence))
}

/// Снять начальный снимок входа из подготовленного корня, не читая сам файл входа.
pub(super) async fn snapshot_login(
    root: PathBuf,
) -> Result<(Option<Vec<u8>>, LoginEvidence), &'static str> {
    tokio::task::spawn_blocking(move || snapshot_login_sync(&root))
        .await
        .map_err(|_| LOGIN_MISSING)?
}

fn verify_login_sync(
    root: &Path,
    stamp: Option<&[u8]>,
    evidence: &LoginEvidence,
) -> Result<(), &'static str> {
    require_auth_file(root)?;
    let current = fs::read(root.join(STAMP)).ok();
    if current.as_deref() != stamp {
        return Err(LOGIN_CHANGED);
    }
    if stable_login_evidence("opencode", root) != *evidence {
        return Err(LOGIN_CHANGED);
    }
    Ok(())
}

/// Повторно сверить вход и его наблюдаемые метаданные с исходным снимком.
pub(super) async fn verify_login(
    root: PathBuf,
    stamp: Option<Vec<u8>>,
    evidence: LoginEvidence,
) -> Result<(), &'static str> {
    tokio::task::spawn_blocking(move || verify_login_sync(&root, stamp.as_deref(), &evidence))
        .await
        .map_err(|_| LOGIN_CHANGED)?
}

fn fresh_tmp_dir(exec_dir: &Path) -> Result<PathBuf, &'static str> {
    let exec = fs::symlink_metadata(exec_dir).map_err(|_| LAYOUT_FAILED)?;
    if exec.file_type().is_symlink() || !exec.is_dir() {
        return Err(LAYOUT_FAILED);
    }
    for _ in 0..1024 {
        let generation = TMP_GENERATION.fetch_add(1, Ordering::Relaxed);
        let path = exec_dir.join(format!(
            "opencode-native-tmp-{}-{generation}",
            std::process::id()
        ));
        match DirBuilder::new().mode(0o700).create(&path) {
            Ok(()) => {
                let meta = fs::symlink_metadata(&path).map_err(|_| LAYOUT_FAILED)?;
                if meta.file_type().is_symlink()
                    || !meta.is_dir()
                    || meta.uid() != rustix::process::geteuid().as_raw()
                    || meta.permissions().mode() & 0o077 != 0
                {
                    return Err(LAYOUT_FAILED);
                }
                return Ok(path);
            }
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(_) => return Err(LAYOUT_FAILED),
        }
    }
    Err(LAYOUT_FAILED)
}

fn native_env(
    parent: &[(OsString, OsString)],
    root: &Path,
    tmp: &Path,
) -> Vec<(OsString, OsString)> {
    let mut env = Vec::new();
    for (name, value) in parent {
        if value.is_empty() {
            continue;
        }
        let key = name.to_string_lossy();
        if matches!(
            key.as_ref(),
            "PATH" | "USER" | "LOGNAME" | "LANG" | "LANGUAGE" | "TERM" | "TZ" | "CARGO_BUILD_JOBS"
        ) || key.starts_with("LC_")
        {
            env.push((name.clone(), value.clone()));
        }
    }
    env.extend([
        ("HOME".into(), root.as_os_str().to_owned()),
        (
            "XDG_CONFIG_HOME".into(),
            root.join(".config").into_os_string(),
        ),
        (
            "XDG_DATA_HOME".into(),
            root.join(".local/share").into_os_string(),
        ),
        (
            "XDG_STATE_HOME".into(),
            root.join(".local/state").into_os_string(),
        ),
        (
            "XDG_CACHE_HOME".into(),
            root.join(".cache").into_os_string(),
        ),
        ("TMPDIR".into(), tmp.as_os_str().to_owned()),
        ("OPENCODE_DISABLE_AUTOUPDATE".into(), "1".into()),
        ("OPENCODE_DISABLE_PROJECT_CONFIG".into(), "1".into()),
    ]);
    env
}

fn prepare_env_sync(
    cfg: &OpenCodeConfig,
    root: &Path,
    parent: &[(OsString, OsString)],
    exec_dir: &Path,
) -> Result<Vec<(OsString, OsString)>, &'static str> {
    let layout = DataLayout::for_profile(root.to_path_buf());
    process::check_root(&layout, cfg, parent).map_err(|error| match error {
        LayoutError::Refused => "data_root_refused",
        LayoutError::Io(_) => "data_root_failed",
    })?;
    let tmp = fresh_tmp_dir(exec_dir)?;
    Ok(native_env(parent, root, &tmp))
}

/// Подготовить чистое окружение профиля с отдельным временным каталогом.
pub(super) async fn prepare_env(
    cfg: OpenCodeConfig,
    root: PathBuf,
    parent: Vec<(OsString, OsString)>,
    exec_dir: PathBuf,
) -> Result<Vec<(OsString, OsString)>, &'static str> {
    tokio::task::spawn_blocking(move || prepare_env_sync(&cfg, &root, &parent, &exec_dir))
        .await
        .map_err(|_| LAYOUT_FAILED)?
}

fn prepare_instruction_file_sync(
    exec_dir: &Path,
    instructions: &InstructionSpec,
) -> Result<Option<PathBuf>, &'static str> {
    let dir = exec_dir.join("opencode-native-instructions");
    let uid = rustix::process::geteuid().as_raw();
    match fs::symlink_metadata(&dir) {
        Ok(meta)
            if !meta.file_type().is_symlink()
                && meta.is_dir()
                && meta.uid() == uid
                && meta.permissions().mode() & 0o077 == 0 => {}
        Ok(_) => return Err("instructions_failed"),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            DirBuilder::new()
                .mode(0o700)
                .create(&dir)
                .map_err(|_| "instructions_failed")?;
            let meta = fs::symlink_metadata(&dir).map_err(|_| "instructions_failed")?;
            if meta.file_type().is_symlink()
                || !meta.is_dir()
                || meta.uid() != uid
                || meta.permissions().mode() & 0o077 != 0
            {
                return Err("instructions_failed");
            }
        }
        Err(_) => return Err("instructions_failed"),
    }
    let path = dir.join("AGENTS.md");
    if instructions.mode != InstructionMode::Preset {
        match fs::remove_file(&path) {
            Err(error) if error.kind() != io::ErrorKind::NotFound => {
                return Err("instructions_failed");
            }
            _ => {}
        }
        return Ok(None);
    }
    let temporary = dir.join(".AGENTS.md.tmp");
    let _ = fs::remove_file(&temporary);
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&temporary)
        .map_err(|_| "instructions_failed")?;
    if file.write_all(instructions.text.as_bytes()).is_err() {
        let _ = fs::remove_file(&temporary);
        return Err("instructions_failed");
    }
    if fs::rename(&temporary, &path).is_err() {
        let _ = fs::remove_file(&temporary);
        return Err("instructions_failed");
    }
    Ok(Some(path))
}

/// Подготовить приватный файл инструкций пресета для нативного профиля.
pub(super) async fn prepare_instruction_file(
    exec_dir: PathBuf,
    instructions: InstructionSpec,
) -> Result<Option<PathBuf>, &'static str> {
    tokio::task::spawn_blocking(move || prepare_instruction_file_sync(&exec_dir, &instructions))
        .await
        .map_err(|_| "instructions_failed")?
}

fn canonical_uuid(value: &str) -> bool {
    uuid::Uuid::parse_str(value).is_ok_and(|id| !id.is_nil() && id.to_string() == value)
}

fn session_marker_path(
    config: &WorkerConfig,
    binding: &GoNativeExecutionBinding,
    session: &str,
) -> Result<PathBuf, &'static str> {
    if !super::valid_session_id(session)
        || !canonical_uuid(&binding.native_profile_id)
        || !canonical_uuid(&binding.native_revision)
    {
        return Err(SESSION_OWNERSHIP_FAILED);
    }
    Ok(config
        .data_dir
        .join(SESSION_STORE_DIR)
        .join(&binding.native_profile_id)
        .join(format!("{session}.{}", binding.native_revision)))
}

fn private_child_dir(parent: &Path, name: &str) -> Result<PathBuf, &'static str> {
    let path = parent.join(name);
    match fs::symlink_metadata(&path) {
        Ok(meta) => {
            if meta.file_type().is_symlink()
                || !meta.is_dir()
                || meta.uid() != rustix::process::geteuid().as_raw()
                || meta.permissions().mode() & 0o077 != 0
            {
                return Err(SESSION_OWNERSHIP_FAILED);
            }
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            match DirBuilder::new().mode(0o700).create(&path) {
                Ok(()) => {}
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
                Err(_) => return Err(SESSION_OWNERSHIP_FAILED),
            }
            let meta = fs::symlink_metadata(&path).map_err(|_| SESSION_OWNERSHIP_FAILED)?;
            if meta.file_type().is_symlink()
                || !meta.is_dir()
                || meta.uid() != rustix::process::geteuid().as_raw()
                || meta.permissions().mode() & 0o077 != 0
            {
                return Err(SESSION_OWNERSHIP_FAILED);
            }
        }
        Err(_) => return Err(SESSION_OWNERSHIP_FAILED),
    }
    Ok(path)
}

fn owns_session_sync(
    config: &WorkerConfig,
    binding: &GoNativeExecutionBinding,
    session: &str,
) -> Result<bool, &'static str> {
    let path = session_marker_path(config, binding, session)?;
    let store = config.data_dir.join(SESSION_STORE_DIR);
    let profile_dir = store.join(&binding.native_profile_id);
    for dir in [&store, &profile_dir] {
        match fs::symlink_metadata(dir) {
            Ok(meta)
                if !meta.file_type().is_symlink()
                    && meta.is_dir()
                    && meta.uid() == rustix::process::geteuid().as_raw()
                    && meta.permissions().mode() & 0o077 == 0 => {}
            Ok(_) => return Err(SESSION_OWNERSHIP_FAILED),
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
            Err(_) => return Err(SESSION_OWNERSHIP_FAILED),
        }
    }
    match fs::symlink_metadata(&path) {
        Ok(meta)
            if !meta.file_type().is_symlink()
                && meta.is_file()
                && meta.uid() == rustix::process::geteuid().as_raw()
                && meta.nlink() == 1 =>
        {
            Ok(true)
        }
        Ok(_) => Err(SESSION_OWNERSHIP_FAILED),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(_) => Err(SESSION_OWNERSHIP_FAILED),
    }
}

fn record_session_sync(
    config: &WorkerConfig,
    binding: &GoNativeExecutionBinding,
    session: &str,
) -> Result<(), &'static str> {
    let path = session_marker_path(config, binding, session)?;
    let store = private_child_dir(&config.data_dir, SESSION_STORE_DIR)?;
    let profile_dir = private_child_dir(&store, &binding.native_profile_id)?;
    let marker = profile_dir.join(path.file_name().ok_or(SESSION_OWNERSHIP_FAILED)?);
    match OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(OFlags::NOFOLLOW.bits() as i32)
        .open(&marker)
    {
        Ok(mut file) => {
            if file.write_all(b"1\n").is_err() {
                let _ = fs::remove_file(&marker);
                return Err(SESSION_OWNERSHIP_FAILED);
            }
            Ok(())
        }
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
            let meta = fs::symlink_metadata(&marker).map_err(|_| SESSION_OWNERSHIP_FAILED)?;
            if meta.file_type().is_symlink()
                || !meta.is_file()
                || meta.uid() != rustix::process::geteuid().as_raw()
                || meta.nlink() != 1
            {
                return Err(SESSION_OWNERSHIP_FAILED);
            }
            Ok(())
        }
        Err(_) => Err(SESSION_OWNERSHIP_FAILED),
    }
}

/// Есть ли точная запись владения сессией у этого профиля и ревизии.
pub(super) async fn owns_session(
    config: Arc<WorkerConfig>,
    binding: GoNativeExecutionBinding,
    session: String,
) -> Result<bool, &'static str> {
    tokio::task::spawn_blocking(move || owns_session_sync(&config, &binding, &session))
        .await
        .map_err(|_| SESSION_OWNERSHIP_FAILED)?
}

/// Записать владение свежей нативной сессией за точной привязкой профиля.
pub(super) async fn record_session(
    config: Arc<WorkerConfig>,
    binding: GoNativeExecutionBinding,
    session: String,
) -> Result<(), &'static str> {
    tokio::task::spawn_blocking(move || record_session_sync(&config, &binding, &session))
        .await
        .map_err(|_| SESSION_OWNERSHIP_FAILED)?
}
