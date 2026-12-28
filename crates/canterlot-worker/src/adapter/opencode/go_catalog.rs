//! Проба каталога именованного профиля OpenCode Go без выбранной модели и без хода.
//!
//! Использует ту же приватную DataLayout профиля, очищенное окружение,
//! политику Go-only и durable guard, что основной именованный запуск. Короткий
//! сервер отдаёт только `/api/model`; временная пустая сессия (если CLI лениво
//! наполняет каталог) не выбирает модель и не отправляет ввод.

use std::{
    collections::BTreeSet,
    ffi::OsString,
    fs,
    os::unix::fs::{DirBuilderExt as _, MetadataExt as _},
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};

use canterlot_proto::go_declarations::{valid_launch_effort, valid_launch_model};
use canterlot_proto::worker::v1::GoLaunchModel;
use serde_json::{Value, json};
use tokio::{
    io::{AsyncBufRead, AsyncBufReadExt, AsyncReadExt, BufReader},
    process::{Child, ChildStdin, ChildStdout, Command},
    sync::watch,
    time::{Instant as TokioInstant, timeout},
};
use uuid::Uuid;

use crate::{
    adapter::{
        cli_version::{CliVersion, DEFAULT_PROBE_DEADLINE},
        opencode::{
            auth,
            catalog::NO_VARIANT,
            go_profile::{self, GoProfileBinding},
            go_warmup::{GoOpenCodeError, GoOpenCodeLease, OpenCodeIdentity, admit_with_warmup},
            http::{Http, HttpError},
            mcp,
            process::{LaunchError, ServerProcess, parse_ready},
            version::{self, LayerPolicy},
        },
    },
    config::OpenCodeConfig,
    containment::{Member, signal_member, start_ticks},
    go_profiles::{GoProfileError, GoProfiles},
    machine::go_native::PrimaryDatabaseIdentity,
};

const GO_PREFIX: &str = "opencode-go/";
const MAX_READY_LINE: usize = 64 * 1024;
const READY_WAIT: Duration = Duration::from_secs(20);
const MODEL_POLL: Duration = Duration::from_millis(100);
const MODEL_QUIET: Duration = Duration::from_millis(1500);
const MODEL_DEADLINE: Duration = Duration::from_secs(20);
const REQUEST_WAIT: Duration = Duration::from_secs(10);
const STOP_GRACE: Duration = Duration::from_secs(2);
const KILL_WAIT: Duration = Duration::from_secs(2);

/// Типизированный отказ пробы OpenCode; наружу не выходят пути, ключи и ответы.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OpenCodeCatalogError {
    Missing,
    Stale,
    Uncertain,
}

impl OpenCodeCatalogError {
    pub fn code(self) -> &'static str {
        match self {
            Self::Missing => "go_catalog_opencode_missing",
            Self::Stale => "go_catalog_opencode_stale",
            Self::Uncertain => "go_catalog_opencode_uncertain",
        }
    }
}

fn map_profile_error(error: GoProfileError) -> OpenCodeCatalogError {
    match error {
        GoProfileError::NotFound
        | GoProfileError::RevisionStale
        | GoProfileError::RotationBusy
        | GoProfileError::SourceMissing
        | GoProfileError::SourceChanged
        | GoProfileError::SourceLinked
        | GoProfileError::SourceOverpermissive => OpenCodeCatalogError::Stale,
        _ => OpenCodeCatalogError::Uncertain,
    }
}

fn map_lifecycle_error(error: GoOpenCodeError) -> OpenCodeCatalogError {
    match error {
        GoOpenCodeError::ProfileMissing | GoOpenCodeError::RevisionStale => {
            OpenCodeCatalogError::Stale
        }
        GoOpenCodeError::Source(profile) => map_profile_error(profile),
        _ => OpenCodeCatalogError::Uncertain,
    }
}

struct ProbeWork(PathBuf);

impl Drop for ProbeWork {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn private_work_dir(data_dir: &Path) -> Result<ProbeWork, OpenCodeCatalogError> {
    let path = data_dir.join(format!("go-catalog-open-{}", Uuid::now_v7().simple()));
    fs::DirBuilder::new()
        .mode(0o700)
        .create(&path)
        .map_err(|_| OpenCodeCatalogError::Uncertain)?;
    Ok(ProbeWork(path))
}

fn append_bounded_chunk(
    line: &mut Vec<u8>,
    available: &[u8],
    limit: usize,
) -> Result<(usize, bool), ()> {
    if available.is_empty() {
        return Err(());
    }
    let (take, newline) = match available.iter().position(|byte| *byte == b'\n') {
        Some(index) => (index + 1, true),
        None => (available.len(), false),
    };
    // Предел проверяется до копирования: чужой кадр не раздувает память.
    if line.len() + take > limit {
        return Err(());
    }
    line.extend_from_slice(&available[..take]);
    Ok((take, newline))
}

async fn read_bounded_line<R: AsyncBufRead + Unpin>(
    stdout: &mut R,
    limit: usize,
    deadline: TokioInstant,
) -> Result<Vec<u8>, OpenCodeCatalogError> {
    let mut line = Vec::new();
    loop {
        let now = TokioInstant::now();
        if now >= deadline {
            return Err(OpenCodeCatalogError::Uncertain);
        }
        let available = match timeout(deadline - now, stdout.fill_buf()).await {
            Ok(Ok(bytes)) => bytes,
            _ => return Err(OpenCodeCatalogError::Uncertain),
        };
        let (take, newline) = append_bounded_chunk(&mut line, available, limit)
            .map_err(|()| OpenCodeCatalogError::Uncertain)?;
        stdout.consume(take);
        if newline {
            return Ok(line);
        }
    }
}

struct ProbeServer {
    child: Option<Child>,
    stdin: Option<ChildStdin>,
    stdout: Option<BufReader<ChildStdout>>,
    stdout_drain: Option<tokio::task::JoinHandle<()>>,
    stderr_drain: Option<tokio::task::JoinHandle<()>>,
    member: Option<Member>,
}

fn wait_proven<T>(result: Result<std::io::Result<T>, tokio::time::error::Elapsed>) -> bool {
    matches!(result, Ok(Ok(_)))
}

async fn wait_reaped(child: &mut Child, limit: Duration) -> bool {
    wait_proven(timeout(limit, child.wait()).await)
}

impl ProbeServer {
    async fn stop(&mut self) -> bool {
        self.stdin.take();
        self.stdout.take();
        if self.child.is_none() {
            self.drop_drains();
            return true;
        }
        let reaped = if let Some(child) = self.child.as_mut() {
            wait_reaped(child, STOP_GRACE).await
        } else {
            false
        };
        if reaped {
            self.child.take();
            self.drop_drains();
            return true;
        }
        if let Some(member) = &self.member {
            let _ = signal_member(member, rustix::process::Signal::TERM);
        }
        let reaped = if let Some(child) = self.child.as_mut() {
            wait_reaped(child, STOP_GRACE).await
        } else {
            false
        };
        if reaped {
            self.child.take();
            self.drop_drains();
            return true;
        }
        if let Some(member) = &self.member {
            let _ = signal_member(member, rustix::process::Signal::KILL);
        }
        let reaped = if let Some(child) = self.child.as_mut() {
            wait_reaped(child, KILL_WAIT).await
        } else {
            false
        };
        self.child.take();
        self.drop_drains();
        reaped
    }

    fn drop_drains(&mut self) {
        if let Some(task) = self.stdout_drain.take() {
            task.abort();
        }
        if let Some(task) = self.stderr_drain.take() {
            task.abort();
        }
    }

    async fn ready_url(&mut self) -> Result<String, OpenCodeCatalogError> {
        let Some(mut stdout) = self.stdout.take() else {
            return Err(OpenCodeCatalogError::Uncertain);
        };
        let deadline = TokioInstant::now() + READY_WAIT;
        let line = read_bounded_line(&mut stdout, MAX_READY_LINE, deadline).await?;
        self.stdout_drain = Some(tokio::spawn(async move {
            let mut sink = [0u8; 4096];
            while matches!(stdout.read(&mut sink).await, Ok(count) if count > 0) {}
        }));
        parse_ready(String::from_utf8_lossy(&line).trim())
            .map_err(|_| OpenCodeCatalogError::Uncertain)
    }
}

impl Drop for ProbeServer {
    fn drop(&mut self) {
        self.stdin.take();
        if let Some(member) = &self.member
            && self.child.is_some()
        {
            let _ = signal_member(member, rustix::process::Signal::KILL);
        }
        self.drop_drains();
    }
}

fn variants_of(row: &Value) -> Result<Vec<String>, OpenCodeCatalogError> {
    let Some(variants) = row.get("variants") else {
        return Ok(Vec::new());
    };
    let Some(variants) = variants.as_array() else {
        return Err(OpenCodeCatalogError::Uncertain);
    };
    let mut result = BTreeSet::new();
    for variant in variants {
        let Some(id) = variant.get("id").and_then(Value::as_str) else {
            return Err(OpenCodeCatalogError::Uncertain);
        };
        if !valid_launch_effort(id) || !result.insert(id.to_owned()) {
            return Err(OpenCodeCatalogError::Uncertain);
        }
    }
    Ok(result.into_iter().collect())
}

fn models_value_to_go_models(value: &Value) -> Result<Vec<GoLaunchModel>, OpenCodeCatalogError> {
    let Some(rows) = value.get("data").and_then(Value::as_array) else {
        return Err(OpenCodeCatalogError::Uncertain);
    };
    let mut models = std::collections::BTreeMap::new();
    for row in rows {
        let Some(object) = row.as_object() else {
            return Err(OpenCodeCatalogError::Uncertain);
        };
        let Some(provider) = object.get("providerID").and_then(Value::as_str) else {
            return Err(OpenCodeCatalogError::Uncertain);
        };
        let Some(id) = object.get("id").and_then(Value::as_str) else {
            return Err(OpenCodeCatalogError::Uncertain);
        };
        if provider != "opencode-go" {
            continue;
        }
        if object.get("enabled").and_then(Value::as_bool) == Some(false)
            || object.get("status").and_then(Value::as_str) == Some("deprecated")
        {
            continue;
        }
        let qualified = format!("{GO_PREFIX}{id}");
        if !valid_launch_model(&qualified) || models.contains_key(&qualified) {
            // Повтор или порча записи Go — противоречивое доказательство.
            return Err(OpenCodeCatalogError::Uncertain);
        }
        let mut efforts = variants_of(row)?;
        if !efforts.iter().any(|effort| effort.as_str() == NO_VARIANT) {
            efforts.push(NO_VARIANT.to_owned());
        }
        efforts.sort();
        models.insert(
            qualified.clone(),
            GoLaunchModel {
                model: qualified,
                efforts,
                default_effort: NO_VARIANT.to_owned(),
            },
        );
    }
    Ok(models.into_values().collect())
}

async fn get_models(http: &Http, deadline: TokioInstant) -> Result<Value, OpenCodeCatalogError> {
    loop {
        let now = TokioInstant::now();
        if now >= deadline {
            return Err(OpenCodeCatalogError::Uncertain);
        }
        let limit = (deadline - now).min(REQUEST_WAIT);
        match http.get("/api/model", limit).await {
            Ok(reply) => return Ok(reply),
            Err(HttpError::Status { status: 503, .. }) if TokioInstant::now() < deadline => {
                tokio::time::sleep(MODEL_POLL).await;
            }
            Err(_) => return Err(OpenCodeCatalogError::Uncertain),
        }
    }
}

async fn fetch_until_quiet(
    http: &Http,
    deadline: TokioInstant,
    session: &mut Option<String>,
    allow_session: bool,
) -> Result<Vec<GoLaunchModel>, OpenCodeCatalogError> {
    let mut last: Option<Vec<GoLaunchModel>> = None;
    let mut changed_at = TokioInstant::now();
    loop {
        let now = TokioInstant::now();
        if now >= deadline {
            return Err(OpenCodeCatalogError::Uncertain);
        }
        let reply = get_models(http, deadline).await?;
        let models = models_value_to_go_models(&reply)?;
        if !models.is_empty() {
            if last.as_deref() != Some(models.as_slice()) {
                last = Some(models.clone());
                changed_at = TokioInstant::now();
            } else if changed_at.elapsed() >= MODEL_QUIET {
                return Ok(models);
            }
        } else {
            last = None;
            changed_at = TokioInstant::now();
            if allow_session && session.is_none() {
                let remaining = deadline.saturating_duration_since(TokioInstant::now());
                if remaining.is_zero() {
                    return Err(OpenCodeCatalogError::Uncertain);
                }
                let created = http
                    .post("/api/session", &json!({}), remaining.min(REQUEST_WAIT))
                    .await
                    .map_err(|_| OpenCodeCatalogError::Uncertain)?;
                *session = created
                    .pointer("/data/id")
                    .and_then(Value::as_str)
                    .map(str::to_owned);
                if session.is_none() {
                    return Err(OpenCodeCatalogError::Uncertain);
                }
            }
        }
        tokio::time::sleep(MODEL_POLL).await;
    }
}

async fn fetch_go_models(
    http: &Http,
    deadline: TokioInstant,
) -> Result<Vec<GoLaunchModel>, OpenCodeCatalogError> {
    let mut session: Option<String> = None;
    let result = fetch_until_quiet(http, deadline, &mut session, true).await;
    if let Some(id) = session.take() {
        let _ = http
            .delete(&format!("/api/session/{id}"), &[], REQUEST_WAIT)
            .await;
    }
    result
}

/// Получить полный список Go-моделей профиля у настоящего OpenCode.
pub async fn probe_named_models(
    cfg: &OpenCodeConfig,
    profiles: &GoProfiles,
    account: &str,
    profile_id: &str,
    binding_revision: &str,
    data_dir: &Path,
) -> Result<Vec<GoLaunchModel>, OpenCodeCatalogError> {
    let lease =
        GoOpenCodeLease::from_registry_nonblocking(profiles, account, profile_id, binding_revision)
            .map_err(map_lifecycle_error)?;
    let work = private_work_dir(data_dir)?;
    let exec_dir = work.0.join("exec");
    fs::DirBuilder::new()
        .mode(0o700)
        .create(&exec_dir)
        .map_err(|_| OpenCodeCatalogError::Uncertain)?;
    let binding = GoProfileBinding::from_registry_for_probe(&lease)
        .map_err(|_| OpenCodeCatalogError::Uncertain)?;
    let prepared = go_profile::prepare_profile_env(cfg, &binding, &exec_dir)
        .await
        .map_err(|_| OpenCodeCatalogError::Uncertain)?;
    let version =
        version::check_with_deadline(&cfg.executable, &prepared.env, DEFAULT_PROBE_DEADLINE)
            .await
            .map_err(|error| match error {
                crate::adapter::cli_version::VersionError::NotFound => {
                    OpenCodeCatalogError::Missing
                }
                _ => OpenCodeCatalogError::Uncertain,
            })?;
    let CliVersion::Verified(label) = &version else {
        return Err(OpenCodeCatalogError::Uncertain);
    };
    let policy = LayerPolicy::for_label(label);
    let config = binding
        .build_probe_config()
        .map_err(|_| OpenCodeCatalogError::Uncertain)?;
    go_profile::write_config(&prepared.config_dir, &config)
        .await
        .map_err(|_| OpenCodeCatalogError::Uncertain)?;
    let password = format!("go-catalog-{}", Uuid::now_v7());
    let mut env = prepared.env;
    env.push((
        "OPENCODE_CONFIG_DIR".into(),
        prepared.config_dir.into_os_string(),
    ));
    env.push(("OPENCODE_PASSWORD".into(), password.clone().into()));
    if let Some(content) = mcp::probe_config_content(policy) {
        env.push(("OPENCODE_CONFIG_CONTENT".into(), content.into()));
    }
    let layout = binding.layout();
    let workdir = layout.tmp();
    let database = layout.data_home().join("opencode").join("opencode.db");
    let identity = OpenCodeIdentity::new(cfg.executable.clone(), label.clone(), database);
    let admission = admit_with_warmup(lease.clone(), identity, env.clone(), workdir.clone())
        .await
        .map_err(map_lifecycle_error)?;
    let spec = crate::go_profiles::GuardSpec::new(
        crate::go_profiles::GuardHarness::Opencode,
        Uuid::now_v7(),
        1,
        format!("discover-{}", Uuid::now_v7().simple()),
    )
    .map_err(map_profile_error)?
    .with_role(crate::go_profiles::GuardRole::Server);
    let mut guard = lease
        .verified()
        .reserve_process_guard(spec)
        .map_err(map_profile_error)?;
    let result = run_server_flow(cfg, &env, &workdir, &password, &lease, &mut guard).await;
    let removed = guard.remove_after_proven_exit(lease.verified());
    drop(admission);
    match result {
        Ok(models) if removed.is_ok() => Ok(models),
        Ok(_) => Err(OpenCodeCatalogError::Uncertain),
        Err(error) => Err(error),
    }
}

async fn run_server_flow(
    cfg: &OpenCodeConfig,
    env: &[(OsString, OsString)],
    workdir: &Path,
    password: &str,
    lease: &GoOpenCodeLease,
    guard: &mut crate::go_profiles::ProfileProcessGuard,
) -> Result<Vec<GoLaunchModel>, OpenCodeCatalogError> {
    let mut command = Command::new(&cfg.executable);
    command
        .env_clear()
        .envs(env.iter().map(|(key, value)| (key, value)))
        .args(["serve", "--stdio", "--port", "0"])
        .current_dir(workdir)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .process_group(0);
    let child = command
        .spawn()
        .map_err(|_| OpenCodeCatalogError::Uncertain)?;
    let pid = child.id().ok_or(OpenCodeCatalogError::Uncertain)?;
    let ticks = start_ticks(pid).map_err(|_| OpenCodeCatalogError::Uncertain)?;
    if ticks == 0 {
        let mut proc = ProbeServer {
            child: Some(child),
            stdin: None,
            stdout: None,
            stdout_drain: None,
            stderr_drain: None,
            member: None,
        };
        let _ = proc.stop().await;
        return Err(OpenCodeCatalogError::Uncertain);
    }
    let member = Member {
        pid,
        start_ticks: ticks,
    };
    let mut proc = ProbeServer {
        child: Some(child),
        stdin: None,
        stdout: None,
        stdout_drain: None,
        stderr_drain: None,
        member: Some(member),
    };
    if let Err(error) = guard.pin_process(
        lease.verified(),
        Member {
            pid,
            start_ticks: ticks,
        },
    ) {
        let _ = proc.stop().await;
        return Err(map_profile_error(error));
    }
    let (inp, outp, errp) = {
        let child = proc.child.as_mut().expect("child present");
        (child.stdin.take(), child.stdout.take(), child.stderr.take())
    };
    proc.stdin = inp;
    proc.stdout = outp.map(BufReader::new);
    proc.stderr_drain = errp.map(|mut stderr| {
        tokio::spawn(async move {
            let mut sink = [0u8; 4096];
            while matches!(stderr.read(&mut sink).await, Ok(count) if count > 0) {}
        })
    });
    let result = async {
        let base = proc.ready_url().await?;
        let http = Http::new(base, password.to_owned())
            .await
            .map_err(|_| OpenCodeCatalogError::Uncertain)?;
        fetch_go_models(&http, TokioInstant::now() + MODEL_DEADLINE).await
    }
    .await;
    let proven_exit = proc.stop().await;
    drop(proc);
    if !proven_exit {
        return Err(OpenCodeCatalogError::Uncertain);
    }
    result
}

async fn wait_cancel(cancel: &mut watch::Receiver<bool>) {
    loop {
        if *cancel.borrow_and_update() {
            return;
        }
        if cancel.changed().await.is_err() {
            return;
        }
    }
}

fn cancel_requested(cancel: &mut watch::Receiver<bool>) -> bool {
    if *cancel.borrow_and_update() {
        return true;
    }
    cancel.has_changed().is_err()
}

fn prepare_native_dirs(work_dir: &Path) -> Result<(PathBuf, PathBuf), OpenCodeCatalogError> {
    let cwd = work_dir.join("cwd");
    let tmp = work_dir.join("tmp");
    let exec_dir = work_dir.join("exec");
    for dir in [&cwd, &tmp, &exec_dir] {
        let mut builder = fs::DirBuilder::new();
        builder.mode(0o700);
        builder
            .create(dir)
            .map_err(|_| OpenCodeCatalogError::Uncertain)?;
    }
    Ok((cwd, tmp))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct DatabaseObservation {
    present: bool,
    dev: u64,
    ino: u64,
}

#[cfg(test)]
fn observe_database_sync(root: &Path) -> Result<DatabaseObservation, OpenCodeCatalogError> {
    observe_database_path(&root.join(".local/share/opencode/opencode.db"))
}

fn observe_database_path(path: &Path) -> Result<DatabaseObservation, OpenCodeCatalogError> {
    match fs::symlink_metadata(path) {
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.is_file() {
                return Err(OpenCodeCatalogError::Stale);
            }
            Ok(DatabaseObservation {
                present: true,
                dev: meta.dev(),
                ino: meta.ino(),
            })
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(DatabaseObservation {
            present: false,
            dev: 0,
            ino: 0,
        }),
        Err(_) => Err(OpenCodeCatalogError::Uncertain),
    }
}

#[cfg(test)]
type DatabaseObservationHook = std::sync::Arc<dyn Fn() + Send + Sync>;
#[cfg(test)]
tokio::task_local! {
    static DATABASE_OBSERVATION_HOOK: DatabaseObservationHook;
}

async fn observe_database(root: PathBuf) -> Result<DatabaseObservation, OpenCodeCatalogError> {
    #[cfg(test)]
    let hook = DATABASE_OBSERVATION_HOOK
        .try_with(std::sync::Arc::clone)
        .ok();
    tokio::task::spawn_blocking(move || {
        #[cfg(test)]
        if let Some(hook) = hook {
            hook();
        }
        observe_database_path(&root)
    })
    .await
    .map_err(|_| OpenCodeCatalogError::Uncertain)?
}

fn database_witness_suffix(observation: DatabaseObservation) -> String {
    if observation.present {
        format!("db:{}:{}", observation.dev, observation.ino)
    } else {
        "db:absent".into()
    }
}

pub(crate) struct PreparedOpenCodeCatalog {
    pub models: Vec<GoLaunchModel>,
    pub connection_witness: String,
    pub database: PrimaryDatabaseIdentity,
}

/// Проба нативного подготовленного профиля OpenCode: только настроенный
/// корень, чистое окружение без управляемого ключа и без конфигурации из
/// окружения. Готовность требует положительных подключений и каталога Go в
/// одном и том же процессе профиля; примета подключений остаётся внутренней.
pub(crate) async fn probe_prepared_models(
    cfg: &OpenCodeConfig,
    profile: &crate::machine::go_native::NativeProfile,
    work_dir: &Path,
    mut cancel: watch::Receiver<bool>,
) -> Result<PreparedOpenCodeCatalog, OpenCodeCatalogError> {
    if cancel_requested(&mut cancel) {
        return Err(OpenCodeCatalogError::Uncertain);
    }
    let work_root = work_dir.to_path_buf();
    let (cwd, tmp) = tokio::task::spawn_blocking(move || prepare_native_dirs(&work_root))
        .await
        .map_err(|_| OpenCodeCatalogError::Uncertain)??;
    if cancel_requested(&mut cancel) {
        return Err(OpenCodeCatalogError::Uncertain);
    }
    let parent: Vec<(OsString, OsString)> = std::env::vars_os().collect();
    let root = &profile.root;
    let mut env = super::native_go::native_env(&profile.layout, &parent, root, &tmp);
    let (access, startup) = if profile.layout.worker() {
        let access = super::database::Access::native(&profile.native_profile_id, &profile.revision)
            .map_err(|_| OpenCodeCatalogError::Stale)?;
        let Some(startup) = super::database::Startup::try_reserve(&root.join("data"), access)
            .map_err(|_| OpenCodeCatalogError::Stale)?
        else {
            tracing::debug!(kind = super::database::BUSY, "OpenCode database busy");
            return Err(OpenCodeCatalogError::Uncertain);
        };
        let version = tokio::select! {
            result = version::check_as(&cfg.executable,&env,DEFAULT_PROBE_DEADLINE,None,Some(access)) =>
                result.map_err(|_| if startup.intact(access) {
                    OpenCodeCatalogError::Uncertain
                } else {
                    OpenCodeCatalogError::Stale
                })?,
            _ = wait_cancel(&mut cancel) => return Err(OpenCodeCatalogError::Uncertain),
        };
        // Те же ограничения на фоновые плагины и автосжатие, что у чата
        // этого закрепления. Проба никогда не выбирает и не изменяет сессию.
        let layer = mcp::probe_config_content(LayerPolicy::for_version(&version))
            .ok_or(OpenCodeCatalogError::Uncertain)?;
        let mut content: Value =
            serde_json::from_str(&layer).map_err(|_| OpenCodeCatalogError::Uncertain)?;
        content["compaction"] = json!({"auto":false});
        env.push(("OPENCODE_CONFIG_CONTENT".into(), content.to_string().into()));
        (Some(access), Some(startup))
    } else {
        (None, None)
    };
    let password = format!("opencode-native-{}", Uuid::now_v7());
    env.push(("OPENCODE_PASSWORD".into(), password.clone().into()));
    let root_path = root.join(if profile.layout.worker() {
        "data/opencode/opencode.db"
    } else {
        ".local/share/opencode/opencode.db"
    });
    let before_database = observe_database(root_path.clone()).await?;
    if cancel_requested(&mut cancel) {
        return Err(OpenCodeCatalogError::Uncertain);
    }
    // После резерва несовместимый процесс уже не мог штатно занять базу.
    if let (Some(guard), Some(access)) = (&startup, access)
        && !guard.intact(access)
    {
        return Err(OpenCodeCatalogError::Stale);
    }
    let mut proc = match ServerProcess::spawn_probe_once(access, &cfg.executable, &cwd, &env) {
        Ok(proc) => proc,
        Err(LaunchError::Spawn(error)) if error.kind() == std::io::ErrorKind::WouldBlock => {
            tracing::debug!(kind = super::database::BUSY, "OpenCode database busy");
            return Err(OpenCodeCatalogError::Stale);
        }
        Err(LaunchError::Spawn(error)) if error.kind() == std::io::ErrorKind::NotFound => {
            return Err(OpenCodeCatalogError::Missing);
        }
        Err(_) => return Err(OpenCodeCatalogError::Uncertain),
    };
    let mut result = tokio::select! {
        res = async {
            let base = proc
                .ready_url(READY_WAIT)
                .await
                .map_err(|_| OpenCodeCatalogError::Uncertain)?;
            let http = Http::new(base, password)
                .await
                .map_err(|_| OpenCodeCatalogError::Uncertain)?;
            let integration = http
                .get("/api/integration/opencode", REQUEST_WAIT)
                .await
                .map_err(|_| OpenCodeCatalogError::Uncertain)?;
            match auth::connection_evidence(&integration) {
                auth::ConnectionEvidence::Positive => {}
                auth::ConnectionEvidence::Empty => return Err(OpenCodeCatalogError::Missing),
                auth::ConnectionEvidence::NeedsAuth => return Err(OpenCodeCatalogError::Stale),
                auth::ConnectionEvidence::Ambiguous => {
                    return Err(OpenCodeCatalogError::Uncertain);
                }
            }
            let connection_witness = auth::connection_witness(&integration)
                .ok_or(OpenCodeCatalogError::Uncertain)?;
            let deadline = TokioInstant::now() + MODEL_DEADLINE;
            let models = if profile.layout.worker() {
                fetch_until_quiet(&http, deadline, &mut None, false).await?
            } else {
                fetch_go_models(&http, deadline).await?
            };
            if models.is_empty() {
                return Err(OpenCodeCatalogError::Uncertain);
            }
            Ok((models, connection_witness))
        } => res,
        _ = wait_cancel(&mut cancel) => Err(OpenCodeCatalogError::Uncertain),
    };
    // stdin закрывается сразу после моделей или отмены. Завершение ребёнка и
    // удерживаемое пост-наблюдение принадлежат независимым ветвям, но обе
    // дожидаются конца: слот профиля держится до возврата блокировки.
    proc.close_stdin();
    let run_post = result.is_ok() && !cancel_requested(&mut cancel);
    let post_root = root_path.clone();
    let post = async move {
        if !run_post {
            return None;
        }
        Some(observe_database(post_root).await)
    };
    let teardown = async {
        let status = match timeout(STOP_GRACE, proc.wait()).await {
            Ok(status) => status,
            Err(_) => {
                proc.signal(rustix::process::Signal::KILL);
                timeout(KILL_WAIT, proc.wait()).await.ok().flatten()
            }
        };
        proc.exit_verified(status)
    };
    let (post_result, gone) = tokio::join!(post, teardown);
    if !gone {
        return Err(OpenCodeCatalogError::Uncertain);
    }
    if let Some(observed) = post_result {
        match observed {
            Ok(observed) if observed == before_database => {}
            Ok(_) => result = Err(OpenCodeCatalogError::Stale),
            Err(error) => result = Err(error),
        }
    }
    if cancel_requested(&mut cancel) {
        result = Err(OpenCodeCatalogError::Uncertain);
    }
    let final_database = if result.is_ok() {
        if cancel_requested(&mut cancel) {
            result = Err(OpenCodeCatalogError::Uncertain);
            None
        } else {
            match observe_database(root_path).await {
                Ok(observed) => Some(observed),
                Err(_) => {
                    result = Err(OpenCodeCatalogError::Stale);
                    None
                }
            }
        }
    } else {
        None
    };
    if result.is_ok() && cancel_requested(&mut cancel) {
        return Err(OpenCodeCatalogError::Uncertain);
    }
    let (models, connection_witness, final_database) = match result {
        Ok((models, connection_witness)) => {
            let Some(final_database) = final_database else {
                return Err(OpenCodeCatalogError::Stale);
            };
            if final_database != before_database {
                return Err(OpenCodeCatalogError::Stale);
            }
            (models, connection_witness, final_database)
        }
        Err(error) => return Err(error),
    };
    let witness = if profile.layout.worker() {
        connection_witness
    } else {
        format!(
            "{}:{}",
            connection_witness,
            database_witness_suffix(final_database)
        )
    };
    let database = if final_database.present {
        PrimaryDatabaseIdentity::Present {
            dev: final_database.dev,
            ino: final_database.ino,
        }
    } else {
        PrimaryDatabaseIdentity::Absent
    };
    Ok(PreparedOpenCodeCatalog {
        models,
        connection_witness: witness,
        database,
    })
}

#[cfg(test)]
mod tests {
    use super::super::process::{PROBE_SPAWN_ATTEMPT_HOOK, ProbeSpawnAttemptHook};
    use super::*;
    use std::{
        os::unix::fs::PermissionsExt as _,
        sync::{
            Arc, Mutex,
            atomic::{AtomicUsize, Ordering},
        },
    };
    use tokio::{io::unix::AsyncFd, net::UnixDatagram, sync::oneshot};

    fn row(id: &str) -> Value {
        json!({
            "id": id,
            "providerID": "opencode-go",
            "name": id,
            "enabled": true,
            "status": "active",
        })
    }

    #[test]
    fn bounded_line_rejects_oversize_and_unterminated_without_allocation() {
        let mut line = Vec::new();
        assert_eq!(
            append_bounded_chunk(&mut line, b"no newline", MAX_READY_LINE),
            Ok((10, false))
        );
        assert_eq!(
            append_bounded_chunk(&mut line, b"", MAX_READY_LINE),
            Err(())
        );

        let mut line = Vec::new();
        let oversized = vec![b'x'; MAX_READY_LINE + 1];
        assert_eq!(
            append_bounded_chunk(&mut line, &oversized, MAX_READY_LINE),
            Err(())
        );
        assert!(line.is_empty(), "oversize chunk must not be copied");

        let mut line = Vec::new();
        assert_eq!(append_bounded_chunk(&mut line, b"{}", 16), Ok((2, false)));
        assert_eq!(append_bounded_chunk(&mut line, b"\n", 16), Ok((1, true)));
        assert_eq!(line, b"{}\n");
    }

    #[tokio::test]
    async fn wait_proven_does_not_treat_wait_error_as_exit() {
        assert!(!wait_proven::<()>(Ok(Err(std::io::Error::other(
            "synthetic wait error"
        )))));
        let timed_out = tokio::time::timeout(
            Duration::ZERO,
            std::future::pending::<std::io::Result<()>>(),
        )
        .await;
        assert!(!wait_proven(timed_out));
    }

    #[test]
    fn parser_rejects_duplicate_or_malformed_go_evidence() {
        let one = json!({"data": [row("deepseek-v4.1-flash")]});
        let parsed = models_value_to_go_models(&one).unwrap();
        assert_eq!(
            parsed
                .iter()
                .map(|model| model.model.as_str())
                .collect::<Vec<_>>(),
            vec!["opencode-go/deepseek-v4.1-flash"]
        );
        assert_eq!(parsed[0].efforts, vec!["default"]);
        assert_eq!(parsed[0].default_effort, "default");
        let duplicate = json!({"data": [row("deepseek-v4.1-flash"), row("deepseek-v4.1-flash")]});
        assert_eq!(
            models_value_to_go_models(&duplicate),
            Err(OpenCodeCatalogError::Uncertain)
        );
        assert_eq!(
            models_value_to_go_models(&json!({"data": [{"providerID": "opencode-go"}]})),
            Err(OpenCodeCatalogError::Uncertain)
        );
        assert_eq!(
            models_value_to_go_models(&json!({"data": ["bad"]})),
            Err(OpenCodeCatalogError::Uncertain)
        );
        let disabled =
            json!({"data": [{"id": "x", "providerID": "opencode-go", "enabled": false}]});
        assert_eq!(models_value_to_go_models(&disabled), Ok(Vec::new()));
        let other = json!({"id": "zen", "providerID": "opencode", "enabled": true});
        let mixed = json!({"data": [other, row("deepseek-v4.1-flash")]});
        assert_eq!(
            models_value_to_go_models(&mixed)
                .unwrap()
                .iter()
                .map(|model| model.model.as_str())
                .collect::<Vec<_>>(),
            vec!["opencode-go/deepseek-v4.1-flash"]
        );
    }

    #[test]
    fn parser_reports_exact_variants_and_native_default_without_inventing_others() {
        let mut with_variants = row("deepseek-v4.1-flash");
        with_variants["variants"] = json!([
            {"id": "high", "settings": {"reasoningEffort": "high"}},
            {"id": "low", "settings": {"reasoningEffort": "low"}}
        ]);
        let parsed = models_value_to_go_models(&json!({"data": [with_variants]})).unwrap();
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].model, "opencode-go/deepseek-v4.1-flash");
        assert_eq!(parsed[0].efforts, vec!["default", "high", "low"]);
        assert_eq!(parsed[0].default_effort, "default");

        for bad_variants in [
            json!("not-an-array"),
            json!(["not-an-object"]),
            json!([{"id": ""}]),
            json!([{"id": "bad*effort"}]),
            json!([{"id": "low"}, {"id": "low"}]),
        ] {
            let mut bad = row("deepseek-v4.1-flash");
            bad["variants"] = bad_variants;
            assert_eq!(
                models_value_to_go_models(&json!({"data": [bad]})),
                Err(OpenCodeCatalogError::Uncertain)
            );
        }
    }
    #[test]
    fn primary_database_observation_tracks_presence_and_inode_only() {
        let root = tempfile::tempdir().unwrap();
        assert_eq!(
            observe_database_sync(root.path()).unwrap(),
            DatabaseObservation {
                present: false,
                dev: 0,
                ino: 0
            }
        );
        let dir = root.path().join(".local/share/opencode");
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&dir)
            .unwrap();
        let database = dir.join("opencode.db");
        fs::File::create(&database).unwrap();
        let first = observe_database_sync(root.path()).unwrap();
        assert!(first.present);
        fs::write(&database, b"ordinary same-inode write").unwrap();
        assert_eq!(observe_database_sync(root.path()).unwrap(), first);
        let replacement = dir.join("opencode.db.replace");
        fs::File::create(&replacement).unwrap();
        fs::rename(&replacement, &database).unwrap();
        let replaced = observe_database_sync(root.path()).unwrap();
        assert!(replaced.present);
        assert_ne!(replaced, first);
        assert_ne!(
            database_witness_suffix(first),
            database_witness_suffix(replaced)
        );
        assert_ne!(
            database_witness_suffix(first),
            database_witness_suffix(DatabaseObservation {
                present: false,
                dev: 0,
                ino: 0
            })
        );
        fs::remove_file(&database).unwrap();
        std::os::unix::fs::symlink(&replacement, &database).unwrap();
        assert_eq!(
            observe_database_sync(root.path()),
            Err(OpenCodeCatalogError::Stale)
        );
    }
    struct ProbeFixture {
        _dir: tempfile::TempDir,
        root: PathBuf,
        work: PathBuf,
        cfg: OpenCodeConfig,
    }

    #[derive(Default)]
    struct NativeProbeTestHooks {
        database: Option<DatabaseObservationHook>,
        spawn_attempt: Option<Box<ProbeSpawnAttemptHook>>,
    }

    impl ProbeFixture {
        fn new(body: &str) -> Self {
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path().join("root");
            let work = dir.path().join("work");
            let bin = root.join("bin");
            for path in [&root, &work, &bin] {
                fs::DirBuilder::new().mode(0o700).create(path).unwrap();
            }
            let executable = bin.join("opencode");
            fs::write(&executable, body).unwrap();
            fs::set_permissions(&executable, fs::Permissions::from_mode(0o700)).unwrap();
            let cfg = OpenCodeConfig {
                executable,
                ..Default::default()
            };
            Self {
                _dir: dir,
                root,
                work,
                cfg,
            }
        }

        async fn probe(
            &self,
            receiver: watch::Receiver<bool>,
            hooks: NativeProbeTestHooks,
        ) -> Result<PreparedOpenCodeCatalog, OpenCodeCatalogError> {
            let probe = async {
                let profile = crate::machine::go_native::NativeProfile {
                    root: self.root.clone(),
                    harness: "opencode".into(),
                    profile_name: "main".into(),
                    revision: Uuid::new_v4().to_string(),
                    usage_source: "main".into(),
                    native_profile_id: Uuid::new_v4().to_string(),
                    root_identity: None,
                    usable: true,
                    layout: Default::default(),
                    pin: None,
                };
                let probe = probe_prepared_models(&self.cfg, &profile, &self.work, receiver);
                match hooks.spawn_attempt {
                    Some(hook) => PROBE_SPAWN_ATTEMPT_HOOK.scope(hook, probe).await,
                    None => probe.await,
                }
            };
            match hooks.database {
                Some(hook) => DATABASE_OBSERVATION_HOOK.scope(hook, probe).await,
                None => probe.await,
            }
        }
    }

    const MARKER_CLI: &str = "#!/bin/sh\necho spawned > \"$HOME/spawned-marker\"\nexit 0\n";

    #[tokio::test]
    async fn closed_cancel_before_probe_does_not_spawn_cli() {
        let fixture = ProbeFixture::new(MARKER_CLI);
        let (cancel, receiver) = watch::channel(false);
        drop(cancel);
        let result = fixture
            .probe(receiver, NativeProbeTestHooks::default())
            .await;
        assert_eq!(result.err(), Some(OpenCodeCatalogError::Uncertain));
        assert!(
            !fixture.root.join("spawned-marker").exists(),
            "closed/canceled probe spawned CLI after cancellation"
        );
    }

    #[tokio::test]
    async fn closed_cancel_during_pre_spawn_database_observation_does_not_attempt_spawn() {
        let fixture = ProbeFixture::new(MARKER_CLI);
        let (cancel, receiver) = watch::channel(false);
        let cancel = Mutex::new(Some(cancel));
        let result = fixture
            .probe(
                receiver,
                NativeProbeTestHooks {
                    database: Some(Arc::new(move || {
                        drop(cancel.lock().unwrap().take().unwrap())
                    })),
                    spawn_attempt: Some(Box::new(|_| panic!("closed probe attempted spawn"))),
                },
            )
            .await;
        assert_eq!(result.err(), Some(OpenCodeCatalogError::Uncertain));
        assert!(fixture.work.join("cwd").is_dir());
        assert!(!fixture.root.join("spawned-marker").exists());
    }

    async fn check_busy_executable(cancel_after_error: bool) {
        let fixture = ProbeFixture::new(MARKER_CLI);
        let executable_writer = fs::OpenOptions::new()
            .write(true)
            .open(&fixture.cfg.executable)
            .unwrap();
        let writer = Mutex::new(Some(executable_writer));
        let (cancel, receiver) = watch::channel(false);
        let attempts = Arc::new(Mutex::new(Vec::new()));
        let observed_attempts = attempts.clone();
        let attempt_hook: Box<ProbeSpawnAttemptHook> = Box::new(move |result| {
            let error = result.as_ref().err().map(std::io::Error::kind);
            observed_attempts.lock().unwrap().push(error);
            if let Some(writer) = writer.lock().unwrap().take() {
                assert_eq!(error, Some(std::io::ErrorKind::ExecutableFileBusy));
                if cancel_after_error {
                    cancel.send(true).unwrap();
                }
                // Держим файл открытым на запись ровно до ошибки первого запуска.
                drop(writer);
            }
        });
        let result = fixture
            .probe(
                receiver,
                NativeProbeTestHooks {
                    spawn_attempt: Some(attempt_hook),
                    ..Default::default()
                },
            )
            .await;
        assert_eq!(result.err(), Some(OpenCodeCatalogError::Uncertain));
        let attempts = attempts.lock().unwrap();
        let spawned = fixture.root.join("spawned-marker").exists();
        println!(
            "cancel after ETXTBSY={cancel_after_error}, attempts={attempts:?}, CLI ran={spawned}"
        );
        assert_eq!(
            attempts.as_slice(),
            [Some(std::io::ErrorKind::ExecutableFileBusy)],
            "native probe must spend at most one spawn attempt"
        );
        assert!(!spawned, "native probe started the CLI after ETXTBSY");
    }

    #[tokio::test]
    async fn busy_executable_is_attempted_once_per_native_probe() {
        check_busy_executable(false).await;
    }

    #[tokio::test]
    async fn busy_executable_is_never_retried_after_native_probe_cancellation() {
        check_busy_executable(true).await;
    }

    async fn check_post_model_database_observation(cancel_while_held: bool) {
        use rustix::process::{Pid, PidfdFlags, pidfd_open};

        let cli = include_str!("../../../tests/go_native_catalog/cli.py");
        let eof = "                break\n            server.handle_request()";
        assert_eq!(cli.matches(eof).count(), 1);
        let fixture = ProbeFixture::new(&cli.replace(
            eof,
            concat!(
                "                if sys.stdin in readable:\n",
                "                    record(\"native-test-stdin-eof\")\n",
                "                break\n",
                "            server.handle_request()",
            ),
        ));
        fs::write(fixture.root.join("store-path"), "").unwrap();
        fs::write(fixture.root.join("fixture-login"), "ready-main").unwrap();
        let calls_path = fixture.root.join("calls.jsonl");
        fs::write(&calls_path, "").unwrap();
        let database_dir = fixture.root.join(".local/share/opencode");
        fs::create_dir_all(&database_dir).unwrap();
        let database_file = database_dir.join("opencode.db");
        fs::write(&database_file, "synthetic DB identity").unwrap();
        let metadata = fs::metadata(database_file).unwrap();
        let expected_database = PrimaryDatabaseIdentity::Present {
            dev: metadata.dev(),
            ino: metadata.ino(),
        };

        let calls = Arc::new(AtomicUsize::new(0));
        let (entered_tx, entered_rx) = oneshot::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let calls_hook = Arc::clone(&calls);
        let entered_tx = Mutex::new(Some(entered_tx));
        let release_rx = Mutex::new(release_rx);
        let database = Arc::new(move || {
            if calls_hook.fetch_add(1, Ordering::SeqCst) + 1 == 2 {
                if let Some(tx) = entered_tx.lock().unwrap().take() {
                    let _ = tx.send(());
                }
                let _ = release_rx.lock().unwrap().recv();
            }
        });

        let (child_tx, child_rx) = oneshot::channel();
        let child_tx = Mutex::new(Some(child_tx));
        let spawn_attempt = Box::new(move |result: &std::io::Result<Child>| {
            let pid = result.as_ref().unwrap().id().unwrap();
            let pid = Pid::from_raw(i32::try_from(pid).unwrap()).unwrap();
            let fd = pidfd_open(pid, PidfdFlags::empty()).unwrap();
            child_tx.lock().unwrap().take().unwrap().send(fd).unwrap();
        });
        let hooks = NativeProbeTestHooks {
            database: Some(database),
            spawn_attempt: Some(spawn_attempt),
        };
        let (cancel, receiver) = watch::channel(false);
        let mut task = tokio::spawn(async move { fixture.probe(receiver, hooks).await });
        timeout(Duration::from_secs(10), entered_rx)
            .await
            .expect("post-model observation entered its gate")
            .unwrap();
        // AsyncFd владеет pidfd до закрытия, а register требует unsafe.
        #[expect(deprecated)]
        let child_exit = AsyncFd::new(child_rx.await.unwrap()).unwrap();
        if cancel_while_held {
            cancel.send(true).unwrap();
            assert!(
                timeout(Duration::from_millis(50), &mut task).await.is_err(),
                "probe returned before joining the blocking observation"
            );
        }
        let exited_while_held = timeout(Duration::from_secs(5), child_exit.readable())
            .await
            .is_ok_and(|ready| ready.is_ok());
        assert!(!task.is_finished(), "probe must own the held observation");
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        let eof_while_held = fs::read_to_string(calls_path)
            .unwrap()
            .contains("\"op\": \"native-test-stdin-eof\"");
        release_tx.send(()).unwrap();
        let result = timeout(Duration::from_secs(10), task)
            .await
            .expect("probe finished after observation release")
            .unwrap();
        if cancel_while_held {
            assert_eq!(result.err(), Some(OpenCodeCatalogError::Uncertain));
            assert_eq!(
                calls.load(Ordering::SeqCst),
                2,
                "cancellation started another observation instead of joining the first"
            );
        } else {
            let prepared = result.expect("stable DB with joined teardown must remain Ready");
            assert_eq!(prepared.models.len(), 1);
            assert_eq!(prepared.models[0].model, "opencode-go/opencode-fixture");
            assert_eq!(prepared.database, expected_database);
            assert_eq!(calls.load(Ordering::SeqCst), 3);
        }
        assert!(
            eof_while_held && exited_while_held,
            "expected stdin EOF and CLI exit while post-model metadata was held (canceled={cancel_while_held}, EOF={eof_while_held}, exit={exited_while_held})"
        );
    }

    #[tokio::test]
    async fn canceled_post_model_database_observation_joins_while_child_exits() {
        check_post_model_database_observation(true).await;
    }

    #[tokio::test]
    async fn post_model_database_observation_joins_while_child_exits() {
        check_post_model_database_observation(false).await;
    }

    fn trigger_cancel(sender: &Mutex<Option<watch::Sender<bool>>>, closed: bool) {
        if closed {
            *sender.lock().unwrap() = None;
        } else {
            sender.lock().unwrap().as_ref().unwrap().send(true).unwrap();
        }
    }

    fn cli_with_eof_signal() -> String {
        let cli = include_str!("../../../tests/go_native_catalog/cli.py");
        let eof = "                break\n            server.handle_request()";
        assert_eq!(cli.matches(eof).count(), 1);
        cli.replace(
            eof,
            concat!(
                "                if sys.stdin in readable:\n",
                "                    signal_socket = socket.socket(socket.AF_UNIX, socket.SOCK_DGRAM)\n",
                "                    signal_socket.sendto(b\"eof\", str(home / \"stdin-eof.sock\"))\n",
                "                    signal_socket.close()\n",
                "                    select.select([], [], [])\n",
                "                break\n",
                "            server.handle_request()"
            ),
        )
    }

    #[tokio::test]
    async fn canceled_during_pre_spawn_database_observation_does_not_attempt_spawn() {
        let fixture = ProbeFixture::new(MARKER_CLI);
        let (cancel, receiver) = watch::channel(false);
        let cancel = Mutex::new(Some(cancel));
        let result = fixture
            .probe(
                receiver,
                NativeProbeTestHooks {
                    database: Some(Arc::new(move || {
                        if let Some(cancel) = cancel.lock().unwrap().take() {
                            cancel.send(true).unwrap();
                        }
                    })),
                    spawn_attempt: Some(Box::new(|_| panic!("canceled probe attempted spawn"))),
                },
            )
            .await;
        assert_eq!(result.err(), Some(OpenCodeCatalogError::Uncertain));
        assert!(fixture.work.join("cwd").is_dir());
        assert!(!fixture.root.join("spawned-marker").exists());
    }

    async fn check_cancel_before_final_database(closed: bool) {
        let fixture = ProbeFixture::new(&cli_with_eof_signal());
        let root = fixture.root.clone();
        let socket_path = root.join("stdin-eof.sock");
        let socket = UnixDatagram::bind(&socket_path).unwrap();
        fs::write(fixture.root.join("store-path"), "").unwrap();
        fs::write(fixture.root.join("fixture-login"), "ready-main").unwrap();
        fs::write(fixture.root.join("calls.jsonl"), "").unwrap();
        let database_dir = fixture.root.join(".local/share/opencode");
        fs::create_dir_all(&database_dir).unwrap();
        fs::write(database_dir.join("opencode.db"), "synthetic DB identity").unwrap();

        let calls = Arc::new(AtomicUsize::new(0));
        let (entered_tx, entered_rx) = oneshot::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let calls_hook = Arc::clone(&calls);
        let entered_tx = Mutex::new(Some(entered_tx));
        let release_rx = Mutex::new(Some(release_rx));
        let database = Arc::new(move || {
            if calls_hook.fetch_add(1, Ordering::SeqCst) + 1 == 2 {
                if let Some(tx) = entered_tx.lock().unwrap().take() {
                    let _ = tx.send(());
                }
                if let Some(rx) = release_rx.lock().unwrap().take() {
                    let _ = rx.recv();
                }
            }
        });
        let pid_slot = Arc::new(Mutex::new(None));
        let pid_hook = Arc::clone(&pid_slot);
        let spawn_attempt: Box<ProbeSpawnAttemptHook> =
            Box::new(move |result: &std::io::Result<Child>| {
                *pid_hook.lock().unwrap() = result.as_ref().ok().and_then(|child| child.id());
            });
        let hooks = NativeProbeTestHooks {
            database: Some(database),
            spawn_attempt: Some(spawn_attempt),
        };
        let (cancel, receiver) = watch::channel(false);
        let cancel = Mutex::new(Some(cancel));
        let task = tokio::spawn(async move { fixture.probe(receiver, hooks).await });
        timeout(Duration::from_secs(10), entered_rx)
            .await
            .expect("post-model observation entered")
            .unwrap();
        let mut signal = [0u8; 16];
        let count = timeout(Duration::from_secs(10), socket.recv(&mut signal))
            .await
            .expect("child observed stdin EOF")
            .unwrap();
        assert_eq!(&signal[..count], b"eof");
        trigger_cancel(&cancel, closed);
        release_tx.send(()).unwrap();
        let result = timeout(Duration::from_secs(10), task)
            .await
            .expect("probe finished after releasing metadata")
            .unwrap();
        assert_eq!(result.err(), Some(OpenCodeCatalogError::Uncertain));
        assert_eq!(
            calls.load(Ordering::SeqCst),
            2,
            "final database metadata started after cancellation (closed={closed})"
        );
        let pid = pid_slot.lock().unwrap().expect("spawn observed");
        let pid = rustix::process::Pid::from_raw(i32::try_from(pid).unwrap()).unwrap();
        assert!(
            matches!(
                rustix::process::test_kill_process(pid),
                Err(rustix::io::Errno::SRCH)
            ),
            "child was not reaped after forced cleanup (closed={closed})"
        );
    }

    #[tokio::test]
    async fn closed_before_final_database_metadata_skips_final_observation_and_reaps_child() {
        check_cancel_before_final_database(true).await;
    }

    #[tokio::test]
    async fn canceled_before_final_database_metadata_skips_final_observation_and_reaps_child() {
        check_cancel_before_final_database(false).await;
    }

    #[tokio::test]
    async fn canceled_final_database_observation_joins_after_child_teardown() {
        use rustix::process::{Pid, test_kill_process};

        let fixture = ProbeFixture::new(include_str!("../../../tests/go_native_catalog/cli.py"));
        fs::write(fixture.root.join("store-path"), "").unwrap();
        fs::write(fixture.root.join("fixture-login"), "ready-main").unwrap();
        fs::write(fixture.root.join("calls.jsonl"), "").unwrap();
        let database_dir = fixture.root.join(".local/share/opencode");
        fs::create_dir_all(&database_dir).unwrap();
        fs::write(database_dir.join("opencode.db"), "synthetic DB identity").unwrap();

        let calls = Arc::new(AtomicUsize::new(0));
        let (entered_tx, entered_rx) = oneshot::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let calls_hook = Arc::clone(&calls);
        let entered_tx = Mutex::new(Some(entered_tx));
        let release_rx = Mutex::new(Some(release_rx));
        let database = Arc::new(move || {
            if calls_hook.fetch_add(1, Ordering::SeqCst) + 1 == 3 {
                if let Some(tx) = entered_tx.lock().unwrap().take() {
                    let _ = tx.send(());
                }
                if let Some(rx) = release_rx.lock().unwrap().take() {
                    let _ = rx.recv();
                }
            }
        });
        let pid_slot = Arc::new(Mutex::new(None));
        let pid_hook = Arc::clone(&pid_slot);
        let spawn_attempt: Box<ProbeSpawnAttemptHook> =
            Box::new(move |result: &std::io::Result<Child>| {
                *pid_hook.lock().unwrap() = result.as_ref().ok().and_then(|child| child.id());
            });
        let hooks = NativeProbeTestHooks {
            database: Some(database),
            spawn_attempt: Some(spawn_attempt),
        };
        let (cancel, receiver) = watch::channel(false);
        let mut task = tokio::spawn(async move { fixture.probe(receiver, hooks).await });
        timeout(Duration::from_secs(10), entered_rx)
            .await
            .expect("final observation entered")
            .unwrap();
        let pid = pid_slot.lock().unwrap().expect("spawn observed");
        let pid = Pid::from_raw(i32::try_from(pid).unwrap()).unwrap();
        assert!(
            matches!(test_kill_process(pid), Err(rustix::io::Errno::SRCH)),
            "final metadata began before child teardown finished"
        );
        cancel.send(true).unwrap();
        assert!(
            timeout(Duration::from_millis(50), &mut task).await.is_err(),
            "probe returned before joining the final blocking observation"
        );
        assert_eq!(calls.load(Ordering::SeqCst), 3);
        release_tx.send(()).unwrap();
        let result = timeout(Duration::from_secs(10), task)
            .await
            .expect("probe finished after final observation release")
            .unwrap();
        assert_eq!(result.err(), Some(OpenCodeCatalogError::Uncertain));
        assert_eq!(
            calls.load(Ordering::SeqCst),
            3,
            "cancellation started another observation"
        );
    }
}
