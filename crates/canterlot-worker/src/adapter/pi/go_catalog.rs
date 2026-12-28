//! Проба каталога именованного профиля Pi без выбранной модели и без хода.
//!
//! CLI запускается в той же приватной tmpfs-проекции и под тем же durable
//! guard, что основной именованный ход, но без `prompt`, без MCP и без сети:
//! получает `get_available_models`, для каждой Go-модели сверяет личность
//! `set_model` и `get_state`, затем читает её уровни усилий.

use std::{
    collections::BTreeSet,
    ffi::OsString,
    fs,
    future::Future,
    os::unix::fs::{DirBuilderExt as _, MetadataExt as _},
    path::{Path, PathBuf},
    pin::Pin,
    process::Stdio,
    time::Duration,
};

use canterlot_proto::go_declarations::{
    MAX_DECLARED_MODELS, valid_launch_effort, valid_launch_model,
};
use canterlot_proto::worker::v1::GoLaunchModel;
use serde_json::Value;
use tokio::{
    io::{AsyncBufRead, AsyncBufReadExt, AsyncWriteExt, BufReader},
    process::{Child, ChildStdin, ChildStdout, Command},
    sync::watch,
    time::{Instant, timeout},
};
use uuid::Uuid;

use crate::{
    adapter::pi::{assets::write_assets, go_profile::GoProfileProjection, launch_command, resolve},
    config::PiConfig,
    containment::{Member, signal_member, start_ticks},
    go_profiles::{GoProfileError, GoProfiles},
    machine::go_native::{PI_PROBE_DIR, validate_nested_paths},
};

const MAX_RPC_LINE: usize = 1024 * 1024;
const PROBE_DEADLINE: Duration = Duration::from_secs(30);
const STOP_GRACE: Duration = Duration::from_secs(2);
const KILL_WAIT: Duration = Duration::from_secs(2);
const RPC_ID: &str = "canterlot_go_catalog";
const GO_PROVIDER: &str = "opencode-go";

/// Единый срок пробы. В тестах время фиксировано, без чтения стеновых часов.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ProbeDeadline {
    System(Instant),
    #[cfg(test)]
    Fixed(Duration),
}

impl ProbeDeadline {
    fn after(duration: Duration) -> Self {
        Self::System(Instant::now() + duration)
    }

    fn remaining(self) -> Result<Duration, PiCatalogError> {
        let remaining = match self {
            Self::System(at) => at.saturating_duration_since(Instant::now()),
            #[cfg(test)]
            Self::Fixed(remaining) => remaining,
        };
        if remaining.is_zero() {
            Err(PiCatalogError::Uncertain)
        } else {
            Ok(remaining)
        }
    }
}

/// Типизированный отказ пробы Pi; наружу не выходят пути, ключи и ответы CLI.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PiCatalogError {
    Missing,
    Stale,
    Uncertain,
    PrivateTmpfsRequired,
}

impl PiCatalogError {
    pub fn code(self) -> &'static str {
        match self {
            Self::Missing => "go_catalog_pi_missing",
            Self::Stale => "go_catalog_pi_stale",
            Self::Uncertain => "go_catalog_pi_uncertain",
            Self::PrivateTmpfsRequired => "go_profile_private_tmpfs_required",
        }
    }
}

fn map_profile_error(error: GoProfileError) -> PiCatalogError {
    match error {
        GoProfileError::NotFound
        | GoProfileError::RevisionStale
        | GoProfileError::RotationBusy
        | GoProfileError::SourceMissing
        | GoProfileError::SourceChanged
        | GoProfileError::SourceLinked
        | GoProfileError::SourceOverpermissive => PiCatalogError::Stale,
        _ => PiCatalogError::Uncertain,
    }
}

struct ProbeWork(PathBuf);

impl Drop for ProbeWork {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn private_work_dir(data_dir: &Path) -> Result<ProbeWork, PiCatalogError> {
    let path = data_dir.join(format!("go-catalog-pi-{}", Uuid::now_v7().simple()));
    fs::DirBuilder::new()
        .mode(0o700)
        .create(&path)
        .map_err(|_| PiCatalogError::Uncertain)?;
    Ok(ProbeWork(path))
}

struct ProbeProcess {
    child: Option<Child>,
    stdout: Option<BufReader<ChildStdout>>,
    stdin: Option<ChildStdin>,
    member: Option<Member>,
}

fn wait_proven<T>(result: Result<std::io::Result<T>, tokio::time::error::Elapsed>) -> bool {
    matches!(result, Ok(Ok(_)))
}

async fn wait_reaped(child: &mut Child, limit: Duration) -> bool {
    wait_proven(timeout(limit, child.wait()).await)
}

impl ProbeProcess {
    async fn stop(&mut self) -> bool {
        self.stdin.take();
        self.stdout.take();
        if self.child.is_none() {
            return true;
        }
        let reaped = if let Some(child) = self.child.as_mut() {
            wait_reaped(child, STOP_GRACE).await
        } else {
            false
        };
        if reaped {
            self.child.take();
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
        reaped
    }
}

impl Drop for ProbeProcess {
    fn drop(&mut self) {
        self.stdin.take();
        if let Some(member) = &self.member
            && self.child.is_some()
        {
            let _ = signal_member(member, rustix::process::Signal::KILL);
        }
    }
}

fn child_env(projection: &GoProfileProjection) -> Vec<(OsString, OsString)> {
    let parent: Vec<(OsString, OsString)> = std::env::vars_os().collect();
    projection.clean_env(&parent)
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

async fn read_line_bounded<R: AsyncBufRead + Unpin>(
    stdout: &mut R,
    deadline: ProbeDeadline,
) -> Result<Vec<u8>, PiCatalogError> {
    let mut line = Vec::new();
    loop {
        let remaining = deadline.remaining()?;
        let available = match timeout(remaining, stdout.fill_buf()).await {
            Ok(Ok(bytes)) => bytes,
            _ => return Err(PiCatalogError::Uncertain),
        };
        let (take, newline) = append_bounded_chunk(&mut line, available, MAX_RPC_LINE)
            .map_err(|()| PiCatalogError::Uncertain)?;
        stdout.consume(take);
        if newline {
            return Ok(line);
        }
    }
}

async fn read_response(
    proc: &mut ProbeProcess,
    id: &str,
    deadline: ProbeDeadline,
) -> Result<Value, PiCatalogError> {
    let Some(stdout) = proc.stdout.as_mut() else {
        return Err(PiCatalogError::Uncertain);
    };
    loop {
        let line = read_line_bounded(stdout, deadline).await?;
        let frame: Value = match serde_json::from_slice(&line) {
            Ok(frame) => frame,
            Err(_) => continue,
        };
        if frame.get("type").and_then(Value::as_str) != Some("response")
            || frame.get("id").and_then(Value::as_str) != Some(id)
        {
            continue;
        }
        if frame.get("success").and_then(Value::as_bool) != Some(true) {
            return Err(PiCatalogError::Uncertain);
        }
        return Ok(frame);
    }
}

async fn rpc_call(
    proc: &mut ProbeProcess,
    id: &str,
    kind: &str,
    body: Value,
    deadline: ProbeDeadline,
) -> Result<Value, PiCatalogError> {
    deadline.remaining()?;
    let Some(stdin) = proc.stdin.as_mut() else {
        return Err(PiCatalogError::Uncertain);
    };
    let mut frame = if body.is_object() {
        body
    } else {
        serde_json::json!({})
    };
    frame["id"] = serde_json::json!(id);
    frame["type"] = serde_json::json!(kind);
    let mut line = frame.to_string();
    line.push('\n');
    let remaining = deadline.remaining()?;
    timeout(remaining, async {
        stdin.write_all(line.as_bytes()).await?;
        stdin.flush().await
    })
    .await
    .map_err(|_| PiCatalogError::Uncertain)?
    .map_err(|_| PiCatalogError::Uncertain)?;
    read_response(proc, id, deadline).await
}

trait PiCatalogRpc {
    fn call<'a>(
        &'a mut self,
        id: &'a str,
        kind: &'a str,
        body: Value,
        deadline: ProbeDeadline,
    ) -> Pin<Box<dyn Future<Output = Result<Value, PiCatalogError>> + Send + 'a>>;
}

impl PiCatalogRpc for ProbeProcess {
    fn call<'a>(
        &'a mut self,
        id: &'a str,
        kind: &'a str,
        body: Value,
        deadline: ProbeDeadline,
    ) -> Pin<Box<dyn Future<Output = Result<Value, PiCatalogError>> + Send + 'a>> {
        Box::pin(rpc_call(self, id, kind, body, deadline))
    }
}

fn parse_levels_reply(reply: &Value) -> Result<Vec<String>, PiCatalogError> {
    let Some(levels) = reply.pointer("/data/levels").and_then(Value::as_array) else {
        return Err(PiCatalogError::Uncertain);
    };
    let mut result = std::collections::BTreeSet::new();
    for level in levels {
        let Some(level) = level.as_str() else {
            return Err(PiCatalogError::Uncertain);
        };
        if !valid_launch_effort(level) || !result.insert(level) {
            return Err(PiCatalogError::Uncertain);
        }
    }
    if result.is_empty() {
        return Err(PiCatalogError::Uncertain);
    }
    Ok(result.into_iter().map(str::to_owned).collect())
}

fn model_identity_matches(object: &Value, raw: &str) -> bool {
    object.get("provider").and_then(Value::as_str) == Some(GO_PROVIDER)
        && object.get("id").and_then(Value::as_str) == Some(raw)
}

fn parse_set_model_reply(reply: &Value, raw: &str) -> Result<(), PiCatalogError> {
    let Some(data) = reply.get("data") else {
        return Err(PiCatalogError::Uncertain);
    };
    if model_identity_matches(data, raw) {
        Ok(())
    } else {
        Err(PiCatalogError::Uncertain)
    }
}

fn parse_state_reply(reply: &Value, raw: &str) -> Result<String, PiCatalogError> {
    let Some(model) = reply.pointer("/data/model") else {
        return Err(PiCatalogError::Uncertain);
    };
    if !model_identity_matches(model, raw) {
        return Err(PiCatalogError::Uncertain);
    }
    let Some(level) = reply.pointer("/data/thinkingLevel").and_then(Value::as_str) else {
        return Err(PiCatalogError::Uncertain);
    };
    if !valid_launch_effort(level) {
        return Err(PiCatalogError::Uncertain);
    }
    Ok(level.to_owned())
}

async fn probe_rpc_with<R: PiCatalogRpc>(
    rpc: &mut R,
    deadline: ProbeDeadline,
) -> Result<Vec<GoLaunchModel>, PiCatalogError> {
    deadline.remaining()?;
    let models_reply = rpc
        .call(
            &format!("{RPC_ID}_models_1"),
            "get_available_models",
            Value::Null,
            deadline,
        )
        .await?;
    let models = parse_models_reply(&models_reply)?;
    if models.len() > MAX_DECLARED_MODELS {
        return Err(PiCatalogError::Uncertain);
    }
    let mut detailed = Vec::with_capacity(models.len());
    for (index, model) in models.into_iter().enumerate() {
        deadline.remaining()?;
        let raw = model
            .strip_prefix("opencode-go/")
            .ok_or(PiCatalogError::Uncertain)?;
        let set_reply = rpc
            .call(
                &format!("{RPC_ID}_set_{index}"),
                "set_model",
                serde_json::json!({"provider": GO_PROVIDER, "modelId": raw}),
                deadline,
            )
            .await?;
        parse_set_model_reply(&set_reply, raw)?;
        let state_reply = rpc
            .call(
                &format!("{RPC_ID}_state_{index}"),
                "get_state",
                Value::Null,
                deadline,
            )
            .await?;
        let default_effort = parse_state_reply(&state_reply, raw)?;
        let levels_reply = rpc
            .call(
                &format!("{RPC_ID}_levels_{index}"),
                "get_available_thinking_levels",
                Value::Null,
                deadline,
            )
            .await?;
        let efforts = parse_levels_reply(&levels_reply)?;
        if !efforts.iter().any(|known| known == &default_effort) {
            return Err(PiCatalogError::Uncertain);
        }
        detailed.push(GoLaunchModel {
            model,
            efforts,
            default_effort,
        });
    }
    detailed.sort_by(|a, b| a.model.cmp(&b.model));
    Ok(detailed)
}

async fn probe_rpc(proc: &mut ProbeProcess) -> Result<Vec<GoLaunchModel>, PiCatalogError> {
    probe_rpc_with(proc, ProbeDeadline::after(PROBE_DEADLINE)).await
}

fn parse_models_reply(reply: &Value) -> Result<Vec<String>, PiCatalogError> {
    let Some(models) = reply.pointer("/data/models").and_then(Value::as_array) else {
        return Err(PiCatalogError::Uncertain);
    };
    let mut result = BTreeSet::new();
    for model in models {
        let Some(object) = model.as_object() else {
            return Err(PiCatalogError::Uncertain);
        };
        let Some(provider) = object.get("provider").and_then(Value::as_str) else {
            return Err(PiCatalogError::Uncertain);
        };
        let Some(id) = object.get("id").and_then(Value::as_str) else {
            return Err(PiCatalogError::Uncertain);
        };
        if provider != GO_PROVIDER {
            continue;
        }
        let qualified = format!("{GO_PROVIDER}/{id}");
        if !valid_launch_model(&qualified)
            || result.contains(&qualified)
            || result.len() >= MAX_DECLARED_MODELS
        {
            // Повтор, переполнение или порча записи Go — противоречивое доказательство.
            return Err(PiCatalogError::Uncertain);
        }
        result.insert(qualified);
    }
    if result.is_empty() {
        return Err(PiCatalogError::Uncertain);
    }
    Ok(result.into_iter().collect())
}

/// Получить полный список Go-моделей профиля у настоящего Pi.
/// Возвращает только публичные полные ID моделей; ключ остаётся на tmpfs.
pub async fn probe_named_models(
    cfg: &PiConfig,
    profiles: &GoProfiles,
    account: &str,
    profile_id: &str,
    binding_revision: &str,
    runtime_root: &Path,
    data_dir: &Path,
) -> Result<Vec<GoLaunchModel>, PiCatalogError> {
    let lease = profiles
        .acquire_pinned_nonblocking(account, profile_id, binding_revision)
        .map_err(map_profile_error)?;
    if !lease.harnesses().iter().any(|name| name == "pi") {
        return Err(PiCatalogError::Stale);
    }
    let key = lease
        .read_key_bounded_nonblocking()
        .map_err(map_profile_error)?;

    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_default();
    let env = |name: &str| std::env::var_os(name);
    let resolve_cfg = cfg.clone();
    let resolve_home = home.clone();
    let install = tokio::task::spawn_blocking(move || {
        let env = |name: &str| std::env::var_os(name);
        resolve(&resolve_cfg, &resolve_home, &env)
    })
    .await
    .map_err(|_| PiCatalogError::Uncertain)?
    .map_err(|error| match error {
        crate::adapter::pi::PiInstallError::NotFound(_) => PiCatalogError::Missing,
        _ => PiCatalogError::Uncertain,
    })?;
    if !super::version::supports_catalog(&install.version_label) {
        return Err(PiCatalogError::Uncertain);
    }
    let owner = crate::adapter::pi::owner_agent_dir(cfg, &home, &env);
    let work = private_work_dir(data_dir)?;
    let sessions = work.0.join("sessions");
    let workdir = work.0.join("work");
    for dir in [&sessions, &workdir] {
        fs::DirBuilder::new()
            .mode(0o700)
            .create(dir)
            .map_err(|_| PiCatalogError::Uncertain)?;
    }
    let projection = GoProfileProjection::create_for_probe(
        runtime_root,
        lease,
        &key,
        Uuid::now_v7(),
        1,
        sessions.clone(),
    )
    .map_err(|code| {
        if code == crate::adapter::pi::go_profile::PRIVATE_TMPFS_REQUIRED {
            PiCatalogError::PrivateTmpfsRequired
        } else {
            PiCatalogError::Uncertain
        }
    })?;
    projection
        .write_probe_agent_files(&owner)
        .map_err(|_| PiCatalogError::Uncertain)?;
    let assets = write_assets(&work.0.join("exec")).map_err(|_| PiCatalogError::Uncertain)?;
    let args: Vec<OsString> = vec![
        "--agent-dir".into(),
        projection.agent_dir().as_os_str().to_owned(),
        "--session-dir".into(),
        sessions.into_os_string(),
        "--no-session".into(),
        "--no-mcp".into(),
        "--no-approve".into(),
        "--no-context-files".into(),
    ];
    let clean = child_env(&projection);
    let mut projection = projection;
    projection.mark_spawn_started();
    let mut command: Command = launch_command(&install, &assets, &args);
    command
        .env_clear()
        .envs(clean.iter().map(|(k, v)| (k, v)))
        .env("CANTERLOT_PI_PACKAGE_DIR", &install.package_dir)
        .env("CANTERLOT_PI_CONTROL", &assets.control)
        .env("PI_OFFLINE", "1")
        .current_dir(&workdir)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .process_group(0);
    let child = command.spawn().map_err(|_| PiCatalogError::Uncertain)?;
    let pid = child.id().ok_or(PiCatalogError::Uncertain)?;
    let ticks = match start_ticks(pid) {
        Ok(ticks) if ticks != 0 => ticks,
        _ => {
            let mut proc = ProbeProcess {
                child: Some(child),
                stdout: None,
                stdin: None,
                member: None,
            };
            let _ = proc.stop().await;
            return Err(PiCatalogError::Uncertain);
        }
    };
    let member = Member {
        pid,
        start_ticks: ticks,
    };
    let mut proc = ProbeProcess {
        child: Some(child),
        stdout: None,
        stdin: None,
        member: Some(member),
    };
    // Забираем каналы у принадлежащего нам процесса перед RPC-обменом.
    let (inp, outp) = {
        let child = proc.child.as_mut().expect("child present");
        (child.stdin.take(), child.stdout.take())
    };
    proc.stdin = inp;
    proc.stdout = outp.map(BufReader::new);
    if projection.mark_cli(pid, ticks).is_err() {
        let _ = proc.stop().await;
        return Err(PiCatalogError::Uncertain);
    }
    let result = probe_rpc(&mut proc).await;
    let proven_exit = proc.stop().await;
    drop(proc);
    let result = if proven_exit {
        result
    } else {
        Err(PiCatalogError::Uncertain)
    };
    drop(projection);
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

/// Разрешённые родительские переменные нативного процесса до добавления
/// собственных путей профиля. Синтетическое окружение теста проходит здесь же.
pub(crate) fn native_parent_env(parent: &[(OsString, OsString)]) -> Vec<(OsString, OsString)> {
    parent
        .iter()
        .filter(|(name, value)| {
            if value.is_empty() {
                return false;
            }
            let key = name.to_string_lossy();
            matches!(
                key.as_ref(),
                "PATH"
                    | "USER"
                    | "LOGNAME"
                    | "LANG"
                    | "LANGUAGE"
                    | "TERM"
                    | "TZ"
                    | "CARGO_BUILD_JOBS"
            ) || key.starts_with("LC_")
        })
        .cloned()
        .collect()
}

pub(crate) fn lookup_env(entries: &[(OsString, OsString)], name: &str) -> Option<OsString> {
    entries
        .iter()
        .rev()
        .find(|(key, _)| key == name)
        .map(|(_, value)| value.clone())
}

pub(crate) fn native_pi_env(
    parent: &[(OsString, OsString)],
    root: &Path,
    agent_dir: &Path,
    tmp: &Path,
) -> Vec<(OsString, OsString)> {
    let mut env = native_parent_env(parent);
    let config_home = root.join(".config");
    let data_home = root.join(".local/share");
    let state_home = root.join(".local/state");
    let cache_home = root.join(".cache");
    env.extend([
        ("HOME".into(), root.as_os_str().to_owned()),
        ("XDG_CONFIG_HOME".into(), config_home.into_os_string()),
        ("XDG_DATA_HOME".into(), data_home.into_os_string()),
        ("XDG_STATE_HOME".into(), state_home.into_os_string()),
        ("XDG_CACHE_HOME".into(), cache_home.into_os_string()),
        ("TMPDIR".into(), tmp.as_os_str().to_owned()),
        (
            "PI_CODING_AGENT_DIR".into(),
            agent_dir.as_os_str().to_owned(),
        ),
        ("PI_OFFLINE".into(), "1".into()),
    ]);
    env
}

struct NativeDirs {
    cwd: PathBuf,
    tmp: PathBuf,
    exec: PathBuf,
    sessions: PathBuf,
}

fn prepare_native_dirs(work_dir: &Path) -> Result<NativeDirs, PiCatalogError> {
    let cwd = work_dir.join("cwd");
    let tmp = work_dir.join("tmp");
    let exec = work_dir.join("exec");
    let sessions = work_dir.join("sessions");
    for dir in [&cwd, &tmp, &exec, &sessions] {
        let mut builder = fs::DirBuilder::new();
        builder.mode(0o700);
        builder.create(dir).map_err(|_| PiCatalogError::Uncertain)?;
    }
    Ok(NativeDirs {
        cwd,
        tmp,
        exec,
        sessions,
    })
}

struct PreparedProbeAgent {
    dir: PathBuf,
    base: PathBuf,
}

impl Drop for PreparedProbeAgent {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
        let _ = fs::remove_dir(&self.base);
    }
}

fn private_dir_ok(path: &Path, euid: u32) -> bool {
    match fs::symlink_metadata(path) {
        Ok(meta) => {
            !meta.file_type().is_symlink()
                && meta.is_dir()
                && meta.uid() == euid
                && meta.mode() & 0o077 == 0
                && fs::canonicalize(path).ok().as_deref() == Some(path)
        }
        Err(_) => false,
    }
}

fn prepare_native_agent(root: &Path) -> Result<(PreparedProbeAgent, PathBuf), PiCatalogError> {
    if !validate_nested_paths("pi", root) {
        return Err(PiCatalogError::Stale);
    }
    let euid = rustix::process::geteuid().as_raw();
    let prepared = root.join(".pi/agent");
    match fs::symlink_metadata(&prepared) {
        Ok(meta) => {
            if meta.file_type().is_symlink()
                || !meta.is_dir()
                || meta.uid() != euid
                || fs::canonicalize(&prepared).ok().as_deref() != Some(prepared.as_path())
            {
                return Err(PiCatalogError::Stale);
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(_) => return Err(PiCatalogError::Uncertain),
    }
    let base = root.join(PI_PROBE_DIR);
    match fs::symlink_metadata(&base) {
        Ok(_) => {
            if !private_dir_ok(&base, euid) {
                return Err(PiCatalogError::Stale);
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            let mut builder = fs::DirBuilder::new();
            builder.mode(0o700);
            match builder.create(&base) {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(_) => return Err(PiCatalogError::Uncertain),
            }
            if !private_dir_ok(&base, euid) {
                return Err(PiCatalogError::Stale);
            }
        }
        Err(_) => return Err(PiCatalogError::Uncertain),
    }
    let probe = base.join(format!("p-{}", Uuid::now_v7().simple()));
    let mut builder = fs::DirBuilder::new();
    builder.mode(0o700);
    builder
        .create(&probe)
        .map_err(|_| PiCatalogError::Uncertain)?;
    let guard = PreparedProbeAgent {
        dir: probe.clone(),
        base,
    };
    let agent = probe.join("agent");
    let mut builder = fs::DirBuilder::new();
    builder.mode(0o700);
    builder
        .create(&agent)
        .map_err(|_| PiCatalogError::Uncertain)?;
    for name in ["auth.json", "models.json"] {
        let source = prepared.join(name);
        match fs::symlink_metadata(&source) {
            Ok(meta) => {
                if meta.file_type().is_symlink()
                    || !meta.is_file()
                    || meta.uid() != euid
                    || meta.nlink() != 1
                    || fs::canonicalize(&source).ok().as_deref() != Some(source.as_path())
                    || !source.starts_with(root)
                {
                    return Err(PiCatalogError::Stale);
                }
                std::os::unix::fs::symlink(&source, agent.join(name))
                    .map_err(|_| PiCatalogError::Uncertain)?;
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => return Err(PiCatalogError::Uncertain),
        }
    }
    Ok((guard, agent))
}

/// Проба нативного подготовленного профиля Pi: только изолированный каталог
/// агента под `pi_home`, без управляемой проекции и ключа опроса. Модели и их
/// уровни усилий проверяются существующим разбором RPC; пустой список входа
/// не выбирает ни одной модели.
pub(crate) async fn probe_prepared_models(
    cfg: &PiConfig,
    root: &Path,
    work_dir: &Path,
    cancel: watch::Receiver<bool>,
    isolated_home: bool,
) -> Result<Vec<GoLaunchModel>, PiCatalogError> {
    probe_prepared_models_with_env(cfg, root, work_dir, cancel, None, isolated_home).await
}

/// Проба с явным родительским окружением: синтетические переменные теста
/// подаются в ту же фильтрацию, что и окружение настоящего воркера.
pub(crate) async fn probe_prepared_models_with_env(
    cfg: &PiConfig,
    root: &Path,
    work_dir: &Path,
    mut cancel: watch::Receiver<bool>,
    parent_env: Option<Vec<(OsString, OsString)>>,
    isolated_home: bool,
) -> Result<Vec<GoLaunchModel>, PiCatalogError> {
    if cancel_requested(&mut cancel) {
        return Err(PiCatalogError::Uncertain);
    }
    let synthetic = parent_env.is_some();
    let raw_parent: Vec<(OsString, OsString)> =
        parent_env.unwrap_or_else(|| std::env::vars_os().collect());
    let resolve_env = if synthetic {
        native_parent_env(&raw_parent)
    } else {
        raw_parent.clone()
    };
    let resolve_home = if synthetic {
        root.to_path_buf()
    } else {
        lookup_env(&raw_parent, "HOME")
            .map(PathBuf::from)
            .unwrap_or_default()
    };
    let resolve_cfg = cfg.clone();
    let install = tokio::task::spawn_blocking(move || {
        let env = |name: &str| lookup_env(&resolve_env, name);
        resolve(&resolve_cfg, &resolve_home, &env)
    })
    .await
    .map_err(|_| PiCatalogError::Uncertain)?
    .map_err(|error| match error {
        crate::adapter::pi::PiInstallError::NotFound(_) => PiCatalogError::Missing,
        _ => PiCatalogError::Uncertain,
    })?;
    if !super::version::supports_catalog(&install.version_label) {
        return Err(PiCatalogError::Uncertain);
    }
    if cancel_requested(&mut cancel) {
        return Err(PiCatalogError::Uncertain);
    }
    let prepare_root = root.to_path_buf();
    let prepare_work = work_dir.to_path_buf();
    let prepared = tokio::task::spawn_blocking(move || {
        let (probe_agent, agent_dir) = prepare_native_agent(&prepare_root)?;
        let dirs = prepare_native_dirs(&prepare_work)?;
        let assets = write_assets(&dirs.exec).map_err(|_| PiCatalogError::Uncertain)?;
        Ok::<_, PiCatalogError>((probe_agent, agent_dir, dirs, assets))
    })
    .await
    .map_err(|_| PiCatalogError::Uncertain)?;
    let (probe_agent, agent_dir, dirs, assets) = prepared?;
    if cancel_requested(&mut cancel) {
        let _ = tokio::task::spawn_blocking(move || drop(probe_agent)).await;
        return Err(PiCatalogError::Uncertain);
    }
    let run = async {
        if cancel_requested(&mut cancel) {
            return Err(PiCatalogError::Uncertain);
        }
        let args: Vec<OsString> = vec![
            "--agent-dir".into(),
            agent_dir.as_os_str().to_owned(),
            "--session-dir".into(),
            dirs.sessions.as_os_str().to_owned(),
            "--no-session".into(),
            "--no-mcp".into(),
            "--no-approve".into(),
            "--no-context-files".into(),
        ];
        let home = if isolated_home { &dirs.tmp } else { root };
        let clean = native_pi_env(&raw_parent, home, &agent_dir, &dirs.tmp);
        let mut command: Command = launch_command(&install, &assets, &args);
        command
            .env_clear()
            .envs(clean.iter().map(|(key, value)| (key, value)))
            .env("CANTERLOT_PI_PACKAGE_DIR", &install.package_dir)
            .env("CANTERLOT_PI_CONTROL", &assets.control)
            .env("PI_OFFLINE", "1")
            .current_dir(&dirs.cwd)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .process_group(0);
        if cancel_requested(&mut cancel) {
            return Err(PiCatalogError::Uncertain);
        }
        let child = command.spawn().map_err(|error| {
            if error.kind() == std::io::ErrorKind::NotFound {
                PiCatalogError::Missing
            } else {
                PiCatalogError::Uncertain
            }
        })?;
        let pid = child.id().ok_or(PiCatalogError::Uncertain)?;
        let ticks = match start_ticks(pid) {
            Ok(ticks) if ticks != 0 => ticks,
            _ => {
                let mut proc = ProbeProcess {
                    child: Some(child),
                    stdout: None,
                    stdin: None,
                    member: None,
                };
                let _ = proc.stop().await;
                return Err(PiCatalogError::Uncertain);
            }
        };
        let member = Member {
            pid,
            start_ticks: ticks,
        };
        let mut proc = ProbeProcess {
            child: Some(child),
            stdout: None,
            stdin: None,
            member: Some(member),
        };
        let (inp, outp) = {
            let child = proc.child.as_mut().expect("child present");
            (child.stdin.take(), child.stdout.take())
        };
        proc.stdin = inp;
        proc.stdout = outp.map(BufReader::new);
        let result = tokio::select! {
            res = probe_rpc(&mut proc) => res,
            _ = wait_cancel(&mut cancel) => Err(PiCatalogError::Uncertain),
        };
        let proven_exit = proc.stop().await;
        drop(proc);
        if proven_exit {
            result
        } else {
            Err(PiCatalogError::Uncertain)
        }
    }
    .await;
    let cleanup = tokio::task::spawn_blocking(move || drop(probe_agent)).await;
    if cleanup.is_err() {
        return Err(PiCatalogError::Uncertain);
    }
    run
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn reply(models: Value) -> Value {
        json!({
            "id": RPC_ID,
            "type": "response",
            "command": "get_available_models",
            "success": true,
            "data": {"models": models},
        })
    }

    #[test]
    fn bounded_line_rejects_oversize_and_unterminated_without_allocation() {
        let mut line = Vec::new();
        assert_eq!(
            append_bounded_chunk(&mut line, b"no newline", MAX_RPC_LINE),
            Ok((10, false))
        );
        assert_eq!(append_bounded_chunk(&mut line, b"", MAX_RPC_LINE), Err(()));

        let mut line = Vec::new();
        let oversized = vec![b'x'; MAX_RPC_LINE + 1];
        assert_eq!(
            append_bounded_chunk(&mut line, &oversized, MAX_RPC_LINE),
            Err(())
        );
        assert!(line.is_empty(), "oversize chunk must not be copied");
        let exact = vec![b'x'; MAX_RPC_LINE];
        assert_eq!(
            append_bounded_chunk(&mut line, &exact, MAX_RPC_LINE),
            Ok((MAX_RPC_LINE, false))
        );
        assert_eq!(append_bounded_chunk(&mut line, b"", MAX_RPC_LINE), Err(()));

        let mut line = Vec::new();
        assert_eq!(append_bounded_chunk(&mut line, b"{}", 16), Ok((2, false)));
        assert_eq!(append_bounded_chunk(&mut line, b"\n", 16), Ok((1, true)));
        assert_eq!(line, b"{}\n");

        let mut line = Vec::new();
        let mut terminated = vec![b'x'; MAX_RPC_LINE];
        terminated.push(b'\n');
        assert_eq!(
            append_bounded_chunk(&mut line, &terminated, MAX_RPC_LINE),
            Err(())
        );
        assert!(line.is_empty());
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
    fn parser_rejects_duplicates_and_malformed_go_rows() {
        let model = json!({"provider": "opencode-go", "id": "deepseek-v4.1-flash"});
        assert_eq!(
            parse_models_reply(&reply(json!([model.clone()]))).unwrap(),
            vec!["opencode-go/deepseek-v4.1-flash"]
        );
        assert_eq!(
            parse_models_reply(&reply(json!([model.clone(), model.clone()]))),
            Err(PiCatalogError::Uncertain)
        );
        assert_eq!(
            parse_models_reply(&reply(json!([{"provider": "opencode-go"}]))),
            Err(PiCatalogError::Uncertain)
        );
        assert_eq!(
            parse_models_reply(&reply(json!(["not-an-object"]))),
            Err(PiCatalogError::Uncertain)
        );
        assert_eq!(
            parse_models_reply(&reply(
                json!([{"provider": "opencode-go", "id": "has/slash"}])
            )),
            Err(PiCatalogError::Uncertain)
        );
        let other = json!({"provider": "opencode", "id": "zen"});
        assert_eq!(
            parse_models_reply(&reply(json!([other, model]))).unwrap(),
            vec!["opencode-go/deepseek-v4.1-flash"]
        );
    }

    #[derive(Default)]
    struct ScriptedRpc {
        replies: std::collections::VecDeque<Result<Value, PiCatalogError>>,
        calls: Vec<(String, String, Value, ProbeDeadline)>,
    }

    impl ScriptedRpc {
        fn new(replies: Vec<Value>) -> Self {
            Self {
                replies: replies.into_iter().map(Ok).collect(),
                calls: Vec::new(),
            }
        }
    }

    impl PiCatalogRpc for ScriptedRpc {
        fn call<'a>(
            &'a mut self,
            id: &'a str,
            kind: &'a str,
            body: Value,
            deadline: ProbeDeadline,
        ) -> Pin<Box<dyn Future<Output = Result<Value, PiCatalogError>> + Send + 'a>> {
            self.calls
                .push((id.to_owned(), kind.to_owned(), body, deadline));
            let reply = self
                .replies
                .pop_front()
                .unwrap_or(Err(PiCatalogError::Uncertain));
            Box::pin(async move { reply })
        }
    }

    fn frame(command: &str, data: Value) -> Value {
        json!({
            "id": RPC_ID,
            "type": "response",
            "command": command,
            "success": true,
            "data": data,
        })
    }

    fn models_reply(ids: &[&str]) -> Value {
        frame(
            "get_available_models",
            json!({
                "models": ids
                    .iter()
                    .map(|id| json!({"provider": GO_PROVIDER, "id": id}))
                    .collect::<Vec<_>>()
            }),
        )
    }

    fn set_reply_with(provider: &str, raw: &str) -> Value {
        frame("set_model", json!({"provider": provider, "id": raw}))
    }

    fn set_reply(raw: &str) -> Value {
        set_reply_with(GO_PROVIDER, raw)
    }

    fn state_reply_with(raw: &str, level: &str) -> Value {
        frame(
            "get_state",
            json!({
                "model": {"provider": GO_PROVIDER, "id": raw},
                "thinkingLevel": level,
            }),
        )
    }

    fn state_reply(raw: &str, level: &str) -> Value {
        state_reply_with(raw, level)
    }

    fn levels_reply(levels: &[&str]) -> Value {
        frame("get_available_thinking_levels", json!({"levels": levels}))
    }

    #[tokio::test]
    async fn probe_verifies_exact_model_identity_and_per_model_defaults() {
        let deadline = ProbeDeadline::Fixed(Duration::from_secs(10));
        let mut rpc = ScriptedRpc::new(vec![
            models_reply(&["model-b", "model-a"]),
            set_reply("model-a"),
            state_reply("model-a", "off"),
            levels_reply(&["off", "low", "medium"]),
            set_reply("model-b"),
            state_reply("model-b", "low"),
            levels_reply(&["high", "low"]),
        ]);
        let models = probe_rpc_with(&mut rpc, deadline).await.unwrap();
        assert_eq!(models.len(), 2);
        assert_eq!(models[0].model, "opencode-go/model-a");
        assert_eq!(models[0].efforts, vec!["low", "medium", "off"]);
        assert_eq!(models[0].default_effort, "off");
        assert_eq!(models[1].model, "opencode-go/model-b");
        assert_eq!(models[1].efforts, vec!["high", "low"]);
        assert_eq!(models[1].default_effort, "low");
        assert_ne!(models[0].default_effort, models[1].default_effort);
        assert_eq!(
            rpc.calls
                .iter()
                .map(|call| call.1.as_str())
                .collect::<Vec<_>>(),
            vec![
                "get_available_models",
                "set_model",
                "get_state",
                "get_available_thinking_levels",
                "set_model",
                "get_state",
                "get_available_thinking_levels",
            ]
        );
        assert!(rpc.calls.iter().all(|call| call.3 == deadline));
        assert_eq!(rpc.calls[1].2["provider"], GO_PROVIDER);
        assert_eq!(rpc.calls[1].2["modelId"], "model-a");
        assert_eq!(rpc.calls[4].2["modelId"], "model-b");
    }

    #[tokio::test]
    async fn probe_fails_closed_on_false_or_missing_model_evidence() {
        let deadline = ProbeDeadline::Fixed(Duration::from_secs(10));
        let cases: Vec<(Vec<Value>, usize)> = vec![
            (
                vec![
                    models_reply(&["model-a"]),
                    set_reply_with("opencode", "model-a"),
                ],
                2,
            ),
            (vec![models_reply(&["model-a"]), set_reply("other")], 2),
            (
                vec![
                    models_reply(&["model-a"]),
                    frame("set_model", json!({"id": "model-a"})),
                ],
                2,
            ),
            (
                vec![
                    models_reply(&["model-a"]),
                    set_reply("model-a"),
                    state_reply("other", "off"),
                ],
                3,
            ),
            (
                vec![
                    models_reply(&["model-a"]),
                    set_reply("model-a"),
                    frame(
                        "get_state",
                        json!({"model": {"provider": GO_PROVIDER, "id": "model-a"}}),
                    ),
                ],
                3,
            ),
            (
                vec![
                    models_reply(&["model-a"]),
                    set_reply("model-a"),
                    state_reply_with("model-a", "bad level"),
                ],
                3,
            ),
            (
                vec![
                    models_reply(&["model-a"]),
                    set_reply("model-a"),
                    state_reply("model-a", "medium"),
                    levels_reply(&["off", "low"]),
                ],
                4,
            ),
            (
                vec![
                    models_reply(&["model-a"]),
                    set_reply("model-a"),
                    state_reply("model-a", "off"),
                    levels_reply(&["off", "off"]),
                ],
                4,
            ),
            (
                vec![
                    models_reply(&["model-a"]),
                    set_reply("model-a"),
                    state_reply("model-a", "off"),
                    levels_reply(&[]),
                ],
                4,
            ),
        ];
        for (replies, expected_calls) in cases {
            let mut rpc = ScriptedRpc::new(replies);
            assert_eq!(
                probe_rpc_with(&mut rpc, deadline).await,
                Err(PiCatalogError::Uncertain)
            );
            assert_eq!(rpc.calls.len(), expected_calls);
        }
        // Вторая модель без своей модели/умолчания не получает умолчание первой.
        let mut rpc = ScriptedRpc::new(vec![
            models_reply(&["model-a", "model-b"]),
            set_reply("model-a"),
            state_reply("model-a", "off"),
            levels_reply(&["off", "low"]),
            set_reply("model-b"),
            state_reply("other", "low"),
        ]);
        assert_eq!(
            probe_rpc_with(&mut rpc, deadline).await,
            Err(PiCatalogError::Uncertain)
        );
        let mut rpc = ScriptedRpc::new(vec![
            models_reply(&["model-a"]),
            set_reply("model-a"),
            state_reply("model-a", "off"),
            levels_reply(&["off", "low"]),
        ]);
        let past = ProbeDeadline::Fixed(Duration::ZERO);
        assert_eq!(
            probe_rpc_with(&mut rpc, past).await,
            Err(PiCatalogError::Uncertain)
        );
        assert!(rpc.calls.is_empty());
    }

    #[test]
    fn native_probe_agent_is_disposable_and_never_links_prepared_settings() {
        use std::os::unix::fs::PermissionsExt as _;
        let base = tempfile::tempdir().unwrap();
        let root = base.path().join("pi-home");
        let prepared = root.join(".pi/agent");
        fs::create_dir_all(&prepared).unwrap();
        for dir in [
            base.path(),
            root.as_path(),
            root.join(".pi").as_path(),
            prepared.as_path(),
        ] {
            fs::set_permissions(dir, fs::Permissions::from_mode(0o700)).unwrap();
        }
        let auth = prepared.join("auth.json");
        fs::write(&auth, b"{\"opencode-go\":{\"key\":\"synthetic\"}}").unwrap();
        fs::set_permissions(&auth, fs::Permissions::from_mode(0o600)).unwrap();
        let settings = prepared.join("settings.json");
        fs::write(&settings, b"{\"defaultModel\":\"prepared\"}").unwrap();
        fs::set_permissions(&settings, fs::Permissions::from_mode(0o600)).unwrap();
        let (guard, agent) = prepare_native_agent(&root).expect("disposable probe agent");
        assert!(agent.starts_with(&root));
        let linked = fs::read_link(agent.join("auth.json")).unwrap();
        assert_eq!(linked, auth);
        assert!(!agent.join("settings.json").exists());
        fs::write(agent.join("settings.json"), b"{\"defaultModel\":\"probe\"}").unwrap();
        assert_eq!(
            fs::read(&settings).unwrap(),
            b"{\"defaultModel\":\"prepared\"}"
        );
        drop(guard);
        assert!(!agent.exists());
        assert!(!root.join(PI_PROBE_DIR).exists());

        let outside = base.path().join("outside-auth.json");
        fs::write(&outside, b"{}").unwrap();
        fs::remove_file(&auth).unwrap();
        std::os::unix::fs::symlink(&outside, &auth).unwrap();
        assert!(matches!(
            prepare_native_agent(&root),
            Err(PiCatalogError::Stale)
        ));
    }

    #[tokio::test]
    async fn probe_bounds_model_list_before_per_model_rpc_work() {
        let deadline = ProbeDeadline::Fixed(Duration::from_secs(10));
        let ids: Vec<String> = (0..=MAX_DECLARED_MODELS)
            .map(|index| format!("model-{index}"))
            .collect();
        let reply = frame(
            "get_available_models",
            json!({
                "models": ids
                    .iter()
                    .map(|id| json!({"provider": GO_PROVIDER, "id": id}))
                    .collect::<Vec<_>>()
            }),
        );
        let mut rpc = ScriptedRpc::new(vec![reply]);
        assert_eq!(
            probe_rpc_with(&mut rpc, deadline).await,
            Err(PiCatalogError::Uncertain)
        );
        assert_eq!(rpc.calls.len(), 1);
        assert_eq!(rpc.calls[0].1, "get_available_models");
    }
    #[tokio::test]
    async fn closed_cancel_before_probe_does_not_spawn_cli() {
        use std::os::unix::fs::PermissionsExt as _;

        let base = tempfile::tempdir().unwrap();
        let root = base.path().join("root");
        let work = base.path().join("work");
        fs::DirBuilder::new().mode(0o700).create(&root).unwrap();
        fs::DirBuilder::new().mode(0o700).create(&work).unwrap();
        let marker = base.path().join("spawned-marker");
        let script = base.path().join("pi");
        fs::write(
            &script,
            format!(
                "#!/bin/sh\necho spawned > \"{}\"\nexit 0\n",
                marker.display()
            ),
        )
        .unwrap();
        fs::set_permissions(&script, fs::Permissions::from_mode(0o700)).unwrap();
        let cfg = PiConfig {
            executable: script,
            ..Default::default()
        };
        let (cancel, receiver) = watch::channel(false);
        drop(cancel);
        let result = probe_prepared_models(&cfg, &root, &work, receiver, false).await;
        assert_eq!(result, Err(PiCatalogError::Uncertain));
        assert!(
            !marker.exists(),
            "closed/canceled Pi probe spawned CLI after cancellation"
        );
    }
}
