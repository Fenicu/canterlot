//! Проба каталога именованного профиля Pi без выбранной модели и без хода.
//!
//! CLI запускается в той же приватной tmpfs-проекции и под тем же durable
//! guard, что основной именованный ход, но получает только
//! `get_available_models`: без `set_model`, без `prompt` и без MCP.

use std::{
    collections::BTreeSet,
    ffi::OsString,
    fs,
    os::unix::fs::DirBuilderExt as _,
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};

use canterlot_proto::go_declarations::valid_launch_model;
use serde_json::Value;
use tokio::{
    io::{AsyncBufRead, AsyncBufReadExt, AsyncWriteExt, BufReader},
    process::{Child, ChildStdin, ChildStdout, Command},
    time::{Instant, timeout},
};
use uuid::Uuid;

use crate::{
    adapter::pi::{assets::write_assets, go_profile::GoProfileProjection, launch_command, resolve},
    config::PiConfig,
    containment::{Member, signal_member, start_ticks},
    go_profiles::{GoProfileError, GoProfiles},
};

/// Проверенный выпуск Pi для именованного каталога Go.
pub const PI_CATALOG_VERSION: (u32, u32, u32) = (1, 10, 0);
const MAX_RPC_LINE: usize = 1024 * 1024;
const RPC_TIMEOUT: Duration = Duration::from_secs(30);
const STOP_GRACE: Duration = Duration::from_secs(2);
const KILL_WAIT: Duration = Duration::from_secs(2);
const RPC_ID: &str = "canterlot_go_catalog_1";
const GO_PROVIDER: &str = "opencode-go";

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
    deadline: Instant,
) -> Result<Vec<u8>, PiCatalogError> {
    let mut line = Vec::new();
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(PiCatalogError::Uncertain);
        }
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

async fn read_response(proc: &mut ProbeProcess) -> Result<Value, PiCatalogError> {
    let Some(stdout) = proc.stdout.as_mut() else {
        return Err(PiCatalogError::Uncertain);
    };
    let deadline = Instant::now() + RPC_TIMEOUT;
    loop {
        let line = read_line_bounded(stdout, deadline).await?;
        let frame: Value = match serde_json::from_slice(&line) {
            Ok(frame) => frame,
            Err(_) => continue,
        };
        if frame.get("type").and_then(Value::as_str) != Some("response")
            || frame.get("id").and_then(Value::as_str) != Some(RPC_ID)
        {
            continue;
        }
        if frame.get("success").and_then(Value::as_bool) != Some(true) {
            return Err(PiCatalogError::Uncertain);
        }
        return Ok(frame);
    }
}

async fn probe_rpc(proc: &mut ProbeProcess) -> Result<Vec<String>, PiCatalogError> {
    let Some(stdin) = proc.stdin.as_mut() else {
        return Err(PiCatalogError::Uncertain);
    };
    let request = serde_json::json!({
        "id": RPC_ID,
        "type": "get_available_models",
    });
    let mut line = request.to_string();
    line.push('\n');
    timeout(RPC_TIMEOUT, async {
        stdin.write_all(line.as_bytes()).await?;
        stdin.flush().await
    })
    .await
    .map_err(|_| PiCatalogError::Uncertain)?
    .map_err(|_| PiCatalogError::Uncertain)?;

    let reply = read_response(proc).await?;
    parse_models_reply(&reply)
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
        if !valid_launch_model(&qualified) || !result.insert(qualified) {
            // Повтор или порча записи Go — противоречивое доказательство.
            return Err(PiCatalogError::Uncertain);
        }
    }
    if result.is_empty() {
        return Err(PiCatalogError::Uncertain);
    }
    Ok(result.into_iter().collect())
}

/// Получить полный список Go-моделей профиля у настоящего Pi 1.10.0.
/// Возвращает только публичные полные ID моделей; ключ остаётся на tmpfs.
pub async fn probe_named_models(
    cfg: &PiConfig,
    profiles: &GoProfiles,
    account: &str,
    profile_id: &str,
    binding_revision: &str,
    runtime_root: &Path,
    data_dir: &Path,
) -> Result<Vec<String>, PiCatalogError> {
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
    let install = resolve(cfg, &home, &env).map_err(|error| match error {
        crate::adapter::pi::PiInstallError::NotFound(_) => PiCatalogError::Missing,
        _ => PiCatalogError::Uncertain,
    })?;
    if install.version != PI_CATALOG_VERSION {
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
}
