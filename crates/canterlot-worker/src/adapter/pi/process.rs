//! Запуск Pi через загрузчик canterlot, окружение и завершение процесса.
//! Окружение наследуется от воркера, кроме секретов: ключи провайдеров и служебные
//! переменные canterlot агенту не нужны, а relay-секрет MCP не должен быть виден
//! ни процессу, ни его `bash`.

use super::assets::{PiAssets, launch_command};
use super::install::PiInstall;
use super::rpc::RpcChannel;
use crate::adapter::{CloseMode, spawn_with_retry_io};
use crate::containment::Containment;
use std::ffi::OsString;
use std::fmt;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::process::{Child, Command};

#[cfg(any(test, feature = "test-seams"))]
type AfterSpawnFaultHook = Box<dyn FnOnce(u32, u64)>;

#[cfg(any(test, feature = "test-seams"))]
thread_local! {
    static AFTER_SPAWN_FAULT_HOOK: std::cell::RefCell<Option<AfterSpawnFaultHook>> =
        const { std::cell::RefCell::new(None) };
}

#[cfg(any(test, feature = "test-seams"))]
fn run_after_spawn_fault(pid: u32, ticks: u64) -> bool {
    AFTER_SPAWN_FAULT_HOOK.with(|slot| {
        if let Some(hook) = slot.borrow_mut().take() {
            hook(pid, ticks);
            true
        } else {
            false
        }
    })
}

#[cfg(not(any(test, feature = "test-seams")))]
fn run_after_spawn_fault(_pid: u32, _ticks: u64) -> bool {
    false
}

/// Тестовый шов: ошибка Tokio после создания std-ребёнка, но до возврата
/// `Child` наружу. Процесс остаётся жить, как при отказе `build_child`.
#[cfg(any(test, feature = "test-seams"))]
#[doc(hidden)]
pub fn set_after_spawn_fault_hook(hook: impl FnOnce(u32, u64) + 'static) {
    AFTER_SPAWN_FAULT_HOOK.with(|slot| *slot.borrow_mut() = Some(Box::new(hook)));
}

#[cfg(any(test, feature = "test-seams"))]
#[doc(hidden)]
pub fn clear_after_spawn_fault_hook() {
    AFTER_SPAWN_FAULT_HOOK.with(|slot| *slot.borrow_mut() = None);
}

/// Каталоги одного исполнения Pi. `workdir` — рабочий каталог сессии: Pi записывает
/// его в заголовок файла сессии и разрешает от него инструменты.
#[derive(Clone, Debug)]
pub struct ExecLayout {
    pub exec_dir: PathBuf,
    pub agent_dir: PathBuf,
    pub tmp: PathBuf,
    pub workdir: PathBuf,
}

impl ExecLayout {
    pub fn new(exec_dir: impl Into<PathBuf>, workdir: impl Into<PathBuf>) -> Self {
        let exec_dir = exec_dir.into();
        Self {
            agent_dir: exec_dir.join("pi-agent"),
            tmp: exec_dir.join("tmp"),
            workdir: workdir.into(),
            exec_dir,
        }
    }
}

#[derive(Debug)]
pub enum PiStartError {
    Io(io::Error),
    NoPid,
    /// Ошибка до `command.spawn`: дочерний процесс точно не создавался.
    NotSpawned(io::Error),
}

impl fmt::Display for PiStartError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(error) | Self::NotSpawned(error) => {
                write!(f, "cannot start pi: {error}")
            }
            Self::NoPid => f.write_str("cannot start pi: the child has no pid"),
        }
    }
}

impl std::error::Error for PiStartError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(error) | Self::NotSpawned(error) => Some(error),
            Self::NoPid => None,
        }
    }
}

impl From<io::Error> for PiStartError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

/// Имена, которые не наследуются: переменные canterlot, служебные переменные
/// Claude Code и переменные Pi/canterlot, которые это исполнение задаёт само.
/// Ключи провайдеров, токены инструментов и прочие `PI_*` остаются: Pi умеет
/// авторизоваться из окружения, а его `bash` пользуется токенами вроде `GH_TOKEN`
/// так же, как в терминале владельца.
fn dropped(name: &str) -> bool {
    matches!(
        name,
        "DATABASE_URL"
            | "TMPDIR"
            | "PI_OFFLINE"
            | "PI_CODING_AGENT_DIR"
            | "PI_CODING_AGENT_SESSION_DIR"
    ) || name.starts_with("CLAUDE_CODE_")
        || name.starts_with("CANTERLOT_")
}

/// Окружение процесса Pi: наследуется всё, кроме переменных canterlot, служебных
/// Claude Code и переменных, которые canterlot перекрывает сам. Ключи провайдеров
/// и токены инструментов не отбрасываются: Pi берёт из них логины, а его `bash`
/// видит то же окружение, что и терминал владельца. `TMPDIR` и `PI_OFFLINE`
/// ставятся свои.
pub fn build_env(
    parent: impl Iterator<Item = (OsString, OsString)>,
    tmp: &Path,
) -> Vec<(OsString, OsString)> {
    let mut env: Vec<(OsString, OsString)> = parent
        .filter(|(name, _)| !dropped(&name.to_string_lossy()))
        .collect();
    env.push(("TMPDIR".into(), tmp.as_os_str().to_owned()));
    env.push(("PI_OFFLINE".into(), "1".into()));
    env
}

/// Процесс Pi с RPC-каналом. Читатель stdout работает отдельной задачей и не
/// останавливает Pi, пока адаптер занят другим.
pub struct PiProcess {
    pub pid: u32,
    /// Время старта прямого CLI для сдерживания; 0 — процесс не зарегистрирован.
    pub start_ticks: u64,
    child: Child,
    channel: RpcChannel,
    stderr: Arc<Mutex<Vec<u8>>>,
    finished: bool,
}

impl PiProcess {
    pub async fn spawn(
        install: &PiInstall,
        assets: &PiAssets,
        args: Vec<OsString>,
        exec: &ExecLayout,
    ) -> Result<Self, PiStartError> {
        Self::spawn_with(install, assets, args, exec, None, &[], None).await
    }

    /// Запуск внутри сдерживания сопровождения: приоритет задаёт `Containment`,
    /// прямой CLI запоминается, чтобы `Started` нёс его pid и время старта.
    /// `overrides` заменяют переменные окружения (временный HOME в живых тестах).
    pub async fn spawn_contained(
        install: &PiInstall,
        assets: &PiAssets,
        args: Vec<OsString>,
        exec: &ExecLayout,
        group: &dyn Containment,
        overrides: &[(OsString, OsString)],
    ) -> Result<Self, PiStartError> {
        Self::spawn_with(install, assets, args, exec, Some(group), overrides, None).await
    }

    /// Запуск с заранее собранным безопасным окружением: наследственное
    /// окружение воркера и тестовые подмены не попадают в процесс.
    pub async fn spawn_contained_clean(
        install: &PiInstall,
        assets: &PiAssets,
        args: Vec<OsString>,
        exec: &ExecLayout,
        group: &dyn Containment,
        env: Vec<(OsString, OsString)>,
    ) -> Result<Self, PiStartError> {
        Self::spawn_with(install, assets, args, exec, Some(group), &[], Some(env)).await
    }

    async fn spawn_with(
        install: &PiInstall,
        assets: &PiAssets,
        args: Vec<OsString>,
        exec: &ExecLayout,
        group: Option<&dyn Containment>,
        overrides: &[(OsString, OsString)],
        clean_env: Option<Vec<(OsString, OsString)>>,
    ) -> Result<Self, PiStartError> {
        std::fs::create_dir_all(&exec.tmp).map_err(PiStartError::NotSpawned)?;
        let envs = match clean_env {
            Some(env) => env,
            None => {
                let mut envs = build_env(std::env::vars_os(), &exec.tmp);
                for (name, value) in overrides {
                    envs.retain(|(key, _)| key != name);
                    envs.push((name.clone(), value.clone()));
                }
                envs
            }
        };
        let child = spawn_with_retry_io(|| {
            let mut command: Command = match group {
                Some(group) => {
                    let mut command = group.command(&install.node);
                    command
                        .arg(&assets.launcher)
                        .args(&args)
                        .env("CANTERLOT_PI_PACKAGE_DIR", &install.package_dir)
                        .env("CANTERLOT_PI_CONTROL", &assets.control)
                        .env("PI_OFFLINE", "1");
                    command
                }
                None => launch_command(install, assets, &args),
            };
            command.env_clear();
            for (name, value) in &envs {
                command.env(name, value);
            }
            // После env_clear: загрузчику нужны свои переменные, сдерживанию — метка.
            command
                .env("CANTERLOT_PI_PACKAGE_DIR", &install.package_dir)
                .env("CANTERLOT_PI_CONTROL", &assets.control)
                .env("PI_OFFLINE", "1");
            if let Some(group) = group {
                group.prepare_command(&mut command);
            }
            command
                .current_dir(&exec.workdir)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .kill_on_drop(false);
            if group.is_none() {
                command.process_group(0);
            }
            async move {
                let spawned = command.spawn();
                if let Ok(child) = &spawned
                    && let Some(pid) = child.id()
                {
                    let start_ticks = crate::containment::start_ticks(pid).unwrap_or(0);
                    if run_after_spawn_fault(pid, start_ticks) {
                        // Как отказ Tokio после std.spawn(): хендл с
                        // kill_on_drop(false) отпускает уже созданный процесс.
                        return Err(io::Error::other("synthetic post-creation spawn fault"));
                    }
                }
                spawned
            }
        })
        .await
        .map_err(PiStartError::Io)?;
        let pid = child.id().ok_or(PiStartError::NoPid)?;
        let mut start_ticks = 0;
        if let Some(group) = group {
            let member = group.direct_member(pid).or_else(|_| {
                crate::containment::start_ticks(pid)
                    .map(|start_ticks| crate::containment::Member { pid, start_ticks })
            });
            if let Ok(member) = member {
                group.register_cli(&member);
                start_ticks = member.start_ticks;
            }
        }
        let mut child = child;
        let stdin = child.stdin.take();
        let stdout = child.stdout.take();
        let stderr = child.stderr.take();
        let ring = Arc::new(Mutex::new(Vec::new()));
        if let Some(mut stderr) = stderr {
            let ring = ring.clone();
            tokio::spawn(async move {
                use tokio::io::AsyncReadExt as _;
                let mut buffer = [0u8; 4096];
                loop {
                    match stderr.read(&mut buffer).await {
                        Ok(0) | Err(_) => break,
                        Ok(read) => {
                            let mut tail = ring.lock().unwrap();
                            tail.extend_from_slice(&buffer[..read]);
                            if tail.len() > 64 * 1024 {
                                let start = tail.len() - 64 * 1024;
                                tail.drain(..start);
                            }
                        }
                    }
                }
            });
        }
        let channel = match (stdin, stdout) {
            (Some(stdin), Some(stdout)) => RpcChannel::new("rpc", stdin, stdout),
            _ => {
                return Err(PiStartError::Io(io::Error::other(
                    "pi stdin/stdout are not piped",
                )));
            }
        };
        Ok(Self {
            pid,
            start_ticks,
            child,
            channel,
            stderr: ring,
            finished: false,
        })
    }

    pub fn channel(&mut self) -> &mut RpcChannel {
        &mut self.channel
    }

    /// Хвост stderr для классификации ошибок запуска; в логи не идёт.
    pub fn stderr_tail(&self) -> Vec<u8> {
        self.stderr.lock().unwrap().clone()
    }

    pub fn signal(&self, signal: rustix::process::Signal) {
        if self.finished {
            return;
        }
        if let Some(pid) = i32::try_from(self.pid)
            .ok()
            .and_then(rustix::process::Pid::from_raw)
        {
            let _ = rustix::process::kill_process_group(pid, signal);
        }
    }

    /// `None` — статус уже забрала проверка сдерживания или ожидание сорвалось.
    pub async fn wait(&mut self) -> Option<std::process::ExitStatus> {
        let status = self.child.wait().await.ok();
        self.finished = true;
        status
    }

    pub fn finished(&self) -> bool {
        self.finished
    }

    /// Закрытие без SIGINT: EOF stdin, затем срок, SIGTERM, снова срок, SIGKILL.
    pub async fn close(
        mut self,
        mode: CloseMode,
        grace: Duration,
    ) -> Option<std::process::ExitStatus> {
        self.channel.close_input().await;
        if matches!(mode, CloseMode::Force) {
            self.signal(rustix::process::Signal::KILL);
            return self.wait().await;
        }
        if let Ok(status) = tokio::time::timeout(grace, self.wait()).await {
            return status;
        }
        self.signal(rustix::process::Signal::TERM);
        if let Ok(status) = tokio::time::timeout(grace, self.wait()).await {
            return status;
        }
        self.signal(rustix::process::Signal::KILL);
        self.wait().await
    }
}

impl Drop for PiProcess {
    // Брошенный процесс не остаётся сиротой: канал закрывает stdin, группа получает TERM.
    fn drop(&mut self) {
        self.channel.drop_input();
        self.signal(rustix::process::Signal::TERM);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env(entries: &[(&str, &str)]) -> Vec<(OsString, OsString)> {
        entries
            .iter()
            .map(|(name, value)| (OsString::from(*name), OsString::from(*value)))
            .collect()
    }

    fn get(env: &[(OsString, OsString)], name: &str) -> Option<OsString> {
        env.iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.clone())
    }

    #[test]
    fn env_passes_provider_and_tool_keys_and_overrides_only_canterlot_variables() {
        let parent = env(&[
            ("PATH", "/usr/bin:/bin"),
            ("HOME", "/srv/home"),
            ("LANG", "C.UTF-8"),
            ("OPENAI_API_KEY", "not-a-real-key"),
            ("GH_TOKEN", "not-a-real-token"),
            ("PI_CACHE_RETENTION", "4h"),
            ("CANTERLOT_RELAY_SECRET", "not-a-real-secret"),
            ("DATABASE_URL", "postgres://user:pass@db.example/canterlot"),
            ("CLAUDE_CODE_ENTRYPOINT", "cli"),
            ("PI_CODING_AGENT_DIR", "/srv/owner/agent"),
            ("PI_CODING_AGENT_SESSION_DIR", "/srv/owner/sessions"),
            ("PI_OFFLINE", "0"),
            ("TMPDIR", "/tmp"),
        ]);
        let built = build_env(parent.into_iter(), Path::new("/srv/exec/tmp"));
        assert_eq!(get(&built, "PATH"), Some("/usr/bin:/bin".into()));
        assert_eq!(get(&built, "HOME"), Some("/srv/home".into()));
        assert_eq!(get(&built, "LANG"), Some("C.UTF-8".into()));
        // Логины провайдеров и токены инструментов Pi видит как в терминале.
        assert_eq!(get(&built, "OPENAI_API_KEY"), Some("not-a-real-key".into()));
        assert_eq!(get(&built, "GH_TOKEN"), Some("not-a-real-token".into()));
        assert_eq!(get(&built, "PI_CACHE_RETENTION"), Some("4h".into()));
        // Своё и служебное не наследуется; TMPDIR и PI_OFFLINE ставит canterlot.
        assert_eq!(get(&built, "TMPDIR"), Some("/srv/exec/tmp".into()));
        assert_eq!(get(&built, "PI_OFFLINE"), Some("1".into()));
        for dropped in [
            "CANTERLOT_RELAY_SECRET",
            "DATABASE_URL",
            "CLAUDE_CODE_ENTRYPOINT",
            "PI_CODING_AGENT_DIR",
            "PI_CODING_AGENT_SESSION_DIR",
        ] {
            assert_eq!(get(&built, dropped), None, "{dropped} leaked");
        }
    }

    #[test]
    fn exec_layout_derives_agent_dir_and_tmp() {
        let layout = ExecLayout::new("/srv/executions/1", "/srv/work");
        assert_eq!(
            layout.agent_dir,
            PathBuf::from("/srv/executions/1/pi-agent")
        );
        assert_eq!(layout.tmp, PathBuf::from("/srv/executions/1/tmp"));
        assert_eq!(layout.workdir, PathBuf::from("/srv/work"));
    }
}
