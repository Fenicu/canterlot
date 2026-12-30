//! Аренда тяжёлых задач на настоящих процессах: сервер воркера на сокете во временном
//! каталоге и обёртки `canterlot-worker lease run`.

use std::{
    io::{BufRead, BufReader, Read, Write},
    os::unix::process::ExitStatusExt,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::{Duration, Instant},
};

use canterlot_worker::admission::{
    AdmissionFence, DrainState, FENCE_ENV, FenceIdentity, FenceRelease, FenceState,
};
use canterlot_worker::containment::LEASE_SOCKET_ENV;
use canterlot_worker::lease::{
    self, Snapshot,
    server::{LeaseServer, ServerConfig},
};
use tokio::sync::watch;

const WORKER: &str = env!("CARGO_BIN_EXE_canterlot-worker");
const WAIT: Duration = Duration::from_secs(20);

struct Fixture {
    root: tempfile::TempDir,
    stop: watch::Sender<bool>,
    server: Option<LeaseServer>,
    slots: u32,
    restore_grace: Duration,
    /// Терпение обёртки к недоступному сокету (`CANTERLOT_LEASE_REFUSED_RETRY_MS`); `None` — боевое.
    patience_ms: Option<u64>,
}

impl Fixture {
    async fn new(slots: u32) -> Self {
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir(root.path().join("data")).unwrap();
        std::fs::create_dir(root.path().join("runtime")).unwrap();
        let (stop, _) = watch::channel(false);
        let mut fixture = Self {
            root,
            stop,
            server: None,
            slots,
            restore_grace: lease::server::RESTORE_GRACE,
            patience_ms: None,
        };
        fixture.start().await;
        fixture
    }

    fn config(&self) -> ServerConfig {
        let mut config = ServerConfig::new(
            Some(&self.root.path().join("runtime")),
            &self.root.path().join("data"),
            self.slots,
        );
        config.restore_grace = self.restore_grace;
        config
    }

    fn socket(&self) -> PathBuf {
        self.config().socket
    }

    async fn start(&mut self) {
        self.server = Some(LeaseServer::start(self.config(), self.stop.subscribe()));
        let socket = self.socket();
        wait_for("socket", || {
            std::os::unix::net::UnixStream::connect(&socket).is_ok()
        })
        .await;
    }

    async fn restart(&mut self) {
        if let Some(server) = self.server.take() {
            server.stop().await;
        }
    }

    fn snapshot(&self) -> Snapshot {
        self.server.as_ref().unwrap().snapshot().borrow().clone()
    }

    fn path(&self, name: &str) -> PathBuf {
        self.root.path().join(name)
    }

    fn wrapper(&self, kind: &str, args: &[&str]) -> Command {
        self.wrapper_with(kind, false, args)
    }

    fn wrapper_with(&self, kind: &str, strict: bool, args: &[&str]) -> Command {
        let mut command = Command::new(WORKER);
        command
            .args(["lease", "run", "--kind", kind, "--label"])
            .arg(format!("test {kind}"));
        if strict {
            command.arg("--strict");
        }
        command
            .arg("--")
            .args(args)
            .current_dir(self.root.path())
            .env(LEASE_SOCKET_ENV, self.socket())
            .env_remove(lease::HELD_ENV)
            .env_remove("CARGO_BUILD_JOBS")
            .env_remove("PW_WORKERS")
            .env_remove("CANTERLOT_EXECUTION_GROUP")
            .stdin(Stdio::null())
            .stderr(Stdio::piped());
        if let Some(ms) = self.patience_ms {
            command.env("CANTERLOT_LEASE_REFUSED_RETRY_MS", ms.to_string());
        }
        command
    }

    /// Задача, которая под арендой пишет свои ограничения в `<name>.held` и ждёт `<name>.go`.
    fn job(&self, kind: &str, name: &str) -> Job {
        self.job_with(kind, name, false)
    }

    fn job_with(&self, kind: &str, name: &str, strict: bool) -> Job {
        let held = self.path(&format!("{name}.held"));
        let go = self.path(&format!("{name}.go"));
        let pid = self.path(&format!("{name}.pid"));
        let script = format!(
            "echo $$ > {pid:?}.tmp && mv {pid:?}.tmp {pid:?}; \
             echo \"$CANTERLOT_LEASE_HELD $CANTERLOT_TEST_THREADS $CARGO_BUILD_JOBS $PW_WORKERS $CANTERLOT_LEASE_BUDGET\" > {held:?}.tmp && mv {held:?}.tmp {held:?}; \
             while [ ! -e {go:?} ]; do sleep 0.05; done"
        );
        let mut command = self.wrapper_with(kind, strict, &["sh", "-c", &script]);
        std::os::unix::process::CommandExt::process_group(&mut command, 0);
        Job {
            child: command.spawn().unwrap(),
            held,
            go,
            command_pid: pid,
            reaped: false,
        }
    }

    async fn waiters(&self, count: usize) {
        let server = self.server.as_ref().unwrap();
        let mut snapshot = server.snapshot();
        tokio::time::timeout(WAIT, async {
            loop {
                if snapshot.borrow_and_update().waiters.len() == count {
                    return;
                }
                snapshot.changed().await.unwrap();
            }
        })
        .await
        .unwrap_or_else(|_| panic!("expected {count} waiters: {:?}", self.snapshot()));
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = self.stop.send(true);
    }
}

struct Job {
    child: std::process::Child,
    held: PathBuf,
    go: PathBuf,
    /// pid и номер группы самой команды: она может быть в своей группе, не в группе обёртки.
    command_pid: PathBuf,
    reaped: bool,
}

impl Job {
    fn granted(&self) -> bool {
        self.held.exists()
    }

    async fn wait_granted(&self) -> Vec<String> {
        let held = self.held.clone();
        wait_for("grant", || held.exists()).await;
        std::fs::read_to_string(&self.held)
            .unwrap()
            .split_whitespace()
            .map(str::to_owned)
            .collect()
    }

    async fn finish(mut self) -> std::process::ExitStatus {
        std::fs::write(&self.go, b"").unwrap();
        let started = Instant::now();
        loop {
            if let Some(status) = self.child.try_wait().unwrap() {
                self.reaped = true;
                return status;
            }
            assert!(started.elapsed() < WAIT, "job did not finish");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    fn pid(&self) -> i32 {
        i32::try_from(self.child.id()).unwrap()
    }
}

impl Drop for Job {
    fn drop(&mut self) {
        let _ = std::fs::write(&self.go, b"");
        if self.reaped {
            return;
        }
        // Неубранный лидер держит номер группы: убиваем группу обёртки и отдельную
        // группу самой команды, иначе она пережила бы обёртку.
        let command = std::fs::read_to_string(&self.command_pid)
            .ok()
            .and_then(|text| text.trim().parse::<i32>().ok());
        for pid in [Some(self.pid()), command].into_iter().flatten() {
            if let Some(group) = rustix::process::Pid::from_raw(pid) {
                let _ = rustix::process::kill_process_group(group, rustix::process::Signal::KILL);
            }
        }
        let _ = self.child.wait();
    }
}

async fn wait_for(what: &str, mut check: impl FnMut() -> bool) {
    let started = Instant::now();
    while !check() {
        assert!(started.elapsed() < WAIT, "timed out waiting for {what}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

async fn after_release(snapshots: &mut watch::Receiver<Snapshot>, lease_id: &str) -> Snapshot {
    tokio::time::timeout(WAIT, async {
        loop {
            {
                let snapshot = snapshots.borrow_and_update();
                if snapshot.holders.iter().all(|h| h.lease_id != lease_id) {
                    return snapshot.clone();
                }
            }
            snapshots.changed().await.unwrap();
        }
    })
    .await
    .unwrap_or_else(|_| panic!("lease {lease_id} still held: {:?}", snapshots.borrow()))
}

/// Порядок FIFO, исключительность гейта и преимущество ожидающего гейта перед поздней
/// сборкой; ограничения ресурсов по формуле аренды.
#[tokio::test(flavor = "multi_thread")]
async fn two_builds_then_gate_respect_order_and_writer_preference() {
    let fixture = Fixture::new(2).await;
    let nproc = lease::nproc();
    let b1 = fixture.job("build", "b1");
    let b1_env = b1.wait_granted().await;
    let b2 = fixture.job("build", "b2");
    let b2_env = b2.wait_granted().await;
    let budget = lease::budget(nproc, 1, 2).to_string();
    let pw = lease::playwright_workers(nproc, 1, 2).to_string();
    assert_eq!(b1_env[1..], [budget.clone(), budget.clone(), pw, budget]);
    assert_ne!(b1_env[0], "unleased");

    let gate = fixture.job("gate", "gate");
    fixture.waiters(1).await;
    let b3 = fixture.job("build", "b3");
    fixture.waiters(2).await;
    let mut snapshots = fixture.server.as_ref().unwrap().snapshot();
    let queued = snapshots.borrow_and_update().clone();
    let holders = |snapshot: &Snapshot| {
        snapshot
            .holders
            .iter()
            .map(|h| h.lease_id.clone())
            .collect::<Vec<_>>()
    };
    assert_eq!(holders(&queued), [b1_env[0].clone(), b2_env[0].clone()]);
    let waiters: Vec<_> = queued
        .waiters
        .iter()
        .map(|w| (w.kind.as_str(), w.position, w.wrapper_pid))
        .collect();
    assert_eq!(
        waiters,
        [
            ("gate", Some(1), gate.child.id()),
            ("build", Some(2), b3.child.id()),
        ]
    );

    // Выход обёртки может опередить публикацию. Ждём только снятия первой аренды,
    // чтобы проверка очереди не могла пропустить ошибочную выдачу.
    assert!(b1.finish().await.success());
    let one_slot_free = after_release(&mut snapshots, &b1_env[0]).await;
    assert_eq!(holders(&one_slot_free).as_slice(), &b2_env[..1]);
    assert_eq!(one_slot_free.waiters, queued.waiters);
    assert!(!gate.granted() && !b3.granted());
    assert!(!gate.command_pid.exists() && !b3.command_pid.exists());

    assert!(b2.finish().await.success());
    let gate_only = after_release(&mut snapshots, &b2_env[0]).await;
    let gate_id = &queued.waiters[0].lease_id;
    assert_eq!(
        holders(&gate_only).as_slice(),
        std::slice::from_ref(gate_id)
    );
    let mut last_waiter = queued.waiters[1].clone();
    last_waiter.position = Some(1);
    assert_eq!(gate_only.waiters, [last_waiter]);
    let gate_env = gate.wait_granted().await;
    assert_eq!(&gate_env[0], gate_id);
    let full = lease::budget(nproc, 2, 2).to_string();
    assert_eq!(gate_env[1], full);
    assert!(!b3.granted(), "build started next to a gate");
    assert!(!b3.command_pid.exists(), "build ran next to a gate");

    assert!(gate.finish().await.success());
    b3.wait_granted().await;
    assert!(b3.finish().await.success());
    wait_for("empty queue", || {
        let snapshot = fixture.snapshot();
        snapshot.holders.is_empty() && snapshot.waiters.is_empty()
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn kill_9_of_holder_wrapper_releases_its_slot() {
    let fixture = Fixture::new(1).await;
    let holder = fixture.job("build", "holder");
    holder.wait_granted().await;
    let next = fixture.job("build", "next");
    fixture.waiters(1).await;
    rustix::process::kill_process(
        rustix::process::Pid::from_raw(holder.pid()).unwrap(),
        rustix::process::Signal::KILL,
    )
    .unwrap();
    next.wait_granted().await;
    assert!(next.finish().await.success());
}

/// Рестарт воркера: живая аренда из `leases.json` держится, мёртвая снимается;
/// держатель переподключается и отпускает аренду своим выходом.
#[tokio::test(flavor = "multi_thread")]
async fn restart_keeps_live_grant_and_drops_dead_one() {
    let mut fixture = Fixture::new(2).await;
    let live = fixture.job("build", "live");
    live.wait_granted().await;
    let dead = fixture.job("build", "dead");
    dead.wait_granted().await;
    let persisted = std::fs::read_to_string(fixture.path("data/leases.json")).unwrap();
    assert_eq!(persisted.matches("\"lease_id\"").count(), 2, "{persisted}");

    fixture.restart().await;
    rustix::process::kill_process(
        rustix::process::Pid::from_raw(dead.pid()).unwrap(),
        rustix::process::Signal::KILL,
    )
    .unwrap();
    wait_for("dead wrapper exit", || {
        !Path::new(&format!("/proc/{}/stat", dead.pid())).exists()
            || std::fs::read_to_string(format!("/proc/{}/stat", dead.pid()))
                .is_ok_and(|s| s.contains(") Z "))
    })
    .await;
    fixture.start().await;
    let holders = fixture.snapshot().holders;
    assert_eq!(holders.len(), 1, "{holders:?}");
    assert_eq!(holders[0].label, "test build");
    assert_eq!(u32::try_from(live.pid()).unwrap(), holders[0].wrapper_pid);

    let third = fixture.job("build", "third");
    third.wait_granted().await;
    let fourth = fixture.job("build", "fourth");
    fixture.waiters(1).await;
    assert!(live.finish().await.success());
    fourth.wait_granted().await;
    assert!(third.finish().await.success());
    assert!(fourth.finish().await.success());
}

/// Рестарт с непустой очередью: ожидающий гейт переподключается и не теряет места —
/// сборка, пришедшая в окно, не получает свободный слот раньше него.
#[tokio::test(flavor = "multi_thread")]
async fn restart_grace_keeps_the_queued_gate_ahead_of_a_new_build() {
    let mut fixture = Fixture::new(2).await;
    fixture.restore_grace = Duration::from_millis(1500);
    let holder = fixture.job("build", "holder");
    holder.wait_granted().await;
    let gate = fixture.job("gate", "queued-gate");
    fixture.waiters(1).await;

    fixture.restart().await;
    fixture.start().await;
    // Сборка просит слот раньше, чем гейт успел переподключиться: один слот свободен.
    let late = fixture.job("build", "late");
    fixture.waiters(2).await;
    let kinds: Vec<_> = fixture
        .snapshot()
        .waiters
        .iter()
        .map(|waiter| waiter.kind.clone())
        .collect();
    assert_eq!(kinds, ["gate", "build"], "gate lost its place");

    // Окно придержки прошло: поздняя сборка не обогнала гейт.
    tokio::time::sleep(Duration::from_millis(1200)).await;
    assert!(!late.granted(), "a new build overtook the restored queue");
    assert!(!gate.granted());

    assert!(holder.finish().await.success());
    gate.wait_granted().await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(!late.granted(), "build started next to a gate");
    assert!(gate.finish().await.success());
    late.wait_granted().await;
    assert!(late.finish().await.success());
}

fn output(mut command: Command) -> (std::process::ExitStatus, String, String) {
    let out = command.stdout(Stdio::piped()).output().unwrap();
    (
        out.status,
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

#[tokio::test(flavor = "multi_thread")]
async fn nested_call_inside_lease_execs_directly() {
    let fixture = Fixture::new(1).await;
    let mut command = fixture.wrapper(
        "gate",
        &["sh", "-c", "echo $$ $CANTERLOT_LEASE_HELD; exit 7"],
    );
    command.env(lease::HELD_ENV, "outer-lease");
    let mut child = command.stdout(Stdio::piped()).spawn().unwrap();
    let pid = child.id();
    let status = child.wait().unwrap();
    let mut stdout = String::new();
    std::io::Read::read_to_string(&mut child.stdout.take().unwrap(), &mut stdout).unwrap();
    let mut stderr = String::new();
    std::io::Read::read_to_string(&mut child.stderr.take().unwrap(), &mut stderr).unwrap();
    assert_eq!(status.code(), Some(7));
    // exec: тот же pid, окружение не тронуто, в очередь никто не встал.
    assert_eq!(stdout.trim(), format!("{pid} outer-lease"));
    assert_eq!(stderr.lines().count(), 1, "{stderr}");
    assert!(
        stderr.contains("already inside lease outer-lease"),
        "{stderr}"
    );
    assert!(fixture.snapshot().holders.is_empty());
}

fn unleased(socket: Option<&Path>) -> Command {
    let mut command = Command::new(WORKER);
    command
        .args(["lease", "run", "--kind", "build", "--", "sh", "-c"])
        .arg("echo held=$CANTERLOT_LEASE_HELD; exit 5")
        .env_remove(lease::HELD_ENV)
        .env_remove(LEASE_SOCKET_ENV)
        .env_remove("XDG_RUNTIME_DIR")
        .stdin(Stdio::null());
    if let Some(socket) = socket {
        command.env(LEASE_SOCKET_ENV, socket);
    }
    command
}

fn assert_unleased(result: (std::process::ExitStatus, String, String), reason: &str) {
    let (status, stdout, stderr) = result;
    assert_eq!(status.code(), Some(5), "{stderr}");
    assert_eq!(stdout.trim(), "held=unleased");
    assert_eq!(stderr.lines().count(), 1, "{stderr}");
    assert!(stderr.contains("running without lease"), "{stderr}");
    assert!(stderr.contains(reason), "{reason}: {stderr}");
}

#[test]
fn without_worker_the_command_runs_unwrapped_with_one_line() {
    let root = tempfile::tempdir().unwrap();
    assert_unleased(output(unleased(None)), "no lease socket known");
    assert_unleased(
        output(unleased(Some(&root.path().join("missing.sock")))),
        "worker unreachable",
    );
    // Сокет без права подключения (EACCES) — та же недоступность.
    let socket = root.path().join("closed.sock");
    let listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
    std::fs::set_permissions(
        root.path(),
        std::os::unix::fs::PermissionsExt::from_mode(0o000),
    )
    .unwrap();
    let result = output(unleased(Some(&socket)));
    std::fs::set_permissions(
        root.path(),
        std::os::unix::fs::PermissionsExt::from_mode(0o700),
    )
    .unwrap();
    drop(listener);
    // root обходит права каталога: тогда подключение проходит и ответа нет, это уже не EACCES.
    if !rustix::process::geteuid().is_root() {
        assert_unleased(result, "worker unreachable");
    }
}

#[test]
fn refusing_socket_is_retried_then_unwrapped() {
    let root = tempfile::tempdir().unwrap();
    let socket = root.path().join("lease.sock");
    drop(std::os::unix::net::UnixListener::bind(&socket).unwrap());
    let started = Instant::now();
    // Боевое терпение 10 с; повтор и выход без аренды видны и на полутора секундах
    // (последний шаг повтора, 250 мс, обёртка не ждёт).
    let mut command = unleased(Some(&socket));
    command.env("CANTERLOT_LEASE_REFUSED_RETRY_MS", "1500");
    assert_unleased(output(command), "worker unreachable");
    let elapsed = started.elapsed();
    assert!(
        elapsed >= Duration::from_millis(1000) && elapsed < Duration::from_secs(10),
        "{elapsed:?}"
    );
}

#[test]
fn unanswered_worker_times_out_and_runs_unwrapped() {
    let root = tempfile::tempdir().unwrap();
    let socket = root.path().join("lease.sock");
    let listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
    let (release, wait) = std::sync::mpsc::channel::<()>();
    let server = std::thread::spawn(move || {
        let (stream, _) = listener.accept().unwrap();
        let mut line = String::new();
        std::io::BufRead::read_line(
            &mut std::io::BufReader::new(stream.try_clone().unwrap()),
            &mut line,
        )
        .unwrap();
        assert!(line.contains("\"op\":\"acquire\""), "{line}");
        let _ = wait.recv_timeout(Duration::from_secs(30));
        drop(stream);
    });
    let started = Instant::now();
    let mut command = unleased(Some(&socket));
    command.env("CANTERLOT_LEASE_REPLY_TIMEOUT_MS", "500");
    assert_unleased(output(command), "did not answer");
    let elapsed = started.elapsed();
    assert!(
        elapsed >= Duration::from_millis(400) && elapsed < Duration::from_secs(5),
        "{elapsed:?}"
    );
    let _ = release.send(());
    server.join().unwrap();
}

#[test]
fn protocol_error_runs_unwrapped() {
    let root = tempfile::tempdir().unwrap();
    let socket = root.path().join("lease.sock");
    let listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
    let server = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let mut line = String::new();
        std::io::BufRead::read_line(
            &mut std::io::BufReader::new(stream.try_clone().unwrap()),
            &mut line,
        )
        .unwrap();
        assert!(line.contains("\"op\":\"acquire\""), "{line}");
        std::io::Write::write_all(&mut stream, b"{\"v\":2,\"op\":\"granted\"}\n").unwrap();
    });
    assert_unleased(
        output(unleased(Some(&socket))),
        "unsupported protocol version 2",
    );
    server.join().unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn exit_codes_and_signals_pass_through() {
    let fixture = Fixture::new(1).await;
    let (status, _, stderr) = output(fixture.wrapper("build", &["sh", "-c", "exit 3"]));
    assert_eq!(status.code(), Some(3), "{stderr}");
    // Под арендой ничего лишнего в stderr: ни ожидания, ни выдачи.
    assert_eq!(stderr, "");
    let (status, _, _) = output(fixture.wrapper("build", &["sh", "-c", "kill -TERM $$"]));
    assert_eq!(status.signal(), Some(libc_signal::TERM), "{status:?}");
    let (status, _, stderr) = output(fixture.wrapper("build", &["/nonexistent/canterlot-command"]));
    assert_eq!(status.code(), Some(127), "{stderr}");
    let mut bad = Command::new(WORKER);
    bad.args(["lease", "run", "--kind", "exclusive", "--", "true"]);
    let (status, _, _) = output(bad);
    assert_eq!(status.code(), Some(2));
    let mut missing = Command::new(WORKER);
    missing.args(["lease", "run", "--kind", "build"]);
    let (status, _, _) = output(missing);
    assert_eq!(status.code(), Some(2));
    wait_for("released", || fixture.snapshot().holders.is_empty()).await;
}

mod libc_signal {
    pub const INT: i32 = 2;
    pub const TERM: i32 = 15;
}

/// Куда уходит TERM: всей группе обёртки или только ей самой.
#[derive(Clone, Copy)]
enum Term {
    Group,
    Wrapper,
}

/// Сколько раз команда под арендой получила TERM. Команда ловит его и живёт до `done`.
async fn term_deliveries(fixture: &Fixture, name: &str, target: Term) -> usize {
    let log = fixture.path(&format!("{name}-term"));
    let ready = fixture.path(&format!("{name}-ready"));
    let done = fixture.path(&format!("{name}-done"));
    let script = format!(
        "trap 'echo term >> {log:?}' TERM; : > {ready:?}; while [ ! -e {done:?} ]; do sleep 0.05; done"
    );
    let mut command = fixture.wrapper("build", &["sh", "-c", &script]);
    std::os::unix::process::CommandExt::process_group(&mut command, 0);
    let mut wrapper = command.spawn().unwrap();
    let group = rustix::process::Pid::from_raw(i32::try_from(wrapper.id()).unwrap()).unwrap();
    wait_for("command start", || ready.exists()).await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    match target {
        Term::Group => rustix::process::kill_process_group(group, rustix::process::Signal::TERM),
        Term::Wrapper => rustix::process::kill_process(group, rustix::process::Signal::TERM),
    }
    .unwrap();
    tokio::time::sleep(Duration::from_millis(500)).await;
    let delivered = std::fs::read_to_string(&log)
        .unwrap_or_default()
        .lines()
        .count();
    std::fs::write(&done, b"").unwrap();
    let status = wrapper.wait().unwrap();
    assert!(status.success(), "{status:?}");
    delivered
}

/// Групповой TERM и TERM одной обёртке доходят до команды ровно по разу: в исполнениях
/// агента и скриптах у неё своя группа процессов, и обёртка пересылает сигнал сама.
#[tokio::test(flavor = "multi_thread")]
async fn term_reaches_the_command_once() {
    let fixture = Fixture::new(1).await;
    assert_eq!(
        term_deliveries(&fixture, "group", Term::Group).await,
        1,
        "group TERM reached the command twice"
    );
    assert_eq!(
        term_deliveries(&fixture, "wrapper", Term::Wrapper).await,
        1,
        "targeted TERM reached the command twice"
    );
}

/// Ctrl-C терминала достаётся всей группе: команда умирает, обёртка повторяет её сигнал
/// и не оставляет сироту. TERM только обёртке пересылается команде.
#[tokio::test(flavor = "multi_thread")]
async fn interrupt_to_group_and_term_to_wrapper_leave_no_orphan() {
    let fixture = Fixture::new(1).await;
    for (signal, to_group) in [(libc_signal::INT, true), (libc_signal::TERM, false)] {
        let pid_file = fixture.path(&format!("child-{signal}.pid"));
        let script = format!(
            "echo $$ > {pid_file:?}.tmp && mv {pid_file:?}.tmp {pid_file:?}; exec sleep 30"
        );
        let mut command = fixture.wrapper("build", &["sh", "-c", &script]);
        std::os::unix::process::CommandExt::process_group(&mut command, 0);
        let mut wrapper = command.spawn().unwrap();
        let file = pid_file.clone();
        wait_for("child pid", || file.exists()).await;
        let child: i32 = std::fs::read_to_string(&pid_file)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        let wrapper_pid =
            rustix::process::Pid::from_raw(i32::try_from(wrapper.id()).unwrap()).unwrap();
        let sig = if signal == libc_signal::INT {
            rustix::process::Signal::INT
        } else {
            rustix::process::Signal::TERM
        };
        if to_group {
            rustix::process::kill_process_group(wrapper_pid, sig).unwrap();
        } else {
            rustix::process::kill_process(wrapper_pid, sig).unwrap();
        }
        let started = Instant::now();
        let status = loop {
            if let Some(status) = wrapper.try_wait().unwrap() {
                break status;
            }
            assert!(started.elapsed() < WAIT, "wrapper did not exit on {signal}");
            tokio::time::sleep(Duration::from_millis(20)).await;
        };
        assert_eq!(status.signal(), Some(signal), "{status:?}");
        assert!(
            !Path::new(&format!("/proc/{child}")).exists()
                || std::fs::read_to_string(format!("/proc/{child}/stat"))
                    .is_ok_and(|s| s.contains(") Z ")),
            "child {child} survived {signal}"
        );
    }
    wait_for("released", || fixture.snapshot().holders.is_empty()).await;
}

/// Унаследованный SIG_IGN (`nohup`, фоновое задание) переживает обёртку: иначе перехват
/// tokio вернул бы команде SIG_DFL, и HUP убил бы её вместе с закрытием терминала.
#[tokio::test(flavor = "multi_thread")]
async fn inherited_ignored_signal_stays_ignored() {
    let fixture = Fixture::new(1).await;
    let mut command = Command::new("sh");
    command
        .arg("-c")
        .arg(
            "trap '' HUP; exec \"$0\" lease run --kind build -- \
             sh -c 'kill -HUP $$; echo survived'",
        )
        .arg(WORKER)
        .current_dir(fixture.root.path())
        .env(LEASE_SOCKET_ENV, fixture.socket())
        .env_remove(lease::HELD_ENV)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let (status, stdout, stderr) = output(command);
    assert_eq!(
        status.code(),
        Some(0),
        "signal {:?}: {stderr}",
        status.signal()
    );
    assert_eq!(stdout.trim(), "survived", "{stderr}");
}

#[tokio::test(flavor = "multi_thread")]
async fn status_lists_holders_and_waiters() {
    let fixture = Fixture::new(1).await;
    let holder = fixture.job("gate", "status-holder");
    holder.wait_granted().await;
    let waiter = fixture.job("build", "status-waiter");
    fixture.waiters(1).await;
    let mut status = Command::new(WORKER);
    status
        .args(["lease", "status"])
        .env(LEASE_SOCKET_ENV, fixture.socket());
    let (exit, stdout, stderr) = output(status);
    assert!(exit.success(), "{stderr}");
    assert!(
        stdout.starts_with("slots 1/1\nholders:\n  held gate «test gate"),
        "{stdout}"
    );
    assert!(
        stdout.contains(&format!("pid {} [", holder.pid())),
        "{stdout}"
    );
    assert!(
        stdout.contains("waiters:\n  #1 build «test build"),
        "{stdout}"
    );
    let mut json = Command::new(WORKER);
    json.args(["lease", "status", "--json"])
        .env(LEASE_SOCKET_ENV, fixture.socket());
    let (_, stdout, _) = output(json);
    let parsed: Snapshot = serde_json::from_str(stdout.trim()).unwrap();
    assert_eq!(parsed.holders.len(), 1);
    assert_eq!(parsed.waiters.len(), 1);
    assert!(!parsed.holders[0].state.is_empty());
    drop(waiter);
    drop(holder);
}

// Строгий режим (задачи на месте): очередь без запуска вне аренды.

/// Событие, после которого проверяется ожидание: сервер показал просителя в очереди или
/// обёртка сама написала в stderr, что ждёт. Таймеров здесь нет.
fn assert_still_waiting(job: &mut Job) {
    assert!(!job.granted(), "the strict request must keep waiting");
    assert!(
        job.child.try_wait().unwrap().is_none(),
        "the strict wrapper must not exit or run the command unleased"
    );
}

async fn wait_note(job: &mut Job, needle: &str) {
    let stderr = job.child.stderr.take().expect("stderr is piped");
    let needle = needle.to_owned();
    let seen = tokio::time::timeout(
        WAIT,
        tokio::task::spawn_blocking(move || {
            use std::io::BufRead;
            std::io::BufReader::new(stderr)
                .lines()
                .map_while(Result::ok)
                .any(|line| line.contains(&needle))
        }),
    )
    .await
    .expect("timed out waiting for the wrapper note")
    .unwrap();
    assert!(seen, "the wrapper never said it keeps waiting");
}

#[tokio::test(flavor = "multi_thread")]
async fn strict_request_waits_behind_a_held_gate_and_never_runs_unleased() {
    let fixture = Fixture::new(2).await;
    let gate = fixture.job_with("gate", "gate", true);
    gate.wait_granted().await;
    let mut behind = fixture.job_with("build", "behind", true);
    fixture.waiters(1).await;
    assert_still_waiting(&mut behind);
    assert_eq!(fixture.snapshot().holders.len(), 1, "no second holder");

    assert!(gate.finish().await.success());
    let env = behind.wait_granted().await;
    assert_eq!(fixture.snapshot().holders.len(), 1);
    assert!(
        !env[0].is_empty() && env[0] != lease::UNLEASED,
        "a real lease id, got {env:?}"
    );
    assert!(behind.finish().await.success());
}

#[tokio::test(flavor = "multi_thread")]
async fn strict_request_does_not_fall_back_while_the_worker_is_unreachable() {
    let mut fixture = Fixture::new(1).await;
    fixture.restart().await;
    // Строгая обёртка пишет «ждёт» после терпения к недоступному сокету: боевые 10 с.
    fixture.patience_ms = Some(500);
    let mut job = fixture.job_with("build", "no-socket", true);
    // Обычный клиент без сокета ушёл бы без аренды сразу; строгий пишет, что ждёт воркер.
    wait_note(&mut job, "still waiting").await;
    assert_still_waiting(&mut job);
    fixture.start().await;
    let env = job.wait_granted().await;
    assert_ne!(env[0], lease::UNLEASED);
    assert_eq!(fixture.snapshot().holders.len(), 1);
    assert!(job.finish().await.success());
}

#[tokio::test(flavor = "multi_thread")]
async fn strict_holder_survives_a_worker_restart_and_keeps_its_slot() {
    let mut fixture = Fixture::new(1).await;
    let holder = fixture.job_with("build", "survivor", true);
    let env = holder.wait_granted().await;
    let lease_id = env[0].clone();
    fixture.restart().await;
    fixture.start().await;
    wait_for("reattached holder", || {
        fixture
            .snapshot()
            .holders
            .iter()
            .any(|entry| entry.lease_id == lease_id)
    })
    .await;
    // Слот остался за держателем: следующая просьба ждёт.
    let mut next = fixture.job_with("build", "next", true);
    fixture.waiters(1).await;
    assert_still_waiting(&mut next);
    assert!(holder.finish().await.success());
    next.wait_granted().await;
    assert!(next.finish().await.success());
}

#[test]
fn strict_without_any_socket_refuses_with_75_instead_of_running() {
    let mut command = Command::new(WORKER);
    command
        .args([
            "lease", "run", "--kind", "build", "--strict", "--", "echo", "ran",
        ])
        .env_remove(LEASE_SOCKET_ENV)
        .env_remove("XDG_RUNTIME_DIR")
        .env_remove(lease::HELD_ENV)
        .stdin(Stdio::null())
        .stderr(Stdio::piped());
    let (status, stdout, stderr) = output(command);
    assert_eq!(status.code(), Some(75), "{stderr}");
    assert!(!stdout.contains("ran"), "{stdout}");
}

/// Воркер ушёл и не вернулся: команда держателя работает дальше, а её выход не ждёт
/// 30 с переподключения.
#[tokio::test(flavor = "multi_thread")]
async fn holder_exits_promptly_while_worker_is_down() {
    let mut fixture = Fixture::new(1).await;
    let job = fixture.job("build", "orphaned");
    job.wait_granted().await;
    fixture.restart().await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    let started = Instant::now();
    let status = job.finish().await;
    assert!(status.success(), "{status:?}");
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "{:?}",
        started.elapsed()
    );
}

/// Обычная обёртка без сокета не уходит в запасной запуск вне аренды, если включён
/// управляемый запрет; повреждённый запрет тоже закрывает запуск.
#[test]
fn ordinary_lease_run_refuses_active_or_corrupt_fence_instead_of_running_unleased() {
    for corrupt in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path().join("data");
        std::fs::create_dir(&data).unwrap();
        let installation = uuid::Uuid::parse_str("00000000-0000-7000-8000-000000000401").unwrap();
        let participant = uuid::Uuid::parse_str("00000000-0000-7000-8000-000000000402").unwrap();
        let fence = AdmissionFence::managed(&data, installation, participant);
        fence.initialize().unwrap();
        if corrupt {
            std::fs::write(fence.path(), b"{broken").unwrap();
        } else {
            fence
                .begin(&FenceIdentity::new(
                    installation,
                    participant,
                    uuid::Uuid::parse_str("00000000-0000-7000-8000-000000000403").unwrap(),
                    1,
                ))
                .unwrap();
        }
        let marker = dir.path().join("ran");
        let script = format!("touch '{}'", marker.display());
        let mut command = Command::new(WORKER);
        command
            .args(["lease", "run", "--kind", "build", "--", "sh", "-c"])
            .arg(script)
            .env(LEASE_SOCKET_ENV, dir.path().join("missing.sock"))
            .env(FENCE_ENV, fence.path())
            .env_remove(lease::HELD_ENV)
            .stdin(Stdio::null())
            .stderr(Stdio::piped());
        let (status, stdout, stderr) = output(command);
        assert_eq!(status.code(), Some(75), "{stderr}");
        assert!(stdout.is_empty(), "{stdout}");
        assert!(
            !marker.exists(),
            "the command ran under fence (corrupt={corrupt})"
        );
        assert!(stderr.contains("admission"), "{stderr}");
    }
}

fn release_for(fence: &AdmissionFence, identity: FenceIdentity) -> FenceRelease {
    FenceRelease {
        identity,
        process_generation: fence.process_generation(),
        lease_generation: fence.lease_generation(),
    }
}

/// Запасной запуск на управляемом пути учитывается от регистрации до выхода команды:
/// закрытие допуска во время его жизни видит незавершённую работу и не даёт тишину.
#[test]
fn managed_unleased_fallback_is_accounted_until_command_exits() {
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().join("data");
    std::fs::create_dir(&data).unwrap();
    let installation = uuid::Uuid::parse_str("00000000-0000-7000-8000-000000000404").unwrap();
    let participant = uuid::Uuid::parse_str("00000000-0000-7000-8000-000000000405").unwrap();
    let fence = AdmissionFence::managed(&data, installation, participant);
    fence.initialize().unwrap();
    let identity = FenceIdentity::new(
        installation,
        participant,
        uuid::Uuid::parse_str("00000000-0000-7000-8000-000000000406").unwrap(),
        1,
    );
    let marker = dir.path().join("fallback-done");
    let script = format!("echo ready; read line; touch '{}'", marker.display());
    let mut command = Command::new(WORKER);
    command
        .args(["lease", "run", "--kind", "build", "--", "sh", "-c"])
        .arg(script)
        .env(FENCE_ENV, fence.path())
        .env("HOME", dir.path())
        .env_remove(LEASE_SOCKET_ENV)
        .env_remove(lease::HELD_ENV)
        .env_remove("XDG_RUNTIME_DIR")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = command.spawn().unwrap();
    let mut stdout = BufReader::new(child.stdout.take().unwrap());
    let mut line = String::new();
    stdout.read_line(&mut line).unwrap();
    assert_eq!(line.trim(), "ready");

    let begun = fence.begin(&identity).unwrap();
    assert_eq!(begun.drain, DrainState::Pending, "{begun:?}");
    assert_eq!(begun.pending_fallbacks, 1, "{begun:?}");
    assert!(
        fence
            .release(&release_for(&fence, identity.clone()))
            .is_err()
    );
    assert!(!marker.exists());

    writeln!(child.stdin.as_mut().unwrap(), "go").unwrap();
    drop(child.stdin.take());
    let status = child.wait().unwrap();
    let mut stderr = String::new();
    std::io::Read::read_to_string(&mut child.stderr.take().unwrap(), &mut stderr).unwrap();
    assert!(status.success(), "{stderr}");
    assert!(marker.exists());
    assert_eq!(fence.drain().unwrap().drain, DrainState::Drained);
    assert_eq!(
        fence.release(&release_for(&fence, identity)).unwrap().state,
        FenceState::Open
    );
}

/// Поддельная метка `CANTERLOT_LEASE_HELD` без доказанного происхождения не открывает
/// вложенный запуск под закрытым запретом.
#[test]
fn active_fence_refuses_forged_held_without_prior_evidence() {
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().join("data");
    std::fs::create_dir(&data).unwrap();
    let installation = uuid::Uuid::parse_str("00000000-0000-7000-8000-000000000407").unwrap();
    let participant = uuid::Uuid::parse_str("00000000-0000-7000-8000-000000000408").unwrap();
    let fence = AdmissionFence::managed(&data, installation, participant);
    fence.initialize().unwrap();
    fence
        .begin(&FenceIdentity::new(
            installation,
            participant,
            uuid::Uuid::parse_str("00000000-0000-7000-8000-000000000409").unwrap(),
            1,
        ))
        .unwrap();
    let marker = dir.path().join("forged");
    let mut command = Command::new(WORKER);
    command
        .args(["lease", "run", "--kind", "build", "--", "sh", "-c"])
        .arg(format!("touch '{}'", marker.display()))
        .env(FENCE_ENV, fence.path())
        .env(lease::HELD_ENV, "forged-lease")
        .env("HOME", dir.path())
        .env_remove(LEASE_SOCKET_ENV)
        .env_remove("XDG_RUNTIME_DIR")
        .stdin(Stdio::null())
        .stderr(Stdio::piped());
    let (status, stdout, stderr) = output(command);
    assert_eq!(status.code(), Some(75), "{stderr}");
    assert!(stdout.is_empty(), "{stdout}");
    assert!(!marker.exists());
    assert!(stderr.contains("admission"), "{stderr}");
}

/// Устаревшая/унаследованная HELD на открытом управляемом запрете в Rust-клиенте
/// регистрирует процесс до exec: begin видит запущенную команду и ждёт её выхода.
#[test]
fn managed_open_held_rust_client_is_registered_before_begin_and_waits_for_exit() {
    for held in ["unleased", "outer"] {
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path().join("data");
        std::fs::create_dir(&data).unwrap();
        let installation = uuid::Uuid::parse_str("00000000-0000-7000-8000-000000000410").unwrap();
        let participant = uuid::Uuid::parse_str("00000000-0000-7000-8000-000000000411").unwrap();
        let fence = AdmissionFence::managed(&data, installation, participant);
        fence.initialize().unwrap();
        let identity = FenceIdentity::new(
            installation,
            participant,
            uuid::Uuid::parse_str("00000000-0000-7000-8000-000000000412").unwrap(),
            1,
        );
        let marker = dir.path().join("held-rust");
        let script = format!(
            "echo ready; read line; touch '{}'; echo finished",
            marker.display()
        );
        let mut command = Command::new(WORKER);
        command
            .args(["lease", "run", "--kind", "build", "--", "sh", "-c"])
            .arg(script)
            .env(FENCE_ENV, fence.path())
            .env(lease::HELD_ENV, held)
            .env("HOME", dir.path())
            .env_remove(LEASE_SOCKET_ENV)
            .env_remove("XDG_RUNTIME_DIR")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = command.spawn().unwrap();
        let mut stdout = BufReader::new(child.stdout.take().unwrap());
        let mut line = String::new();
        stdout.read_line(&mut line).unwrap();
        assert_eq!(line.trim(), "ready", "held={held}");

        let begun = fence.begin(&identity).unwrap();
        assert_eq!(begun.drain, DrainState::Pending, "held={held}: {begun:?}");
        assert_eq!(begun.pending_fallbacks, 1, "held={held}: {begun:?}");
        assert!(
            fence
                .release(&release_for(&fence, identity.clone()))
                .is_err()
        );
        assert!(!marker.exists());

        writeln!(child.stdin.as_mut().unwrap(), "go").unwrap();
        drop(child.stdin.take());
        let mut rest = String::new();
        stdout.read_to_string(&mut rest).unwrap();
        let status = child.wait().unwrap();
        let mut stderr = String::new();
        std::io::Read::read_to_string(&mut child.stderr.take().unwrap(), &mut stderr).unwrap();
        assert!(status.success(), "held={held}: {stderr}");
        assert!(marker.exists());
        assert!(rest.contains("finished"), "{rest}");
        assert_eq!(fence.drain().unwrap().drain, DrainState::Drained);
        assert_eq!(
            fence.release(&release_for(&fence, identity)).unwrap().state,
            FenceState::Open
        );
    }
}
