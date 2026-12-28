//! Нативное исполнение подготовленного профиля Pi без управляемой проекции.
//!
//! Режим хранит точную привязку и конфигурацию на всё время жизни дочернего
//! процесса, но не удерживает замок профиля на простое: локальная сверка
//! берётся заново перед каждым действием. Подготовленный вход используется
//! только по своим метаданным; содержимое файлов входа не читается и не
//! копируется, ключ источника опроса не открывается.

use std::{
    ffi::OsString,
    fs,
    io::{self, Write as _},
    os::unix::fs::{
        DirBuilderExt as _, MetadataExt as _, OpenOptionsExt as _, PermissionsExt as _, symlink,
    },
    path::{Component, Path, PathBuf},
    sync::Arc,
};

use canterlot_proto::worker::v1::{GoLaunchModel, GoNativeExecutionBinding};
use rustix::{
    fs::{FileType, Mode, OFlags, fstat, openat},
    io::Errno,
};
use uuid::Uuid;

use super::{
    assets::{PiAssets, write_assets},
    context::{self, Prepared},
    go_catalog,
    mcp::{self, McpPlan, McpReport},
    process::ExecLayout,
};
use crate::{
    adapter::StartSpec,
    config::WorkerConfig,
    go_execution::{LocalNativeBindingError, acquire_local_native_execution_profile},
    machine::{
        go_native::{
            Layout, LoginEvidence, NativeProfileLease, acquire_profile_lease, validate_nested_paths,
        },
        nofollow,
    },
};

/// Точные локальные закрепления, снятые на коротком участке запуска.
pub(crate) struct NativePin {
    pub(crate) layout: Layout,
    pub(crate) root: PathBuf,
    pub(crate) baseline: LoginEvidence,
}

/// Состояние нативного режима: неизменяемые закрепления и последний
/// подтверждённый каталог моделей. Замки здесь не хранятся.
pub(crate) struct NativeGoMode {
    config: Arc<WorkerConfig>,
    binding: GoNativeExecutionBinding,
    inherited_env: Option<Vec<(OsString, OsString)>>,
    root: Option<PathBuf>,
    login_baseline: Option<LoginEvidence>,
    models: Vec<GoLaunchModel>,
    scratch: Option<PathBuf>,
}

impl NativeGoMode {
    pub(crate) fn new(config: Arc<WorkerConfig>, binding: GoNativeExecutionBinding) -> Self {
        Self {
            config,
            binding,
            inherited_env: None,
            root: None,
            login_baseline: None,
            models: Vec::new(),
            scratch: None,
        }
    }

    pub(crate) fn set_scratch(&mut self, path: PathBuf) {
        self.scratch = Some(path);
    }

    pub(crate) fn take_scratch(&mut self) -> Option<PathBuf> {
        self.scratch.take()
    }

    #[cfg(feature = "test-seams")]
    pub(crate) fn set_inherited_env(&mut self, env: Vec<(OsString, OsString)>) {
        self.inherited_env = Some(env);
    }

    pub(crate) fn parent_env(&self) -> Vec<(OsString, OsString)> {
        self.inherited_env
            .clone()
            .unwrap_or_else(|| std::env::vars_os().collect())
    }

    pub(crate) fn config(&self) -> Arc<WorkerConfig> {
        self.config.clone()
    }

    pub(crate) fn binding(&self) -> GoNativeExecutionBinding {
        self.binding.clone()
    }

    pub(crate) fn root(&self) -> Option<PathBuf> {
        self.root.clone()
    }

    pub(crate) fn login_baseline(&self) -> Option<LoginEvidence> {
        self.login_baseline.clone()
    }

    pub(crate) fn commit_session(
        &mut self,
        root: PathBuf,
        baseline: LoginEvidence,
        models: Vec<GoLaunchModel>,
    ) {
        self.root = Some(root);
        self.login_baseline = Some(baseline);
        self.models = models;
    }

    pub(crate) fn allows_model(&self, model: &str) -> bool {
        self.models.iter().any(|entry| entry.model == model)
    }

    pub(crate) fn allows_effort(&self, model: &str, effort: &str) -> bool {
        effort.is_empty()
            || self
                .models
                .iter()
                .find(|entry| entry.model == model)
                .is_some_and(|entry| entry.efforts.iter().any(|known| known == effort))
    }

    pub(crate) fn gate(&self) -> Option<NativeGate> {
        Some(NativeGate::new(
            self.config(),
            self.binding(),
            self.root()?,
            self.login_baseline()?,
        ))
    }
}

/// Собственные значения для короткой сверки без заимствования адаптера
/// через `.await`: будущее остаётся `Send` на многопоточном исполнителе.
pub(crate) struct NativeGate {
    config: Arc<WorkerConfig>,
    binding: GoNativeExecutionBinding,
    root: PathBuf,
    baseline: LoginEvidence,
}

impl NativeGate {
    pub(crate) fn new(
        config: Arc<WorkerConfig>,
        binding: GoNativeExecutionBinding,
        root: PathBuf,
        baseline: LoginEvidence,
    ) -> Self {
        Self {
            config,
            binding,
            root,
            baseline,
        }
    }

    pub(crate) async fn revalidate(&self) -> Result<(), &'static str> {
        revalidate_pin_off_executor(
            self.config.clone(),
            self.binding.clone(),
            self.root.clone(),
            self.baseline.clone(),
        )
        .await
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

/// Короткая сверка закреплений и снимок метаданных входа до любых действий.
pub(crate) fn validate_native_pin(
    config: &WorkerConfig,
    binding: &GoNativeExecutionBinding,
) -> Result<NativePin, &'static str> {
    if binding.harness != "pi" {
        return Err("go_native_pi_harness_mismatch");
    }
    let profile = acquire_local_native_execution_profile(config, binding).map_err(binding_error)?;
    profile.revalidate(config).map_err(binding_error)?;
    let root = profile.profile().root.clone();
    let layout = profile.profile().layout.clone();
    let baseline = layout.evidence("pi", &root, None).0;
    Ok(NativePin {
        layout,
        root,
        baseline,
    })
}

/// Повторная сверка с текущим локальным состоянием и наблюдённым входом.
pub(crate) fn revalidate_native_pin(
    config: &WorkerConfig,
    binding: &GoNativeExecutionBinding,
    root: &Path,
    baseline: &LoginEvidence,
) -> Result<(), &'static str> {
    if binding.harness != "pi" {
        return Err("go_native_pi_harness_mismatch");
    }
    let profile = acquire_local_native_execution_profile(config, binding).map_err(binding_error)?;
    profile.revalidate(config).map_err(binding_error)?;
    if profile.profile().root != root {
        return Err("go_native_pi_identity_mismatch");
    }
    if !login_ready(root) {
        return Err("go_native_pi_login_missing");
    }
    if profile.profile().layout.evidence("pi", root, None).0 != *baseline {
        return Err("go_native_pi_login_changed");
    }
    Ok(())
}

// Во время чужой пробы меняется число ссылок на корень из-за временного
// подкаталога. До получения замка сравниваем сами файлы входа и настроек,
// а полный снимок фиксируем только на свободном профиле.
#[derive(PartialEq, Eq)]
struct PendingLogin(Vec<Option<LoginFile>>);

#[derive(PartialEq, Eq)]
struct LoginFile {
    device: u64,
    inode: u64,
    len: u64,
    modified: (i64, i64),
    mode: u32,
}

fn pending_login(root: &Path) -> Result<PendingLogin, &'static str> {
    if !validate_nested_paths("pi", root) || !login_ready(root) {
        return Err("go_native_pi_login_missing");
    }
    let agent = root.join(".pi/agent");
    let mut files = Vec::new();
    for name in ["auth.json", "models.json", "settings.json", "trust.json"] {
        match fs::symlink_metadata(agent.join(name)) {
            Ok(m) if m.is_file() && m.nlink() == 1 => {
                files.push(Some(LoginFile {
                    device: m.dev(),
                    inode: m.ino(),
                    len: m.len(),
                    modified: (m.mtime(), m.mtime_nsec()),
                    mode: m.mode(),
                }));
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound && name != "auth.json" => {
                files.push(None)
            }
            _ => return Err("go_native_pi_login_invalid"),
        }
    }
    Ok(PendingLogin(files))
}

// Замок на каталоге разделяет запуски разных процессов до конца настройки
// дочернего Pi. Иначе следующая проба отберёт замок у завершающей сверки.
// Замок каталога моделей по-прежнему исключительный и только на время пробы.
fn try_start(
    config: &WorkerConfig,
    binding: &GoNativeExecutionBinding,
    expected: &PendingLogin,
) -> Result<(NativePin, fs::File, NativeProfileLease), &'static str> {
    let pin = validate_native_pin(config, binding)?;
    let dir = nofollow::open_dir(&pin.root).map_err(|_| "go_native_pi_root_invalid")?;
    let guard = fs::File::from(
        openat(
            &dir,
            ".",
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .map_err(|_| "go_native_pi_root_invalid")?,
    );
    match guard.try_lock() {
        Ok(()) => {}
        Err(fs::TryLockError::WouldBlock) => return Err("local_native_busy"),
        Err(_) => return Err("local_native_lock_unavailable"),
    }
    let lease = acquire_profile_lease(&config.data_dir, &binding.native_profile_id)
        .ok_or("local_native_busy")?;
    if pending_login(&pin.root)? != *expected
        || pin.layout.evidence("pi", &pin.root, None).0 != pin.baseline
    {
        return Err("go_native_pi_login_changed");
    }
    crate::go_profiles::GoProfiles::new(&config.data_dir)
        .verify_pinned_source_metadata_nonblocking(
            &binding.usage_source,
            &binding.source_profile_id,
            &binding.source_binding_revision,
        )
        .map_err(|_| "local_native_source_rejected")?;
    Ok((pin, guard, lease))
}

pub(crate) async fn acquire_start(
    config: Arc<WorkerConfig>,
    binding: GoNativeExecutionBinding,
) -> Result<(NativePin, fs::File, NativeProfileLease), &'static str> {
    let root = config
        .go_profiles
        .get(&binding.profile_name)
        .and_then(|profile| profile.root_path())
        .ok_or("local_native_config_mismatch")?
        .to_owned();
    let expected = tokio::task::spawn_blocking(move || pending_login(&root).map(Arc::new))
        .await
        .map_err(|_| "go_native_pi_blocking_failed")??;
    // Достаточно для одной полной пробы с остановкой и настройки процесса.
    tokio::time::timeout(std::time::Duration::from_secs(45), async {
        loop {
            let config = config.clone();
            let binding = binding.clone();
            let expected = expected.clone();
            let result =
                tokio::task::spawn_blocking(move || try_start(&config, &binding, &expected))
                    .await
                    .map_err(|_| "go_native_pi_blocking_failed")?;
            match result {
                Err("local_native_busy") => {
                    tokio::time::sleep(std::time::Duration::from_millis(50)).await
                }
                other => return other,
            }
        }
    })
    .await
    .map_err(|_| "go_native_pi_catalog_busy")?
}

async fn revalidate_pin_off_executor(
    config: Arc<WorkerConfig>,
    binding: GoNativeExecutionBinding,
    root: PathBuf,
    baseline: LoginEvidence,
) -> Result<(), &'static str> {
    tokio::task::spawn_blocking(move || revalidate_native_pin(&config, &binding, &root, &baseline))
        .await
        .map_err(|_| "go_native_pi_blocking_failed")?
}

/// Рабочий каталог одной пробы; удаляется только целиком и только свой.
pub(crate) struct ProbeWork {
    pub(crate) path: PathBuf,
}

impl Drop for ProbeWork {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

pub(crate) fn create_probe_work(
    data_dir: &Path,
    profile_id: &str,
) -> Result<PathBuf, &'static str> {
    if !canonical_uuid(profile_id) {
        return Err("go_native_pi_probe_invalid");
    }
    let base = data_dir.join("pi-native-probe");
    ensure_dir_under(data_dir, &base)?;
    let profile = base.join(profile_id);
    ensure_dir_under(data_dir, &profile)?;
    let work = profile.join(Uuid::now_v7().simple().to_string());
    create_private_dir(&work)?;
    Ok(work)
}

pub(crate) fn native_exec_env(
    parent: &[(OsString, OsString)],
    root: &Path,
    agent_dir: &Path,
    tmp: &Path,
) -> Vec<(OsString, OsString)> {
    go_catalog::native_pi_env(parent, root, agent_dir, tmp)
}

pub(crate) fn native_session_base(data_dir: &Path, profile_id: &str) -> PathBuf {
    data_dir
        .join("pi-native-sessions")
        .join(format!("native-{profile_id}"))
}

pub(crate) fn native_execution_session_root(
    data_dir: &Path,
    profile_id: &str,
    execution_id: Uuid,
) -> Result<PathBuf, &'static str> {
    if !canonical_uuid(profile_id) || execution_id.is_nil() {
        return Err("go_native_pi_session_invalid");
    }
    let base = native_session_base(data_dir, profile_id);
    ensure_dir_under(data_dir, &base)?;
    let root = base.join(execution_id.to_string());
    ensure_dir_under(data_dir, &root)?;
    Ok(root)
}

/// Продолжение разрешено только файлу под базой своего нативного профиля.
pub(crate) fn native_resume_allowed(session: &Path, data_dir: &Path, profile_id: &str) -> bool {
    validate_resume_path(session, data_dir, profile_id).is_ok_and(|allowed| allowed)
}

fn validate_resume_path(
    session: &Path,
    data_dir: &Path,
    profile_id: &str,
) -> Result<bool, &'static str> {
    if !canonical_uuid(profile_id) {
        return Err("go_native_pi_session_mismatch");
    }
    let base = native_session_base(data_dir, profile_id);
    if !safe_absolute(session) || !safe_absolute(&base) || !session.starts_with(&base) {
        return Err("go_native_pi_session_mismatch");
    }
    let relative = session
        .strip_prefix(&base)
        .map_err(|_| "go_native_pi_session_mismatch")?;
    let mut parts = relative.components();
    if parts.next().is_none()
        || parts
            .clone()
            .any(|part| !matches!(part, Component::Normal(_)))
    {
        return Err("go_native_pi_session_mismatch");
    }
    let _base_fd = nofollow::open_dir(&base).map_err(|_| "go_native_pi_session_mismatch")?;
    let parent = session.parent().ok_or("go_native_pi_session_mismatch")?;
    let parent_path_fd = nofollow::open_dir(parent).map_err(|_| "go_native_pi_session_mismatch")?;
    let parent_fd = openat(
        &parent_path_fd,
        ".",
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .map_err(|_| "go_native_pi_session_mismatch")?;
    let name = session
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or("go_native_pi_session_mismatch")?;
    if name.is_empty() || name == "." || name == ".." || name.contains('/') {
        return Err("go_native_pi_session_mismatch");
    }
    let file = match nofollow::open_file(&parent_fd, name) {
        Ok(file) => file,
        Err(Errno::NOENT) => return Ok(false),
        Err(_) => return Err("go_native_pi_session_mismatch"),
    };
    let stat = fstat(&file).map_err(|_| "go_native_pi_session_mismatch")?;
    if FileType::from_raw_mode(stat.st_mode) != FileType::RegularFile
        || stat.st_uid != current_uid()
        || stat.st_nlink != 1
    {
        return Err("go_native_pi_session_mismatch");
    }
    Ok(true)
}

/// Готовый к запуску изолированный каталог исполнения нативного профиля.
pub(crate) struct PreparedExecution {
    pub(crate) layout: ExecLayout,
    pub(crate) assets: PiAssets,
    pub(crate) prepared: Prepared,
    pub(crate) mcp: McpReport,
    pub(crate) session_root: PathBuf,
}

pub(crate) fn prepare_execution(
    data_dir: &Path,
    profile_id: &str,
    execution_id: Uuid,
    root: PathBuf,
    prepared_root: &Path,
    spec: &StartSpec,
    mcp_plan: McpPlan,
) -> Result<PreparedExecution, &'static str> {
    let mut layout = ExecLayout::new(root.clone(), spec.workdir.clone());
    layout.agent_dir = root.join("pi-agent");
    create_private_dir(&layout.tmp)?;
    prepare_execution_agent(prepared_root, &layout.agent_dir)?;
    let assets = write_assets(&root).map_err(|_| "exec_dir_failed")?;
    let report =
        mcp::write_canterlot_only(&layout.agent_dir, &mcp_plan).map_err(|_| "agent_dir_failed")?;
    let session_root = native_execution_session_root(data_dir, profile_id, execution_id)?;
    let dil_hint = crate::adapter::dil_guidance::eligible(spec);
    let inline_revision = crate::adapter::inline_next_guidance::revision(spec);
    let prepared = context::prepare(
        &root,
        &spec.workdir,
        prepared_root,
        &spec.instructions,
        dil_hint,
        inline_revision,
    )
    .map_err(|_| "exec_dir_failed")?;
    Ok(PreparedExecution {
        layout,
        assets,
        prepared,
        mcp: report,
        session_root,
    })
}

/// Уникальный короткий каталог запуска: атомарное создание без повторного
/// использования живого пути, чтобы чужие файлы и сокет никогда не трогать.
pub(crate) fn allocate_execution_root(data_dir: &Path) -> Result<PathBuf, &'static str> {
    let base = data_dir.join("pi-native");
    ensure_dir_under(data_dir, &base)?;
    for _ in 0..1024 {
        let path = base.join(Uuid::new_v4().simple().to_string());
        let mut builder = fs::DirBuilder::new();
        builder.mode(0o700);
        match builder.create(&path) {
            Ok(()) => {
                let meta = fs::symlink_metadata(&path).map_err(|_| "go_native_pi_dir_invalid")?;
                if !private_dir_meta(&meta) {
                    return Err("go_native_pi_dir_invalid");
                }
                return Ok(path);
            }
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(_) => return Err("go_native_pi_dir_invalid"),
        }
    }
    Err("go_native_pi_dir_invalid")
}

/// Убрать только собственный каталог запуска после доказанного выхода CLI.
pub(crate) fn cleanup_scratch(path: PathBuf) {
    if !safe_absolute(&path) {
        return;
    }
    let Some(parent) = path.parent() else {
        return;
    };
    if parent.file_name().and_then(|name| name.to_str()) != Some("pi-native") {
        return;
    }
    let Ok(meta) = fs::symlink_metadata(&path) else {
        return;
    };
    if !private_dir_meta(&meta) {
        return;
    }
    let _ = fs::remove_dir_all(path);
}

fn prepare_execution_agent(prepared_root: &Path, agent_dir: &Path) -> Result<(), &'static str> {
    if !validate_nested_paths("pi", prepared_root) {
        return Err("go_native_pi_root_invalid");
    }
    create_private_dir(agent_dir)?;
    let source_agent = prepared_root.join(".pi/agent");
    let meta = fs::symlink_metadata(&source_agent).map_err(|_| "go_native_pi_login_missing")?;
    let uid = current_uid();
    if meta.file_type().is_symlink()
        || !meta.is_dir()
        || meta.uid() != uid
        || fs::canonicalize(&source_agent).ok().as_deref() != Some(source_agent.as_path())
    {
        return Err("go_native_pi_login_invalid");
    }
    for name in ["auth.json", "models.json"] {
        let source = source_agent.join(name);
        match fs::symlink_metadata(&source) {
            Ok(meta) => {
                if meta.file_type().is_symlink()
                    || !meta.is_file()
                    || meta.uid() != uid
                    || meta.nlink() != 1
                    || fs::canonicalize(&source).ok().as_deref() != Some(source.as_path())
                    || !source.starts_with(prepared_root)
                {
                    return Err("go_native_pi_login_invalid");
                }
                symlink(&source, agent_dir.join(name)).map_err(|_| "go_native_pi_agent_failed")?;
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                if name == "auth.json" {
                    return Err("go_native_pi_login_missing");
                }
            }
            Err(_) => return Err("go_native_pi_login_invalid"),
        }
    }
    // Для фоновых запросов нет отдельного допуска. Настройки действуют
    // только в приватном каталоге нативного процесса.
    write_private(
        &agent_dir.join("settings.json"),
        br#"{"compaction":{"enabled":false},"cacheWarming":"off"}"#,
    )
    .map_err(|_| "go_native_pi_agent_failed")?;
    Ok(())
}

fn login_ready(root: &Path) -> bool {
    let path = root.join(".pi/agent/auth.json");
    let Ok(meta) = fs::symlink_metadata(&path) else {
        return false;
    };
    !meta.file_type().is_symlink()
        && meta.is_file()
        && meta.uid() == current_uid()
        && meta.nlink() == 1
        && meta.len() > 0
        && fs::canonicalize(&path).ok().as_deref() == Some(path.as_path())
        && path.starts_with(root)
}

fn write_private(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)?;
    file.write_all(bytes)?;
    file.set_permissions(fs::Permissions::from_mode(0o600))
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

fn current_uid() -> u32 {
    rustix::process::geteuid().as_raw()
}

fn private_dir_meta(meta: &fs::Metadata) -> bool {
    !meta.file_type().is_symlink()
        && meta.is_dir()
        && meta.uid() == current_uid()
        && meta.mode() & 0o077 == 0
}

fn ensure_dir_under(base: &Path, path: &Path) -> Result<(), &'static str> {
    let base_meta = fs::symlink_metadata(base).map_err(|_| "go_native_pi_dir_invalid")?;
    if base_meta.file_type().is_symlink() || !base_meta.is_dir() || base_meta.uid() != current_uid()
    {
        return Err("go_native_pi_dir_invalid");
    }
    let relative = path
        .strip_prefix(base)
        .map_err(|_| "go_native_pi_dir_invalid")?;
    let mut current = base.to_path_buf();
    for component in relative.components() {
        let Component::Normal(name) = component else {
            return Err("go_native_pi_dir_invalid");
        };
        current.push(name);
        match fs::symlink_metadata(&current) {
            Ok(meta) => {
                if !private_dir_meta(&meta) {
                    return Err("go_native_pi_dir_invalid");
                }
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                create_private_dir(&current)?;
            }
            Err(_) => return Err("go_native_pi_dir_invalid"),
        }
    }
    Ok(())
}

fn create_private_dir(path: &Path) -> Result<(), &'static str> {
    let mut builder = fs::DirBuilder::new();
    builder.mode(0o700);
    builder
        .create(path)
        .map_err(|_| "go_native_pi_dir_invalid")?;
    let meta = fs::symlink_metadata(path).map_err(|_| "go_native_pi_dir_invalid")?;
    if !private_dir_meta(&meta) {
        return Err("go_native_pi_dir_invalid");
    }
    fs::set_permissions(path, fs::Permissions::from_mode(0o700))
        .map_err(|_| "go_native_pi_dir_invalid")?;
    Ok(())
}
