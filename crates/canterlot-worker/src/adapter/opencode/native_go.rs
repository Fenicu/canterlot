//! Нативный профиль OpenCode Go: подготовленный корень входа, чистое
//! окружение и наблюдение входа без управляемого ключа и без проекции.

use std::{
    ffi::OsString,
    fs::{self, DirBuilder, OpenOptions},
    io::{self, Read as _, Write as _},
    os::unix::fs::{
        DirBuilderExt as _, MetadataExt as _, OpenOptionsExt as _, PermissionsExt as _,
    },
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use canterlot_proto::worker::v1::GoNativeExecutionBinding;
use rustix::fs::OFlags;
use serde_json::Value;

use crate::{
    adapter::opencode::{
        auth,
        auth_cli::STAMP,
        go_models_ready, go_profile,
        http::{Http, HttpError},
        process::{self, DataLayout, LayoutError},
        requests::Reply,
    },
    adapter::{InstructionMode, InstructionSpec},
    config::{OpenCodeConfig, WorkerConfig},
    go_execution::{
        LocalNativeBindingError, LocalNativeExecutionProfile,
        acquire_local_native_execution_profile,
    },
    machine::go_native::{Layout, LoginEvidence, PrimaryDatabaseIdentity},
};

pub(super) const LOGIN_MISSING: &str = "native_go_login_missing";
pub(super) const LOGIN_INVALID: &str = "native_go_login_invalid";
pub(super) const LOGIN_CHANGED: &str = "native_go_login_changed";
pub(super) const CONNECTIONS_UNAVAILABLE: &str = "native_go_connections_unavailable";
pub(super) const CONNECTIONS_CHANGED: &str = "native_go_connections_changed";
pub(super) const RESUME_OWNER_MISMATCH: &str = "native_go_resume_owner_mismatch";
pub(super) const SESSION_OWNERSHIP_FAILED: &str = "native_go_session_ownership_failed";
pub(super) const LAYOUT_FAILED: &str = "native_go_layout_failed";
pub(super) const UNAVAILABLE: &str = "native_go_unavailable";

const SESSION_STORE_DIR: &str = "go-native-opencode-sessions";
const SHELL_JOURNAL_DIR: &str = "go-native-opencode-shells";
const MAX_STAMP_BYTES: usize = 4096;
static TMP_GENERATION: AtomicU64 = AtomicU64::new(0);

/// Причина отказа нативной операции: разделяет временную занятость замка
/// каталога и необратимую инвалидацию профиля до пересоздания адаптера.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct NativeRefusal {
    pub(super) reason: &'static str,
    pub(super) sticky: bool,
}

impl NativeRefusal {
    pub(super) const fn sticky(reason: &'static str) -> Self {
        Self {
            reason,
            sticky: true,
        }
    }

    pub(super) const fn transient(reason: &'static str) -> Self {
        Self {
            reason,
            sticky: false,
        }
    }
}

/// Наблюдённые локальные опоры входа: здоровый legacy-файл и/или типизированная
/// примета основной базы SQLite (наличие и dev/inode), без чтения содержимого.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct NativeLoginState {
    legacy_auth: bool,
    database: PrimaryDatabaseIdentity,
}

impl NativeLoginState {
    fn usable(self) -> bool {
        self.legacy_auth || matches!(self.database, PrimaryDatabaseIdentity::Present { .. })
    }
}

/// Снимок входа и подключений, снятый при запуске и действиях.
#[derive(Clone)]
pub(super) struct NativeLoginBaseline {
    state: NativeLoginState,
    stamp: Option<Vec<u8>>,
    stable: LoginEvidence,
    evidence: LoginEvidence,
    connection_witness: Option<String>,
}

impl NativeLoginBaseline {
    pub(super) fn same_login(&self, other: &Self) -> bool {
        self.state == other.state
            && self.stamp == other.stamp
            && self.stable == other.stable
            && self.evidence == other.evidence
    }

    pub(super) fn confirm_compatible(&self, current: &Self) -> bool {
        if self.connection_witness.is_some() {
            self.same_login(current)
        } else {
            launch_compatible(self, current)
        }
    }

    pub(super) fn connection_witness(&self) -> Option<&str> {
        self.connection_witness.as_deref()
    }

    fn with_witness(mut self, witness: String) -> Self {
        self.connection_witness = Some(witness);
        self
    }
}

/// Совместимость снимка до запуска с состоянием после запуска: метка, legacy
/// и все небазовые метаданные (`stable`) не меняются, существующая база не
/// подменяется; при здоровом legacy запуск OpenCode может впервые создать SQLite-базу.
fn launch_compatible(previous: &NativeLoginBaseline, current: &NativeLoginBaseline) -> bool {
    if previous.stamp != current.stamp
        || previous.state.legacy_auth != current.state.legacy_auth
        || previous.stable != current.stable
    {
        return false;
    }
    match (previous.state.database, current.state.database) {
        (
            PrimaryDatabaseIdentity::Present { dev: d1, ino: i1 },
            PrimaryDatabaseIdentity::Present { dev: d2, ino: i2 },
        ) => d1 == d2 && i1 == i2,
        (PrimaryDatabaseIdentity::Absent, PrimaryDatabaseIdentity::Absent) => true,
        (PrimaryDatabaseIdentity::Absent, PrimaryDatabaseIdentity::Present { .. }) => {
            previous.state.legacy_auth
        }
        _ => false,
    }
}

/// Неподделываемое свидетельство того, что асинхронные проверки сервера
/// (`/api/integration/opencode` и `/api/model`) прошли до финальной локальной
/// сверки и выдачи одноразового допуска мутации.
pub(super) struct VerifiedServerState {
    connection_witness: String,
}

/// Короткоживущий одноразовый допуск на одну HTTP-мутацию нативного профиля.
/// Удерживает разделяемый `flock` только на время этой отправки и освобождает
/// его сразу по завершении или отмене. Не реализует `Clone`/`Copy`, поэтому
/// повторный запрос по тому же допуску невозможен на уровне типов.
pub(super) struct NativeMutationPermit {
    _lease: LocalNativeExecutionProfile,
}

impl NativeMutationPermit {
    pub(super) async fn post_once(
        self,
        http: &Http,
        path: &str,
        body: &Value,
        limit: Duration,
    ) -> Result<Value, HttpError> {
        http.post_direct(path, body, limit).await
    }

    pub(super) async fn patch_once(
        self,
        http: &Http,
        path: &str,
        body: &Value,
        limit: Duration,
    ) -> Result<Value, HttpError> {
        http.patch_direct(path, body, limit).await
    }

    pub(super) async fn delete_once(
        self,
        http: &Http,
        path: &str,
        limit: Duration,
    ) -> Result<Value, HttpError> {
        http.delete_direct(path, &[], limit).await
    }

    pub(super) async fn send_reply_once(self, http: &Http, reply: &Reply) -> Result<(), HttpError> {
        reply.send_direct(http).await
    }
}

/// Владеемый снимок закреплений для одного цикла проверки вне заимствования адаптера.
#[derive(Clone)]
pub(super) struct MutationCheckContext {
    pub(super) config: Arc<WorkerConfig>,
    pub(super) binding: GoNativeExecutionBinding,
    pub(super) root: PathBuf,
    pub(super) baseline: NativeLoginBaseline,
    pub(super) model: String,
    pub(super) resume_session: Option<String>,
}

pub(super) struct NativeGoProfile {
    config: Arc<WorkerConfig>,
    binding: GoNativeExecutionBinding,
    inherited_env: Option<Vec<(OsString, OsString)>>,
    pub(super) layout: Layout,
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
            layout: Layout::Home,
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

    pub(super) fn set_start_context(&mut self, root: PathBuf, baseline: NativeLoginBaseline) {
        self.root = Some(root);
        self.baseline = Some(baseline);
        self.invalidated = None;
    }

    pub(super) fn commit_confirmed_baseline(&mut self, baseline: NativeLoginBaseline) {
        self.baseline = Some(baseline);
    }

    pub(super) fn invalidate(&mut self, reason: &'static str) {
        self.invalidated = Some(reason);
    }

    /// Путь журнала сирот для нативного профиля: хранится в рабочем каталоге
    /// воркера, а не в подготовленном корне входа (чтобы не менять его `nlink`).
    pub(super) fn orphan_journal_path(&self, session: &str) -> Option<PathBuf> {
        if !super::valid_session_id(session) || !canonical_uuid(&self.binding.native_profile_id) {
            return None;
        }
        Some(
            self.config
                .data_dir
                .join(SHELL_JOURNAL_DIR)
                .join(&self.binding.native_profile_id)
                .join(format!("{session}.json")),
        )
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

fn binding_refusal(error: LocalNativeBindingError) -> NativeRefusal {
    let reason = binding_error(error);
    if matches!(error, LocalNativeBindingError::Busy) {
        NativeRefusal::transient(reason)
    } else {
        NativeRefusal::sticky(reason)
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

fn observe_stamp_sync(root: &Path) -> Result<Option<Vec<u8>>, &'static str> {
    let path = root.join(STAMP);
    let meta = match fs::symlink_metadata(&path) {
        Ok(meta) => meta,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err(LOGIN_INVALID),
    };
    let uid = rustix::process::geteuid().as_raw();
    if meta.file_type().is_symlink()
        || !meta.is_file()
        || meta.uid() != uid
        || meta.nlink() != 1
        || meta.len() > MAX_STAMP_BYTES as u64
    {
        return Err(LOGIN_INVALID);
    }
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(OFlags::NOFOLLOW.bits() as i32)
        .open(&path)
        .map_err(|_| LOGIN_INVALID)?;
    let opened = file.metadata().map_err(|_| LOGIN_INVALID)?;
    if !opened.is_file()
        || opened.uid() != uid
        || opened.nlink() != 1
        || opened.dev() != meta.dev()
        || opened.ino() != meta.ino()
    {
        return Err(LOGIN_INVALID);
    }
    let mut bytes = Vec::new();
    file.take((MAX_STAMP_BYTES + 1) as u64)
        .read_to_end(&mut bytes)
        .map_err(|_| LOGIN_INVALID)?;
    if bytes.len() > MAX_STAMP_BYTES {
        return Err(LOGIN_INVALID);
    }
    Ok(Some(bytes))
}

fn legacy_auth_present(root: &Path, layout: &Layout) -> Result<bool, &'static str> {
    let auth = root.join(if layout.worker() {
        "data/opencode/auth.json"
    } else {
        ".local/share/opencode/auth.json"
    });
    match fs::symlink_metadata(&auth) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Ok(meta) => {
            let uid = rustix::process::geteuid().as_raw();
            if meta.file_type().is_symlink()
                || !meta.is_file()
                || meta.len() == 0
                || meta.uid() != uid
                || meta.nlink() != 1
            {
                return Err(LOGIN_INVALID);
            }
            Ok(true)
        }
        Err(_) => Err(LOGIN_INVALID),
    }
}

fn primary_database_identity(
    root: &Path,
    layout: &Layout,
) -> Result<PrimaryDatabaseIdentity, &'static str> {
    match layout
        .database("opencode", root)
        .map_err(|_| LOGIN_INVALID)?
    {
        Some(identity) => Ok(identity),
        None => Err(LOGIN_INVALID),
    }
}

struct LoginObservation {
    state: NativeLoginState,
    stamp: Option<Vec<u8>>,
    stable: LoginEvidence,
    evidence: LoginEvidence,
}

fn observe_login_sync(root: &Path, layout: &Layout) -> Result<LoginObservation, &'static str> {
    let legacy_auth = legacy_auth_present(root, layout)?;
    let database = primary_database_identity(root, layout)?;
    let state = NativeLoginState {
        legacy_auth,
        database,
    };
    if !state.usable() {
        return Err(LOGIN_MISSING);
    }
    let stamp = observe_stamp_sync(root)?;
    // Стабильная часть сохраняет все небазовые метаданные для сверки запуска;
    // полная примета добавляет только наличие и dev/ino основной базы SQLite.
    let (stable, evidence) = layout.evidence("opencode", root, Some(database));
    Ok(LoginObservation {
        state,
        stamp,
        stable,
        evidence,
    })
}

fn inspect_login_sync(root: &Path, layout: &Layout) -> Result<NativeLoginBaseline, &'static str> {
    let observed = observe_login_sync(root, layout)?;
    Ok(NativeLoginBaseline {
        state: observed.state,
        stamp: observed.stamp,
        stable: observed.stable,
        evidence: observed.evidence,
        connection_witness: None,
    })
}

/// Снять начальный снимок входа из подготовленного корня, не читая вход и базу.
pub(super) async fn snapshot_login(
    root: PathBuf,
    layout: Layout,
) -> Result<NativeLoginBaseline, &'static str> {
    tokio::task::spawn_blocking(move || inspect_login_sync(&root, &layout))
        .await
        .map_err(|_| LOGIN_MISSING)?
}

fn verify_login_sync(
    root: &Path,
    layout: &Layout,
    baseline: &NativeLoginBaseline,
) -> Result<(), &'static str> {
    let current = inspect_login_sync(root, layout)?;
    if !baseline.same_login(&current) {
        return Err(LOGIN_CHANGED);
    }
    Ok(())
}

/// Повторно сверить вход, его метаданные и типизированную примету базы с исходным снимком.
pub(super) async fn verify_login(
    root: PathBuf,
    layout: Layout,
    baseline: NativeLoginBaseline,
) -> Result<(), &'static str> {
    tokio::task::spawn_blocking(move || verify_login_sync(&root, &layout, &baseline))
        .await
        .map_err(|_| LOGIN_CHANGED)?
}

fn check_local_with_lease_sync(
    ctx: &MutationCheckContext,
    precheck_observed: Option<&NativeLoginBaseline>,
) -> Result<(LocalNativeExecutionProfile, NativeLoginBaseline), NativeRefusal> {
    let lease = acquire_local_native_execution_profile(&ctx.config, &ctx.binding)
        .map_err(binding_refusal)?;
    if lease.profile().root != ctx.root {
        return Err(NativeRefusal::sticky("local_native_identity_mismatch"));
    }
    let current =
        inspect_login_sync(&ctx.root, &lease.profile().layout).map_err(NativeRefusal::sticky)?;
    if !ctx.baseline.confirm_compatible(&current) {
        return Err(NativeRefusal::sticky(LOGIN_CHANGED));
    }
    if let Some(observed) = precheck_observed
        && !observed.confirm_compatible(&current)
    {
        return Err(NativeRefusal::sticky(LOGIN_CHANGED));
    }
    if let Some(session) = ctx.resume_session.as_deref() {
        let owned =
            owns_session_sync(&ctx.config, &ctx.binding, session).map_err(NativeRefusal::sticky)?;
        if !owned {
            return Err(NativeRefusal::sticky(RESUME_OWNER_MISMATCH));
        }
    }
    Ok((lease, current))
}

/// Шаг 1 границы мутации: быстрая локальная проверка до HTTP-запросов.
/// Разделяемый замок берётся и сразу освобождается внутри `spawn_blocking`.
pub(super) async fn precheck_local(
    ctx: MutationCheckContext,
) -> Result<NativeLoginBaseline, NativeRefusal> {
    tokio::task::spawn_blocking(move || {
        let (_lease, observed) = check_local_with_lease_sync(&ctx, None)?;
        Ok(observed)
    })
    .await
    .map_err(|_| NativeRefusal::sticky("local_native_lock_unavailable"))?
}

/// Шаг 2 границы мутации: асинхронная проверка подключений и каталога моделей
/// без удержания разделяемого замка профиля.
pub(super) async fn verify_server_state(
    http: &Http,
    model: &str,
    expected_witness: Option<&str>,
    wait: Duration,
) -> Result<VerifiedServerState, NativeRefusal> {
    let integration = http
        .get("/api/integration/opencode", wait)
        .await
        .map_err(|_| NativeRefusal::sticky(CONNECTIONS_UNAVAILABLE))?;
    if auth::connection_evidence(&integration) != auth::ConnectionEvidence::Positive {
        return Err(NativeRefusal::sticky(CONNECTIONS_UNAVAILABLE));
    }
    let witness = auth::connection_witness(&integration)
        .ok_or_else(|| NativeRefusal::sticky(CONNECTIONS_UNAVAILABLE))?;
    if let Some(expected) = expected_witness
        && expected != witness
    {
        return Err(NativeRefusal::sticky(CONNECTIONS_CHANGED));
    }
    let models = http
        .get("/api/model", wait)
        .await
        .map_err(|_| NativeRefusal::sticky(go_profile::MODEL_NOT_IN_CATALOG))?;
    if !go_models_ready(&models, model) {
        return Err(NativeRefusal::sticky(go_profile::MODEL_NOT_IN_CATALOG));
    }
    Ok(VerifiedServerState {
        connection_witness: witness,
    })
}

/// Шаг 3 границы мутации: финальная синхронная локальная перепроверка под
/// свежевзятым разделяемым замком после всех асинхронных ожиданий.
pub(super) async fn finalize_mutation_permit(
    ctx: MutationCheckContext,
    precheck_observed: NativeLoginBaseline,
    verified: VerifiedServerState,
) -> Result<(NativeMutationPermit, NativeLoginBaseline), NativeRefusal> {
    tokio::task::spawn_blocking(move || {
        let (lease, current) = check_local_with_lease_sync(&ctx, Some(&precheck_observed))?;
        if !crate::machine::go_native::worker_connection_matches(
            &ctx.config.data_dir,
            lease.profile(),
            &verified.connection_witness,
            None,
        ) {
            return Err(NativeRefusal::sticky(CONNECTIONS_CHANGED));
        }
        let confirmed = current.with_witness(verified.connection_witness);
        Ok((NativeMutationPermit { _lease: lease }, confirmed))
    })
    .await
    .map_err(|_| NativeRefusal::sticky("local_native_lock_unavailable"))?
}

/// Локальная сверка без выдачи допуска мутации (для быстрого отказа до
/// перезапуска сервера или проверки в конце возобновления).
pub(super) async fn verify_local_only(ctx: MutationCheckContext) -> Result<(), NativeRefusal> {
    precheck_local(ctx).await.map(drop)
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

pub(super) fn native_env(
    layout: &Layout,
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
    let (config, data, state, cache) = if let Layout::Worker { config, .. } = layout {
        let data = DataLayout::for_profile(root.to_owned());
        (
            config.parent().expect("absolute config").to_owned(),
            data.data_home(),
            data.state_home(),
            data.cache_home(),
        )
    } else {
        (
            root.join(".config"),
            root.join(".local/share"),
            root.join(".local/state"),
            root.join(".cache"),
        )
    };
    env.extend([
        ("HOME".into(), root.as_os_str().to_owned()),
        ("XDG_CONFIG_HOME".into(), config.into_os_string()),
        ("XDG_DATA_HOME".into(), data.into_os_string()),
        ("XDG_STATE_HOME".into(), state.into_os_string()),
        ("XDG_CACHE_HOME".into(), cache.into_os_string()),
        ("TMPDIR".into(), tmp.as_os_str().to_owned()),
        ("OPENCODE_DISABLE_AUTOUPDATE".into(), "1".into()),
        ("OPENCODE_DISABLE_PROJECT_CONFIG".into(), "1".into()),
    ]);
    env
}

fn prepare_env_sync(
    mode: &Layout,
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
    Ok(native_env(mode, parent, root, &tmp))
}

/// Подготовить чистое окружение профиля с отдельным временным каталогом.
pub(super) async fn prepare_env(
    mode: Layout,
    cfg: OpenCodeConfig,
    root: PathBuf,
    parent: Vec<(OsString, OsString)>,
    exec_dir: PathBuf,
) -> Result<Vec<(OsString, OsString)>, &'static str> {
    tokio::task::spawn_blocking(move || prepare_env_sync(&mode, &cfg, &root, &parent, &exec_dir))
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
