//! `canterlot-worker job run` против настоящего сокета воркера и подмены хаба.

use std::{
    ffi::OsString,
    fs,
    path::{Path, PathBuf},
    process::Command,
    sync::{Arc, Mutex},
    time::Duration,
};

use async_trait::async_trait;
use canterlot_proto::worker::v1::{
    CancelInPlaceJob, Command as WorkerCommand, JobLease, MediaHeader, StartInPlaceJob,
    command::Kind, record_body::Body,
};
use canterlot_worker::{
    config::JobsConfig,
    jobs::{JobError, JobManager, JobSink, JobsRuntime},
    owner_jobs::{
        Finished, Hub, JobSpec, Refusal, Store,
        client::{RunArgs, execute},
        server::{Executions, OwnerJobServer},
    },
};
use tokio::sync::watch;
use uuid::Uuid;

const JOB_WAIT: Duration = Duration::from_secs(20);

struct FakeHub {
    specs: Mutex<Vec<JobSpec>>,
    refuse: Mutex<Option<Refusal>>,
    /// Идентификатор последней принятой задачи; ожидание без опроса.
    issued: watch::Sender<Option<Uuid>>,
}

impl FakeHub {
    fn new() -> Self {
        Self {
            specs: Mutex::default(),
            refuse: Mutex::default(),
            issued: watch::channel(None).0,
        }
    }
}

#[async_trait]
impl Hub for FakeHub {
    async fn submit(&self, spec_json: String) -> Result<Uuid, Refusal> {
        if let Some(refusal) = self.refuse.lock().unwrap().clone() {
            return Err(refusal);
        }
        self.specs
            .lock()
            .unwrap()
            .push(serde_json::from_str(&spec_json).unwrap());
        let id = Uuid::now_v7();
        self.issued.send_replace(Some(id));
        Ok(id)
    }
}

struct Fixture {
    dir: tempfile::TempDir,
    socket: PathBuf,
    store: Arc<Store>,
    hub: Arc<FakeHub>,
    stop: watch::Sender<bool>,
    server: Option<OwnerJobServer>,
    /// Участники «исполнений», которые сервер считает сессиями агентов.
    executions: Arc<Mutex<Vec<(u32, u64)>>>,
    _repo: tempfile::TempDir,
    /// `<репозиторий>@<sha>` настоящего репозитория для `--source`.
    source: String,
}

impl Fixture {
    fn start() -> Self {
        let dir = tempfile::Builder::new()
            .prefix("ownerjobs-")
            .tempdir_in("/tmp")
            .unwrap();
        let (repo_guard, repo_path, sha) = repo();
        let socket = dir.path().join("run/jobs.sock");
        let store = Store::open(&dir.path().join("data")).unwrap();
        let hub = Arc::new(FakeHub::new());
        let (stop, shutdown) = watch::channel(false);
        let executions: Arc<Mutex<Vec<(u32, u64)>>> = Arc::default();
        let server = Some(OwnerJobServer::start(
            socket.clone(),
            store.clone(),
            hub.clone(),
            Self::provider(&executions),
            shutdown,
        ));
        Self {
            dir,
            socket,
            store,
            hub,
            stop,
            server,
            executions,
            _repo: repo_guard,
            source: format!("{}@{sha}", repo_path.display()),
        }
    }

    fn provider(executions: &Arc<Mutex<Vec<(u32, u64)>>>) -> Executions {
        let executions = executions.clone();
        Arc::new(move || executions.lock().unwrap().clone())
    }

    /// Рестарт воркера: сокет и хранилище те же, процесс новый.
    async fn restart(&mut self) {
        drop(self.server.take());
        // Отмена задачи сервера доходит до слушателя на следующем шаге планировщика.
        tokio::task::yield_now().await;
        self.store = Store::open(&self.dir.path().join("data")).unwrap();
        let shutdown = self.stop.subscribe();
        self.server = Some(OwnerJobServer::start(
            self.socket.clone(),
            self.store.clone(),
            self.hub.clone(),
            Self::provider(&self.executions),
            shutdown,
        ));
    }

    async fn run(&self, args: RunArgs) -> (i32, String, String) {
        let mut out = Vec::new();
        let mut err = Vec::new();
        let code = tokio::time::timeout(
            JOB_WAIT,
            execute(
                args,
                Some(self.socket.clone()),
                Duration::from_secs(15),
                &mut out,
                &mut err,
            ),
        )
        .await
        .expect("job run finished in time");
        (
            code,
            String::from_utf8(out).unwrap(),
            String::from_utf8(err).unwrap(),
        )
    }
}

impl Fixture {
    fn args(&self, command: &[&str]) -> RunArgs {
        RunArgs {
            title: "gate".into(),
            source: Some(self.source.clone()),
            command: command.iter().map(OsString::from).collect(),
            ..RunArgs::default()
        }
    }
}

fn finished(job_id: &str, state: &str, code: Option<i32>) -> Finished {
    Finished {
        job_id: job_id.to_owned(),
        state: state.into(),
        exit_code: code,
        tail: "last line\n".into(),
        outputs_dir: "/data/job-outputs/x".into(),
        outputs_note: "outputs not collected: unreachable".into(),
    }
}

async fn issued(hub: &FakeHub) -> String {
    let mut rx = hub.issued.subscribe();
    let id = tokio::time::timeout(JOB_WAIT, rx.wait_for(Option::is_some))
        .await
        .expect("the hub got a job in time")
        .unwrap()
        .expect("issued");
    id.to_string()
}

#[tokio::test]
async fn submit_without_wait_prints_the_job_id_and_exits_zero() {
    let fx = Fixture::start();
    let mut a = fx.args(&["echo", "hello world"]);
    a.labels = vec!["kernel-6.12".into()];
    a.outputs = vec!["out".into()];
    a.lease = Some("gate".into());
    a.expected_minutes = Some(40);
    a.timeout_minutes = Some(90);
    let (code, out, _err) = fx.run(a).await;
    assert_eq!(code, 0);
    let id = issued(&fx.hub).await;
    assert_eq!(out.trim(), id);
    let spec = fx.hub.specs.lock().unwrap()[0].clone();
    assert_eq!(spec.title, "gate");
    assert_eq!(spec.shell, "echo 'hello world'");
    assert_eq!(spec.labels, ["kernel-6.12"]);
    assert_eq!(spec.outputs, ["out"]);
    assert_eq!(spec.lease.as_deref(), Some("gate"));
    assert_eq!(spec.expected_minutes, Some(40));
    assert_eq!(spec.timeout_minutes, Some(90));
    assert!(spec.source.is_some());
    assert!(spec.machine.is_none());
    // Один аргумент — это уже текст оболочки.
    let (_, _, _) = fx.run(fx.args(&["cd /x && make 2>&1 | tail"])).await;
    assert_eq!(
        fx.hub.specs.lock().unwrap()[1].shell,
        "cd /x && make 2>&1 | tail"
    );
}

#[tokio::test]
async fn wait_returns_the_job_exit_code_whenever_the_result_arrives() {
    let fx = Fixture::start();
    let table = [
        ("succeeded", Some(0), 0),
        ("failed", Some(3), 3),
        ("failed", None, 1),
        ("lost", None, 1),
        ("timed_out", None, 124),
        ("canceled", None, 130),
    ];
    for (state, code, want) in table {
        // Итог записывается, как только хаб принял задачу: команда уже ждёт или ещё идёт к
        // ожиданию, итог находится при любом порядке.
        fx.hub.issued.send_replace(None);
        let waiting = {
            let mut a = fx.args(&["true"]);
            a.wait = true;
            fx.run(a)
        };
        let deliver = async {
            let id = issued(&fx.hub).await;
            fx.store.record(&finished(&id, state, code)).unwrap();
        };
        let ((got, out, err), ()) = tokio::join!(waiting, deliver);
        assert_eq!(got, want, "{state} {code:?}: {err}");
        assert_eq!(out, "last line\n");
        assert!(err.contains("outputs: /data/job-outputs/x"), "{err}");
        assert!(err.contains("outputs not collected: unreachable"), "{err}");
    }
}

#[tokio::test]
async fn wait_gets_a_result_that_arrived_before_the_command_attached() {
    let fx = Fixture::start();
    // Задача уже принята хабом, итог уже записан, а команда ещё не спрашивала.
    let id = Uuid::now_v7().to_string();
    fx.store.record(&finished(&id, "failed", Some(7))).unwrap();
    let mut stream = tokio::net::UnixStream::connect(&fx.socket).await.unwrap();
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    stream
        .write_all(format!("{{\"v\":1,\"op\":\"wait\",\"job_id\":\"{id}\"}}\n").as_bytes())
        .await
        .unwrap();
    let mut line = String::new();
    BufReader::new(&mut stream)
        .read_line(&mut line)
        .await
        .unwrap();
    assert!(
        line.contains("\"op\":\"finished\"") && line.contains("\"exit_code\":7"),
        "{line}"
    );
}

#[tokio::test]
async fn wait_survives_a_worker_restart() {
    let mut fx = Fixture::start();
    // Новая команда ждёт, воркер перезапускается, итог приходит уже после рестарта.
    let mut again = fx.args(&["true"]);
    again.wait = true;
    let dir_data = fx.dir.path().join("data");
    let waiter = tokio::spawn({
        let socket = fx.socket.clone();
        async move {
            let mut out = Vec::new();
            let mut err = Vec::new();
            let code = execute(
                again,
                Some(socket),
                Duration::from_secs(15),
                &mut out,
                &mut err,
            )
            .await;
            (code, String::from_utf8(err).unwrap())
        }
    });
    let second = issued(&fx.hub).await;
    fx.restart().await;
    fx.store
        .record(&finished(&second, "failed", Some(5)))
        .unwrap();
    let (code, err) = tokio::time::timeout(JOB_WAIT, waiter)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(code, 5, "{err}");
    assert!(Path::new(&dir_data).join("owner-jobs").is_dir());
}

#[tokio::test]
async fn a_refusal_from_the_hub_exits_two_with_the_code() {
    let fx = Fixture::start();
    *fx.hub.refuse.lock().unwrap() =
        Some(Refusal::new("domain_mismatch", "repo is in another domain"));
    let (code, out, err) = fx.run(fx.args(&["true"])).await;
    assert_eq!(code, 2);
    assert!(out.is_empty());
    assert!(err.contains("domain_mismatch"), "{err}");
    // Негодное описание воркер отклоняет сам, до хаба.
    *fx.hub.refuse.lock().unwrap() = None;
    let mut bad = fx.args(&["true"]);
    bad.title = String::new();
    let (code, _, err) = fx.run(bad).await;
    assert_eq!(code, 2);
    assert!(err.contains("bad_spec"), "{err}");
    assert!(fx.hub.specs.lock().unwrap().is_empty());
}

fn git(dir: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(["-c", "user.name=t", "-c", "user.email=t@example.test"])
        .args([
            "-c",
            "commit.gpgsign=false",
            "-c",
            "init.defaultBranch=main",
        ])
        .args(args)
        .output()
        .unwrap();
    assert!(output.status.success(), "git {args:?}");
    String::from_utf8(output.stdout).unwrap().trim().to_owned()
}

fn repo() -> (tempfile::TempDir, PathBuf, String) {
    let dir = tempfile::Builder::new()
        .prefix("ojrepo-")
        .tempdir_in("/tmp")
        .unwrap();
    let repo = dir.path().join("project");
    fs::create_dir(&repo).unwrap();
    git(&repo, &["init", "-q"]);
    fs::write(repo.join("a"), "1").unwrap();
    git(&repo, &["add", "."]);
    git(&repo, &["commit", "-q", "-m", "one"]);
    let sha = git(&repo, &["rev-parse", "HEAD"]);
    (dir, repo, sha)
}

#[tokio::test]
async fn source_head_requires_a_clean_tree_and_resolves_to_a_full_sha() {
    let fx = Fixture::start();
    let (_guard, repo, sha) = repo();
    let source = |text: String| {
        let mut a = fx.args(&["true"]);
        a.source = Some(text);
        a.outputs = vec!["result".into()];
        a
    };
    // Чистое дерево: HEAD превращается в полный sha, машина по умолчанию `auto`.
    let (code, _, err) = fx.run(source(format!("{}@HEAD", repo.display()))).await;
    assert_eq!(code, 0, "{err}");
    let spec = fx.hub.specs.lock().unwrap()[0].clone();
    let got = spec.source.unwrap();
    assert_eq!(got.rev, sha);
    assert_eq!(got.repo, repo.display().to_string());
    // Без названной машины выбор остаётся хабу.
    assert!(spec.machine.is_none());
    assert_eq!(spec.outputs, ["result"]);
    // Полный sha принимается без проверки чистоты дерева.
    fs::write(repo.join("a"), "dirty").unwrap();
    let (code, _, err) = fx.run(source(format!("{}@{sha}", repo.display()))).await;
    assert_eq!(code, 0, "{err}");
    // Грязное дерево: отказ до хаба.
    let before = fx.hub.specs.lock().unwrap().len();
    let (code, out, err) = fx.run(source(format!("{}@HEAD", repo.display()))).await;
    assert_eq!(code, 2);
    assert!(out.is_empty());
    assert!(err.contains("dirty"), "{err}");
    // Неотслеживаемый файл тоже делает дерево грязным.
    git(&repo, &["checkout", "-q", "--", "a"]);
    fs::write(repo.join("new.txt"), "x").unwrap();
    let (code, _, err) = fx.run(source(format!("{}@HEAD", repo.display()))).await;
    assert_eq!(code, 2, "{err}");
    // Короткий sha и произвольное имя ссылки не принимаются, неизвестный sha тоже.
    for bad in [&sha[..12], "main", &"0".repeat(40)] {
        let (code, _, err) = fx.run(source(format!("{}@{bad}", repo.display()))).await;
        assert_eq!(code, 2, "{bad}: {err}");
    }
    assert_eq!(fx.hub.specs.lock().unwrap().len(), before);
    // Не корень репозитория.
    let (code, _, err) = fx
        .run(source(format!("{}@{sha}", repo.join("sub").display())))
        .await;
    assert_eq!(code, 2, "{err}");
}

/// `sh`, который ждёт строку на stdin и только потом зовёт настоящую команду `job run`:
/// сначала тест успевает записать оболочку в список исполнений.
fn waiting_job_run(fx: &Fixture) -> std::process::Child {
    Command::new("sh")
        .arg("-c")
        .arg(r#"read _; "$0" job run --title t --source "$1" -- true; echo "exit=$?" >&2"#)
        .arg(env!("CARGO_BIN_EXE_canterlot-worker"))
        .arg(&fx.source)
        .env("CANTERLOT_JOBS_SOCKET", &fx.socket)
        .env_remove("XDG_RUNTIME_DIR")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap()
}

/// Отпускает оболочку и ждёт её, не занимая поток сервера.
async fn release(mut child: std::process::Child) -> (bool, String) {
    use std::io::Write;
    child.stdin.take().unwrap().write_all(b"go\n").unwrap();
    tokio::task::spawn_blocking(move || {
        let output = child.wait_with_output().unwrap();
        (
            output.status.success(),
            String::from_utf8_lossy(&output.stderr).into_owned(),
        )
    })
    .await
    .unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_process_started_as_an_execution_cannot_submit_jobs() {
    let fx = Fixture::start();
    // Не исполнение: та же команда проходит.
    let (ok, err) = release(waiting_job_run(&fx)).await;
    assert!(ok, "{err}");
    assert_eq!(fx.hub.specs.lock().unwrap().len(), 1, "{err}");
    // Оболочка записана как участник исполнения, а `job run` — её потомок. Метку окружения
    // потомок мог бы снять, а предка в дереве процессов — нет.
    let child = waiting_job_run(&fx);
    let ticks = canterlot_worker::containment::start_ticks(child.id()).unwrap();
    fx.executions.lock().unwrap().push((child.id(), ticks));
    let (_ok, err) = release(child).await;
    assert!(err.contains("refused: not_allowed"), "{err}");
    assert!(err.contains("exit=2"), "{err}");
    assert_eq!(
        fx.hub.specs.lock().unwrap().len(),
        1,
        "the hub must not see a job from inside an execution"
    );
    // Исполнение закончилось и ушло из списка: владелец снова проходит.
    fx.executions.lock().unwrap().clear();
    let (ok, err) = release(waiting_job_run(&fx)).await;
    assert!(ok, "{err}");
    assert_eq!(fx.hub.specs.lock().unwrap().len(), 2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_client_does_not_find_the_jobs_socket_through_the_lease_socket_env() {
    let fx = Fixture::start();
    // Сокет аренды лежит в одном каталоге с jobs.sock; прежний запасной путь находил его так.
    let output = Command::new(env!("CARGO_BIN_EXE_canterlot-worker"))
        .args([
            "job", "run", "--title", "t", "--source", &fx.source, "--", "true",
        ])
        .env(
            "CANTERLOT_LEASE_SOCKET",
            fx.socket.with_file_name("lease.sock"),
        )
        .env_remove("CANTERLOT_JOBS_SOCKET")
        .env_remove("XDG_RUNTIME_DIR")
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(2));
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("no worker socket known"),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(fx.hub.specs.lock().unwrap().is_empty());
}

#[test]
fn the_binary_exposes_job_run_and_refuses_without_a_socket() {
    let binary = env!("CARGO_BIN_EXE_canterlot-worker");
    let (_guard, repo_path, _sha) = repo();
    // Путь под обычным файлом: сокета там быть не может, и команда отказывает сразу, а не
    // через 10 с терпения к отсутствующему сокету.
    let nowhere = tempfile::tempdir().unwrap();
    std::fs::write(nowhere.path().join("file"), "").unwrap();
    let output = Command::new(binary)
        .args(["job", "run", "--title", "t", "--source"])
        .arg(format!("{}@HEAD", repo_path.display()))
        .args(["--", "true"])
        .env(
            "CANTERLOT_JOBS_SOCKET",
            nowhere.path().join("file/jobs.sock"),
        )
        .env_remove("XDG_RUNTIME_DIR")
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&output.stderr).contains("not reachable"));
    // Без `--source` хаб задачу владельца не принял бы: отказ до сокета.
    let output = Command::new(binary)
        .args(["job", "run", "--title", "t", "--", "true"])
        .env("CANTERLOT_JOBS_SOCKET", "/nonexistent-dir/jobs.sock")
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&output.stderr).contains("--source"));
    let help = Command::new(binary)
        .args(["job", "run", "--help"])
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&help.stdout);
    for flag in [
        "--title", "--source", "--output", "--wait", "--lease", "--labels",
    ] {
        assert!(text.contains(flag), "{flag}");
    }
}

/// Приёмник фактов задач: тестам этого файла нужны только файлы попытки.
struct NoFacts;

#[async_trait]
impl JobSink for NoFacts {
    async fn facts(&self, _: Vec<Body>, _: Vec<(String, u32)>) -> Result<(), JobError> {
        Ok(())
    }

    async fn upload_log(&self, _: MediaHeader, _: PathBuf) -> Result<(), JobError> {
        Ok(())
    }
}

/// Задачи на месте так, как их ведёт воркер: настоящий менеджер и настоящая `job-shim` над тем
/// же каталогом данных, что и у сокета задач владельца.
struct InPlace {
    manager: Arc<JobManager>,
    stop: watch::Sender<bool>,
    data: PathBuf,
    work: PathBuf,
}

impl InPlace {
    fn new(fx: &Fixture) -> Self {
        let data = fx.dir.path().join("data");
        let work = fx.dir.path().join("work");
        fs::create_dir_all(&work).unwrap();
        let work = work.canonicalize().unwrap();
        let mut rt = JobsRuntime::new(
            data.clone(),
            vec![work.clone()],
            JobsConfig::default(),
            PathBuf::from(env!("CARGO_BIN_EXE_canterlot-worker")),
            None,
        );
        rt.env = vec![
            ("PATH".into(), "/usr/local/bin:/usr/bin:/bin".into()),
            ("HOME".into(), work.display().to_string()),
        ];
        rt.poll_interval = Duration::from_millis(40);
        let (stop, shutdown) = watch::channel(false);
        let manager = JobManager::new(rt, Arc::new(NoFacts), shutdown);
        manager.set_enabled(true);
        Self {
            manager,
            stop,
            data,
            work,
        }
    }

    /// Команда `StartInPlaceJob`, какой её присылает хаб: для `job_run` сессии и для задачи
    /// владельца, размещённой на этой машине, она одна и та же.
    async fn start(&self, job_id: &str, shell: String) {
        self.manager
            .start(&WorkerCommand {
                command_id: Uuid::now_v7().to_string(),
                dispatch_attempt: 1,
                kind: Some(Kind::StartInPlaceJob(StartInPlaceJob {
                    job_id: job_id.into(),
                    attempt: 1,
                    workdir: self.work.display().to_string(),
                    shell,
                    env: vec![],
                    timeout_seconds: 60,
                    lease: JobLease::None as i32,
                })),
                ..Default::default()
            })
            .await
            .unwrap();
    }

    /// Именованный канал в рабочем каталоге: через него тест и задача ждут друг друга.
    fn fifo(&self, name: &str) -> PathBuf {
        let path = self.work.join(name);
        assert!(
            Command::new("mkfifo")
                .arg(&path)
                .status()
                .unwrap()
                .success()
        );
        path
    }

    /// `job run` из команды задачи: вывод и код выхода уходят в канал `name`.
    fn job_run(&self, fx: &Fixture, name: &str) -> String {
        let report = self.fifo(name);
        format!(
            "{{ CANTERLOT_JOBS_SOCKET='{socket}' '{bin}' job run --title nested \
             --source '{source}' -- true; echo \"exit=$?\"; }} >'{report}.part' 2>&1; \
             cat '{report}.part' >'{report}'",
            socket = fx.socket.display(),
            bin = env!("CARGO_BIN_EXE_canterlot-worker"),
            source = fx.source,
            report = report.display(),
        )
    }

    /// Что задача записала в канал. Чтение ждёт писателя в отдельном потоке: при провале он не
    /// удерживает рантайм теста.
    async fn report(&self, name: &str) -> String {
        let path = self.work.join(name);
        let (sent, received) = tokio::sync::oneshot::channel();
        std::thread::spawn(move || sent.send(fs::read_to_string(path)));
        tokio::time::timeout(JOB_WAIT, received)
            .await
            .unwrap_or_else(|_| panic!("the job never wrote {name}"))
            .unwrap()
            .unwrap()
    }

    async fn cancel(&self, job_id: &str) {
        self.manager
            .cancel(&WorkerCommand {
                command_id: Uuid::now_v7().to_string(),
                dispatch_attempt: 1,
                kind: Some(Kind::CancelInPlaceJob(CancelInPlaceJob {
                    job_id: job_id.into(),
                    attempt: 1,
                })),
                ..Default::default()
            })
            .await
            .unwrap();
    }

    /// Потомок в своей сессии, без окружения и вывода задачи: ждёт, пока тест напишет в `go`,
    /// и только тогда подаёт задачу, отчитываясь в канал `name`.
    fn detached_job_run(&self, fx: &Fixture, go: &Path, name: &str) -> String {
        let late = format!(
            "read -r _ <'{}'; cd '{}'; {}",
            go.display(),
            self.work.display(),
            self.job_run(fx, name),
        );
        format!(
            "env -i setsid -f bash -c {} </dev/null >/dev/null 2>&1",
            quoted(&late)
        )
    }

    /// Задача на месте завершилась по мнению воркера: итог записан.
    async fn finished(&self, job_id: &str) {
        let result = self
            .data
            .join("jobs")
            .join(job_id)
            .join("1")
            .join("result.json");
        let progress = self.manager.progress();
        tokio::time::timeout(JOB_WAIT, async {
            loop {
                let notified = progress.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();
                if result.exists() {
                    return;
                }
                notified.await;
            }
        })
        .await
        .expect("the in-place job finished in time");
    }
}

impl Drop for InPlace {
    fn drop(&mut self) {
        let _ = self.stop.send(true);
    }
}

fn assert_refused(report: &str, fx: &Fixture) {
    assert!(report.contains("refused: not_allowed"), "{report}");
    assert!(
        report.contains("job run is for the owner's terminal"),
        "{report}"
    );
    assert!(report.contains("exit=2"), "{report}");
    assert!(
        fx.hub.specs.lock().unwrap().is_empty(),
        "the hub must not see a job from inside an in-place job"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_process_of_an_in_place_job_cannot_submit_jobs() {
    let fx = Fixture::start();
    let jobs = InPlace::new(&fx);
    // Прямо из команды и из дочерней оболочки со снятым окружением.
    let direct = jobs.job_run(&fx, "direct");
    let bare = jobs.job_run(&fx, "bare");
    let id = Uuid::now_v7().to_string();
    jobs.start(
        &id,
        format!(
            "{direct}; env -i bash -c \"$(printf %s {})\"",
            quoted(&bare)
        ),
    )
    .await;
    assert_refused(&jobs.report("direct").await, &fx);
    assert_refused(&jobs.report("bare").await, &fx);
    jobs.finished(&id).await;
}

/// Хранитель дерева задачи: `job-shim <каталог попытки>` без других аргументов.
fn keeper_of(jobs: &InPlace, job_id: &str) -> u32 {
    let dir = jobs.data.join("jobs").join(job_id).join("1");
    let want = format!("job-shim\0{}\0", dir.display()).into_bytes();
    fs::read_dir("/proc")
        .unwrap()
        .flatten()
        .filter_map(|entry| entry.file_name().to_str()?.parse::<u32>().ok())
        .find(|pid| {
            fs::read(format!("/proc/{pid}/cmdline")).is_ok_and(|line| line.ends_with(&want))
        })
        .expect("the job still has its keeper process")
}

/// Одно слово оболочки с одинарными кавычками.
fn quoted(text: &str) -> String {
    format!("'{}'", text.replace('\'', "'\\''"))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_process_left_behind_by_a_finished_in_place_job_cannot_submit_jobs() {
    let fx = Fixture::start();
    let jobs = InPlace::new(&fx);
    // Потомок уходит в свою сессию двойным запуском, отцепляется от вывода задачи, снимает
    // окружение и ждёт, пока тест разрешит: к этому времени задача давно закончена.
    let go = jobs.fifo("go");
    let id = Uuid::now_v7().to_string();
    jobs.start(&id, jobs.detached_job_run(&fx, &go, "late"))
        .await;
    jobs.finished(&id).await;
    // Итог уже есть, а процесс задачи, в чьём дереве потомок, ещё жив.
    let keeper = keeper_of(&jobs, &id);
    // Следит за оболочкой, пока она жива: подписка до того, как потомок отпущен.
    let mut exit = tokio::process::Command::new("tail")
        .arg(format!("--pid={keeper}"))
        .args(["-f", "/dev/null"])
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    std::thread::spawn(move || fs::write(go, "go\n"));
    assert_refused(&jobs.report("late").await, &fx);
    // Последний потомок вышел: оболочке больше незачем жить.
    let status = tokio::time::timeout(JOB_WAIT, exit.wait())
        .await
        .expect("the shim exits after its last descendant")
        .unwrap();
    assert!(status.success());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cancelling_a_job_does_not_free_what_it_detached() {
    let fx = Fixture::start();
    let jobs = InPlace::new(&fx);
    // `job_cancel` доступен самой сессии: сигнал получает вся сессия задачи вместе с оболочкой,
    // а ушедший из неё потомок остаётся.
    let go = jobs.fifo("go");
    let ready = jobs.fifo("ready");
    let id = Uuid::now_v7().to_string();
    jobs.start(
        &id,
        format!(
            "{}; echo up >'{}'; sleep 600",
            jobs.detached_job_run(&fx, &go, "late"),
            ready.display()
        ),
    )
    .await;
    jobs.report("ready").await;
    jobs.cancel(&id).await;
    jobs.finished(&id).await;
    std::thread::spawn(move || fs::write(go, "go\n"));
    assert_refused(&jobs.report("late").await, &fx);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_job_that_killed_its_own_shim_still_cannot_submit_jobs() {
    let fx = Fixture::start();
    let jobs = InPlace::new(&fx);
    // Лидер сессии задачи — оболочка попытки: команда убивает её и ещё уходит из сессии.
    let id = Uuid::now_v7().to_string();
    jobs.start(
        &id,
        format!(
            "shim=$(ps -o sid= -p $$ | tr -d ' '); kill -9 \"$shim\"; \
             tail --pid=\"$shim\" -f /dev/null; \
             env -i setsid -f bash -c {} </dev/null >/dev/null 2>&1",
            quoted(&jobs.job_run(&fx, "orphan")),
        ),
    )
    .await;
    assert_refused(&jobs.report("orphan").await, &fx);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_owner_job_run_on_this_machine_may_still_submit_jobs() {
    let mut fx = Fixture::start();
    // Задачу подал терминал владельца, хаб разместил её на этой же машине.
    let (code, out, err) = fx.run(fx.args(&["true"])).await;
    assert_eq!(code, 0, "{err}");
    let owner_job = out.trim().to_owned();
    // Воркер успел перезапуститься между принятием задачи и её запуском.
    fx.restart().await;
    let jobs = InPlace::new(&fx);
    let nested = jobs.job_run(&fx, "nested");
    jobs.start(&owner_job, nested).await;
    let report = jobs.report("nested").await;
    assert!(report.contains("exit=0"), "{report}");
    assert_eq!(fx.hub.specs.lock().unwrap().len(), 2, "{report}");
    jobs.finished(&owner_job).await;
    // Чужая задача рядом не получает прав задачи владельца, а терминал проходит как раньше.
    let other = Uuid::now_v7().to_string();
    let nested = jobs.job_run(&fx, "other");
    jobs.start(&other, nested).await;
    let report = jobs.report("other").await;
    assert!(report.contains("refused: not_allowed"), "{report}");
    jobs.finished(&other).await;
    let (ok, err) = release(waiting_job_run(&fx)).await;
    assert!(ok, "{err}");
    assert_eq!(fx.hub.specs.lock().unwrap().len(), 3, "{err}");
}

/// Предпроверка расписания: команду присылает владелец через хаб, но запускает её сам воркер,
/// поэтому без охраны она подавала бы задачи на другие машины так же, как `job_run` сессии.
fn precheck_request(
    dir: &Path,
    fx: &Fixture,
    command: &str,
) -> canterlot_proto::worker::v1::SchedulePrecheck {
    let shell = format!(
        "CANTERLOT_JOBS_SOCKET={socket} {command}",
        socket = quoted(&fx.socket.to_string_lossy()),
    );
    canterlot_proto::worker::v1::SchedulePrecheck {
        attempt_id: Uuid::now_v7().to_string(),
        workdir: dir.to_string_lossy().into_owned(),
        command: shell,
        timeout_seconds: 30,
    }
}

async fn run_precheck(
    dir: &Path,
    request: canterlot_proto::worker::v1::SchedulePrecheck,
) -> (i32, String) {
    use canterlot_proto::worker::v1::precheck_result::Outcome;
    let result = canterlot_worker::machine::precheck::run_with(
        request,
        vec![dir.to_path_buf()],
        Duration::from_secs(20),
        None,
    )
    .await;
    match result.outcome.unwrap() {
        Outcome::Finished(done) => (done.exit_code, done.output_tail),
        other => panic!("expected a finished precheck: {other:?}"),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_schedule_precheck_cannot_submit_jobs() {
    let fx = Fixture::start();
    let dir = tempfile::Builder::new()
        .prefix("precheck-")
        .tempdir_in("/tmp")
        .unwrap();
    let binary = quoted(env!("CARGO_BIN_EXE_canterlot-worker"));
    let source = quoted(&fx.source);
    let job_run = format!("{binary} job run --title t --source {source} -- true");
    // Обычная предпроверка не затронута: код выхода и вывод доходят как раньше.
    let request = precheck_request(dir.path(), &fx, "echo ok; exit 3");
    let (code, output) = run_precheck(dir.path(), request).await;
    assert_eq!((code, output.trim()), (3, "ok"));
    // Предпроверка, которая зовёт `job run`, получает тот же отказ, что и задача на месте.
    let request = precheck_request(dir.path(), &fx, &format!("{job_run}; echo exit=$?"));
    let (code, output) = run_precheck(dir.path(), request).await;
    assert_eq!(code, 0, "{output}");
    assert!(output.contains("refused: not_allowed"), "{output}");
    assert!(output.contains("exit=2"), "{output}");
    // Уход в свою сессию и потомок под `setsid` родства не рвут.
    let request = precheck_request(
        dir.path(),
        &fx,
        &format!("setsid {job_run} 2>&1; echo exit=$?"),
    );
    let (_code, output) = run_precheck(dir.path(), request).await;
    assert!(output.contains("refused: not_allowed"), "{output}");
    assert!(
        fx.hub.specs.lock().unwrap().is_empty(),
        "the hub must not see a job from inside a precheck"
    );
    // Проверка закончилась: терминал владельца проходит, охрана не залипла.
    let (ok, err) = release(waiting_job_run(&fx)).await;
    assert!(ok, "{err}");
    assert_eq!(fx.hub.specs.lock().unwrap().len(), 1, "{err}");
}
