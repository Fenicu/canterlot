//! Каталоги, окружение и процесс `opencode serve --stdio`.

use super::database::{self, Access};
use crate::{
    adapter::{reaped, spawn_with_retry_io},
    config::OpenCodeConfig,
    containment::Containment,
};
use std::{
    ffi::{OsStr, OsString},
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, BufReader},
    process::{Child, ChildStdin, ChildStdout, Command},
};

/// Ровно это наследуется от воркера: ключи провайдеров и служебные переменные отрезаны.
/// Переменные кешей инструментов разбираются отдельно, в [`TOOL_CACHES`].
const INHERITED_ENV: [&str; 7] = [
    "PATH",
    "HOME",
    "USER",
    "LANG",
    "TERM",
    "XDG_CONFIG_HOME",
    "CARGO_BUILD_JOBS",
];

/// Куда инструменты, запускаемые агентом в shell, кладут свои кеши по умолчанию:
/// переменная, корень владельца (кеш или данные) и подкаталог. Значения совпадают
/// с умолчаниями самих инструментов, поэтому без нашей изоляции не отличались бы.
const TOOL_CACHES: [(&str, OwnerRoot, &str); 7] = [
    ("UV_CACHE_DIR", OwnerRoot::Cache, "uv"),
    ("UV_PYTHON_INSTALL_DIR", OwnerRoot::Data, "uv/python"),
    ("PIP_CACHE_DIR", OwnerRoot::Cache, "pip"),
    ("HF_HOME", OwnerRoot::Cache, "huggingface"),
    (
        "PLAYWRIGHT_BROWSERS_PATH",
        OwnerRoot::Cache,
        "ms-playwright",
    ),
    ("GOCACHE", OwnerRoot::Cache, "go-build"),
    ("TORCH_HOME", OwnerRoot::Cache, "torch"),
];

#[derive(Clone, Copy)]
enum OwnerRoot {
    Cache,
    Data,
}

/// Каталоги canterlot для OpenCode. База, журнал и файлы shell лежат здесь:
/// база владельца не годится, сервер на ней подхватит чужие исполнения.
#[derive(Clone, Debug)]
pub struct DataLayout {
    root: PathBuf,
}

#[derive(Debug)]
pub enum LayoutError {
    Refused,
    Io(std::io::Error),
}

impl DataLayout {
    /// Корень для запуска при старте воркера: `<data_dir>/opencode`.
    pub fn for_worker(cfg: &OpenCodeConfig, data_dir: &Path) -> Self {
        Self {
            root: cfg
                .data_root
                .clone()
                .unwrap_or_else(|| data_dir.join("opencode")),
        }
    }

    /// Корень для исполнения: каталог исполнения лежит в `<data_dir>/executions/<id>`.
    pub fn for_execution(cfg: &OpenCodeConfig, exec_dir: &Path) -> Self {
        let mut ancestors = exec_dir.ancestors().skip(1);
        let data_dir = match (ancestors.next(), ancestors.next()) {
            (Some(executions), Some(data))
                if executions
                    .file_name()
                    .is_some_and(|name| name == "executions") =>
            {
                data
            }
            _ => exec_dir,
        };
        Self::for_worker(cfg, data_dir)
    }

    /// Корень данных именованного профиля: база, журналы и кеши общие для процессов
    /// одного профиля и отдельные от данных владельца и обычного пути воркера.
    pub fn for_profile(root: PathBuf) -> Self {
        Self { root }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn data_home(&self) -> PathBuf {
        self.root.join("data")
    }

    pub fn state_home(&self) -> PathBuf {
        self.root.join("state")
    }

    pub fn cache_home(&self) -> PathBuf {
        self.root.join("cache")
    }

    pub fn tmp(&self) -> PathBuf {
        self.root.join("tmp")
    }

    pub fn create(&self) -> std::io::Result<()> {
        use std::os::unix::fs::DirBuilderExt as _;
        for dir in [
            self.data_home(),
            self.state_home(),
            self.cache_home(),
            self.tmp(),
        ] {
            std::fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(dir)?;
        }
        Ok(())
    }
}

fn env_value<'a>(env: &'a [(OsString, OsString)], key: &str) -> Option<&'a OsStr> {
    env.iter()
        .find(|(name, _)| name == key)
        .map(|(_, value)| value.as_os_str())
        .filter(|value| !value.is_empty())
}

/// Каталог владельца: `XDG_*_HOME`, если он абсолютный, иначе обычное место под `$HOME`.
/// Относительный путь инструменты понимают иначе, чем владелец, поэтому он не годится.
fn owner_root(env: &[(OsString, OsString)], xdg: &str, home_sub: &str) -> Option<PathBuf> {
    env_value(env, xdg)
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .or_else(|| env_value(env, "HOME").map(|home| Path::new(home).join(home_sub)))
}

// Симлинк не должен скрывать совпадение: путь сравнивается по самому длинному
// существующему предку.
fn resolved(path: &Path) -> std::io::Result<PathBuf> {
    let mut tail = Vec::new();
    let mut current = path;
    loop {
        match std::fs::canonicalize(current) {
            Ok(mut found) => {
                found.extend(tail.iter().rev());
                return Ok(found);
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                let (Some(parent), Some(name)) = (current.parent(), current.file_name()) else {
                    return Ok(path.to_owned());
                };
                tail.push(name);
                current = parent;
            }
            Err(error) => return Err(error),
        }
    }
}

/// База canterlot не может лежать в данных владельца, совпадать с ними или содержать их.
pub fn check_root(
    layout: &DataLayout,
    cfg: &OpenCodeConfig,
    parent: &[(OsString, OsString)],
) -> Result<(), LayoutError> {
    let mut refused: Vec<PathBuf> = cfg.refuse_paths.clone();
    if let Some(data) = env_value(parent, "XDG_DATA_HOME") {
        refused.push(Path::new(data).join("opencode"));
    }
    if let Some(home) = env_value(parent, "HOME") {
        refused.push(Path::new(home).join(".local/share/opencode"));
    }
    let root = resolved(&layout.root).map_err(LayoutError::Io)?;
    let database = resolved(&layout.data_home().join("opencode")).map_err(LayoutError::Io)?;
    for path in refused {
        let path = resolved(&path).map_err(LayoutError::Io)?;
        if root.starts_with(&path) || database.starts_with(&path) || path.starts_with(&database) {
            return Err(LayoutError::Refused);
        }
    }
    Ok(())
}

/// Общая часть окружения сервера и проверки версии: `--version` тоже заводит каталоги и журнал.
pub fn base_env(
    parent: impl Iterator<Item = (OsString, OsString)>,
    layout: &DataLayout,
    tmp: &Path,
) -> Vec<(OsString, OsString)> {
    let parent: Vec<(OsString, OsString)> = parent.collect();
    let mut env: Vec<(OsString, OsString)> = parent
        .iter()
        .filter(|(key, _)| INHERITED_ENV.iter().any(|name| key == name))
        .cloned()
        .collect();
    env.extend([
        ("XDG_DATA_HOME".into(), layout.data_home().into_os_string()),
        (
            "XDG_STATE_HOME".into(),
            layout.state_home().into_os_string(),
        ),
        (
            "XDG_CACHE_HOME".into(),
            layout.cache_home().into_os_string(),
        ),
        ("TMPDIR".into(), tmp.as_os_str().to_owned()),
        ("OPENCODE_DISABLE_AUTOUPDATE".into(), "1".into()),
    ]);
    // Кеши инструментов остаются у владельца: изолированный `XDG_CACHE_HOME` увёл бы
    // их в данные воркера. Заданное владельцем значение важнее умолчания.
    let cache = owner_root(&parent, "XDG_CACHE_HOME", ".cache");
    let data = owner_root(&parent, "XDG_DATA_HOME", ".local/share");
    for (name, root, sub) in TOOL_CACHES {
        let value = env_value(&parent, name).map(OsStr::to_owned).or_else(|| {
            let root = match root {
                OwnerRoot::Cache => cache.as_ref(),
                OwnerRoot::Data => data.as_ref(),
            }?;
            Some(root.join(sub).into_os_string())
        });
        if let Some(value) = value {
            env.push((name.into(), value));
        }
    }
    env
}

/// Каталоги и окружение дочернего OpenCode: общая часть сервера, проверки версии и входа
/// из CLI, чтобы правила окружения жили в одном месте.
pub fn prepare_layout(
    cfg: &OpenCodeConfig,
    layout: &DataLayout,
    tmp: &Path,
    parent: Vec<(OsString, OsString)>,
) -> Result<Vec<(OsString, OsString)>, LayoutError> {
    check_root(layout, cfg, &parent)?;
    layout.create().map_err(LayoutError::Io)?;
    std::fs::create_dir_all(tmp).map_err(LayoutError::Io)?;
    Ok(base_env(parent.into_iter(), layout, tmp))
}

#[derive(Debug)]
pub enum LaunchError {
    Spawn(std::io::Error),
    NotInContainment,
    Inspect,
}

#[derive(Debug, PartialEq, Eq)]
pub enum ReadyError {
    /// Строки нет: срок вышел или процесс завершился.
    NoLine,
    Malformed,
    NotLoopback,
}

/// `{"url":"http://127.0.0.1:PORT"}`: только loopback и только HTTP. Пароль уходит на
/// этот адрес, поэтому чужой хост недопустим.
pub fn parse_ready(line: &str) -> Result<String, ReadyError> {
    let value: serde_json::Value = serde_json::from_str(line).map_err(|_| ReadyError::Malformed)?;
    let url = value
        .get("url")
        .and_then(serde_json::Value::as_str)
        .ok_or(ReadyError::Malformed)?;
    let url = url::Url::parse(url).map_err(|_| ReadyError::Malformed)?;
    let loopback = match url.host() {
        Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
        Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
        _ => false,
    };
    if url.scheme() != "http" || !loopback || !url.username().is_empty() || url.password().is_some()
    {
        return Err(ReadyError::NotLoopback);
    }
    let port = url.port().ok_or(ReadyError::Malformed)?;
    let host = url.host_str().ok_or(ReadyError::Malformed)?;
    Ok(format!("http://{host}:{port}"))
}

/// Задача, которая не переживает владельца.
struct Drain(tokio::task::JoinHandle<()>);

impl Drop for Drain {
    fn drop(&mut self) {
        self.0.abort();
    }
}

fn drain<R>(mut reader: R) -> Drain
where
    R: AsyncRead + Unpin + Send + 'static,
{
    Drain(tokio::spawn(async move {
        let mut sink = [0u8; 4096];
        while matches!(reader.read(&mut sink).await, Ok(count) if count > 0) {}
    }))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ExitProbe {
    Gone,
    Zombie,
    Running { start_ticks: u64 },
    PermissionDenied,
    Malformed,
    Unknown,
}

fn classify_exit_probe(
    result: Result<crate::containment::Stat, crate::containment::ContainmentError>,
) -> ExitProbe {
    match result {
        Ok(stat) if stat.zombie => ExitProbe::Zombie,
        Ok(stat) => ExitProbe::Running {
            start_ticks: stat.member.start_ticks,
        },
        Err(crate::containment::ContainmentError::Io(error))
            if error.kind() == std::io::ErrorKind::NotFound
                || error.raw_os_error() == Some(rustix::io::Errno::SRCH.raw_os_error()) =>
        {
            ExitProbe::Gone
        }
        Err(crate::containment::ContainmentError::Io(error))
            if error.kind() == std::io::ErrorKind::PermissionDenied =>
        {
            ExitProbe::PermissionDenied
        }
        Err(crate::containment::ContainmentError::InvalidStat) => ExitProbe::Malformed,
        Err(_) => ExitProbe::Unknown,
    }
}

pub(crate) fn exit_verified_with(
    status_present: bool,
    finished: bool,
    expected_start_ticks: u64,
    probe: ExitProbe,
) -> bool {
    if status_present {
        return true;
    }
    if !finished {
        return false;
    }
    match probe {
        ExitProbe::Gone | ExitProbe::Zombie => true,
        ExitProbe::Running { start_ticks } => {
            expected_start_ticks != 0 && start_ticks != expected_start_ticks
        }
        ExitProbe::PermissionDenied | ExitProbe::Malformed | ExitProbe::Unknown => false,
    }
}

/// Процесс сервера. stdin держится открытым всё время жизни: его закрытие, в том числе
/// при смерти супервизора, завершает сервер вместе с его shell.
pub struct ServerProcess {
    pub pid: u32,
    pub start_ticks: u64,
    child: Child,
    stdin: Option<ChildStdin>,
    stdout: Option<BufReader<ChildStdout>>,
    stdout_drain: Option<Drain>,
    _stderr_drain: Option<Drain>,
    finished: bool,
}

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

/// Тестовый шов: отказ Tokio после создания std-ребёнка, но до возврата
/// `Child` наружу. Процесс остаётся жить, как при отказе `build_child`.
#[cfg(any(test, feature = "test-seams"))]
#[doc(hidden)]
pub fn set_after_spawn_fault_hook(hook: impl FnOnce(u32, u64) + 'static) {
    AFTER_SPAWN_FAULT_HOOK.with(|slot| *slot.borrow_mut() = Some(Box::new(hook)));
}

/// Сбросить неиспользованный тестовый шов отказа после создания процесса.
#[cfg(any(test, feature = "test-seams"))]
#[doc(hidden)]
pub fn clear_after_spawn_fault_hook() {
    AFTER_SPAWN_FAULT_HOOK.with(|slot| *slot.borrow_mut() = None);
}

pub(crate) const MAX_READY_LINE: u64 = 64 * 1024;

#[cfg(test)]
pub(super) type ProbeSpawnAttemptHook = dyn Fn(&std::io::Result<Child>) + Send + Sync;

#[cfg(test)]
tokio::task_local! {
    pub(super) static PROBE_SPAWN_ATTEMPT_HOOK: Box<ProbeSpawnAttemptHook>;
}

fn command(
    group: Option<&dyn Containment>,
    executable: &Path,
    workdir: &Path,
    env: &[(OsString, OsString)],
) -> Command {
    let mut cmd = group.map_or_else(
        || Command::new(executable),
        |group| group.command(executable),
    );
    cmd.env_clear()
        .envs(env.iter().map(|(key, value)| (key, value)))
        .args(["serve", "--stdio", "--port", "0"])
        .current_dir(workdir)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(false);
    cmd
}

impl ServerProcess {
    pub async fn spawn(
        executable: &Path,
        workdir: &Path,
        env: &[(OsString, OsString)],
        group: &dyn Containment,
    ) -> Result<Self, LaunchError> {
        Self::spawn_as(executable, workdir, env, group, Some(Access::Ordinary)).await
    }

    pub(super) async fn spawn_as(
        executable: &Path,
        workdir: &Path,
        env: &[(OsString, OsString)],
        group: &dyn Containment,
        access: Option<Access>,
    ) -> Result<Self, LaunchError> {
        let child = spawn_with_retry_io(|| {
            let mut cmd = command(Some(group), executable, workdir, env);
            group.prepare_command(&mut cmd);
            async move {
                let spawned = database::spawn(env, access, || cmd.spawn(), Child::id);
                if let Ok(child) = &spawned
                    && let Some(pid) = child.id()
                {
                    let ticks = crate::containment::start_ticks(pid).unwrap_or(0);
                    if run_after_spawn_fault(pid, ticks) {
                        // Как отказ Tokio в build_child: хендл с kill_on_drop(false)
                        // отпускает уже созданный процесс.
                        return Err(std::io::Error::other("synthetic post-creation spawn fault"));
                    }
                }
                spawned
            }
        })
        .await
        .map_err(LaunchError::Spawn)?;
        let pid = child
            .id()
            .ok_or(LaunchError::Spawn(std::io::Error::other("no pid")))?;
        let member = group
            .members()
            .map_err(|_| LaunchError::Inspect)?
            .into_iter()
            .find(|member| member.pid == pid)
            .ok_or(LaunchError::NotInContainment)?;
        group.register_cli(&member);
        Ok(Self::owning(child, pid, member.start_ticks))
    }

    /// Одна фактическая попытка запуска короткой пробы: без повторов, чтобы
    /// нативный каталог сам вернулся в обычный планировщик при занятом файле.
    fn spawn_probe_child(
        access: Option<Access>,
        executable: &Path,
        workdir: &Path,
        env: &[(OsString, OsString)],
    ) -> std::io::Result<Child> {
        let mut cmd = command(None, executable, workdir, env);
        cmd.process_group(0);
        let result = database::spawn(env, access, || cmd.spawn(), Child::id);
        #[cfg(test)]
        let _ = PROBE_SPAWN_ATTEMPT_HOOK.try_with(|hook| hook(&result));
        result
    }

    fn owning_probe(child: Child) -> Result<Self, LaunchError> {
        let pid = child
            .id()
            .ok_or(LaunchError::Spawn(std::io::Error::other("no pid")))?;
        Ok(Self::owning(child, pid, 0))
    }

    /// Короткий запуск в процессе воркера для чтения каталога: сдерживание принадлежит
    /// супервизорам исполнений, здесь хватает своей группы процессов.
    pub async fn spawn_probe(
        executable: &Path,
        workdir: &Path,
        env: &[(OsString, OsString)],
    ) -> Result<Self, LaunchError> {
        let child = spawn_with_retry_io(|| {
            let result = Self::spawn_probe_child(Some(Access::Ordinary), executable, workdir, env);
            async move { result }
        })
        .await
        .map_err(LaunchError::Spawn)?;
        Self::owning_probe(child)
    }

    /// Одиночная попытка для одноразовой нативной пробы каталога: занятый
    /// исполняемый файл не повторяется внутри пробы, его повторит планировщик.
    pub(super) fn spawn_probe_once(
        access: Option<Access>,
        executable: &Path,
        workdir: &Path,
        env: &[(OsString, OsString)],
    ) -> Result<Self, LaunchError> {
        let child = Self::spawn_probe_child(access, executable, workdir, env)
            .map_err(LaunchError::Spawn)?;
        Self::owning_probe(child)
    }

    fn owning(mut child: Child, pid: u32, start_ticks: u64) -> Self {
        let stdin = child.stdin.take();
        let stdout = child.stdout.take().map(BufReader::new);
        let stderr = child.stderr.take().map(drain);
        Self {
            pid,
            start_ticks,
            child,
            stdin,
            stdout,
            stdout_drain: None,
            _stderr_drain: stderr,
            finished: false,
        }
    }

    /// Первая строка stdout; дальше сервер в stdout не пишет, но вычитывается до конца.
    pub async fn ready_url(&mut self, limit: Duration) -> Result<String, ReadyError> {
        let mut stdout = self.stdout.take().ok_or(ReadyError::NoLine)?;
        let mut line = Vec::new();
        let read = tokio::time::timeout(
            limit,
            (&mut stdout)
                .take(MAX_READY_LINE)
                .read_until(b'\n', &mut line),
        )
        .await;
        self.stdout_drain = Some(drain(stdout));
        match read {
            Ok(Ok(count)) if count > 0 && line.ends_with(b"\n") => {
                parse_ready(String::from_utf8_lossy(&line).trim())
            }
            Ok(Ok(count)) if count > 0 => Err(ReadyError::Malformed),
            _ => Err(ReadyError::NoLine),
        }
    }

    pub fn close_stdin(&mut self) {
        self.stdin.take();
    }

    /// Сигнал группе сервера. После выхода PID мог достаться другому процессу.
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

    /// Выход процесса; `None` — статус уже забрала проверка сдерживания.
    pub async fn wait(&mut self) -> Option<std::process::ExitStatus> {
        match self.child.wait().await {
            Ok(status) => {
                self.finished = true;
                Some(status)
            }
            Err(error) if reaped(&error) => {
                self.finished = true;
                None
            }
            Err(_) => None,
        }
    }

    /// Подтверждённый выход: статус от `wait` или проверенный по времени старта
    /// `pid` уже не тот процесс (в том числе забранный сдерживанием).
    pub fn exit_verified(&self, status: Option<std::process::ExitStatus>) -> bool {
        exit_verified_with(
            status.is_some(),
            self.finished,
            self.start_ticks,
            classify_exit_probe(crate::containment::stat(self.pid)),
        )
    }

    pub fn finished(&self) -> bool {
        self.finished
    }
}

impl Drop for ServerProcess {
    // Брошенный адаптер не оставляет сервера: EOF stdin и SIGTERM дают ему снять свои shell.
    fn drop(&mut self) {
        self.close_stdin();
        self.signal(rustix::process::Signal::TERM);
    }
}

#[cfg(test)]
mod tests {
    use super::{ExitProbe, exit_verified_with};

    #[test]
    fn exit_verification_requires_genuine_missing_or_positive_different_identity() {
        assert!(exit_verified_with(true, false, 42, ExitProbe::Unknown));
        assert!(!exit_verified_with(false, false, 42, ExitProbe::Gone));
        assert!(exit_verified_with(false, true, 42, ExitProbe::Gone));
        assert!(exit_verified_with(false, true, 42, ExitProbe::Zombie));
        assert!(exit_verified_with(
            false,
            true,
            42,
            ExitProbe::Running { start_ticks: 43 }
        ));
        assert!(!exit_verified_with(
            false,
            true,
            42,
            ExitProbe::Running { start_ticks: 42 }
        ));
        assert!(!exit_verified_with(
            false,
            true,
            0,
            ExitProbe::Running { start_ticks: 43 }
        ));
    }

    #[test]
    fn exit_verification_refuses_unreadable_malformed_and_unknown_stat() {
        for probe in [
            ExitProbe::PermissionDenied,
            ExitProbe::Malformed,
            ExitProbe::Unknown,
        ] {
            assert!(
                !exit_verified_with(false, true, 42, probe),
                "unverified stat probe must not permit release: {probe:?}"
            );
        }
    }
}
