//! Задачи на месте на настоящих процессах: оболочка попытки (`canterlot-worker job-shim`),
//! каталоги состояния во временных каталогах и временный HOME.
//!
//! Ожидания событийные: менеджер будит `progress` после каждого шага наблюдателя, сервер
//! аренды публикует снимок очереди, живой вывод приходит кусками. Таймеров и часов в тестах нет.

use std::{
    fs,
    io::{BufRead, BufReader, Read, Write},
    path::{Path, PathBuf},
    process::{Child, Command as Process, Stdio},
    sync::{Arc, Mutex},
    time::Duration,
};

use async_trait::async_trait;
use canterlot_proto::worker::v1::{
    CancelInPlaceJob, Command, JobEnvVar, JobLease, JobOutcome, JobPhase, MediaHeader,
    StartInPlaceJob, command::Kind, record_body::Body,
};
use canterlot_worker::{
    admission::{AdmissionFence, DrainState, FENCE_ENV, FenceIdentity, FenceRelease, FenceState},
    config::JobsConfig,
    containment::LEASE_SOCKET_ENV,
    jobs::{JobError, JobManager, JobSink, JobsRuntime},
    lease,
    lease::server::{LeaseServer, ServerConfig},
};
use tokio::sync::{Notify, watch};
use uuid::Uuid;

const WORKER: &str = env!("CARGO_BIN_EXE_canterlot-worker");
const WAIT: Duration = Duration::from_secs(30);

#[derive(Default)]
struct Recorder {
    facts: Mutex<Vec<Body>>,
    terminals: Mutex<Vec<(String, u32)>>,
    uploads: Mutex<Vec<(MediaHeader, Vec<u8>)>>,
}

#[async_trait]
impl JobSink for Recorder {
    async fn facts(&self, facts: Vec<Body>, terminal: Vec<(String, u32)>) -> Result<(), JobError> {
        self.facts.lock().unwrap().extend(facts);
        self.terminals.lock().unwrap().extend(terminal);
        Ok(())
    }

    async fn upload_log(&self, header: MediaHeader, path: PathBuf) -> Result<(), JobError> {
        let bytes = fs::read(path).map_err(|_| JobError::Io)?;
        self.uploads.lock().unwrap().push((header, bytes));
        Ok(())
    }
}

impl Recorder {
    fn facts(&self) -> Vec<Body> {
        self.facts.lock().unwrap().clone()
    }

    fn finished(&self, job_id: &str) -> Option<canterlot_proto::worker::v1::JobFinished> {
        self.facts().into_iter().find_map(|body| match body {
            Body::JobFinished(fact) if fact.job_id == job_id => Some(fact),
            _ => None,
        })
    }

    /// Названия фактов задачи по порядку записи.
    fn kinds(&self, job_id: &str) -> Vec<&'static str> {
        self.facts()
            .into_iter()
            .filter_map(|body| match body {
                Body::JobDispatched(fact) if fact.job_id == job_id => Some("dispatched"),
                Body::JobWaitingLease(fact) if fact.job_id == job_id => Some("waiting_lease"),
                Body::JobStarted(fact) if fact.job_id == job_id => Some("started"),
                Body::JobFinished(fact) if fact.job_id == job_id => Some("finished"),
                _ => None,
            })
            .collect()
    }

    fn uploaded(&self) -> bool {
        !self.uploads.lock().unwrap().is_empty()
    }
}

/// Ждёт условие, перепроверяя его после каждого события; без события дольше `WAIT` — отказ.
async fn until(progress: Arc<Notify>, what: &str, mut check: impl FnMut() -> bool) {
    tokio::time::timeout(WAIT, async {
        loop {
            let notified = progress.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if check() {
                return;
            }
            notified.await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("timed out waiting for {what}"));
}

/// Убивает потомка по его pid и ждёт, даже если проверка в тесте упала.
struct ChildGuard(Child);

impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Запускает лидера своей сессии: строка из канала означает, что `setsid` уже выполнен.
fn spawn_session_leader() -> ChildGuard {
    let mut child = ChildGuard(
        Process::new("setsid")
            .args(["sh", "-c", "echo ready; exec sleep 600"])
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let mut line = String::new();
    BufReader::new(child.0.stdout.take().unwrap())
        .read_line(&mut line)
        .unwrap();
    assert_eq!(line.trim(), "ready");
    child
}

struct Harness {
    data: tempfile::TempDir,
    work: tempfile::TempDir,
    home: tempfile::TempDir,
    sink: Arc<Recorder>,
    stop: watch::Sender<bool>,
    manager: Arc<JobManager>,
    lease_socket: Option<PathBuf>,
    config: JobsConfig,
}

fn runtime(
    data: &Path,
    work: &Path,
    home: &Path,
    config: &JobsConfig,
    lease_socket: Option<PathBuf>,
    shim: &str,
) -> JobsRuntime {
    let mut rt = JobsRuntime::new(
        data.to_path_buf(),
        vec![work.to_path_buf()],
        config.clone(),
        PathBuf::from(shim),
        lease_socket,
    );
    rt.env = vec![
        ("PATH".into(), "/usr/local/bin:/usr/bin:/bin".into()),
        ("HOME".into(), home.display().to_string()),
        ("USER".into(), "tester".into()),
        ("LANG".into(), "C".into()),
        ("TERM".into(), "dumb".into()),
    ];
    rt.poll_interval = Duration::from_millis(40);
    rt.cancel_grace = Duration::from_millis(600);
    rt.chunk_interval = Duration::from_millis(100);
    rt
}

impl Harness {
    async fn new() -> Self {
        Self::with(JobsConfig::default(), None, WORKER).await
    }

    async fn with(config: JobsConfig, lease_socket: Option<PathBuf>, shim: &str) -> Self {
        let data = tempfile::tempdir().unwrap();
        let work = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        let (stop, shutdown) = watch::channel(false);
        let sink = Arc::new(Recorder::default());
        let manager = JobManager::new(
            runtime(
                data.path(),
                &work.path().canonicalize().unwrap(),
                home.path(),
                &config,
                lease_socket.clone(),
                shim,
            ),
            sink.clone(),
            shutdown,
        );
        manager.set_enabled(true);
        Self {
            data,
            work,
            home,
            sink,
            stop,
            manager,
            lease_socket,
            config,
        }
    }

    async fn wait(&self, what: &str, check: impl FnMut() -> bool) {
        until(self.manager.progress(), what, check).await;
    }

    fn work(&self) -> PathBuf {
        self.work.path().canonicalize().unwrap()
    }

    /// Новый менеджер над теми же каталогами: так выглядит перезапуск воркера.
    async fn restart(&mut self) {
        let _ = self.stop.send(true);
        let old = self.manager.clone();
        until(old.progress(), "old watchers to stop", || {
            old.watching() == 0
        })
        .await;
        let (stop, shutdown) = watch::channel(false);
        self.stop = stop;
        self.manager = JobManager::new(
            runtime(
                self.data.path(),
                &self.work(),
                self.home.path(),
                &self.config,
                self.lease_socket.clone(),
                WORKER,
            ),
            self.sink.clone(),
            shutdown,
        );
        self.manager.set_enabled(true);
    }

    fn start_command(&self, job_id: &str, shell: &str) -> StartInPlaceJob {
        StartInPlaceJob {
            job_id: job_id.into(),
            attempt: 1,
            workdir: self.work().display().to_string(),
            shell: shell.into(),
            env: vec![],
            timeout_seconds: 60,
            lease: JobLease::None as i32,
        }
    }

    fn envelope(kind: Kind) -> Command {
        Command {
            command_id: Uuid::now_v7().to_string(),
            dispatch_attempt: 1,
            kind: Some(kind),
            ..Default::default()
        }
    }

    async fn start(&self, start: StartInPlaceJob) -> String {
        let job_id = start.job_id.clone();
        self.manager
            .start(&Self::envelope(Kind::StartInPlaceJob(start)))
            .await
            .unwrap();
        job_id
    }

    async fn run(&self, shell: &str) -> String {
        let id = Uuid::now_v7().to_string();
        self.start(self.start_command(&id, shell)).await
    }

    async fn cancel(&self, job_id: &str) {
        self.manager
            .cancel(&Self::envelope(Kind::CancelInPlaceJob(CancelInPlaceJob {
                job_id: job_id.into(),
                attempt: 1,
            })))
            .await
            .unwrap();
    }

    fn attempt_dir(&self, job_id: &str) -> PathBuf {
        self.data.path().join("jobs").join(job_id).join("1")
    }

    async fn finished(&self, job_id: &str) -> canterlot_proto::worker::v1::JobFinished {
        self.wait("JobFinished", || self.sink.finished(job_id).is_some())
            .await;
        self.sink.finished(job_id).unwrap()
    }

    /// Журнал загружен: после итога и после загрузки наблюдатель будит `progress`.
    async fn uploaded(&self) {
        self.wait("log upload", || self.sink.uploaded()).await;
    }

    /// Ждёт, пока команда напечатает `needle`: куски живого вывода идут по мере записи.
    async fn output_has(
        chunks: &mut tokio::sync::broadcast::Receiver<canterlot_proto::worker::v1::JobLogChunk>,
        needle: &str,
    ) {
        tokio::time::timeout(WAIT, async {
            let mut seen = String::new();
            loop {
                if let Ok(chunk) = chunks.recv().await {
                    seen.push_str(&String::from_utf8_lossy(&chunk.data));
                    if seen.contains(needle) {
                        return;
                    }
                }
            }
        })
        .await
        .unwrap_or_else(|_| panic!("the command never printed {needle}"));
    }
}

impl Drop for Harness {
    fn drop(&mut self) {
        let _ = self.stop.send(true);
        // Брошенные попытки не должны пережить тест.
        if let Ok(jobs) = fs::read_dir(self.data.path().join("jobs")) {
            for job in jobs.flatten() {
                for attempt in fs::read_dir(job.path()).into_iter().flatten().flatten() {
                    if let Ok(text) = fs::read_to_string(attempt.path().join("pid"))
                        && let Some(pid) = text
                            .split_whitespace()
                            .next()
                            .and_then(|pid| pid.parse::<i32>().ok())
                    {
                        kill_session(pid);
                    }
                }
            }
        }
    }
}

fn session_ids(session: i32) -> Vec<i32> {
    let mut found = Vec::new();
    for entry in fs::read_dir("/proc").into_iter().flatten().flatten() {
        let Some(pid) = entry
            .file_name()
            .to_str()
            .and_then(|name| name.parse::<i32>().ok())
        else {
            continue;
        };
        let Ok(stat) = fs::read_to_string(format!("/proc/{pid}/stat")) else {
            continue;
        };
        let Some(end) = stat.rfind(')') else { continue };
        let fields: Vec<_> = stat[end + 1..].split_whitespace().collect();
        let zombie = fields.first() == Some(&"Z");
        if !zombie && fields.get(3).and_then(|sid| sid.parse::<i32>().ok()) == Some(session) {
            found.push(pid);
        }
    }
    found
}

fn kill_session(session: i32) {
    for pid in session_ids(session) {
        if let Some(pid) = rustix::process::Pid::from_raw(pid) {
            let _ = rustix::process::kill_process(pid, rustix::process::Signal::KILL);
        }
    }
}

fn gunzip(bytes: &[u8]) -> String {
    let mut text = String::new();
    flate2::read::GzDecoder::new(bytes)
        .read_to_string(&mut text)
        .unwrap();
    text
}

#[tokio::test(flavor = "multi_thread")]
async fn success_reports_dispatched_started_finished_with_the_output_tail() {
    let harness = Harness::new().await;
    let id = harness.run("echo hello; echo from-stderr >&2").await;
    let finished = harness.finished(&id).await;
    assert_eq!(finished.outcome, JobOutcome::Succeeded as i32);
    assert_eq!(finished.exit_code, Some(0));
    assert_eq!(finished.tail, b"hello\nfrom-stderr\n");
    assert_eq!(finished.log_bytes, 18);
    assert!(!finished.truncated);
    assert_eq!(
        harness.sink.kinds(&id),
        ["dispatched", "started", "finished"]
    );
    // Команда запуска погашена вместе с фактом «принято», а не держится до конца задачи.
    assert_eq!(harness.sink.terminals.lock().unwrap().len(), 1);
    let started = harness
        .sink
        .facts()
        .into_iter()
        .find_map(|body| match body {
            Body::JobStarted(fact) => Some(fact),
            _ => None,
        });
    let started = started.unwrap();
    assert!(started.pid > 0 && started.start_time > 0, "{started:?}");
    // Журнал уходит вложением через существующий путь загрузки, сжатый.
    harness.uploaded().await;
    let uploads = harness.sink.uploads.lock().unwrap();
    assert_eq!(uploads[0].0.job_id, id);
    assert_eq!(uploads[0].0.job_attempt, 1);
    assert_eq!(uploads[0].0.mime, "application/gzip");
    assert_eq!(gunzip(&uploads[0].1), "hello\nfrom-stderr\n");
    assert_eq!(uploads[0].0.size as usize, uploads[0].1.len());
}

#[tokio::test(flavor = "multi_thread")]
async fn failure_keeps_the_exit_code_and_timeout_wins_over_it() {
    let harness = Harness::new().await;
    let id = harness.run("echo bad >&2; exit 3").await;
    let finished = harness.finished(&id).await;
    assert_eq!(finished.outcome, JobOutcome::Failed as i32);
    assert_eq!(finished.exit_code, Some(3));
    assert_eq!(finished.tail, b"bad\n");

    let slow = Uuid::now_v7().to_string();
    let mut start = harness.start_command(&slow, "echo begun; sleep 30");
    start.timeout_seconds = 1;
    harness.start(start).await;
    let finished = harness.finished(&slow).await;
    assert_eq!(finished.outcome, JobOutcome::TimedOut as i32);
    // Секунда лимита, а не тридцать секунд команды: `timeout` оборвал её сам.
    assert!(
        finished.duration_ms >= 900 && finished.duration_ms < 15_000,
        "{finished:?}"
    );
    assert_eq!(finished.tail, b"begun\n");
}

#[tokio::test(flavor = "multi_thread")]
async fn command_runs_in_the_workdir_with_a_minimal_environment_plus_env() {
    let harness = Harness::new().await;
    let id = Uuid::now_v7().to_string();
    let mut start = harness.start_command(&id, "pwd; echo \"$HOME|$USER|$LANG|$TERM|$MODE\"; env");
    start.env = vec![JobEnvVar {
        name: "MODE".into(),
        value: "deploy".into(),
    }];
    harness.start(start).await;
    let finished = harness.finished(&id).await;
    let text = String::from_utf8(finished.tail).unwrap();
    let mut lines = text.lines();
    assert_eq!(lines.next().unwrap(), harness.work().display().to_string());
    assert_eq!(
        lines.next().unwrap(),
        format!("{}|tester|C|dumb|deploy", harness.home.path().display())
    );
    // Окружение воркера не просачивается: только заданное воркером и `env` задачи.
    for line in lines {
        let name = line.split('=').next().unwrap();
        assert!(
            matches!(
                name,
                "PATH"
                    | "HOME"
                    | "USER"
                    | "LANG"
                    | "TERM"
                    | "MODE"
                    | "PWD"
                    | "SHLVL"
                    | "_"
                    | "OLDPWD"
                    | "LOGNAME"
                    | "SHELL"
                    | "CANTERLOT_ADMISSION_FENCE"
            ) || name.starts_with("XDG_"),
            "unexpected variable {name}"
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn env_file_gives_a_job_only_the_proxy_variables() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("egress.env");
    fs::write(
        &file,
        "# прокси облачного раннера\n\n\
         HTTP_PROXY=socks5h://127.0.0.1:1080\n\
         no_proxy=localhost,127.0.0.1\n\
         SECRET_TOKEN=nope\n\
         PATH=/file/bin\n",
    )
    .unwrap();
    let config = JobsConfig {
        env_file: Some(file),
        ..JobsConfig::default()
    };
    let harness = Harness::with(config, None, WORKER).await;
    let id = Uuid::now_v7().to_string();
    harness
        .start(harness.start_command(
            &id,
            "printf '%s|%s|%s|%s|%s\\n' \"$HTTP_PROXY\" \"$no_proxy\" \
             \"${SECRET_TOKEN-unset}\" \"${HTTPS_PROXY-unset}\" \"$PATH\"",
        ))
        .await;
    let finished = harness.finished(&id).await;
    let text = String::from_utf8(finished.tail).unwrap();
    let line = text.lines().next().expect("command output");
    let fields: Vec<&str> = line.split('|').collect();
    assert_eq!(
        &fields[..4],
        [
            "socks5h://127.0.0.1:1080",
            "localhost,127.0.0.1",
            "unset",
            "unset"
        ],
        "only the allowlisted proxy names reach the job"
    );
    assert!(
        !fields[4].starts_with("/file/bin"),
        "PATH from the file must not reach the job: {}",
        fields[4]
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_missing_env_file_adds_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let config = JobsConfig {
        env_file: Some(dir.path().join("absent.env")),
        ..JobsConfig::default()
    };
    let harness = Harness::with(config, None, WORKER).await;
    let id = Uuid::now_v7().to_string();
    harness
        .start(harness.start_command(
            &id,
            "printf '%s|%s\\n' \"${HTTP_PROXY-unset}\" \"${no_proxy-unset}\"",
        ))
        .await;
    let finished = harness.finished(&id).await;
    let text = String::from_utf8(finished.tail).unwrap();
    assert_eq!(text.lines().next(), Some("unset|unset"));
}

#[tokio::test(flavor = "multi_thread")]
async fn env_file_does_not_touch_the_worker_environment() {
    let before = std::env::var_os("HTTPS_PROXY");
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("egress.env");
    fs::write(&file, "HTTPS_PROXY=socks5h://127.0.0.1:1080\n").unwrap();
    let config = JobsConfig {
        env_file: Some(file),
        ..JobsConfig::default()
    };
    let harness = Harness::with(config, None, WORKER).await;
    let id = Uuid::now_v7().to_string();
    harness
        .start(harness.start_command(&id, "printf '%s\\n' \"$HTTPS_PROXY\""))
        .await;
    let finished = harness.finished(&id).await;
    let text = String::from_utf8(finished.tail).unwrap();
    assert_eq!(text.lines().next(), Some("socks5h://127.0.0.1:1080"));
    assert_eq!(
        std::env::var_os("HTTPS_PROXY"),
        before,
        "the worker process keeps its own environment"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn lease_variables_cannot_be_smuggled_through_env() {
    let harness = Harness::new().await;
    let id = Uuid::now_v7().to_string();
    let mut start = harness.start_command(&id, "true");
    start.env = vec![JobEnvVar {
        name: "CANTERLOT_LEASE_HELD".into(),
        value: "unleased".into(),
    }];
    let refused = harness
        .manager
        .start(&Harness::envelope(Kind::StartInPlaceJob(start)))
        .await;
    assert!(matches!(refused, Err(JobError::Invalid)));
    assert!(!harness.data.path().join("jobs").join(&id).exists());
}

#[tokio::test(flavor = "multi_thread")]
async fn cancel_before_start_prevents_the_command_from_ever_running() {
    let harness = Harness::new().await;
    let id = Uuid::now_v7().to_string();
    harness.cancel(&id).await;
    let marker = harness.work().join("ran");
    harness
        .start(harness.start_command(&id, &format!("touch {}", marker.display())))
        .await;
    let finished = harness.finished(&id).await;
    assert_eq!(finished.outcome, JobOutcome::Canceled as i32);
    assert_eq!(finished.exit_code, None);
    // Итог записан без запуска оболочки: ни `pid`, ни факта запуска.
    assert!(!harness.attempt_dir(&id).join("pid").exists());
    assert!(!marker.exists(), "a cancelled job must not start");
    assert!(!harness.sink.kinds(&id).contains(&"started"));
}

/// Оболочку убили, а команда не слушает TERM: лидера сессии уже нет, воркер участников
/// заранее не видел, и их опознаёт записанный хранитель. Отмена не подтверждается, пока
/// они живы.
#[tokio::test(flavor = "multi_thread")]
async fn cancel_kills_survivors_that_outlive_the_shim() {
    let harness = Harness::new().await;
    let mut chunks = harness.manager.subscribe_chunks();
    let pids = harness.work().join("pids");
    let id = harness
        .run(&format!(
            "trap '' TERM; sleep 300 & echo $! > {pids}; echo ready; wait",
            pids = pids.display()
        ))
        .await;
    Harness::output_has(&mut chunks, "ready").await;
    let sleeper: i32 = fs::read_to_string(&pids).unwrap().trim().parse().unwrap();
    let leader = canterlot_worker::jobs::state::read_leader(&harness.attempt_dir(&id)).unwrap();
    canterlot_worker::containment::signal_member(
        &canterlot_worker::containment::Member {
            pid: leader.pid,
            start_ticks: leader.start_ticks,
        },
        rustix::process::Signal::KILL,
    );
    harness.cancel(&id).await;
    let finished = harness.finished(&id).await;
    assert_eq!(finished.outcome, JobOutcome::Canceled as i32);
    assert!(
        !fs::read_to_string(format!("/proc/{sleeper}/stat"))
            .is_ok_and(|stat| !stat.contains(") Z") && !stat.contains(") X")),
        "the confirmation came while a survivor was alive"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn cancel_during_the_run_is_confirmed_only_after_the_group_is_gone() {
    let harness = Harness::new().await;
    let mut chunks = harness.manager.subscribe_chunks();
    let pids = harness.work().join("pids");
    // Внуки в своей группе и в своей сессии: подтверждение не должно опередить их смерть.
    let id = harness
        .run(&format!(
            "sleep 300 & echo $! >> {pids}; setsid sleep 300 & echo $! >> {pids}; echo ready; wait",
            pids = pids.display()
        ))
        .await;
    Harness::output_has(&mut chunks, "ready").await;
    let leader = fs::read_to_string(harness.attempt_dir(&id).join("pid"))
        .unwrap()
        .split_whitespace()
        .next()
        .unwrap()
        .parse::<i32>()
        .unwrap();
    assert!(!session_ids(leader).is_empty());
    let sleepers: Vec<i32> = fs::read_to_string(&pids)
        .unwrap()
        .lines()
        .map(|line| line.trim().parse().unwrap())
        .collect();
    assert_eq!(sleepers.len(), 2);
    harness.cancel(&id).await;
    let finished = harness.finished(&id).await;
    assert_eq!(finished.outcome, JobOutcome::Canceled as i32);
    // К моменту факта сессия пуста: фоновый потомок убит.
    assert_eq!(session_ids(leader), Vec::<i32>::new());
    let alive = |pid: i32| {
        fs::read_to_string(format!("/proc/{pid}/stat"))
            .is_ok_and(|stat| !stat.contains(") Z") && !stat.contains(") X"))
    };
    assert!(!alive(sleepers[0]), "the background child is gone");
    // Процесс, ушедший в свою сессию, остаётся: границей служит сессия попытки.
    for pid in sleepers {
        if let Some(pid) = rustix::process::Pid::from_raw(pid) {
            let _ = rustix::process::kill_process(pid, rustix::process::Signal::KILL);
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn crash_between_claim_and_pid_becomes_launch_interrupted_and_never_runs() {
    // Воркер занял каталог и умер до записи `pid`: оболочка так и не запустилась.
    let harness = Harness::new().await;
    let id = Uuid::now_v7().to_string();
    fs::create_dir_all(harness.attempt_dir(&id)).unwrap();
    harness.manager.recover().await;
    let finished = harness.finished(&id).await;
    assert_eq!(finished.outcome, JobOutcome::LaunchInterrupted as i32);
    assert_eq!(finished.exit_code, None);

    // Описание записано, а оболочки нет: тот же исход, команда не запускалась.
    let claimed = Harness::new().await;
    let marker = claimed.work().join("ran");
    let id = Uuid::now_v7().to_string();
    let dir = claimed.attempt_dir(&id);
    fs::create_dir_all(&dir).unwrap();
    let spec = serde_json::json!({
        "job_id": id, "attempt": 1, "command_id": "", "dispatch_attempt": 0,
        "workdir": claimed.work().display().to_string(),
        "shell": format!("touch {}", marker.display()),
        "env": [], "timeout_seconds": 60, "lease": "none", "lease_socket": null,
        "log_max_bytes": 1_048_576, "label": "job",
    });
    fs::write(dir.join("spec.json"), spec.to_string()).unwrap();
    claimed.manager.recover().await;
    let finished = claimed.finished(&id).await;
    assert_eq!(finished.outcome, JobOutcome::LaunchInterrupted as i32);
    assert!(!marker.exists());

    // Оболочка стартовала, но не дошла до `pid`: тот же исход.
    let broken = Harness::with(JobsConfig::default(), None, "/bin/true").await;
    let marker = broken.work().join("ran");
    let id = broken.run(&format!("touch {}", marker.display())).await;
    let finished = broken.finished(&id).await;
    assert_eq!(finished.outcome, JobOutcome::LaunchInterrupted as i32);
    assert!(!marker.exists());
}

/// Машина перезагрузилась во время задачи: в каталоге попытки остался `pid` лидера прошлой
/// загрузки, а в новой загрузке этот номер занял лидер чужой сессии. Попытка закрывается
/// сразу, и чужая сессия не получает ни одного сигнала.
#[tokio::test(flavor = "multi_thread")]
async fn attempt_of_a_previous_boot_never_signals_the_new_owner_of_its_pid() {
    for cancel in [true, false] {
        let harness = Harness::new().await;
        let mut foreign = spawn_session_leader();
        let pid = foreign.0.id();
        let ticks = canterlot_worker::containment::start_ticks(pid).unwrap();
        let id = Uuid::now_v7().to_string();
        let dir = harness.attempt_dir(&id);
        fs::create_dir_all(&dir).unwrap();
        let spec = serde_json::json!({
            "job_id": id, "attempt": 1, "command_id": "", "dispatch_attempt": 0,
            "workdir": harness.work().display().to_string(),
            "shell": "true",
            "env": [], "timeout_seconds": 60, "lease": "none", "lease_socket": null,
            "log_max_bytes": 1_048_576, "label": "job",
        });
        fs::write(dir.join("spec.json"), spec.to_string()).unwrap();
        // Третье поле — загрузка, в которой оболочка записала файл: здесь она не текущая.
        let previous_boot = Uuid::now_v7();
        fs::write(dir.join("pid"), format!("{pid} {ticks} {previous_boot}\n")).unwrap();
        if cancel {
            fs::write(dir.join("cancel"), "").unwrap();
        }
        harness.manager.recover().await;
        let finished = harness.finished(&id).await;
        let expected = if cancel {
            JobOutcome::Canceled
        } else {
            JobOutcome::Failed
        };
        assert_eq!(finished.outcome, expected as i32, "cancel={cancel}");
        assert_eq!(finished.exit_code, None);
        assert!(
            foreign.0.try_wait().unwrap().is_none(),
            "a session of the current boot was signalled (cancel={cancel})"
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn restart_after_pid_reattaches_without_relaunching() {
    let mut harness = Harness::new().await;
    let mut chunks = harness.manager.subscribe_chunks();
    let counter = harness.work().join("launches");
    let id = harness
        .run(&format!(
            "echo x >> {counter}; echo up; sleep 2; echo end",
            counter = counter.display()
        ))
        .await;
    Harness::output_has(&mut chunks, "up").await;
    harness
        .wait("started fact", || {
            harness.sink.kinds(&id).contains(&"started")
        })
        .await;
    let before = harness.sink.facts().len();

    harness.restart().await;
    // Хаб повторно присылает ту же команду, воркер заново проигрывает сохранённые.
    harness.manager.recover().await;
    harness
        .manager
        .start(&Harness::envelope(Kind::StartInPlaceJob(
            harness.start_command(&id, "echo SHOULD-NOT-RUN"),
        )))
        .await
        .unwrap();
    let finished = harness.finished(&id).await;
    assert_eq!(finished.outcome, JobOutcome::Succeeded as i32);
    assert_eq!(finished.tail, b"up\nend\n");
    assert_eq!(
        fs::read_to_string(&counter).unwrap().lines().count(),
        1,
        "the command ran exactly once"
    );
    assert!(harness.sink.facts().len() > before);
    // Факт запуска не дублируется после перезапуска.
    let started = harness
        .sink
        .kinds(&id)
        .into_iter()
        .filter(|kind| *kind == "started")
        .count();
    assert_eq!(started, 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn workdir_must_canonicalize_to_itself_inside_the_allowed_roots() {
    let harness = Harness::new().await;
    let marker = harness.work().join("ran");
    let shell = format!("touch {}", marker.display());
    let sub = harness.work().join("sub");
    fs::create_dir(&sub).unwrap();
    let link = harness.work().join("link");
    std::os::unix::fs::symlink(&sub, &link).unwrap();
    let outside = tempfile::tempdir().unwrap();
    let outside_link = harness.work().join("escape");
    std::os::unix::fs::symlink(outside.path(), &outside_link).unwrap();

    for refused in [
        // символьная ссылка: канонический путь иной
        link.display().to_string(),
        // `..` и лишний слэш
        format!("{}/sub/../sub", harness.work().display()),
        format!("{}//sub", harness.work().display()),
        // за корнем
        outside.path().display().to_string(),
        outside_link.display().to_string(),
        // не абсолютный, нет такого, корень файловой системы
        "relative/dir".into(),
        harness.work().join("missing").display().to_string(),
        "/".into(),
    ] {
        let id = Uuid::now_v7().to_string();
        let mut start = harness.start_command(&id, &shell);
        start.workdir = refused.clone();
        harness.start(start).await;
        let finished = harness.finished(&id).await;
        assert_eq!(
            finished.outcome,
            JobOutcome::WorkdirRefused as i32,
            "{refused}"
        );
        assert_eq!(harness.sink.kinds(&id), ["dispatched", "finished"]);
        assert!(!harness.attempt_dir(&id).join("pid").exists());
    }
    assert!(!marker.exists(), "no refused job may run");

    let id = Uuid::now_v7().to_string();
    let mut start = harness.start_command(&id, "pwd");
    start.workdir = sub.display().to_string();
    harness.start(start).await;
    assert_eq!(
        harness.finished(&id).await.outcome,
        JobOutcome::Succeeded as i32
    );
}

/// На замке `flock` файла кто-то ждёт: в `/proc/locks` ожидающий стоит строкой со стрелкой,
/// а файл назван номером устройства и inode.
fn flock_has_waiter(path: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    let Ok(inode) = fs::metadata(path).map(|meta| meta.ino()) else {
        return false;
    };
    let suffix = format!(":{inode}");
    fs::read_to_string("/proc/locks")
        .unwrap()
        .lines()
        .filter(|line| line.contains("->") && line.contains("FLOCK"))
        .any(|line| {
            line.split_whitespace()
                .any(|field| field.ends_with(&suffix))
        })
}

/// Исполняемый файл-обёртка: тот же воркер, но оболочка попытки останавливается перед
/// созданием процесса команды (тестовый шов `CANTERLOT_JOB_SHIM_PAUSE`).
fn pausing_shim(dir: &Path) -> String {
    use std::os::unix::fs::PermissionsExt;
    let path = dir.join("pausing-shim.sh");
    fs::write(
        &path,
        format!("#!/bin/sh\nexport CANTERLOT_JOB_SHIM_PAUSE=1\nexec {WORKER} \"$@\"\n"),
    )
    .unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
    path.display().to_string()
}

#[tokio::test(flavor = "multi_thread")]
async fn workdir_swapped_for_a_symlink_while_waiting_for_the_lease_is_refused() {
    let root = tempfile::tempdir().unwrap();
    fs::create_dir(root.path().join("data")).unwrap();
    fs::create_dir(root.path().join("runtime")).unwrap();
    let (stop, _) = watch::channel(false);
    let config = ServerConfig::new(
        Some(&root.path().join("runtime")),
        &root.path().join("data"),
        2,
    );
    let socket = config.socket.clone();
    let server = LeaseServer::start(config, stop.subscribe());
    let harness = Harness::with(JobsConfig::default(), Some(socket.clone()), WORKER).await;
    let mut gate = HeldLease::take("gate", &socket, root.path());
    snapshot_until(&server, "the gate to be held", |s| s.holders.len() == 1).await;

    // Каталог проходит проверку воркера, затем попытка встаёт в очередь за гейтом.
    let sub = harness.work().join("sub");
    let other = harness.work().join("other");
    fs::create_dir(&sub).unwrap();
    fs::create_dir(&other).unwrap();
    let marker = harness.work().join("ran");
    let id = Uuid::now_v7().to_string();
    let mut start = harness.start_command(
        &id,
        &format!("touch {}; touch ./ran-in-cwd", marker.display()),
    );
    start.workdir = sub.display().to_string();
    start.lease = JobLease::Build as i32;
    harness.start(start).await;
    snapshot_until(&server, "the job to queue behind the gate", |s| {
        s.waiters.len() == 1
    })
    .await;

    // Пока попытка ждёт, каталог подменяют ссылкой на другой каталог внутри того же корня.
    fs::remove_dir(&sub).unwrap();
    std::os::unix::fs::symlink(&other, &sub).unwrap();
    gate.release();

    let finished = harness.finished(&id).await;
    assert_eq!(finished.outcome, JobOutcome::WorkdirRefused as i32);
    assert_eq!(finished.exit_code, None);
    assert!(!marker.exists(), "the command must not run");
    assert!(!other.join("ran-in-cwd").exists());
    assert!(!harness.sink.kinds(&id).contains(&"started"));
    assert!(!harness.attempt_dir(&id).join("started").exists());
    server.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn workdir_swapped_after_the_check_does_not_move_the_command() {
    let shims = tempfile::tempdir().unwrap();
    let harness = Harness::with(JobsConfig::default(), None, &pausing_shim(shims.path())).await;
    let sub = harness.work().join("sub");
    let moved = harness.work().join("moved");
    let other = harness.work().join("other");
    fs::create_dir(&sub).unwrap();
    fs::create_dir(&other).unwrap();
    let id = Uuid::now_v7().to_string();
    let mut start = harness.start_command(&id, "touch ./ran-in-cwd");
    start.workdir = sub.display().to_string();
    harness.start(start).await;

    // Оболочка проверила каталог и стоит перед созданием процесса: путь подменяют.
    let dir = harness.attempt_dir(&id);
    harness
        .wait("the shim to reach the start", || {
            dir.join("pause_reached").exists()
        })
        .await;
    fs::rename(&sub, &moved).unwrap();
    std::os::unix::fs::symlink(&other, &sub).unwrap();
    fs::write(dir.join("pause_release"), b"").unwrap();

    let finished = harness.finished(&id).await;
    assert_eq!(finished.outcome, JobOutcome::Succeeded as i32);
    assert!(
        moved.join("ran-in-cwd").exists(),
        "the command runs in the directory that was checked"
    );
    assert!(
        !other.join("ran-in-cwd").exists(),
        "the swapped path must not be followed"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn cancel_is_serialized_with_process_creation_and_leaves_no_survivor() {
    let shims = tempfile::tempdir().unwrap();
    let harness = Harness::with(JobsConfig::default(), None, &pausing_shim(shims.path())).await;
    let marker = harness.work().join("ran");
    let id = harness
        .run(&format!("touch {}; sleep 300", marker.display()))
        .await;
    let dir = harness.attempt_dir(&id);
    harness
        .wait("the shim to reach the start", || {
            dir.join("pause_reached").exists()
        })
        .await;

    // Оболочка прошла последнюю проверку отмены и стоит перед созданием процесса. Отмена не
    // может сохраниться в этом окне: иначе команда стартовала бы после сохранённой отмены.
    let manager = harness.manager.clone();
    let cancel_id = id.clone();
    let cancel = tokio::spawn(async move {
        manager
            .cancel(&Harness::envelope(Kind::CancelInPlaceJob(
                CancelInPlaceJob {
                    job_id: cancel_id,
                    attempt: 1,
                },
            )))
            .await
    });
    let lock = dir.join("start.lock");
    harness
        .wait("the cancel to queue behind the start lock", || {
            flock_has_waiter(&lock)
        })
        .await;
    assert!(
        !cancel.is_finished() && !dir.join("cancel").exists(),
        "a cancel must not be persisted between the last check and the process creation"
    );
    fs::write(dir.join("pause_release"), b"").unwrap();
    cancel.await.unwrap().unwrap();

    // Отмена сохранена после создания процесса: группа убрана, живых не осталось.
    let finished = harness.finished(&id).await;
    assert_eq!(
        finished.outcome,
        JobOutcome::Canceled as i32,
        "exit code {:?}",
        finished.exit_code
    );
    let leader = fs::read_to_string(dir.join("pid"))
        .unwrap()
        .split_whitespace()
        .next()
        .unwrap()
        .parse::<i32>()
        .unwrap();
    assert_eq!(session_ids(leader), Vec::<i32>::new());
}

#[tokio::test(flavor = "multi_thread")]
async fn log_is_capped_on_disk_and_the_upload_has_head_marker_and_tail() {
    let config = JobsConfig {
        log_max_mib: 1,
        ..Default::default()
    };
    let harness = Harness::with(config, None, WORKER).await;
    let id = harness
        .run("echo HEAD-LINE; head -c 6000000 /dev/zero | tr '\\0' 'x'; echo; echo TAIL-LINE")
        .await;
    let finished = harness.finished(&id).await;
    assert_eq!(finished.outcome, JobOutcome::Succeeded as i32);
    assert!(finished.truncated);
    assert_eq!(finished.log_bytes, 10 + 6_000_000 + 1 + 10);
    assert!(finished.tail.ends_with(b"TAIL-LINE\n"));
    assert!(finished.tail.len() <= 32 * 1024);
    let on_disk: u64 = fs::read_dir(harness.attempt_dir(&id))
        .unwrap()
        .flatten()
        .filter(|entry| {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            name == "log.head" || name.starts_with("log.t.")
        })
        .map(|entry| entry.metadata().unwrap().len())
        .sum();
    assert!(on_disk <= 1024 * 1024, "{on_disk}");
    harness.uploaded().await;
    let text = gunzip(&harness.sink.uploads.lock().unwrap()[0].1);
    assert!(text.starts_with("HEAD-LINE\n"));
    assert!(text.contains("bytes omitted"));
    assert!(text.ends_with("TAIL-LINE\n"));
    assert!(text.len() < 1024 * 1024 + 100);
}

/// Держатель аренды: настоящая обёртка `lease run --strict`, которая ждёт слот сколько нужно,
/// поэтому сокет сервера может подняться позже неё.
struct HeldLease {
    child: std::process::Child,
    go: PathBuf,
}

impl HeldLease {
    fn take(kind: &str, socket: &Path, dir: &Path) -> Self {
        let go = dir.join("holder.go");
        let script = format!("while [ ! -e {go:?} ]; do sleep 0.05; done", go = go);
        let mut command = Process::new(WORKER);
        command
            .args([
                "lease", "run", "--kind", kind, "--strict", "--", "sh", "-c", &script,
            ])
            .env(LEASE_SOCKET_ENV, socket)
            .env_remove("CANTERLOT_LEASE_HELD")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        Self {
            child: command.spawn().unwrap(),
            go,
        }
    }

    fn release(&mut self) {
        fs::write(&self.go, b"").unwrap();
        let _ = self.child.wait();
    }
}

impl Drop for HeldLease {
    fn drop(&mut self) {
        let _ = fs::write(&self.go, b"");
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

async fn snapshot_until(
    server: &LeaseServer,
    what: &str,
    mut check: impl FnMut(&canterlot_worker::lease::Snapshot) -> bool,
) {
    let mut snapshot = server.snapshot();
    tokio::time::timeout(WAIT, snapshot.wait_for(|snapshot| check(snapshot)))
        .await
        .unwrap_or_else(|_| panic!("timed out waiting for {what}"))
        .unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn strict_lease_waits_behind_a_held_gate_and_never_runs_unleased() {
    let root = tempfile::tempdir().unwrap();
    fs::create_dir(root.path().join("data")).unwrap();
    fs::create_dir(root.path().join("runtime")).unwrap();
    let (stop, _) = watch::channel(false);
    let config = ServerConfig::new(
        Some(&root.path().join("runtime")),
        &root.path().join("data"),
        2,
    );
    let socket = config.socket.clone();
    let server = LeaseServer::start(config, stop.subscribe());

    let harness = Harness::with(JobsConfig::default(), Some(socket.clone()), WORKER).await;
    let mut gate = HeldLease::take("gate", &socket, root.path());
    snapshot_until(&server, "the gate to be held", |s| s.holders.len() == 1).await;

    let marker = harness.work().join("ran");
    let id = Uuid::now_v7().to_string();
    let mut start = harness.start_command(&id, &format!("touch {}; echo leased", marker.display()));
    start.lease = JobLease::Build as i32;
    harness.start(start).await;

    // Попытка стоит в очереди сервера за гейтом: слот ей не выдан, команда не запущена,
    // запуска вне аренды нет.
    snapshot_until(&server, "the job to queue behind the gate", |s| {
        s.waiters.len() == 1
    })
    .await;
    harness
        .wait("waiting_lease fact", || {
            harness.sink.kinds(&id).contains(&"waiting_lease")
        })
        .await;
    assert!(!marker.exists(), "no unleased fallback behind a gate");
    assert!(!harness.sink.kinds(&id).contains(&"started"));
    assert!(harness.sink.finished(&id).is_none());
    assert_eq!(server.snapshot().borrow().holders.len(), 1);

    gate.release();
    let finished = harness.finished(&id).await;
    assert_eq!(finished.outcome, JobOutcome::Succeeded as i32);
    assert_eq!(finished.tail, b"leased\n");
    assert!(marker.exists());
    assert_eq!(
        harness.sink.kinds(&id),
        ["dispatched", "waiting_lease", "started", "finished"]
    );
    server.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn strict_lease_without_a_worker_socket_keeps_waiting_instead_of_running() {
    // Путь, которого не бывает (каталог — обычный файл): обёртка сразу видит недоступный
    // воркер, а не высиживает 10 с, повторяя отсутствующий сокет. Тот путь проверяет lease.
    let nowhere = tempfile::tempdir().unwrap();
    fs::write(nowhere.path().join("file"), "").unwrap();
    let harness = Harness::with(
        JobsConfig::default(),
        Some(nowhere.path().join("file/missing.sock")),
        WORKER,
    )
    .await;
    let marker = harness.work().join("ran");
    let id = Uuid::now_v7().to_string();
    let mut start = harness.start_command(&id, &format!("touch {}", marker.display()));
    start.lease = JobLease::Gate as i32;
    harness.start(start).await;
    // Оболочка сама сообщает, что воркера нет и она продолжает ждать. Факт об ожидании пишет
    // наблюдатель своим шагом, и строка журнала может появиться раньше него: ждём оба.
    let shim_log = harness.attempt_dir(&id).join("shim.log");
    harness
        .wait("the shim to report the missing socket", || {
            fs::read_to_string(&shim_log).is_ok_and(|log| log.contains("still waiting"))
                && harness.sink.kinds(&id).contains(&"waiting_lease")
        })
        .await;
    assert!(!marker.exists());
    assert_eq!(harness.sink.kinds(&id), ["dispatched", "waiting_lease"]);
    // Отмена в ожидании снимает попытку, не запустив команду.
    harness.cancel(&id).await;
    let finished = harness.finished(&id).await;
    assert_eq!(finished.outcome, JobOutcome::Canceled as i32);
    assert!(!marker.exists());
}

/// Характеризация №11: при недоступном сокете строгая попытка с арендой ждёт и не стартует,
/// а попытка без аренды в том же менеджере запускается и завершается. Запрет обслуживания
/// обязан остановить вторую до локального старта, не полагаясь на сокет аренды.
#[tokio::test(flavor = "multi_thread")]
async fn lease_free_job_runs_while_a_leased_shim_waits_for_a_missing_worker() {
    let nowhere = tempfile::tempdir().unwrap();
    fs::write(nowhere.path().join("file"), "").unwrap();
    let harness = Harness::with(
        JobsConfig::default(),
        Some(nowhere.path().join("file/missing.sock")),
        WORKER,
    )
    .await;
    let leased = Uuid::now_v7().to_string();
    let mut start = harness.start_command(&leased, "echo leased");
    start.lease = JobLease::Build as i32;
    harness.start(start).await;
    let shim_log = harness.attempt_dir(&leased).join("shim.log");
    harness
        .wait("the leased shim to wait without a socket", || {
            fs::read_to_string(&shim_log).is_ok_and(|log| log.contains("still waiting"))
                && harness.sink.kinds(&leased).contains(&"waiting_lease")
        })
        .await;

    let free = harness.run("echo free").await;
    let finished = harness.finished(&free).await;
    assert_eq!(finished.outcome, JobOutcome::Succeeded as i32);
    assert_eq!(finished.tail, b"free\n");
    assert_eq!(harness.sink.kinds(&leased), ["dispatched", "waiting_lease"]);
    assert!(harness.sink.finished(&leased).is_none());

    harness.cancel(&leased).await;
    let finished = harness.finished(&leased).await;
    assert_eq!(finished.outcome, JobOutcome::Canceled as i32);
}

#[tokio::test(flavor = "multi_thread")]
async fn sweep_removes_only_the_expired_attempt_directory() {
    let harness = Harness::new().await;
    let old = harness.run("echo old").await;
    harness.finished(&old).await;
    harness.uploaded().await;
    let fresh = harness.run("echo fresh").await;
    harness.finished(&fresh).await;
    harness
        .wait("both logs uploaded", || {
            harness.sink.uploads.lock().unwrap().len() == 2
        })
        .await;
    // Соседняя незавершённая попытка той же задачи и посторонние файлы остаются.
    let sibling = harness.data.path().join("jobs").join(&old).join("2");
    fs::create_dir_all(&sibling).unwrap();
    // Настоящий лидер своей сессии: поддельный pid 1 в контейнере убил бы весь гейт.
    let sibling_leader = spawn_session_leader();
    let leader_pid = sibling_leader.0.id();
    let leader_ticks = canterlot_worker::containment::start_ticks(leader_pid).unwrap();
    fs::write(
        sibling.join("pid"),
        format!("{leader_pid} {leader_ticks}\n"),
    )
    .unwrap();
    let stranger = harness.data.path().join("jobs").join("stranger.txt");
    fs::write(&stranger, "keep").unwrap();
    let workfile = harness.work().join("data.txt");
    fs::write(&workfile, "keep").unwrap();

    // Срок ещё не вышел: ничего не убрано.
    let now = canterlot_worker::jobs::state::now_ms();
    assert_eq!(harness.manager.sweep(now).await, 0);
    assert!(harness.attempt_dir(&old).exists());

    // Через три дня и час: убирается только каталог завершённой попытки каждой задачи.
    let later = now + (3 * 24 + 1) * 3600 * 1000;
    assert_eq!(harness.manager.sweep(later).await, 2);
    assert!(!harness.attempt_dir(&old).exists());
    assert!(!harness.attempt_dir(&fresh).exists());
    assert!(sibling.exists(), "unfinished sibling attempt stays");
    assert!(
        harness.data.path().join("jobs").join(&old).exists(),
        "job directory with a live attempt stays"
    );
    assert!(
        !harness.data.path().join("jobs").join(&fresh).exists(),
        "an emptied job directory goes with its last attempt"
    );
    assert!(stranger.exists());
    assert!(workfile.exists());
}

#[tokio::test(flavor = "multi_thread")]
async fn facts_are_written_only_while_the_capability_is_negotiated() {
    let harness = Harness::new().await;
    harness.manager.set_enabled(false);
    // Без согласованной возможности команда не принимается и состояния не создаёт.
    let id = Uuid::now_v7().to_string();
    let refused = harness
        .manager
        .start(&Harness::envelope(Kind::StartInPlaceJob(
            harness.start_command(&id, "echo never"),
        )))
        .await;
    assert!(matches!(refused, Err(JobError::NotNegotiated)));
    assert!(harness.sink.facts().is_empty());
    assert!(!harness.data.path().join("jobs").join(&id).exists());

    // Задача, начатая на согласованном соединении, доживает разрыв без записи фактов:
    // итог ждёт нового согласованного соединения и отчёта.
    harness.manager.set_enabled(true);
    let mut chunks = harness.manager.subscribe_chunks();
    let live = harness.run("echo up; sleep 1; echo down").await;
    Harness::output_has(&mut chunks, "up").await;
    harness
        .wait("started fact", || {
            harness.sink.kinds(&live).contains(&"started")
        })
        .await;
    harness.manager.set_enabled(false);
    let seen = harness.sink.facts().len();
    // Задача заканчивается сама, пока соединения нет: итог лежит на диске, а не в журнале.
    harness
        .wait("the job to finish on disk", || {
            fs::read_to_string(harness.attempt_dir(&live).join("result.json")).is_ok()
        })
        .await;
    assert_eq!(
        harness.sink.facts().len(),
        seen,
        "no job facts on a connection without the capability"
    );
    harness.manager.set_enabled(true);
    let finished = harness.finished(&live).await;
    assert_eq!(finished.outcome, JobOutcome::Succeeded as i32);
}

#[tokio::test(flavor = "multi_thread")]
async fn jobs_report_lists_every_known_job_with_its_last_state() {
    let harness = Harness::new().await;
    let done = harness.run("echo ok").await;
    harness.finished(&done).await;
    let failed = harness.run("exit 5").await;
    harness.finished(&failed).await;
    let running = harness.run("sleep 30").await;
    harness
        .wait("started fact", || {
            harness.sink.kinds(&running).contains(&"started")
        })
        .await;
    // Попытка, у которой воркер умер до запуска оболочки, в отчёте ещё «принята».
    let claimed = Uuid::now_v7().to_string();
    let dir = harness.data.path().join("jobs").join(&claimed).join("1");
    fs::create_dir_all(&dir).unwrap();

    let report = harness.manager.report().await;
    let find = |id: &str| report.jobs.iter().find(|job| job.job_id == id);
    let done = find(&done).unwrap();
    assert_eq!(done.phase, JobPhase::Finished as i32);
    assert_eq!(done.outcome, JobOutcome::Succeeded as i32);
    assert_eq!(done.exit_code, Some(0));
    assert_eq!(done.log_bytes, 3);
    let failed = find(&failed).unwrap();
    assert_eq!(failed.outcome, JobOutcome::Failed as i32);
    assert_eq!(failed.exit_code, Some(5));
    let running = find(&running).unwrap();
    assert_eq!(running.phase, JobPhase::Running as i32);
    assert!(running.pid > 0 && running.start_time > 0 && running.started_at_ms > 0);
    assert_eq!(running.outcome, JobOutcome::Unspecified as i32);
    let claimed = find(&claimed).unwrap();
    assert_eq!(claimed.phase, JobPhase::Dispatched as i32);
    assert_eq!(report.jobs.len(), 4);
    assert!(report.observed_at_ms > 0);
    harness.cancel(&running.job_id.clone()).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn live_output_arrives_as_ordered_rate_limited_chunks() {
    let harness = Harness::new().await;
    let mut chunks = harness.manager.subscribe_chunks();
    let id = harness
        .run("for i in 1 2 3 4 5 6; do echo line-$i; sleep 0.2; done")
        .await;
    harness.finished(&id).await;
    let mut seen = Vec::new();
    let mut position = 0;
    while let Ok(chunk) = chunks.try_recv() {
        assert_eq!(chunk.job_id, id);
        assert_eq!(chunk.attempt, 1);
        assert!(chunk.offset >= position, "chunks never go backwards");
        assert!(chunk.data.len() <= 16 * 1024);
        position = chunk.offset + chunk.data.len() as u64;
        seen.extend(chunk.data);
    }
    let text = String::from_utf8(seen).unwrap();
    assert!(text.starts_with("line-1\n"), "{text}");
    assert!(text.contains("line-3\n"));
}

#[tokio::test(flavor = "multi_thread")]
async fn an_orphan_of_the_command_disappears_while_the_job_still_runs() {
    let harness = Harness::new().await;
    // Потомок осиротел и вышел раньше команды: `kill -0` на него обязан перестать отвечать, а не
    // видеть зомби до конца задачи. На это опираются проверки внутри задач (гейт).
    let id = harness
        .run(
            "pid=$(sh -c 'sleep 0.1 >/dev/null 2>&1 & echo $!'); \
             for _ in $(seq 500); do kill -0 \"$pid\" 2>/dev/null || { echo gone; exit 0; }; \
             sleep 0.02; done; echo still-there; exit 1",
        )
        .await;
    let finished = harness.finished(&id).await;
    assert_eq!(finished.tail, b"gone\n");
    assert_eq!(finished.outcome, JobOutcome::Succeeded as i32);
}

fn admission_ids() -> (Uuid, Uuid) {
    (
        Uuid::parse_str("00000000-0000-7000-8000-000000000201").unwrap(),
        Uuid::parse_str("00000000-0000-7000-8000-000000000202").unwrap(),
    )
}

fn managed_fence(data: &Path) -> AdmissionFence {
    let (installation, participant) = admission_ids();
    let fence = AdmissionFence::managed(data, installation, participant);
    fence.initialize().unwrap();
    fence
}

fn command_for(work: &Path, job_id: &str, shell: &str, lease: JobLease) -> Command {
    Command {
        command_id: Uuid::now_v7().to_string(),
        dispatch_attempt: 1,
        kind: Some(Kind::StartInPlaceJob(StartInPlaceJob {
            job_id: job_id.into(),
            attempt: 1,
            workdir: work.display().to_string(),
            shell: shell.into(),
            env: vec![],
            timeout_seconds: 60,
            lease: lease as i32,
        })),
        ..Default::default()
    }
}

fn release_for(fence: &AdmissionFence, identity: FenceIdentity) -> FenceRelease {
    FenceRelease {
        identity,
        process_generation: fence.process_generation(),
        lease_generation: fence.lease_generation(),
    }
}

/// Совместный сценарий №11: занятый слот, ранее выданный shim в очереди аренды, новая
/// локальная обёртка, новая попытка без аренды, потеря сокета/рестарт и слив прежней
/// работы после освобождения места; новый запуск не стартует до разрешённого снятия.
#[tokio::test(flavor = "multi_thread")]
async fn combined_fence_drains_prior_shim_and_blocks_new_work_across_socket_restart() {
    let root = tempfile::tempdir().unwrap();
    let data = root.path().join("data");
    let runtime_dir = root.path().join("runtime");
    let work = root.path().join("work");
    let home = root.path().join("home");
    for path in [&data, &runtime_dir, &work, &home] {
        fs::create_dir(path).unwrap();
    }
    let work = work.canonicalize().unwrap();
    let fence = managed_fence(&data);
    let (installation, participant) = admission_ids();
    let identity = FenceIdentity::new(
        installation,
        participant,
        Uuid::parse_str("00000000-0000-7000-8000-000000000203").unwrap(),
        1,
    );
    let mut config = ServerConfig::new(Some(&runtime_dir), &data, 1).with_fence(fence.clone());
    config.restore_grace = Duration::ZERO;
    let socket = config.socket.clone();
    let (stop, shutdown) = watch::channel(false);
    let server = LeaseServer::start(config.clone(), shutdown);
    let mut holder = HeldLease::take("gate", &socket, root.path());
    snapshot_until(&server, "holder gate", |s| s.holders.len() == 1).await;

    let (manager_stop, manager_shutdown) = watch::channel(false);
    let sink = Arc::new(Recorder::default());
    let rt = runtime(
        &data,
        &work,
        &home,
        &JobsConfig::default(),
        Some(socket.clone()),
        WORKER,
    )
    .with_fence(fence.clone());
    let manager = JobManager::new(rt, sink.clone(), manager_shutdown);
    manager.set_enabled(true);

    let issued_id = Uuid::now_v7().to_string();
    let issued_marker = root.path().join("issued");
    let issued_command = command_for(
        &work,
        &issued_id,
        &format!("echo issued; touch '{}'", issued_marker.display()),
        JobLease::Build,
    );
    manager.start(&issued_command).await.unwrap();
    snapshot_until(&server, "issued shim waiting behind holder", |s| {
        s.holders.len() == 1 && s.waiters.len() == 1
    })
    .await;
    until(manager.progress(), "waiting lease fact", || {
        sink.kinds(&issued_id).contains(&"waiting_lease")
    })
    .await;
    let issued_dir = data.join("jobs").join(&issued_id).join("1");
    assert!(
        issued_dir.join("pid").is_file(),
        "the shim must record its identity before begin"
    );

    let begun = fence.begin(&identity).unwrap();
    assert_eq!(begun.state, FenceState::Closed);
    assert_eq!(begun.drain, DrainState::Pending);
    assert!(begun.pending_jobs.iter().any(|attempt| {
        attempt.job_id.to_string() == issued_id
            && attempt.attempt == 1
            && attempt.command_id.to_string() == issued_command.command_id
    }));

    // Новая локальная обёртка и новая попытка без аренды не стартуют под запретом.
    let local_marker = root.path().join("new-local");
    let script = format!("touch '{}'", local_marker.display());
    let out = Process::new(WORKER)
        .args(["lease", "run", "--kind", "build", "--", "sh", "-c"])
        .arg(&script)
        .env(LEASE_SOCKET_ENV, &socket)
        .env(FENCE_ENV, fence.path())
        .env("HOME", &home)
        .env_remove(lease::HELD_ENV)
        .stdin(Stdio::null())
        .stderr(Stdio::piped())
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(75), "{out:?}");
    assert!(
        !local_marker.exists(),
        "a new local wrapper ran under the fence"
    );

    let new_free_id = Uuid::now_v7().to_string();
    let free_marker = root.path().join("new-free");
    let free_command = command_for(
        &work,
        &new_free_id,
        &format!("touch '{}'", free_marker.display()),
        JobLease::None,
    );
    assert!(matches!(
        manager.start(&free_command).await,
        Err(JobError::AdmissionClosed)
    ));
    assert!(
        !free_marker.exists(),
        "a new lease-free attempt ran under the fence"
    );
    assert!(!data.join("jobs").join(&new_free_id).exists());

    // Сокет потерян и поднят заново: прежний запрет и выданный shim живут на диске.
    server.stop().await;
    let _ = fs::remove_file(&socket);
    let (stop2, shutdown2) = watch::channel(false);
    let restarted = LeaseServer::start(config.clone(), shutdown2);
    snapshot_until(
        &restarted,
        "holder restored and issued shim reconnected",
        |s| s.holders.len() == 1 && s.waiters.len() == 1,
    )
    .await;

    let blocked_after_restart = command_for(
        &work,
        &Uuid::now_v7().to_string(),
        &format!("touch '{}'", local_marker.display()),
        JobLease::None,
    );
    assert!(matches!(
        manager.start(&blocked_after_restart).await,
        Err(JobError::AdmissionClosed)
    ));
    assert!(!local_marker.exists());

    // Освобождение занятого слота даёт прежнему shim получить аренду и завершиться.
    holder.release();
    until(manager.progress(), "issued shim finished", || {
        sink.finished(&issued_id).is_some()
    })
    .await;
    let finished = sink.finished(&issued_id).unwrap();
    assert_eq!(finished.outcome, JobOutcome::Succeeded as i32);
    assert_eq!(finished.tail, b"issued\n");
    assert!(issued_marker.exists());
    snapshot_until(&restarted, "lease queue drained", |s| {
        s.holders.is_empty() && s.waiters.is_empty()
    })
    .await;

    let drained = fence.drain().unwrap();
    assert_eq!(drained.drain, DrainState::Drained, "{drained:?}");
    assert_eq!(drained.state, FenceState::Closed);

    // Новый запуск всё ещё запрещён до явного снятия; чужое поколение не снимает запрет.
    let blocked_after_drain = command_for(
        &work,
        &Uuid::now_v7().to_string(),
        &format!("touch '{}'", free_marker.display()),
        JobLease::None,
    );
    assert!(matches!(
        manager.start(&blocked_after_drain).await,
        Err(JobError::AdmissionClosed)
    ));
    assert!(!free_marker.exists());
    assert!(
        fence
            .release(&FenceRelease {
                identity: identity.clone(),
                process_generation: Uuid::now_v7(),
                lease_generation: drained.lease_generation,
            })
            .is_err()
    );
    assert_eq!(fence.status().state, FenceState::Closed);

    let released = fence.release(&release_for(&fence, identity)).unwrap();
    assert_eq!(released.state, FenceState::Open);
    let after_id = Uuid::now_v7().to_string();
    let after_command = command_for(
        &work,
        &after_id,
        &format!("touch '{}'", free_marker.display()),
        JobLease::None,
    );
    manager.start(&after_command).await.unwrap();
    until(manager.progress(), "new job after release", || {
        sink.finished(&after_id).is_some()
    })
    .await;
    assert_eq!(
        sink.finished(&after_id).unwrap().outcome,
        JobOutcome::Succeeded as i32
    );
    assert!(free_marker.exists());

    restarted.stop().await;
    let _ = manager_stop.send(true);
    let _ = stop.send(true);
    let _ = stop2.send(true);
}

/// Ранее выданная ожидающая попытка выполняет настоящий скрипт репозитория и вложенный
/// Rust-вызов аренды под закрытым запретом после потери сокета и рестарта: это продолжение
/// прежней работы по доказанному происхождению, а не новая выдача.
#[tokio::test(flavor = "multi_thread")]
async fn prior_issued_shim_runs_real_wrapper_and_rust_nested_call_under_closed_fence() {
    let root = tempfile::tempdir().unwrap();
    let data = root.path().join("data");
    let runtime_dir = root.path().join("runtime");
    let work = root.path().join("work");
    let home = root.path().join("home");
    for path in [&data, &runtime_dir, &work, &home] {
        fs::create_dir(path).unwrap();
    }
    let work = work.canonicalize().unwrap();
    let fence = managed_fence(&data);
    let (installation, participant) = admission_ids();
    let identity = FenceIdentity::new(
        installation,
        participant,
        Uuid::parse_str("00000000-0000-7000-8000-000000000206").unwrap(),
        1,
    );
    let mut config = ServerConfig::new(Some(&runtime_dir), &data, 1).with_fence(fence.clone());
    config.restore_grace = Duration::ZERO;
    let socket = config.socket.clone();
    let (stop, shutdown) = watch::channel(false);
    let server = LeaseServer::start(config.clone(), shutdown);
    let mut holder = HeldLease::take("gate", &socket, root.path());
    snapshot_until(&server, "holder gate", |s| s.holders.len() == 1).await;

    let (manager_stop, manager_shutdown) = watch::channel(false);
    let sink = Arc::new(Recorder::default());
    let rt = runtime(
        &data,
        &work,
        &home,
        &JobsConfig::default(),
        Some(socket.clone()),
        WORKER,
    )
    .with_fence(fence.clone());
    let manager = JobManager::new(rt, sink.clone(), manager_shutdown);
    manager.set_enabled(true);

    let lib = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../scripts/lease.sh")
        .canonicalize()
        .unwrap();
    let script_marker = root.path().join("script-marker");
    let rust_marker = root.path().join("rust-marker");
    let shell = format!(
        "set -euo pipefail; source '{}'; lease_self_wrap build nested true; touch '{}'; \"$CANTERLOT_WORKER_BIN\" lease run --kind build -- touch '{}'; echo wrapped",
        lib.display(),
        script_marker.display(),
        rust_marker.display()
    );
    let issued_id = Uuid::now_v7().to_string();
    let mut issued_command = command_for(&work, &issued_id, &shell, JobLease::Build);
    if let Some(Kind::StartInPlaceJob(start)) = issued_command.kind.as_mut() {
        start.env.push(JobEnvVar {
            name: "CANTERLOT_WORKER_BIN".into(),
            value: WORKER.into(),
        });
    }
    manager.start(&issued_command).await.unwrap();
    snapshot_until(&server, "issued shim waiting behind holder", |s| {
        s.holders.len() == 1 && s.waiters.len() == 1
    })
    .await;
    until(manager.progress(), "waiting lease fact", || {
        sink.kinds(&issued_id).contains(&"waiting_lease")
    })
    .await;

    assert_eq!(fence.begin(&identity).unwrap().drain, DrainState::Pending);
    server.stop().await;
    let _ = fs::remove_file(&socket);
    let (stop2, shutdown2) = watch::channel(false);
    let restarted = LeaseServer::start(config.clone(), shutdown2);
    snapshot_until(
        &restarted,
        "holder restored and issued shim reconnected",
        |s| s.holders.len() == 1 && s.waiters.len() == 1,
    )
    .await;

    holder.release();
    until(manager.progress(), "issued shim finished", || {
        sink.finished(&issued_id).is_some()
    })
    .await;
    let finished = sink.finished(&issued_id).unwrap();
    assert_eq!(
        finished.outcome,
        JobOutcome::Succeeded as i32,
        "{}",
        String::from_utf8_lossy(&finished.tail)
    );
    assert!(
        script_marker.exists(),
        "real script wrapper did not continue"
    );
    assert!(
        rust_marker.exists(),
        "nested Rust lease run did not continue"
    );
    assert!(String::from_utf8_lossy(&finished.tail).contains("wrapped"));
    assert_eq!(
        fence.drain().unwrap().drain,
        DrainState::Drained,
        "prior issued work did not drain under closed fence"
    );
    assert_eq!(
        fence.release(&release_for(&fence, identity)).unwrap().state,
        FenceState::Open
    );

    restarted.stop().await;
    let _ = manager_stop.send(true);
    let _ = stop.send(true);
    let _ = stop2.send(true);
}

/// Потеря настроенного наблюдателя аренды закрывает тишину: новый раунд не может
/// объявить слив, пока нет положительного наблюдения.
#[tokio::test(flavor = "multi_thread")]
async fn closed_fence_does_not_drain_without_configured_lease_observer() {
    let root = tempfile::tempdir().unwrap();
    let data = root.path().join("data");
    let runtime_dir = root.path().join("runtime");
    for path in [&data, &runtime_dir] {
        fs::create_dir(path).unwrap();
    }
    let fence = managed_fence(&data);
    let (installation, participant) = admission_ids();
    let first = FenceIdentity::new(
        installation,
        participant,
        Uuid::parse_str("00000000-0000-7000-8000-000000000207").unwrap(),
        1,
    );
    let mut config = ServerConfig::new(Some(&runtime_dir), &data, 1).with_fence(fence.clone());
    config.restore_grace = Duration::ZERO;
    let socket = config.socket.clone();
    let (stop, shutdown) = watch::channel(false);
    let server = LeaseServer::start(config, shutdown);
    snapshot_until(&server, "lease server ready", |_| true).await;
    assert_eq!(fence.begin(&first).unwrap().drain, DrainState::Drained);
    server.stop().await;
    let _ = fs::remove_file(&socket);

    let lost = fence.drain().unwrap();
    assert_ne!(lost.drain, DrainState::Drained, "{lost:?}");
    assert!(fence.release(&release_for(&fence, first)).is_err());

    let second = FenceIdentity::new(
        installation,
        participant,
        Uuid::parse_str("00000000-0000-7000-8000-000000000208").unwrap(),
        2,
    );
    let next = fence.begin(&second).unwrap();
    assert_ne!(next.drain, DrainState::Drained, "{next:?}");
    assert!(fence.release(&release_for(&fence, second)).is_err());
    assert_eq!(managed_fence(&data).status().state, FenceState::Closed);
    let _ = stop.send(true);
}

/// Сервер аренды отказывает новой заявке под запретом, даже если клиент не знает путь файла.
#[tokio::test(flavor = "multi_thread")]
async fn active_fence_rejects_new_lease_request_at_server() {
    let root = tempfile::tempdir().unwrap();
    let data = root.path().join("data");
    let runtime_dir = root.path().join("runtime");
    let home = root.path().join("home");
    for path in [&data, &runtime_dir, &home] {
        fs::create_dir(path).unwrap();
    }
    let fence = managed_fence(&data);
    let (installation, participant) = admission_ids();
    let mut config = ServerConfig::new(Some(&runtime_dir), &data, 1).with_fence(fence.clone());
    config.restore_grace = Duration::ZERO;
    let socket = config.socket.clone();
    let (stop, shutdown) = watch::channel(false);
    let server = LeaseServer::start(config, shutdown);
    let mut holder = HeldLease::take("gate", &socket, root.path());
    snapshot_until(&server, "holder gate", |s| s.holders.len() == 1).await;
    let identity = FenceIdentity::new(
        installation,
        participant,
        Uuid::parse_str("00000000-0000-7000-8000-000000000204").unwrap(),
        1,
    );
    fence.begin(&identity).unwrap();

    let marker = root.path().join("rejected");
    let script = format!("touch '{}'", marker.display());
    let out = Process::new(WORKER)
        .args(["lease", "run", "--kind", "build", "--", "sh", "-c"])
        .arg(&script)
        .env(LEASE_SOCKET_ENV, &socket)
        .env("HOME", &home)
        .env_remove(FENCE_ENV)
        .env_remove(lease::HELD_ENV)
        .stdin(Stdio::null())
        .stderr(Stdio::piped())
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(75), "{stderr}");
    assert!(!marker.exists(), "a rejected wrapper started its command");
    assert!(stderr.contains("admission"), "{stderr}");
    assert_eq!(server.snapshot().borrow().waiters.len(), 0);
    holder.release();
    server.stop().await;
    let _ = stop.send(true);
}

#[tokio::test(flavor = "multi_thread")]
async fn restarted_worker_keeps_fence_and_rejects_new_jobs_until_release() {
    let root = tempfile::tempdir().unwrap();
    let data = root.path().join("data");
    let work = root.path().join("work");
    let home = root.path().join("home");
    for path in [&data, &work, &home] {
        fs::create_dir(path).unwrap();
    }
    let work = work.canonicalize().unwrap();
    let fence = managed_fence(&data);
    let (installation, participant) = admission_ids();
    let identity = FenceIdentity::new(
        installation,
        participant,
        Uuid::parse_str("00000000-0000-7000-8000-000000000205").unwrap(),
        1,
    );
    assert_eq!(fence.begin(&identity).unwrap().drain, DrainState::Drained);

    let restarted = managed_fence(&data);
    let (stop, shutdown) = watch::channel(false);
    let sink = Arc::new(Recorder::default());
    let rt = runtime(&data, &work, &home, &JobsConfig::default(), None, WORKER)
        .with_fence(restarted.clone());
    let manager = JobManager::new(rt, sink.clone(), shutdown);
    manager.set_enabled(true);
    let refused_marker = root.path().join("refused");
    let refused_id = Uuid::now_v7().to_string();
    let refused = command_for(
        &work,
        &refused_id,
        &format!("touch '{}'", refused_marker.display()),
        JobLease::None,
    );
    assert!(matches!(
        manager.start(&refused).await,
        Err(JobError::AdmissionClosed)
    ));
    assert!(!refused_marker.exists());
    assert!(!data.join("jobs").join(&refused_id).exists());
    let drained = restarted.drain().unwrap();
    assert_eq!(drained.drain, DrainState::Drained);
    restarted
        .release(&release_for(&restarted, identity))
        .unwrap();

    let allowed_id = Uuid::now_v7().to_string();
    let allowed_marker = root.path().join("allowed");
    manager
        .start(&command_for(
            &work,
            &allowed_id,
            &format!("touch '{}'", allowed_marker.display()),
            JobLease::None,
        ))
        .await
        .unwrap();
    until(manager.progress(), "allowed job finished", || {
        sink.finished(&allowed_id).is_some()
    })
    .await;
    assert_eq!(
        sink.finished(&allowed_id).unwrap().outcome,
        JobOutcome::Succeeded as i32
    );
    assert!(allowed_marker.exists());
    let _ = stop.send(true);
}

#[tokio::test(flavor = "multi_thread")]
async fn unmanaged_worker_without_fence_file_keeps_starting_jobs() {
    let harness = Harness::new().await;
    let id = harness.run("echo free").await;
    let finished = harness.finished(&id).await;
    assert_eq!(finished.outcome, JobOutcome::Succeeded as i32);
    assert_eq!(finished.tail, b"free\n");
}

#[tokio::test(flavor = "multi_thread")]
async fn admission_fence_variable_cannot_be_smuggled_through_env() {
    let harness = Harness::new().await;
    let id = Uuid::now_v7().to_string();
    let mut start = harness.start_command(&id, "true");
    start.env = vec![JobEnvVar {
        name: "CANTERLOT_ADMISSION_FENCE".into(),
        value: "/tmp/forged".into(),
    }];
    let refused = harness
        .manager
        .start(&Harness::envelope(Kind::StartInPlaceJob(start)))
        .await;
    assert!(matches!(refused, Err(JobError::Invalid)));
    assert!(!harness.data.path().join("jobs").join(&id).exists());
}
