#![forbid(unsafe_code)]

use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use canterlot_hub::{
    blocks,
    config::HubTimers,
    delivery::{
        control::{self, StopExecutionOutcome, StopOutcome},
        submit::{self, ContentBlock, SubmitInput, SubmittedInput},
    },
    executions,
    fault_injection::{Faults, Point, SjFact},
    machines,
    testkit::{self, TestHub, spawn_test_hub, spawn_test_hub_with_faults},
};
use canterlot_journal::{Journal, JournalOptions};
use canterlot_proto::worker::v1::{InterruptState, RecordBody, command, record_body::Body};
use canterlot_worker::{
    adapter::opencode::replay::Script,
    config::{
        ExecutionConfig, OpenCodeConfig, SupervisorPeriods, SupervisorTimers, WorkerConfig,
        WorkerTimers,
    },
    fault_injection::{SessionProbe, StoreProbe},
    session::{SessionState, Worker, WorkerError},
    store::WorkerStore,
};
use prost::Message;
use rustix::process::Signal;
use serde_json::{Value, json};
use sqlx::PgPool;
use tempfile::TempDir;
use tokio::{
    sync::watch,
    task::JoinHandle,
    time::{sleep, timeout},
};
use tonic::Code;
use uuid::Uuid;

use crate::opencode;
use crate::support::{TempSecrets, hold_redispatch, release_redispatch};
#[path = "support/process_guard.rs"]
mod process_guard;
use opencode::fake_exec;
use process_guard::ProcessGuard;

const WAIT: Duration = Duration::from_secs(60);
type Identity = (u32, u64);
type ProcessHistory = Arc<Mutex<BTreeSet<(Identity, bool)>>>;

#[path = "container_shutdown.rs"]
mod container_shutdown;

fn hub_timers() -> HubTimers {
    HubTimers {
        dispatch_sweep: Duration::from_millis(20),
        ..Default::default()
    }
}

/// Для тестов, где подтверждения не теряются: срок диапазона в десятки секунд, чтобы он
/// не срабатывал. Хаб отменяет приём пачки, когда поток закрыт, а воркер закрывает его
/// после двух сроков. Под нагрузкой приём пачки в десятки записей идёт дольше этого окна,
/// откат не оставляет прогресса, и следующая пачка только больше: поток дельт стоит до
/// `WAIT`. Разрывы потока такие тесты вносят сами.
fn patient_timers() -> WorkerTimers {
    WorkerTimers {
        range_ack: Duration::from_secs(30),
        ..worker_timers()
    }
}

fn worker_timers() -> WorkerTimers {
    WorkerTimers {
        handshake: Duration::from_secs(5),
        heartbeat: Duration::from_millis(100),
        heartbeat_ack: Duration::from_secs(5),
        range_ack: Duration::from_secs(3),
        backoff_min: Duration::from_millis(250),
        backoff_max: Duration::from_millis(500),
        ..Default::default()
    }
}

async fn until(what: &str, mut condition: impl AsyncFnMut() -> bool) {
    timeout(WAIT, async {
        while !condition().await {
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("timed out: {what}"));
}

fn script(steps: &str) -> String {
    format!(r#"{{"synthetic":[{steps}]}}"#)
}

fn answer(count: usize, delay_ms: u64) -> (String, String) {
    let mut steps = Vec::new();
    let mut expected = String::new();
    for index in 0..count {
        let delta = format!("{index:04}λ|");
        expected.push_str(&delta);
        steps.push(json!({"delta":delta}));
        if delay_ms > 0 {
            steps.push(json!({"delay_ms":delay_ms}));
        }
    }
    (json!({"synthetic":steps}).to_string(), expected)
}

/// Ответ крупными дельтами: каждая дельта больше порога слияния и становится отдельной
/// записью — так проверки набирают локальную очередь журнала.
fn bulk_answer(count: usize, hang: bool) -> (String, String) {
    let mut steps = Vec::new();
    let mut expected = String::new();
    let filler = "x".repeat(2048);
    for index in 0..count {
        let delta = format!("{index:04}λ|{filler}");
        expected.push_str(&delta);
        steps.push(json!({"delta":delta}));
    }
    if hang {
        steps.push(json!({"hang":true}));
    }
    (serde_json::to_string(&steps).unwrap(), expected)
}

/// Ответ с затворами: после `gates[i].0` дельт CLI ждёт файл `gates[i].1`. Тест открывает
/// затвор прямо перед сбоем, так что поток идёт во время сбоя, но не обгоняет тест,
/// как обгонял ответ на сроках под нагрузкой (и не тянется секунды без нагрузки).
fn gated_answer(count: usize, gates: &[(usize, &Path)]) -> (String, String) {
    let mut steps = Vec::new();
    let mut expected = String::new();
    for index in 0..count {
        let delta = format!("{index:04}λ|");
        expected.push_str(&delta);
        steps.push(json!({"delta":delta}));
        steps.push(json!({"delay_ms":10}));
        if let Some((_, gate)) = gates.iter().find(|(after, _)| *after == index + 1) {
            steps.push(json!({"wait_file":gate}));
        }
    }
    (json!({"synthetic":steps}).to_string(), expected)
}

fn open_gate(gate: &Path) {
    fs::write(gate, []).unwrap();
}

fn process_role_at(proc: &Path, expected_ticks: u64) -> Option<bool> {
    const PF_FORKNOEXEC: u64 = 0x40;
    let live_execution = || {
        let stat = fs::read_to_string(proc.join("stat")).ok()?;
        let fields: Vec<_> = stat[stat.rfind(')')? + 1..].split_whitespace().collect();
        Some(
            !matches!(fields.first(), Some(&"Z") | Some(&"X"))
                && fields.get(19)?.parse::<u64>().ok()? == expected_ticks
                && fields.get(6)?.parse::<u64>().ok()? & PF_FORKNOEXEC == 0,
        )
    };
    // До exec ребёнок показывает exe и argv родителя. Проверяем флаг до cmdline,
    // чтобы exec между чтениями не выдал унаследованный argv за новую роль.
    if !live_execution()? {
        return None;
    }
    let args = fs::read(proc.join("cmdline")).ok()?;
    let supervisor = args.split(|b| *b == 0).any(|arg| arg == b"supervise");
    if !supervisor && !args.split(|b| *b == 0).any(|arg| arg == b"synthetic-cli") {
        return None;
    }
    live_execution()?.then_some(supervisor)
}

fn process_observation(identity: Identity) -> Option<(Identity, bool)> {
    process_role_at(&PathBuf::from(format!("/proc/{}", identity.0)), identity.1)
        .map(|supervisor| (identity, supervisor))
}

#[test]
fn process_observation_waits_for_exec_without_hiding_second_supervisor() {
    let proc = tempfile::tempdir().unwrap();
    let child = (27, 208356280);
    let supervisor = ((20, 208356235), true);
    let mut history = BTreeSet::from([supervisor]);
    // Снимок CLI перед execve из воспроизведения под strace: argv ещё от родителя.
    let forked_stat =
        "27 (canterlot-worke) R 20 27 20 0 -1 4194368 1 0 0 0 0 0 0 0 20 0 1 0 208356280\n";
    fs::write(proc.path().join("stat"), forked_stat).unwrap();
    fs::write(proc.path().join("cmdline"), b"worker\0supervise\0").unwrap();
    history.extend(process_role_at(proc.path(), child.1).map(|role| (child, role)));
    assert_eq!(history, BTreeSet::from([supervisor]));

    fs::write(
        proc.path().join("stat"),
        forked_stat.replace("4194368", "4194304"),
    )
    .unwrap();
    fs::write(proc.path().join("cmdline"), b"worker\0synthetic-cli\0").unwrap();
    history.extend(process_role_at(proc.path(), child.1).map(|role| (child, role)));
    assert_eq!(history, BTreeSet::from([supervisor, (child, false)]));

    // Если ребёнок действительно исполнил supervise, второй владелец учитывается.
    fs::write(proc.path().join("cmdline"), b"worker\0supervise\0").unwrap();
    history.extend(process_role_at(proc.path(), child.1).map(|role| (child, role)));
    assert_eq!(
        history.iter().filter(|(_, supervisor)| *supervisor).count(),
        2
    );
}

#[test]
fn process_observation_rejects_stale_or_exited_process() {
    let proc = tempfile::tempdir().unwrap();
    let stat = "27 (canterlot-worke) R 20 27 20 0 -1 4194304 1 0 0 0 0 0 0 0 20 0 1 0 208356280\n";
    fs::write(proc.path().join("stat"), stat).unwrap();
    fs::write(proc.path().join("cmdline"), b"worker\0supervise\0").unwrap();
    assert_eq!(process_role_at(proc.path(), 208356280), Some(true));
    assert_eq!(process_role_at(proc.path(), 208356279), None);
    for state in ["Z", "X"] {
        fs::write(
            proc.path().join("stat"),
            stat.replace(") R ", &format!(") {state} ")),
        )
        .unwrap();
        assert_eq!(process_role_at(proc.path(), 208356280), None);
    }
    fs::write(proc.path().join("stat"), stat).unwrap();
    fs::write(proc.path().join("cmdline"), b"").unwrap();
    assert_eq!(process_role_at(proc.path(), 208356280), None);
}

fn same_process((pid, ticks): Identity) -> bool {
    let Ok(stat) = fs::read_to_string(format!("/proc/{pid}/stat")) else {
        return false;
    };
    let Some(end) = stat.rfind(')') else {
        return false;
    };
    let fields: Vec<_> = stat[end + 1..].split_whitespace().collect();
    !matches!(fields.first(), Some(&"Z") | Some(&"X"))
        && fields.get(19).and_then(|s| s.parse::<u64>().ok()) == Some(ticks)
}

struct RunningWorker {
    stop: watch::Sender<bool>,
    state: watch::Receiver<SessionState>,
    join: JoinHandle<Result<(), WorkerError>>,
}

impl Drop for RunningWorker {
    fn drop(&mut self) {
        let _ = self.stop.send(true);
        self.join.abort();
    }
}

impl RunningWorker {
    async fn stop(mut self) {
        self.stop.send(true).unwrap();
        timeout(WAIT, &mut self.join)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
    }
}

struct Fixture {
    worker: Option<RunningWorker>,
    watcher: JoinHandle<()>,
    guard: Arc<ProcessGuard>,
    root: TempDir,
    hub: Option<TestHub>,
    pool: PgPool,
    config: WorkerConfig,
    owner: Uuid,
    conversation: Uuid,
    execution: Uuid,
    start_command: Uuid,
    store_probe: StoreProbe,
    session_probe: SessionProbe,
    history: ProcessHistory,
    _secrets: TempSecrets,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        self.watcher.abort();
        self.worker.take();
        if let Some(hub) = self.hub.take() {
            let _ = hub.shutdown.send(());
        }
        self.guard.cleanup();
    }
}

impl Fixture {
    async fn new(pool: &PgPool, profile: &str, env: &[(&str, &str)]) -> Self {
        Self::new_with(pool, profile, env, false, true).await
    }

    async fn new_with(
        pool: &PgPool,
        profile: &str,
        env: &[(&str, &str)],
        long_dir: bool,
        auto_start: bool,
    ) -> Self {
        Self::new_full(pool, profile, env, long_dir, auto_start, None).await
    }

    async fn new_full(
        pool: &PgPool,
        profile: &str,
        env: &[(&str, &str)],
        long_dir: bool,
        auto_start: bool,
        opencode: Option<OpenCodeConfig>,
    ) -> Self {
        Self::new_full_with_timers(
            pool,
            profile,
            env,
            long_dir,
            auto_start,
            opencode,
            worker_timers(),
        )
        .await
    }

    async fn new_full_with_timers(
        pool: &PgPool,
        profile: &str,
        env: &[(&str, &str)],
        long_dir: bool,
        auto_start: bool,
        opencode: Option<OpenCodeConfig>,
        timers: WorkerTimers,
    ) -> Self {
        let hub = spawn_test_hub(pool.clone(), hub_timers()).await;
        let root = tempfile::tempdir().unwrap();
        let guard = Arc::new(ProcessGuard::new(root.path()));
        let history: ProcessHistory = Arc::default();
        let process_guard = guard.clone();
        let observed = history.clone();
        let watcher = tokio::spawn(async move {
            loop {
                for (member, supervisor) in process_guard
                    .members()
                    .into_iter()
                    .filter_map(process_observation)
                {
                    observed.lock().unwrap().insert((member, supervisor));
                }
                sleep(Duration::from_millis(10)).await;
            }
        });
        let machine = machines::add(pool, hub.installation.owner_id, "exec-e2e")
            .await
            .unwrap();
        let token_file = root.path().join("token");
        fs::write(&token_file, machine.token).unwrap();
        fs::set_permissions(&token_file, fs::Permissions::from_mode(0o600)).unwrap();
        let ca_cert = root.path().join("ca.pem");
        fs::write(&ca_cert, &hub.pki.ca_pem).unwrap();
        let workdir = root.path().join("work");
        fs::create_dir(&workdir).unwrap();
        let secrets_guard = TempSecrets::new();
        let wrapper = root.path().join("supervisor");
        let mut script = format!(
            "#!/bin/sh\nexport CANTERLOT_SYNTHETIC_STDIN_LOG='{}'\n",
            root.path().join("receipts").display()
        );
        for (key, value) in env {
            script.push_str(&format!("export {key}='{value}'\n"));
        }
        // Сопровождение старого релиза под новым воркером: README, «Проверки».
        let supervisor = std::env::var("CANTERLOT_E2E_SUPERVISOR_BIN")
            .unwrap_or_else(|_| env!("CARGO_BIN_EXE_canterlot-worker").to_owned());
        script.push_str(&format!("exec '{supervisor}' \"$@\"\n"));
        fake_exec::write_executable(&wrapper, script, 0o700);
        let config = WorkerConfig {
            secrets: secrets_guard.config(),
            memory: Default::default(),
            jobs: Default::default(),
            machine: Default::default(),
            attachments: Default::default(),
            claude_code: None,
            codex: None,
            hub_url: format!("https://localhost:{}", hub.addr.port()),
            ca_cert,
            token_file,
            machine_id: machine.machine_id,
            installation_id: hub.installation.installation_id,
            restore_generation: hub.installation.restore_generation,
            data_dir: if long_dir {
                root.path().join("d".repeat(80)).join("store")
            } else {
                root.path().join("store")
            },
            timers,
            execution: ExecutionConfig {
                allowed_workdir_roots: vec![workdir.clone()],
                supervisor_exe: Some(wrapper),
                // Срок запуска сопровождения: проверяет его только тест с затвором перед
                // присоединением. Остальным 2 с не хватало под нагрузкой гейта: старт падал с
                // `supervisor_start_failed`, и тест до потолка ждал «running» (флейк 1.54.2).
                spawn_timeout: if env.contains(&("CANTERLOT_FAULT_HOLD_AT", "before_attach")) {
                    Duration::from_secs(2)
                } else {
                    Duration::from_secs(30)
                },
                build_jobs: Some(6),
                agent_nice: 0,
                supervisor: SupervisorTimers {
                    stop_grace: Duration::from_millis(500),
                    stop_retry: Duration::from_millis(300),
                    // Сокет, стёртый вместе с runtime-каталогом, сопровождение восстанавливает
                    // на проверке; боевая раз в 5 с, и тесты стирания ждали её дважды.
                    periods: SupervisorPeriods {
                        socket_check: Duration::from_millis(200),
                        ..Default::default()
                    },
                    ..Default::default()
                },
                delegate_mcp_servers: Vec::new(),
            },
            opencode,
            pi: None,
            legacy_ignored: None,
            hub_dial: None,
            runners: Default::default(),
            shutdown_inhibit: false,
            container: Default::default(),
            go_profiles: Default::default(),
        };
        let owner = hub.installation.owner_id;
        let conversation = testkit::seed_conversation(pool, owner, machine.machine_id).await;
        sqlx::query("update conversations set workdir = $2, harness = $3 where id = $1")
            .bind(conversation)
            .bind(workdir.to_str().unwrap())
            .bind(profile)
            .execute(pool)
            .await
            .unwrap();
        let mut fixture = Self {
            worker: None,
            watcher,
            guard,
            root,
            hub: Some(hub),
            pool: pool.clone(),
            config,
            owner,
            conversation,
            execution: Uuid::nil(),
            start_command: Uuid::nil(),
            store_probe: StoreProbe::default(),
            session_probe: SessionProbe::default(),
            history,
            _secrets: secrets_guard,
        };
        fixture.start_worker().await;
        if !auto_start {
            return fixture;
        }
        let started = executions::start(pool, owner, conversation, Uuid::now_v7())
            .await
            .unwrap();
        fixture.execution = started.execution_id;
        fixture.start_command = started.command_id;
        fixture.wait_state("running").await;
        until("start command completed", async || {
            fixture.command_done(fixture.start_command).await
        })
        .await;
        let native: Option<String> =
            sqlx::query_scalar("select native_conversation_id from executions where id = $1")
                .bind(fixture.execution)
                .fetch_one(pool)
                .await
                .unwrap();
        assert!(native.is_some_and(|id| id.starts_with("synthetic-")));
        fixture.identities();
        fixture
    }

    fn hub(&self) -> &TestHub {
        self.hub.as_ref().unwrap()
    }
    fn faults(&self) -> &Faults {
        &self.hub().faults
    }
    fn exec_dir(&self) -> PathBuf {
        self.config
            .data_dir
            .join("executions")
            .join(self.execution.to_string())
    }

    /// Дочерние сценарии задают свой временный XDG_RUNTIME_DIR; остальные тесты — приватный.
    fn runtime_dir(&self) -> PathBuf {
        std::env::var_os("XDG_RUNTIME_DIR")
            .map(PathBuf::from)
            .filter(|path| path.starts_with(std::env::temp_dir()))
            .unwrap_or_else(|| self.config.data_dir.join("runtime"))
    }

    async fn start_worker(&mut self) {
        let store = WorkerStore::open(&self.config.data_dir)
            .unwrap()
            .with_probe(self.store_probe.clone());
        let runtime_dir = self.runtime_dir();
        let worker = Worker::new(self.config.clone(), store)
            .with_runtime_dir(runtime_dir)
            .with_job_shim_exe(env!("CARGO_BIN_EXE_canterlot-worker"))
            .with_session_probe(self.session_probe.clone());
        let state = worker.state();
        let (stop, shutdown) = watch::channel(false);
        self.worker = Some(RunningWorker {
            stop,
            state,
            join: tokio::spawn(worker.run(shutdown)),
        });
        // Live выставляется при отправке сверки, раньше её применения хабом.
        until("worker live", async || {
            *self.worker.as_ref().unwrap().state.borrow() == SessionState::Live
                && self.hub().registry.is_reconciled(self.config.machine_id)
        })
        .await;
    }

    async fn stop_worker(&mut self) {
        self.worker.take().unwrap().stop().await;
    }

    async fn restart_hub(&mut self) {
        let hub = self.hub.take().unwrap();
        let addr = hub.addr;
        let pki = hub.pki.clone();
        let faults = hub.faults.clone();
        hub.shutdown.send(()).unwrap();
        timeout(WAIT, hub.join).await.unwrap().unwrap().unwrap();
        self.hub = Some(
            spawn_test_hub_with_faults(self.pool.clone(), hub_timers(), Some(addr), pki, faults)
                .await,
        );
        until("worker reconnected", async || {
            *self.worker.as_ref().unwrap().state.borrow() == SessionState::Live
                && self.hub().registry.is_reconciled(self.config.machine_id)
        })
        .await;
    }

    async fn state(&self) -> String {
        sqlx::query_scalar("select state from executions where id = $1")
            .bind(self.execution)
            .fetch_one(&self.pool)
            .await
            .unwrap()
    }

    async fn wait_state(&self, state: &str) {
        until(state, async || self.state().await == state).await;
    }

    fn identities(&self) -> (Identity, Identity) {
        let (supervisors, cli): (Vec<_>, Vec<_>) = self
            .guard
            .members()
            .into_iter()
            .filter_map(process_observation)
            .partition(|(_, supervisor)| *supervisor);
        assert_eq!(supervisors.len(), 1);
        assert_eq!(cli.len(), 1);
        let (supervisor, cli) = (supervisors[0].0, cli[0].0);
        assert!(same_process(supervisor) && same_process(cli));
        self.history
            .lock()
            .unwrap()
            .extend([(supervisor, true), (cli, false)]);
        (supervisor, cli)
    }

    fn assert_same_processes(&self, identities: (Identity, Identity)) {
        assert_eq!(self.identities(), identities);
        let history = self.history.lock().unwrap();
        assert_eq!(
            history.iter().filter(|(_, supervisor)| *supervisor).count(),
            1,
            "process history: {history:?}"
        );
        assert_eq!(
            history.iter().filter(|(_, supervisor)| !supervisor).count(),
            1,
            "process history: {history:?}"
        );
    }

    async fn submit(&self, text: String) -> SubmittedInput {
        let result = submit::submit_input(
            &self.pool,
            SubmitInput {
                owner_id: self.owner,
                conversation_id: self.conversation,
                idempotency_key: Uuid::now_v7().to_string(),
                content: vec![ContentBlock::Text { text }],
                received_at: chrono::Utc::now(),
                correlation_id: Uuid::now_v7(),
                origin: None,
            },
        )
        .await
        .unwrap();
        self.hub().dispatcher.trigger(self.conversation);
        result
    }

    /// Крупный скрипт идёт файлом: ввод ограничен 1 МиБ, а локальную очередь надо набрать больше.
    async fn submit_script_file(&self, steps: &str) -> SubmittedInput {
        let path = self
            .root
            .path()
            .join(format!("script-{}.json", Uuid::now_v7()));
        fs::write(&path, steps).unwrap();
        self.submit(json!({"synthetic":[{"script_file": path.to_str().unwrap()}]}).to_string())
            .await
    }

    async fn input_state(&self, input: Uuid) -> String {
        sqlx::query_scalar("select state from inputs where id = $1")
            .bind(input)
            .fetch_one(&self.pool)
            .await
            .unwrap()
    }

    async fn command_done(&self, command: Uuid) -> bool {
        sqlx::query_scalar("select delivery_state = 'completed' from commands where id = $1")
            .bind(command)
            .fetch_one(&self.pool)
            .await
            .unwrap()
    }

    async fn wait_deltas(&self, count: i64) {
        if count > 1 {
            // Слияние дельт меняет число событий, но не текст: ждём последнюю метку
            // стандартного ответа `answer`/`gated_answer` (`NNNNλ|`).
            let marker = format!("{:04}λ|", count - 1);
            until("streamed deltas", async || {
                self.received_text_contains(&marker).await
            })
            .await;
        } else {
            until("streamed deltas", async || {
                self.event_count("block_delta").await >= 1
            })
            .await;
        }
        assert_eq!(self.state().await, "running");
        let states: Vec<String> =
            sqlx::query_scalar("select state from blocks where execution_id = $1")
                .bind(self.execution)
                .fetch_all(&self.pool)
                .await
                .unwrap();
        assert_eq!(states.len(), 1);
        assert!(matches!(states[0].as_str(), "streaming" | "final"));
    }

    async fn received_text_contains(&self, marker: &str) -> bool {
        let text: Option<String> = sqlx::query_scalar(
            "select string_agg(bc.text, '' order by bc.seq) from block_chunks bc \
             join blocks b on b.block_id = bc.block_id where b.execution_id = $1",
        )
        .bind(self.execution)
        .fetch_one(&self.pool)
        .await
        .unwrap();
        text.is_some_and(|text| text.contains(marker))
    }

    async fn event_count(&self, kind: &str) -> i64 {
        sqlx::query_scalar("select count(*) from events where execution_id = $1 and kind = $2")
            .bind(self.execution)
            .bind(kind)
            .fetch_one(&self.pool)
            .await
            .unwrap()
    }

    async fn slot(&self) -> String {
        sqlx::query_scalar("select run_slot from queue_state where conversation_id = $1")
            .bind(self.conversation)
            .fetch_one(&self.pool)
            .await
            .unwrap()
    }

    async fn paused(&self, reason: &str) -> bool {
        sqlx::query_scalar("select pause_reasons @> jsonb_build_array(jsonb_build_object('reason', $2::text)) from queue_state where conversation_id = $1")
            .bind(self.conversation)
            .bind(reason)
            .fetch_one(&self.pool)
            .await
            .unwrap()
    }

    async fn interrupt(&self) -> (Uuid, Option<Uuid>) {
        let StopOutcome::Requested {
            interrupt_command_id,
            withdraw_command_id,
        } = control::request_stop(
            &self.pool,
            self.owner,
            self.conversation,
            &Uuid::now_v7().to_string(),
            Uuid::now_v7(),
        )
        .await
        .unwrap();
        assert!(
            !self.paused("user_stop").await,
            "an interrupt ends the turn without pausing the queue"
        );
        (interrupt_command_id.unwrap(), withdraw_command_id)
    }

    async fn stop_execution(&self, force: bool) -> Uuid {
        let result = control::request_stop_execution(
            &self.pool,
            self.owner,
            self.conversation,
            force,
            &Uuid::now_v7().to_string(),
            Uuid::now_v7(),
        )
        .await
        .unwrap();
        match result {
            StopExecutionOutcome::Requested { command_id, .. }
            | StopExecutionOutcome::AlreadyRequested { command_id } => command_id,
            StopExecutionOutcome::NothingToStop | StopExecutionOutcome::OwnerLost => {
                panic!("execution unexpectedly absent")
            }
        }
    }

    fn sj_snapshot(&self) -> Option<(TempDir, Journal)> {
        for _ in 0..100 {
            // Открытый inode переживает compaction; временные файлы ACK не входят в снимок.
            let entries = match fs::read_dir(self.exec_dir().join("sj")) {
                Ok(entries) => entries,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => return None,
                Err(error) => panic!("SJ snapshot failed: {}", error.kind()),
            };
            let sources: std::io::Result<Vec<_>> = entries
                .filter_map(|entry| match entry {
                    Ok(entry) => {
                        let name = entry.file_name();
                        let name_str = name.to_string_lossy();
                        if matches!(name_str.as_ref(), "header" | "ack" | "sealed")
                            || (name_str.starts_with("seg-") && name_str.ends_with(".log"))
                        {
                            Some(fs::File::open(entry.path()).map(|file| (name, file)))
                        } else {
                            None
                        }
                    }
                    Err(error) => Some(Err(error)),
                })
                .collect();
            let sources = match sources {
                Ok(sources) => sources,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                Err(error) => panic!("SJ snapshot open failed: {}", error.kind()),
            };
            let copy = tempfile::tempdir().unwrap();
            for (name, mut source) in sources {
                let mut target = fs::File::create(copy.path().join(name)).unwrap();
                std::io::copy(&mut source, &mut target).unwrap();
            }
            if let Ok((journal, report)) = Journal::open(copy.path(), JournalOptions::default())
                && report.corrupted_tail.is_none()
                && journal.is_sealed().is_none()
            {
                return Some((copy, journal));
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        panic!("could not obtain a complete SJ snapshot");
    }

    fn sj(&self) -> (Uuid, u64, Vec<Body>) {
        self.sj_of(None)
    }

    /// `known` — журнал исполнения по данным хаба: без снимка на диске первый пересланный
    /// журнал после `resume` принадлежит прежнему исполнению.
    fn sj_of(&self, known: Option<Uuid>) -> (Uuid, u64, Vec<Body>) {
        let disk = self.sj_snapshot();
        let batches = self
            .hub
            .as_ref()
            .map(|hub| hub.faults.batches())
            .unwrap_or_default();
        let journal_id = disk
            .as_ref()
            .map(|(_, j)| j.id().0)
            .or(known)
            .unwrap_or_else(|| {
                batches
                    .iter()
                    .find(|b| b.records.iter().any(|r| r.sj_fact.is_some()))
                    .map(|b| Uuid::parse_str(&b.journal_id).unwrap())
                    .expect("missing SJ trace")
            });
        let mut last_seq = disk.as_ref().map_or(0, |(_, j)| j.last_seq());
        let mut bodies = BTreeMap::new();
        if let Some((_, journal)) = &disk {
            let mut next = journal.first_seq();
            while next <= journal.last_seq() {
                for record in journal.read_from(next, 524288).unwrap() {
                    next = record.seq + 1;
                    bodies.insert(
                        record.seq,
                        RecordBody::decode(record.payload.as_slice())
                            .unwrap()
                            .body
                            .unwrap(),
                    );
                }
            }
        }
        // После ACK сегмент удалён; метаданные принятых записей объединяются по seq.
        for batch in batches
            .iter()
            .filter(|b| b.journal_id == journal_id.to_string())
        {
            for record in &batch.records {
                last_seq = last_seq.max(record.seq);
                let body = match &record.sj_fact {
                    Some(SjFact::TransmissionStarted(id, attempt)) => Body::TransmissionStarted(
                        canterlot_proto::worker::v1::InputTransmissionStarted {
                            command_id: id.clone(),
                            dispatch_attempt: *attempt,
                            ..Default::default()
                        },
                    ),
                    Some(SjFact::InputWithdrawn(id, attempt)) => {
                        Body::InputWithdrawn(canterlot_proto::worker::v1::InputWithdrawn {
                            command_id: id.clone(),
                            dispatch_attempt: *attempt,
                        })
                    }
                    Some(SjFact::InterruptStatus(id, state)) => {
                        Body::InterruptStatus(canterlot_proto::worker::v1::InterruptStatus {
                            command_id: id.clone(),
                            state: *state,
                            ..Default::default()
                        })
                    }
                    Some(SjFact::JournalClosed) => Body::JournalClosed(Default::default()),
                    Some(SjFact::BlockDelta) => Body::BlockDelta(Default::default()),
                    None => continue,
                };
                bodies.entry(record.seq).or_insert(body);
            }
        }
        (journal_id, last_seq, bodies.into_values().collect())
    }

    async fn assert_cursor(&self, closed: bool) {
        // Каталог исполнения удаляется сразу после подтверждённого закрытия журнала: к этому
        // моменту снимка на диске может уже не быть.
        let known: Option<Uuid> = sqlx::query_scalar(
            "select journal_id from journal_cursors where execution_id = $1 and kind = 'sj'",
        )
        .bind(self.execution)
        .fetch_optional(&self.pool)
        .await
        .unwrap();
        let journal = self.sj_of(known).0;
        until("SJ cursor caught up", async || {
            let length = self.sj_of(known).1;
            sqlx::query_scalar::<_, i64>(
                "select committed_seq from journal_cursors where journal_id = $1",
            )
            .bind(journal)
            .fetch_optional(&self.pool)
            .await
            .unwrap()
                == Some(length as i64)
        })
        .await;
        let row: (Uuid, Uuid, String, bool) = sqlx::query_as("select machine_id, execution_id, kind, closed from journal_cursors where journal_id = $1")
            .bind(journal).fetch_one(&self.pool).await.unwrap();
        assert_eq!(
            row,
            (self.config.machine_id, self.execution, "sj".into(), closed)
        );
        for ack in self.faults().acks() {
            assert!(ack.range.up_to_seq <= ack.committed_seq);
        }
    }

    fn cli_receipts(&self, command: Uuid) -> Vec<u32> {
        fs::read_to_string(self.root.path().join("receipts"))
            .unwrap_or_default()
            .lines()
            .filter_map(|line| serde_json::from_str::<Value>(line).ok())
            .inspect(|row| {
                let fields = row.as_object().unwrap();
                assert_eq!(fields.len(), 3);
                assert!(
                    fields
                        .keys()
                        .all(|key| matches!(key.as_str(), "type" | "command_id" | "attempt"))
                );
            })
            .filter(|row| row["command_id"].as_str() == Some(command.to_string().as_str()))
            .map(|row| row["attempt"].as_u64().unwrap() as u32)
            .collect()
    }

    async fn assert_answer(&self, input: &SubmittedInput, expected: &str, deltas: usize) {
        until("answer finalized and slot free", async || {
            self.event_count("block_final").await == 1 && self.slot().await == "free"
        })
        .await;
        assert_eq!(self.input_state(input.input_id).await, "accepted");
        let command: (String, String, bool, bool) = sqlx::query_as("select delivery_state, last_status, stored_at is not null, completed_at is not null from commands where id = $1")
            .bind(input.command_id).fetch_one(&self.pool).await.unwrap();
        assert_eq!(command, ("completed".into(), "accepted".into(), true, true));
        let rows: Vec<(Uuid, String, String, i64, String, Uuid)> = sqlx::query_as("select block_id, state, content, rev, checksum, input_command_id from blocks where execution_id = $1")
            .bind(self.execution).fetch_all(&self.pool).await.unwrap();
        assert_eq!(rows.len(), 1);
        let (block, state, content, rev, checksum, input_command) = &rows[0];
        assert_eq!(state, "final");
        assert!(content == expected, "block content mismatch");
        assert_eq!(checksum, &blocks::checksum(expected));
        assert_eq!(*input_command, input.command_id);
        let events: Vec<(String, Value)> = sqlx::query_as("select kind, payload from events where execution_id = $1 and kind in ('block_started','block_delta','block_final') order by scope_seq")
            .bind(self.execution).fetch_all(&self.pool).await.unwrap();
        assert_eq!(events.first().unwrap().0, "block_started");
        assert_eq!(events.last().unwrap().0, "block_final");
        // Супервизор склеивает дельты, поэтому событий не больше, чем исходных дельт,
        // но текст и ревизии обязаны совпасть.
        assert!(
            events.len() >= 2 && events.len() <= deltas + 2,
            "{} events for {deltas} deltas",
            events.len()
        );
        let mut previous = None;
        let mut accumulated = String::new();
        for (kind, payload) in events {
            assert_eq!(
                payload["block_id"].as_str(),
                Some(block.to_string().as_str())
            );
            let current = payload["rev"].as_i64().unwrap();
            if let Some(last) = previous {
                assert!(current > last, "block revisions must grow");
            }
            if kind == "block_delta" {
                assert_eq!(payload["base_rev"].as_i64(), previous);
                accumulated.push_str(payload["append"].as_str().unwrap());
            }
            previous = Some(current);
        }
        assert!(accumulated == expected, "delta event content mismatch");
        assert_eq!(previous, Some(*rev));
        assert_eq!(self.event_count("run_finished").await, 1);
        assert_eq!(
            self.cli_receipts(input.command_id),
            [self.attempt(input.command_id).await as u32]
        );
        self.assert_cursor(false).await;
        self.assert_contiguous().await;
    }

    async fn attempt(&self, command: Uuid) -> i32 {
        sqlx::query_scalar("select dispatch_attempt from commands where id = $1")
            .bind(command)
            .fetch_one(&self.pool)
            .await
            .unwrap()
    }

    async fn assert_contiguous(&self) {
        let bad: i64 = sqlx::query_scalar("select count(*) from (select e.scope from events e join scope_counters s on s.scope = e.scope group by e.scope, s.last_seq having min(e.scope_seq) <> 1 or max(e.scope_seq) <> count(*) or max(e.scope_seq) <> s.last_seq) gaps")
            .fetch_one(&self.pool).await.unwrap();
        assert_eq!(bad, 0, "events must be contiguous in every scope");
        let diagnostics: i64 = sqlx::query_scalar("select count(*) from events where kind in ('block_revision_gap','block_checksum_mismatch','block_conflicting_final','journal_record_mismatch','state_divergence')")
            .fetch_one(&self.pool).await.unwrap();
        assert_eq!(diagnostics, 0);
    }

    async fn assert_never_left_running(&self) {
        assert_eq!(self.state().await, "running");
        let states: Vec<String> = sqlx::query_scalar("select payload->>'state' from events where execution_id = $1 and kind = 'execution_state_changed' order by scope_seq")
            .bind(self.execution).fetch_all(&self.pool).await.unwrap();
        assert_eq!(states, ["created", "starting", "running"]);
    }

    async fn finish(mut self) {
        if self.state().await == "running" {
            self.stop_execution(true).await;
        }
        if !matches!(self.state().await.as_str(), "owner_lost" | "failed") {
            self.wait_state("stopped").await;
            until("journal closed", async || sqlx::query_scalar::<_, bool>("select coalesce(bool_or(closed), false) from journal_cursors where execution_id = $1")
                .bind(self.execution).fetch_one(&self.pool).await.unwrap()).await;
            self.assert_cursor(true).await;
            until("acked execution directory removed", async || {
                !self.exec_dir().exists()
            })
            .await;
        }
        self.stop_worker().await;
        let hub = self.hub.take().unwrap();
        hub.shutdown.send(()).unwrap();
        timeout(WAIT, hub.join).await.unwrap().unwrap().unwrap();
        self.guard.cleanup();
    }
}

fn transmissions(bodies: &[Body], command: Uuid) -> Vec<u32> {
    bodies
        .iter()
        .filter_map(|body| match body {
            Body::TransmissionStarted(fact) if fact.command_id == command.to_string() => {
                Some(fact.dispatch_attempt)
            }
            _ => None,
        })
        .collect()
}

#[tokio::test]
async fn conversation_turn_end_to_end() {
    let pool = canterlot_hub::testkit::db().await;
    let fixture = Fixture::new(&pool, "synthetic", &[]).await;
    let identities = fixture.identities();
    let before = fixture.faults().pause_next(Point::BeforeSjCommit);
    let (script, expected) = answer(8, 80);
    let input = fixture.submit(script).await;
    let resume = timeout(WAIT, before).await.unwrap().unwrap();
    until("input on machine", async || {
        fixture.input_state(input.input_id).await == "on_machine"
    })
    .await;
    assert_eq!(fixture.slot().await, "dispatching");
    resume.send(()).unwrap();
    fixture.wait_deltas(1).await;
    fixture.assert_answer(&input, &expected, 8).await;
    let states: Vec<String> = sqlx::query_scalar("select payload->>'state' from events where conversation_id = $1 and kind in ('input_queued', 'input_state_changed') and payload->>'input_id' = $2 order by scope_seq")
        .bind(fixture.conversation).bind(input.input_id.to_string()).fetch_all(&pool).await.unwrap();
    assert_eq!(
        states,
        [
            "queued",
            "dispatched",
            "on_machine",
            "transmitting",
            "accepted"
        ]
    );
    assert_eq!(transmissions(&fixture.sj().2, input.command_id), [1]);
    fixture.assert_never_left_running().await;
    fixture.assert_same_processes(identities);
    fixture.finish().await;
}

#[tokio::test]
async fn status_json_reports_attached_executions() {
    let pool = canterlot_hub::testkit::db().await;
    let fixture = Fixture::new(&pool, "synthetic", &[]).await;
    // `status` берёт из конфига только каталог данных: остальное ему не нужно.
    let config = fixture.root.path().join("worker.toml");
    let data_dir = fixture.config.data_dir.display().to_string();
    fs::write(
        &config,
        toml::to_string(&toml::toml! { data_dir = data_dir }).unwrap(),
    )
    .unwrap();
    let out = tokio::process::Command::new(env!("CARGO_BIN_EXE_canterlot-worker"))
        .args(["status", "--json", "--config"])
        .arg(&config)
        .env("XDG_RUNTIME_DIR", fixture.runtime_dir())
        .output()
        .await
        .unwrap();
    assert!(
        out.status.success(),
        "status failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let status: Value = serde_json::from_slice(&out.stdout).unwrap();
    let version = env!("CARGO_PKG_VERSION");
    assert_eq!(status["version"], version, "{status}");
    assert_eq!(status["connected"], true, "{status}");
    assert_eq!(status["hub_version"], version, "{status}");
    assert!(status["connected_since"].is_string(), "{status}");
    let executions = status["executions"].as_array().unwrap();
    assert_eq!(executions.len(), 1, "{status}");
    assert_eq!(executions[0]["id"], fixture.execution.to_string());
    assert_eq!(executions[0]["attached"], true);
    let exe = PathBuf::from(executions[0]["supervisor_exe"].as_str().unwrap());
    assert!(exe.is_file(), "{}", exe.display());
    fixture.finish().await;
}

#[tokio::test]
async fn stream_break_mid_answer_yields_exact_block_text() {
    let pool = canterlot_hub::testkit::db().await;
    let mut fixture = Fixture::new(&pool, "synthetic", &[]).await;
    let identities = fixture.identities();
    let gates: Vec<_> = (0..3)
        .map(|n| fixture.root.path().join(format!("gate-{n}")))
        .collect();
    let (script, expected) = gated_answer(50, &[(3, &gates[0]), (8, &gates[1]), (15, &gates[2])]);
    let input = fixture.submit(script).await;
    fixture.wait_deltas(3).await;
    fixture.faults().drop_next_sj_acks(6);
    open_gate(&gates[0]);
    fixture.faults().fail_data(Code::Cancelled);
    fixture.wait_deltas(8).await;
    let hellos = fixture.faults().hellos().len();
    open_gate(&gates[1]);
    fixture.faults().fail_control(Code::Unavailable);
    until("control reconnected", async || {
        fixture.faults().hellos().len() > hellos
    })
    .await;
    fixture.wait_deltas(15).await;
    open_gate(&gates[2]);
    fixture.restart_hub().await;
    fixture.assert_answer(&input, &expected, 50).await;
    assert!(fixture.faults().acks().iter().any(|ack| ack.dropped));
    fixture.assert_same_processes(identities);
    fixture.assert_never_left_running().await;
    fixture.finish().await;
}

#[tokio::test]
async fn control_service_restart_keeps_execution_and_answer() {
    let pool = canterlot_hub::testkit::db().await;
    let mut fixture = Fixture::new(&pool, "synthetic", &[]).await;
    let identities = fixture.identities();
    let gate = fixture.root.path().join("gate");
    let (script, expected) = gated_answer(50, &[(4, &gate)]);
    let input = fixture.submit(script).await;
    fixture.wait_deltas(4).await;
    fixture.stop_worker().await;
    assert!(same_process(identities.0) && same_process(identities.1));
    // Остаток ответа пишется, пока управляющей службы нет.
    open_gate(&gate);
    until(
        "answer written while the control service is down",
        async || {
            fixture
                .sj()
                .2
                .iter()
                .any(|b| matches!(b, Body::BlockFinal(_)))
        },
    )
    .await;
    fixture.start_worker().await;
    fixture.assert_answer(&input, &expected, 50).await;
    fixture.assert_same_processes(identities);
    fixture.assert_never_left_running().await;
    fixture.finish().await;
}

#[tokio::test]
async fn interrupt_ends_the_turn_and_the_next_input_is_transmitted_once() {
    let pool = canterlot_hub::testkit::db().await;
    sqlx::raw_sql(
        "create function check_interrupt_owner_stop() returns trigger language plpgsql as $$
        begin
          if new.kind = 'interrupt' and not exists (
            select 1 from executions e where e.id = new.execution_id
              and e.owner_stop_input_seq >= coalesce((
                select max(i.input_seq) from inputs i join commands c on c.id = i.command_id
                  where c.execution_id = e.id), 0)
          ) then raise exception 'interrupt precedes owner stop'; end if;
          return new;
        end $$;
        create trigger check_interrupt_owner_stop before insert on commands
          for each row execute function check_interrupt_owner_stop();",
    )
    .execute(&pool)
    .await
    .unwrap();
    for profile in ["synthetic", "synthetic-exit-on-interrupt"] {
        let fixture = Fixture::new(&pool, profile, &[]).await;
        let identities = fixture.identities();
        // Ход держится до прерывания: скрипт со сроком обгонял прерывание под нагрузкой.
        let first = fixture
            .submit(script(
                r#"{"delta":"0000λ|"},{"delta":"0001λ|"},{"delta":"0002λ|"},{"hang":true}"#,
            ))
            .await;
        let (second_script, second_expected) = answer(2, 0);
        let second = fixture.submit(second_script).await;
        fixture.wait_deltas(3).await;
        let before = fixture.faults().pause_next(Point::BeforeCommandSend);
        let (interrupt, _) = fixture.interrupt().await;
        let resume = timeout(WAIT, before).await.unwrap().unwrap();
        assert!(!fixture.paused("user_stop").await);
        assert!(
            !fixture
                .store_probe
                .snapshots()
                .iter()
                .any(|s| s.cj.iter().any(|r| r
                    .stored_command
                    .as_ref()
                    .is_some_and(|(id, _)| *id == interrupt.to_string())))
        );
        let sent = fixture.faults().commands().len();
        resume.send(()).unwrap();
        until("interrupt completed", async || {
            fixture.command_done(interrupt).await
        })
        .await;
        if profile == "synthetic" {
            // Прерванный ход кончился, и очередь сама отдала следующий ввод.
            until("next input accepted", async || {
                fixture.input_state(second.input_id).await == "accepted"
            })
            .await;
            until("next turn finished", async || {
                fixture.slot().await == "free"
            })
            .await;
            assert_eq!(fixture.input_state(first.input_id).await, "accepted");
            let first_block: (String, String) = sqlx::query_as(
                "select state, coalesce(content, '') from blocks where execution_id = $1 and input_command_id = $2",
            )
            .bind(fixture.execution)
            .bind(first.command_id)
            .fetch_one(&pool)
            .await
            .unwrap();
            assert!(matches!(first_block.0.as_str(), "incomplete" | "final"));
            assert_eq!(first_block.1, "0000λ|0001λ|0002λ|");
            let second_block: (String, String) = sqlx::query_as(
                "select state, coalesce(content, '') from blocks where execution_id = $1 and input_command_id = $2",
            )
            .bind(fixture.execution)
            .bind(second.command_id)
            .fetch_one(&pool)
            .await
            .unwrap();
            assert_eq!(second_block, ("final".into(), second_expected));
            fixture.assert_never_left_running().await;
            fixture.assert_same_processes(identities);
        } else {
            fixture.wait_state("stopped").await;
            let outcome: String =
                sqlx::query_scalar("select outcome from executions where id = $1")
                    .bind(fixture.execution)
                    .fetch_one(&pool)
                    .await
                    .unwrap();
            assert_eq!(outcome, "user_stop");
            assert!(!same_process(identities.1));
            assert_eq!(fixture.input_state(first.input_id).await, "accepted");
            // Ввод, попавший на машину в окне остановки, возвращается в очередь.
            until("queued input returned", async || {
                fixture.input_state(second.input_id).await == "queued"
            })
            .await;
        }
        // После прерывания отправлен только следующий ввод; прерванную команду не переслали.
        let after = &fixture.faults().commands()[sent..];
        assert!(
            after
                .iter()
                .all(|c| c.command_id != first.command_id.to_string())
        );
        let dispatched: Vec<_> = after
            .iter()
            .filter(|c| {
                c.kind
                    == Some(std::mem::discriminant(&command::Kind::DeliverInput(
                        Default::default(),
                    )))
            })
            .map(|c| c.command_id.clone())
            .collect();
        let bodies = fixture.sj().2;
        assert_eq!(transmissions(&bodies, first.command_id), [1]);
        assert_eq!(fixture.cli_receipts(first.command_id), [1]);
        if profile == "synthetic" {
            assert_eq!(dispatched, [second.command_id.to_string()]);
            assert_eq!(transmissions(&bodies, second.command_id), [1]);
            assert_eq!(fixture.cli_receipts(second.command_id), [1]);
            assert_eq!(
                bodies
                    .iter()
                    .filter(|b| matches!(b, Body::TransmissionStarted(_)))
                    .count(),
                2
            );
        } else {
            // Исполнение остановилось: ввод мог попасть на машину в окне остановки,
            // но передаваться агенту он не должен.
            assert!(
                dispatched
                    .iter()
                    .all(|id| id == &second.command_id.to_string())
            );
            assert!(transmissions(&bodies, second.command_id).is_empty());
            assert!(fixture.cli_receipts(second.command_id).is_empty());
            assert_eq!(
                bodies
                    .iter()
                    .filter(|b| matches!(b, Body::TransmissionStarted(_)))
                    .count(),
                1
            );
        }
        fixture.assert_contiguous().await;
        fixture.finish().await;
    }
}

#[tokio::test]
async fn stop_execution_reaches_stopped_only_after_group_empty() {
    let pool = canterlot_hub::testkit::db().await;
    for force in [false, true] {
        let fixture = Fixture::new(
            &pool,
            "synthetic",
            &[("CANTERLOT_FAULT_TERMINATE_SURVIVORS", "until_release")],
        )
        .await;
        let identities = fixture.identities();
        let input = fixture
            .submit(
                json!({"synthetic":[{"delta":"x"},{"detach_child":true},{"hang":true}]})
                    .to_string(),
            )
            .await;
        fixture.wait_deltas(1).await;
        until("escaped child", async || fixture.guard.members().len() == 3).await;
        let child = fixture
            .guard
            .members()
            .into_iter()
            .find(|p| *p != identities.0 && *p != identities.1)
            .unwrap();
        let child_stat = fs::read_to_string(format!("/proc/{}/stat", child.0)).unwrap();
        let cli_stat = fs::read_to_string(format!("/proc/{}/stat", identities.1.0)).unwrap();
        let cli_fields: Vec<_> = cli_stat[cli_stat.rfind(')').unwrap() + 1..]
            .split_whitespace()
            .collect();
        let child_fields: Vec<_> = child_stat[child_stat.rfind(')').unwrap() + 1..]
            .split_whitespace()
            .collect();
        assert_ne!(child_fields[3], cli_fields[3], "child escaped CLI session");
        assert_eq!(
            child_fields[1].parse::<u32>().unwrap(),
            identities.0.0,
            "double-fork child adopted by supervisor"
        );
        let stop = fixture.stop_execution(force).await;
        fixture.wait_state("stopping").await;
        // Раунды выживших идут, пока тест не отпустит группу: четыре выживших по сроку
        // под нагрузкой кончались раньше, чем тест успевал их увидеть (флейк 1.55.0).
        for _ in 0..4 {
            assert!(same_process(child));
            assert_eq!(fixture.state().await, "stopping");
            sleep(Duration::from_millis(80)).await;
        }
        fs::write(fixture.exec_dir().join("survivors_release"), []).unwrap();
        fixture.wait_state("stopped").await;
        assert!(!same_process(child) && !same_process(identities.1));
        let outcome: String = sqlx::query_scalar("select outcome from executions where id = $1")
            .bind(fixture.execution)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(outcome, if force { "force_stopped" } else { "user_stop" });
        assert_eq!(fixture.slot().await, "free");
        until("stop command completed", async || {
            fixture.command_done(stop).await
        })
        .await;
        until("journal closed", async || {
            fixture
                .sj()
                .2
                .iter()
                .any(|b| matches!(b, Body::JournalClosed(_)))
        })
        .await;
        fixture.assert_cursor(true).await;
        assert_eq!(transmissions(&fixture.sj().2, input.command_id), [1]);
        let open: i64 = sqlx::query_scalar(
            "select count(*) from blocks where execution_id = $1 and state = 'streaming'",
        )
        .bind(fixture.execution)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(open, 0);
        fixture.assert_contiguous().await;
        fixture.finish().await;
    }
}

#[tokio::test]
async fn large_answer_backlog_does_not_starve_control_session() {
    let pool = canterlot_hub::testkit::db().await;
    let fixture = Fixture::new(&pool, "synthetic", &[]).await;
    let identities = fixture.identities();
    // Пауза 500 мс на пакет до 256 записей плюс ~4,5 мс на запись держат приём хаба около
    // 150 записей в секунду: 1800 дельт локально опережают курсор хаба больше чем на 1024.
    const DELTAS: usize = 1800;
    fixture
        .faults()
        .set_sj_batch_pause(Duration::from_millis(500));
    // Крупные дельты не сливаются: очередь журнала растёт на запись за дельту. Мелкие
    // супервизор склеил бы в несколько записей, и отставания в 1024 записи не было бы.
    let (script, expected) = bulk_answer(DELTAS, true);
    let input = fixture.submit_script_file(&script).await;
    until("deltas durable locally", async || {
        fixture
            .sj()
            .2
            .iter()
            .filter(|b| matches!(b, Body::BlockDelta(_)))
            .count()
            == DELTAS
    })
    .await;
    let (journal, length, _) = fixture.sj();
    let started = Instant::now();
    let (interrupt, _) = fixture.interrupt().await;
    // Курсор хаба только растёт: прочитанный после отправки прерывания он ограничивает
    // отставание в момент отправки снизу.
    let committed: i64 =
        sqlx::query_scalar("select committed_seq from journal_cursors where journal_id = $1")
            .bind(journal)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert!(
        length > committed as u64 + 1024,
        "the interrupt must be sent behind an SJ backlog of more than 1024 records: local {length}, hub {committed}"
    );
    println!("MEASURE sj_backlog_at_interrupt local={length} hub={committed}");
    until("interrupt stored locally", async || {
        fixture.store_probe.snapshots().iter().any(|s| {
            s.cj.iter().any(|r| {
                r.stored_command
                    .as_ref()
                    .is_some_and(|(id, _)| *id == interrupt.to_string())
            })
        })
    })
    .await;
    assert!(started.elapsed() < Duration::from_secs(5));
    fixture.faults().set_sj_batch_pause(Duration::ZERO);
    timeout(Duration::from_secs(180), async {
        while !fixture.command_done(interrupt).await {
            assert_eq!(fixture.faults().hellos().len(), 1);
            assert!(
                fixture
                    .session_probe
                    .heartbeat_acks()
                    .iter()
                    .all(|elapsed| *elapsed < fixture.config.timers.heartbeat_ack)
            );
            sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("interrupt completion behind SJ backlog");
    let acks = fixture.session_probe.heartbeat_acks();
    assert!(acks.len() >= 3);
    assert!(
        acks.iter()
            .all(|elapsed| *elapsed < fixture.config.timers.heartbeat_ack)
    );
    assert_eq!(fixture.faults().hellos().len(), 1);
    fixture.faults().set_sj_batch_pause(Duration::ZERO);
    fixture.assert_cursor(false).await;
    assert_eq!(fixture.event_count("block_delta").await, DELTAS as i64);
    assert_eq!(fixture.slot().await, "free");
    assert_eq!(fixture.input_state(input.input_id).await, "accepted");
    let block: (String, String) =
        sqlx::query_as("select state, content from blocks where execution_id = $1")
            .bind(fixture.execution)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(block.0, "incomplete");
    assert!(block.1 == expected, "backlog block content mismatch");
    assert_eq!(transmissions(&fixture.sj().2, input.command_id), [1]);
    fixture.assert_never_left_running().await;
    fixture.assert_same_processes(identities);
    fixture.assert_contiguous().await;
    fixture.finish().await;
}

#[tokio::test]
async fn lost_sj_acks_do_not_duplicate_blocks() {
    let pool = canterlot_hub::testkit::db().await;
    // Боевой срок диапазона: с 500 мс под нагрузкой воркер закрывал поток раньше, чем хаб
    // успевал принять накопившуюся пачку (см. `patient_timers`), а подтверждения тут потеряны
    // все, и длинный срок оставил бы поток без повтора.
    let fixture = Fixture::new_full(&pool, "synthetic", &[], false, true, None).await;
    let identities = fixture.identities();
    // Сначала включить потерю, потом взять отметку: хаб решает и пишет каждое
    // подтверждение под одним замком, так что после отметки потеряны все. В обратном
    // порядке подтверждение стартовых записей под нагрузкой проскакивало между ними.
    fixture.faults().drop_next_sj_acks(usize::MAX);
    let ack_start = fixture.faults().acks().len();
    let (script, expected) = answer(60, 30);
    let input = fixture.submit(script).await;
    fixture.wait_deltas(3).await;
    fixture.faults().fail_data(Code::Cancelled);
    fixture.wait_deltas(15).await;
    fixture.faults().fail_control(Code::Unavailable);
    fixture.assert_answer(&input, &expected, 60).await;
    let journal = fixture.sj().0.to_string();
    until("SJ replay observed", async || {
        let mut seen = BTreeSet::new();
        fixture
            .faults()
            .batches()
            .iter()
            .filter(|batch| batch.journal_id == journal)
            .flat_map(|batch| &batch.records)
            .any(|record| !seen.insert(record.seq))
    })
    .await;
    fixture.assert_answer(&input, &expected, 60).await;
    let acks: Vec<_> = fixture
        .faults()
        .acks()
        .into_iter()
        .skip(ack_start)
        .filter(|a| a.range.journal_id == journal)
        .collect();
    // Сколько подтверждений набралось, зависит от того, как воркер склеил записи в пачки:
    // под нагрузкой пачек меньше. Контракт — потеряны все, а повтор уже проверен выше.
    assert!(
        !acks.is_empty() && acks.iter().all(|ack| ack.dropped),
        "{acks:?}"
    );
    fixture.faults().drop_next_sj_acks(0);
    fixture.faults().fail_data(Code::Cancelled);
    fixture.assert_same_processes(identities);
    fixture.assert_never_left_running().await;
    fixture.finish().await;
}

#[tokio::test]
async fn withdrawn_input_is_redispatched_with_new_attempt_and_transmitted_once() {
    let pool = canterlot_hub::testkit::db().await;
    let fixture = Fixture::new(
        &pool,
        "synthetic",
        &[("CANTERLOT_FAULT_HOLD_AT", "before_gate")],
    )
    .await;
    let identities = fixture.identities();
    let (script, expected) = answer(4, 30);
    let input = fixture.submit(script).await;
    until("input on machine", async || {
        fixture.input_state(input.input_id).await == "on_machine"
    })
    .await;
    assert!(transmissions(&fixture.sj().2, input.command_id).is_empty());
    hold_redispatch(&pool).await;
    let (interrupt, withdraw) = fixture.interrupt().await;
    let withdraw = withdraw.expect("withdraw command required");
    until("withdraw completed", async || {
        fixture.command_done(withdraw).await
            && fixture.command_done(interrupt).await
            && fixture.input_state(input.input_id).await == "queued"
    })
    .await;
    let bodies = fixture.sj().2;
    assert!(bodies.iter().any(|b| matches!(b, Body::InputWithdrawn(f) if f.command_id == input.command_id.to_string() && f.dispatch_attempt == 1)));
    assert!(bodies.iter().any(|b| matches!(b, Body::InterruptStatus(f) if f.command_id == interrupt.to_string() && f.state == InterruptState::NotApplicable as i32)));
    assert!(transmissions(&bodies, input.command_id).is_empty());
    assert!(fixture.cli_receipts(input.command_id).is_empty());
    // Прерывание не ставит очередь на паузу: снятый с отправки ввод уходит сам,
    // без «Продолжить очередь», новым подходом.
    assert!(!fixture.paused("user_stop").await);
    release_redispatch(&pool).await;
    fs::write(fixture.exec_dir().join("fault_release"), []).unwrap();
    fixture.assert_answer(&input, &expected, 4).await;
    assert_eq!(fixture.attempt(input.command_id).await, 2);
    assert_eq!(transmissions(&fixture.sj().2, input.command_id), [2]);
    let stored: BTreeSet<_> = fixture
        .faults()
        .batches()
        .iter()
        .flat_map(|b| &b.records)
        .filter_map(|r| r.stored_command.as_ref())
        .filter(|(id, _)| *id == input.command_id.to_string())
        .map(|(_, attempt)| *attempt)
        .collect();
    assert_eq!(stored, BTreeSet::from([1, 2]));
    fixture.assert_same_processes(identities);
    fixture.assert_never_left_running().await;
    fixture.finish().await;
}

#[tokio::test]
async fn transport_errors_never_stop_an_execution() {
    let pool = canterlot_hub::testkit::db().await;
    let mut fixture =
        Fixture::new_full_with_timers(&pool, "synthetic", &[], false, true, None, patient_timers())
            .await;
    let identities = fixture.identities();
    let gates: Vec<_> = (0..5)
        .map(|n| fixture.root.path().join(format!("gate-{n}")))
        .collect();
    let (script, expected) = gated_answer(
        80,
        &[
            (3, &gates[0]),
            (10, &gates[1]),
            (20, &gates[2]),
            (30, &gates[3]),
            (40, &gates[4]),
        ],
    );
    let input = fixture.submit(script).await;
    fixture.wait_deltas(3).await;
    for (index, code) in [Code::Cancelled, Code::DeadlineExceeded, Code::Unavailable]
        .into_iter()
        .enumerate()
    {
        let hellos = fixture.faults().hellos().len();
        open_gate(&gates[index]);
        fixture.faults().fail_control(code);
        until("control reconnected after transport error", async || {
            fixture.faults().hellos().len() > hellos
        })
        .await;
        fixture.wait_deltas((index as i64 + 1) * 10).await;
        fixture.assert_never_left_running().await;
        fixture.assert_same_processes(identities);
    }
    let hellos = fixture.faults().hellos().len();
    open_gate(&gates[3]);
    fixture.faults().goaway();
    until("GOAWAY issued", async || {
        fixture.faults().goaway_count() == 1
    })
    .await;
    fixture.wait_deltas(40).await;
    assert_eq!(fixture.faults().hellos().len(), hellos);
    fixture.assert_never_left_running().await;
    fixture.assert_same_processes(identities);
    open_gate(&gates[4]);
    fixture.restart_hub().await;
    fixture.assert_answer(&input, &expected, 80).await;
    fixture.assert_never_left_running().await;
    fixture.assert_same_processes(identities);
    fixture.finish().await;
}

#[tokio::test]
async fn killed_supervisor_is_never_respawned_and_exits_when_the_group_empties() {
    let pool = canterlot_hub::testkit::db().await;
    let fixture = Fixture::new(&pool, "synthetic", &[]).await;
    let identities = fixture.identities();
    let input = fixture
        .submit(json!({"synthetic":[{"delta":"x"},{"hang":true}]}).to_string())
        .await;
    fixture.wait_deltas(1).await;
    fixture.assert_cursor(false).await;
    assert!(fixture.guard.signal(identities.0, Signal::KILL));
    fixture.wait_state("failed").await;
    assert!(fixture.paused("owner_lost").await);
    assert!(!same_process(identities.0));
    for _ in 0..15 {
        assert!(
            !fixture.guard.members().iter().any(
                |member| process_observation(*member).is_some_and(|(_, supervisor)| supervisor)
            )
        );
        assert!(fixture.guard.members().iter().all(|p| *p == identities.1));
        sleep(Duration::from_millis(100)).await;
    }
    assert_eq!(fixture.history.lock().unwrap().len(), 2);
    assert_eq!(fixture.input_state(input.input_id).await, "accepted");
    assert_eq!(fixture.slot().await, "free");
    fixture.assert_contiguous().await;
    fixture.finish().await;
}

impl Fixture {
    async fn outcome(&self) -> Option<String> {
        sqlx::query_scalar("select outcome from executions where id = $1")
            .bind(self.execution)
            .fetch_one(&self.pool)
            .await
            .unwrap()
    }

    async fn resume(&mut self) {
        let resumed = executions::start_with_key(
            &self.pool,
            self.owner,
            self.conversation,
            &Uuid::now_v7().to_string(),
            (true, true),
            Uuid::now_v7(),
            #[cfg(feature = "fault-injection")]
            &Default::default(),
        )
        .await
        .unwrap();
        self.execution = resumed.execution_id;
        self.wait_state("running").await;
        self.hub().dispatcher.trigger(self.conversation);
    }

    async fn assert_answers(&self) {
        let input = self
            .submit(json!({"synthetic":[{"delta":"after"}]}).to_string())
            .await;
        until("the resumed session accepts input", async || {
            self.input_state(input.input_id).await == "accepted"
        })
        .await;
    }
}

#[tokio::test]
async fn killed_supervisor_with_nothing_left_fails_and_the_session_resumes() {
    let pool = canterlot_hub::testkit::db().await;
    let mut fixture = Fixture::new(&pool, "synthetic", &[]).await;
    let identities = fixture.identities();
    fixture
        .submit(json!({"synthetic":[{"delta":"x"},{"hang":true}]}).to_string())
        .await;
    fixture.wait_deltas(1).await;
    assert!(fixture.guard.signal(identities.1, Signal::KILL));
    assert!(fixture.guard.signal(identities.0, Signal::KILL));
    fixture.wait_state("failed").await;
    assert_eq!(fixture.outcome().await.as_deref(), Some("supervisor_died"));
    assert!(fixture.paused("fatal_error").await);
    // Сопровождение успевает записать `stopping` до смерти, а воркер сообщает `owner_lost` по
    // другому каналу: поздний `stopping` после `owner_lost` хаб штатно отклоняет как поздний факт
    // (внутреннее событие, клиенту оно скрыто). Другой отказ — настоящая ошибка порядка.
    let rejected: Vec<String> = sqlx::query_scalar(
        "select payload::text from events where execution_id = $1 and kind = 'execution_fact_rejected'",
    )
    .bind(fixture.execution)
    .fetch_all(&fixture.pool)
    .await
    .unwrap();
    for payload in rejected {
        let payload: serde_json::Value = serde_json::from_str(&payload).unwrap();
        assert_eq!(
            (payload["from"].as_str(), payload["to"].as_str()),
            (Some("owner_lost"), Some("stopping")),
            "only the late stopping of the dead supervisor may be rejected: {payload}"
        );
    }
    // Финал записей догоняет смену состояния под нагрузкой: ждём условие, а не миг.
    until("nothing keeps streaming after the exit", async || {
        sqlx::query_scalar::<_, i64>(
            "select count(*) from blocks where execution_id = $1 and state = 'streaming'",
        )
        .bind(fixture.execution)
        .fetch_one(&fixture.pool)
        .await
        .unwrap()
            == 0
    })
    .await;
    until("execution directory removed", async || {
        !fixture.exec_dir().exists()
    })
    .await;
    let dead = fixture.exec_dir();
    fixture.resume().await;
    assert_ne!(dead, fixture.exec_dir());
    assert!(!fixture.paused("owner_lost").await);
    assert!(!fixture.paused("fatal_error").await);
    fixture.assert_answers().await;
    fixture.finish().await;
}

#[tokio::test]
async fn orphan_process_waits_for_the_owner_and_stop_leads_to_the_resolve() {
    let pool = canterlot_hub::testkit::db().await;
    let mut fixture = Fixture::new(&pool, "synthetic", &[]).await;
    let identities = fixture.identities();
    fixture
        .submit(
            json!({"synthetic":[{"detach_child":true},{"delta":"x"},{"hang":true}]}).to_string(),
        )
        .await;
    fixture.wait_deltas(1).await;
    let orphan = fixture
        .guard
        .members()
        .into_iter()
        .find(|(pid, _)| {
            fs::read(format!("/proc/{pid}/cmdline"))
                .is_ok_and(|line| line.windows(14).any(|part| part == b"__detach_sleep"))
        })
        .expect("detached descendant");
    assert!(fixture.guard.signal(identities.0, Signal::KILL));
    fixture.wait_state("owner_lost").await;
    sleep(Duration::from_millis(1500)).await;
    assert_eq!(
        fixture.state().await,
        "owner_lost",
        "the group is not empty"
    );
    assert!(same_process(orphan), "nobody kills it uninvited");
    assert_eq!(
        control::request_stop_execution(
            &fixture.pool,
            fixture.owner,
            fixture.conversation,
            true,
            &Uuid::now_v7().to_string(),
            Uuid::now_v7(),
        )
        .await
        .unwrap(),
        StopExecutionOutcome::OwnerLost
    );
    control::request_resolve_owner_lost(
        &fixture.pool,
        fixture.owner,
        fixture.conversation,
        &Uuid::now_v7().to_string(),
    )
    .await
    .unwrap();
    fixture.wait_state("failed").await;
    assert_eq!(fixture.outcome().await.as_deref(), Some("supervisor_died"));
    assert!(!same_process(orphan), "the rest of the group is gone");
    fixture.resume().await;
    fixture.assert_answers().await;
    fixture.finish().await;
}

/// Сопровождение умерло между фиксацией записи на хабе и сохранением подтверждения: запись
/// закоммичена, воркер это знает, а на диске журнала её подтверждения нет.
#[tokio::test]
async fn exit_of_a_lost_session_survives_an_ack_the_supervisor_never_saved() {
    let pool = canterlot_hub::testkit::db().await;
    // Боевой срок повтора диапазона: с коротким воркер успевал переподключить поток данных,
    // пока подтверждения ещё терялись, и повтор упирался в замороженное сопровождение.
    let mut fixture = Fixture::new(&pool, "synthetic", &[]).await;
    let identities = fixture.identities();
    fixture.faults().drop_next_sj_acks(usize::MAX);
    fixture
        .submit(
            json!({"synthetic":[{"detach_child":true},{"delta":"x"},{"hang":true}]}).to_string(),
        )
        .await;
    fixture.wait_deltas(1).await;
    let journal = fixture.sj().0;
    let committed = async || -> u64 {
        sqlx::query_scalar::<_, i64>(
            "select committed_seq from journal_cursors where journal_id = $1",
        )
        .bind(journal)
        .fetch_one(&pool)
        .await
        .unwrap() as u64
    };
    // Подтверждения задержаны, поэтому хвост журнала цел. Замороженное сопровождение их уже
    // не прочитает: повтор диапазона доводит их до воркера, а на диск они не попадают.
    assert!(fixture.guard.signal(identities.0, Signal::STOP));
    until("hub committed the whole journal", async || {
        committed().await == fixture.sj().1
    })
    .await;
    let last = fixture.sj().1;
    let journal_text = journal.to_string();
    fixture.faults().drop_next_sj_acks(0);
    // Воркер узнаёт о фиксации подтверждением или ответом на hello: под нагрузкой поток данных
    // успевал истечь, пока подтверждения терялись, и после переподключения хаб сообщал курсор
    // в ответе, а повторять диапазон было уже нечего. Ждём любого из двух путей.
    until("the worker heard the ack of the last record", async || {
        fixture
            .faults()
            .grants()
            .iter()
            .any(|grant| grant.journal_id == journal_text && grant.up_to_seq >= last)
    })
    .await;
    assert!(fixture.guard.signal(identities.0, Signal::KILL));
    fixture.wait_state("owner_lost").await;
    sleep(Duration::from_millis(500)).await;
    let on_disk = Journal::open_read_only(&fixture.exec_dir().join("sj")).unwrap();
    assert!(
        on_disk.acked_seq() < last && on_disk.first_seq() <= on_disk.acked_seq() + 1,
        "the state of the crash: {} acked of {last}, from {}",
        on_disk.acked_seq(),
        on_disk.first_seq()
    );
    drop(on_disk);
    assert_eq!(committed().await, last);
    let shipped = async || {
        fixture
            .faults()
            .batches()
            .iter()
            .filter(|batch| batch.journal_id == journal_text)
            .count()
    };
    let before = shipped().await;

    control::request_resolve_owner_lost(
        &fixture.pool,
        fixture.owner,
        fixture.conversation,
        &Uuid::now_v7().to_string(),
    )
    .await
    .unwrap();
    fixture.wait_state("failed").await;
    assert_eq!(fixture.outcome().await.as_deref(), Some("supervisor_died"));
    assert_eq!(committed().await, last, "no record is lost");
    assert_eq!(
        shipped().await,
        before,
        "the hub is not sent what it already has"
    );
    fixture.resume().await;
    fixture.assert_answers().await;
    fixture.finish().await;
}

const SPEC_B644882: &str = include_str!("fixtures/spec/b644882ac458.toml");

impl Fixture {
    /// Повторяет сбой обновления: новый воркер не читает спеку и докладывает `owner_lost`.
    async fn lose_owner_to_a_bad_spec(&mut self) -> String {
        let spec = self.exec_dir().join("spec.toml");
        let text = fs::read_to_string(&spec).unwrap();
        self.stop_worker().await;
        fs::write(&spec, "[broken").unwrap();
        self.start_worker().await;
        self.wait_state("owner_lost").await;
        assert!(self.paused("owner_lost").await);
        text
    }

    async fn request_state(&self) -> Option<String> {
        sqlx::query_scalar("select state from requests where execution_id = $1")
            .bind(self.execution)
            .fetch_optional(&self.pool)
            .await
            .unwrap()
    }

    /// Исправленный воркер: спека осталась от старого релиза, сопровождение то же.
    async fn restart_fixed_worker(&mut self, spec: &str) {
        self.stop_worker().await;
        let mut table: toml::Table = toml::from_str(spec).unwrap();
        let frozen: toml::Table = toml::from_str(SPEC_B644882).unwrap();
        for key in ["claude_code", "codex", "opencode"] {
            table.insert(key.into(), frozen[key].clone());
        }
        fs::write(
            self.exec_dir().join("spec.toml"),
            toml::to_string(&table).unwrap(),
        )
        .unwrap();
        self.start_worker().await;
    }
}

#[tokio::test]
async fn lost_owner_returns_with_buffered_journal_and_queued_input() {
    let pool = canterlot_hub::testkit::db().await;
    let mut fixture = Fixture::new(&pool, "synthetic", &[]).await;
    let identities = fixture.identities();
    // Остаток ответа ждёт затвор и пишется, когда владелец уже потерян.
    let gate = fixture.root.path().join("gate");
    let mut steps = vec![json!({"delta":"a"}), json!({"wait_file":gate})];
    let mut expected = String::from("a");
    for index in 0..60 {
        let delta = format!("b{index:02}|");
        expected.push_str(&delta);
        steps.push(json!({"delta":delta}));
        steps.push(json!({"delay_ms":20}));
    }
    let first = fixture.submit(json!({"synthetic":steps}).to_string()).await;
    fixture.wait_deltas(1).await;
    let spec = fixture.lose_owner_to_a_bad_spec().await;
    open_gate(&gate);
    let queued = fixture
        .submit(json!({"synthetic":[{"delta":"queued"},{"hang":true}]}).to_string())
        .await;
    sleep(Duration::from_millis(300)).await;
    assert_eq!(fixture.input_state(queued.input_id).await, "queued");
    until("output buffered while lost", async || {
        fixture.sj_snapshot().is_some_and(|(_dir, journal)| {
            journal
                .read_from(journal.first_seq(), usize::MAX)
                .unwrap()
                .iter()
                .any(|record| {
                    RecordBody::decode(record.payload.as_slice())
                        .ok()
                        .and_then(|body| body.body)
                        .is_some_and(|body| matches!(body, Body::RunFinished(_)))
                })
        })
    })
    .await;
    let before = fixture.event_count("block_delta").await;

    fixture.restart_fixed_worker(&spec).await;
    assert_eq!(fixture.state().await, "running");
    assert!(!fixture.paused("owner_lost").await);
    fixture.assert_same_processes(identities);
    assert_eq!(fixture.input_state(first.input_id).await, "accepted");
    until("buffered journal shipped", async || {
        sqlx::query_scalar::<_, bool>(
            "select exists(select 1 from blocks where execution_id = $1 and state = 'final' and content = $2)",
        )
        .bind(fixture.execution)
        .bind(&expected)
        .fetch_one(&fixture.pool)
        .await
        .unwrap()
    })
    .await;
    assert!(fixture.event_count("block_delta").await > before);
    until("queued input delivered", async || {
        fixture.input_state(queued.input_id).await == "accepted"
    })
    .await;
    assert_eq!(fixture.event_count("execution_fact_rejected").await, 0);
    fixture.assert_contiguous().await;
    fixture.assert_same_processes(identities);
    fixture.finish().await;
}

#[tokio::test]
async fn request_waiting_through_the_loss_is_answered_after_the_return() {
    let pool = canterlot_hub::testkit::db().await;
    let mut fixture = Fixture::new(&pool, "synthetic", &[]).await;
    let identities = fixture.identities();
    let steps = json!([
        {"request_permission":{"tool_name":"Bash","command":"cargo test","args":{}}},
        {"delta":"resumed"},
    ]);
    fixture.submit(json!({"synthetic":steps}).to_string()).await;
    until("request opened", async || {
        fixture.request_state().await.as_deref() == Some("open")
    })
    .await;
    let spec = fixture.lose_owner_to_a_bad_spec().await;
    assert_eq!(
        fixture.request_state().await.as_deref(),
        Some("closed_without_decision")
    );
    fixture.restart_fixed_worker(&spec).await;
    assert_eq!(fixture.state().await, "running");
    until("request reopened", async || {
        fixture.request_state().await.as_deref() == Some("open")
    })
    .await;
    let (request, generation): (Uuid, i64) =
        sqlx::query_as("select id, generation from requests where execution_id = $1")
            .bind(fixture.execution)
            .fetch_one(&fixture.pool)
            .await
            .unwrap();
    let mut tx = fixture.pool.begin().await.unwrap();
    canterlot_hub::requests::save_decision_in_tx(
        &mut tx,
        fixture.conversation,
        request,
        generation,
        &canterlot_proto::requests::DecisionPayload::Permission {
            behavior: canterlot_proto::requests::PermissionBehavior::Allow,
            message: None,
        },
        &Uuid::now_v7().to_string(),
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();
    until("decision applied", async || {
        fixture.request_state().await.as_deref() == Some("decision_applied")
    })
    .await;
    fixture.assert_same_processes(identities);
    fixture.assert_contiguous().await;
    fixture.finish().await;
}

#[tokio::test]
async fn wave_w_d1a_dead_supervisor_then_control_restart() {
    let pool = canterlot_hub::testkit::db().await;
    let mut fixture = Fixture::new(&pool, "synthetic", &[]).await;
    let identities = fixture.identities();
    fixture
        .submit(json!({"synthetic":[{"delta":"x"},{"hang":true}]}).to_string())
        .await;
    fixture.wait_deltas(1).await;
    fixture.assert_cursor(false).await;
    assert!(fixture.guard.signal(identities.0, Signal::KILL));
    until("lost", async || fixture.paused("owner_lost").await).await;
    fixture.stop_worker().await;
    fixture.start_worker().await;
    fixture.wait_state("failed").await;
    assert_eq!(fixture.outcome().await.as_deref(), Some("supervisor_died"));
    fixture.finish().await;
}

#[tokio::test]
async fn wave_w_d1b_supervisor_dies_while_control_down() {
    let pool = canterlot_hub::testkit::db().await;
    let mut fixture = Fixture::new(&pool, "synthetic", &[]).await;
    let identities = fixture.identities();
    fixture
        .submit(json!({"synthetic":[{"delta":"x"},{"hang":true}]}).to_string())
        .await;
    fixture.wait_deltas(1).await;
    fixture.assert_cursor(false).await;
    fixture.stop_worker().await;
    assert!(fixture.guard.signal(identities.0, Signal::KILL));
    until("supervisor died", async || !same_process(identities.0)).await;
    fixture.start_worker().await;
    fixture.wait_state("failed").await;
    assert!(fixture.paused("owner_lost").await);
    fixture.finish().await;
}

#[tokio::test]
async fn wave_w_d3_exit_during_outage_reattaches_draining_supervisor() {
    let pool = canterlot_hub::testkit::db().await;
    let mut fixture = Fixture::new(&pool, "synthetic", &[]).await;
    let identities = fixture.identities();
    // Остаток хода ждёт затвор: он открывается, когда хаба и управляющей службы уже нет.
    let gate = fixture.root.path().join("gate");
    let mut steps = vec![json!({"delta":"a"}), json!({"wait_file":gate})];
    for index in 0..40 {
        steps.push(json!({"delta":format!("b{index:02}| ")}));
        steps.push(json!({"delay_ms":20}));
    }
    steps.push(json!({"exit":0}));
    fixture.submit(json!({"synthetic":steps}).to_string()).await;
    fixture.wait_deltas(1).await;
    let hub = fixture.hub.take().unwrap();
    let pki = hub.pki.clone();
    let faults = hub.faults.clone();
    hub.shutdown.send(()).unwrap();
    timeout(WAIT, hub.join).await.unwrap().unwrap().unwrap();
    fixture.stop_worker().await;
    open_gate(&gate);
    until("local journal closed", async || {
        fixture
            .sj()
            .2
            .iter()
            .any(|b| matches!(b, Body::JournalClosed(_)))
    })
    .await;
    sleep(Duration::from_secs(2)).await;
    assert!(
        same_process(identities.0),
        "draining supervisor exited without ACK"
    );
    assert!(!same_process(identities.1));
    // За время простоя другой тест мог занять порт. Воркер остановлен и получит новый адрес.
    let hub = spawn_test_hub_with_faults(pool.clone(), hub_timers(), None, pki, faults).await;
    fixture.config.hub_url = format!("https://localhost:{}", hub.addr.port());
    fixture.hub = Some(hub);
    fixture.start_worker().await;
    fixture.wait_state("stopped").await;
    until("closed ingested", async || {
        fixture.event_count("journal_closed").await == 1
    })
    .await;
    fixture.finish().await;
}

#[tokio::test]
async fn wave_w_d5_dead_sj_intent_is_never_deferred_by_cj() {
    let pool = canterlot_hub::testkit::db().await;
    let mut fixture = Fixture::new(
        &pool,
        "synthetic",
        &[("CANTERLOT_FAULT_ABORT_AT", "before_first_byte")],
    )
    .await;
    fixture.faults().drop_next_acks(100);
    let input = fixture.submit("hello".into()).await;
    fixture.wait_state("owner_lost").await;
    assert_eq!(transmissions(&fixture.sj().2, input.command_id), [1]);
    // Намерение уходит хабу до первого байта, а сопровождение падает сразу за ним: дошло ли оно, гонка.
    let unresolved = ["on_machine", "transmitting"];
    let state = fixture.input_state(input.input_id).await;
    assert!(unresolved.contains(&state.as_str()), "{state}");
    fixture.stop_worker().await;
    fixture.faults().drop_next_acks(0);
    fixture.start_worker().await;
    fixture.wait_state("failed").await;
    until("the undetermined input", async || {
        fixture.input_state(input.input_id).await == "acceptance_unconfirmed"
    })
    .await;
    fixture.stop_worker().await;
    let store = WorkerStore::open(&fixture.config.data_dir).unwrap();
    assert!(!store.cj_records_from(store.cj_cursor().unwrap().first_stored_seq, usize::MAX).unwrap().iter().any(|r|
        matches!(r.body.as_ref().and_then(|b| b.body.as_ref()), Some(Body::DispatchDeferred(f)) if f.command_id == input.command_id.to_string())));
    drop(store);
    fixture.start_worker().await;
    assert_eq!(
        transmissions(&fixture.sj().2, input.command_id),
        [1],
        "a started transmission is never repeated"
    );
    fixture.finish().await;
}

#[tokio::test]
async fn wave_w_d6_stop_behind_slow_sj_backlog() {
    let pool = canterlot_hub::testkit::db().await;
    let fixture = Fixture::new(&pool, "synthetic", &[]).await;
    let identities = fixture.identities();
    // Пакет до 256 записей и пауза 500 мс на пакет: за секунду ожидания хаб принимает не больше
    // двух пакетов, то есть меньше 800 записей. Очередь пакетов за паузой ждёт меньше срока
    // подтверждения (3 с): с секундной паузой она его переходила, и воркер переподключал поток.
    const DELTAS: usize = 800;
    fixture
        .faults()
        .set_sj_batch_pause(Duration::from_millis(500));
    // Крупные дельты не сливаются: очередь журнала растёт на запись за дельту.
    let (script, _) = bulk_answer(DELTAS, true);
    fixture.submit_script_file(&script).await;
    until("local deltas", async || {
        fixture
            .sj()
            .2
            .iter()
            .filter(|b| matches!(b, Body::BlockDelta(_)))
            .count()
            == DELTAS
    })
    .await;
    let stop = fixture.stop_execution(true).await;
    until("local journal closed", async || {
        fixture
            .sj()
            .2
            .iter()
            .any(|b| matches!(b, Body::JournalClosed(_)))
    })
    .await;
    sleep(Duration::from_secs(1)).await;
    assert!(
        same_process(identities.0),
        "draining supervisor exited behind backlog"
    );
    fixture.faults().set_sj_batch_pause(Duration::ZERO);
    fixture.wait_state("stopped").await;
    until("stop completed", async || fixture.command_done(stop).await).await;
    until("closed ingested", async || {
        fixture.event_count("journal_closed").await == 1
    })
    .await;
    fixture.finish().await;
}

/// Сценарии с переменной XDG_RUNTIME_DIR идут дочерними процессами и параллельно; у каждого своё имя
/// теста, потому что sqlx называет тестовую базу по пути теста и сносит одноимённую.
fn run_runtime_children(children: &[(&str, &str, &str, PathBuf)], label: &str) {
    let running: Vec<_> = children
        .iter()
        .map(|(test, variable, case, runtime)| {
            let exact = format!("exec_e2e::{test}");
            let child = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", &exact, "--ignored", "--nocapture"])
                .env(variable, case)
                .env("XDG_RUNTIME_DIR", runtime)
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::piped())
                .spawn()
                .unwrap();
            (case, child)
        })
        .collect();
    for (case, child) in running {
        let output = child.wait_with_output().unwrap();
        assert!(
            output.status.success(),
            "{label} {case}: {}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(
            String::from_utf8_lossy(&output.stdout).contains("1 passed"),
            "{label} {case}: the child test did not run"
        );
    }
}

#[test]
fn wave2_n3_runtime_wipe_and_replacement() {
    let root = tempfile::tempdir().unwrap();
    let children: Vec<_> = [
        ("wave2_n3_runtime_child_canterlot", "canterlot"),
        ("wave2_n3_runtime_child_runtime", "runtime"),
        ("wave2_n3_runtime_child_replacement", "replacement"),
    ]
    .into_iter()
    .map(|(test, case)| {
        (
            test,
            "CANTERLOT_WAVE2_RUNTIME_CASE",
            case,
            root.path().join(case).join("runtime"),
        )
    })
    .collect();
    run_runtime_children(&children, "");
}

macro_rules! wave2_runtime_children {
    ($($name:ident => $case:literal),*) => {$(
        #[tokio::test]
        #[ignore]
        async fn $name() {
            let pool = canterlot_hub::testkit::db().await;
            wave2_n3_runtime_child(pool, $case).await;
        }
    )*};
}
wave2_runtime_children!(
    wave2_n3_runtime_child_canterlot => "canterlot",
    wave2_n3_runtime_child_runtime => "runtime",
    wave2_n3_runtime_child_replacement => "replacement"
);

async fn wave2_n3_runtime_child(pool: PgPool, case: &str) {
    use canterlot_proto::worker::ipc::{self, control_to_supervisor::Msg};
    use canterlot_worker::supervisor::ipc::{read_message, write_message};
    use std::os::unix::fs::MetadataExt;
    let mut fixture = Fixture::new(&pool, "synthetic", &[]).await;
    let identities = fixture.identities();
    let runtime = PathBuf::from(std::env::var_os("XDG_RUNTIME_DIR").unwrap());
    let socket = runtime
        .join("canterlot")
        .join(format!("{}.sock", fixture.execution));
    let old = fs::metadata(&socket).unwrap();
    fixture.stop_worker().await;
    if case == "replacement" {
        fs::remove_file(&socket).unwrap();
        let replacement = tokio::net::UnixListener::bind(&socket).unwrap();
        assert_ne!(fs::metadata(&socket).unwrap().ino(), old.ino());
        drop(replacement);
    } else {
        fs::remove_dir_all(if case == "runtime" {
            runtime.clone()
        } else {
            runtime.join("canterlot")
        })
        .unwrap();
    }
    fixture.config.execution.supervisor.attach_wait = Duration::from_secs(8);
    fixture.start_worker().await;
    assert_eq!(
        fixture.state().await,
        "running",
        "live supervisor was declared owner_lost"
    );
    fixture.assert_same_processes(identities);
    assert_eq!(
        fs::metadata(runtime.join("canterlot"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o700
    );
    assert_eq!(
        fs::metadata(&socket).unwrap().permissions().mode() & 0o777,
        0o600
    );
    let input = fixture
        .submit(json!({"synthetic":[{"delta":"tail"},{"hang":true}]}).to_string())
        .await;
    until("tail delivered", async || {
        fixture.command_done(input.command_id).await
    })
    .await;
    fixture.wait_deltas(1).await;
    fixture.stop_worker().await;
    let mut connection = tokio::net::UnixStream::connect(&socket).await.unwrap();
    write_message(
        &mut connection,
        &ipc::ControlToSupervisor {
            msg: Some(Msg::Attach(ipc::Attach {
                go_native_input_reconcile_v1: None,
                protocol_version: 1,
                secret: fs::read(fixture.exec_dir().join("secret")).unwrap(),
                execution_id: fixture.execution.to_string(),
                generation: 1,
            })),
        },
    )
    .await
    .unwrap();
    let reply: ipc::SupervisorToControl = read_message(&mut connection).await.unwrap();
    assert!(matches!(
        reply.msg,
        Some(ipc::supervisor_to_control::Msg::Attached(_))
    ));
    write_message(
        &mut connection,
        &ipc::ControlToSupervisor {
            msg: Some(Msg::Stop(ipc::StopRequest {
                force: true,
                ..Default::default()
            })),
        },
    )
    .await
    .unwrap();
    until("draining", async || {
        fixture
            .sj()
            .2
            .iter()
            .any(|b| matches!(b, Body::JournalClosed(_)))
    })
    .await;
    drop(connection);
    assert!(same_process(identities.0));
    fs::remove_dir_all(&runtime).unwrap();
    fixture.start_worker().await;
    fixture.wait_state("stopped").await;
    until("tail shipped", async || {
        fixture.event_count("journal_closed").await == 1
    })
    .await;
    assert_eq!(
        blocks::read_text(
            &mut pool.acquire().await.unwrap(),
            sqlx::query_scalar::<_, Uuid>("select block_id from blocks where execution_id = $1")
                .bind(fixture.execution)
                .fetch_one(&pool)
                .await
                .unwrap()
        )
        .await
        .unwrap(),
        "tail"
    );
    fixture.finish().await;
}

#[tokio::test]
async fn wave2_n1_draining_delivery_releases_slot() {
    let pool = canterlot_hub::testkit::db().await;
    // Коммит SJ держится паузой весь тест. С `range_ack` в 3 с воркер после повтора
    // перезапускал поток данных, хаб ронял задержанный обработчик вместе с паузой, и под
    // нагрузкой `resume.send` падал: срок подтверждения здесь длиннее любого ожидания теста.
    let fixture = Fixture::new_full_with_timers(
        &pool,
        "synthetic",
        &[],
        false,
        true,
        None,
        WorkerTimers {
            range_ack: WAIT * 4,
            ..worker_timers()
        },
    )
    .await;
    let paused = fixture.faults().pause_next(Point::BeforeSjCommit);
    let stop = fixture.stop_execution(true).await;
    let resume = timeout(WAIT, paused).await.unwrap().unwrap();
    until("draining", async || {
        fixture
            .sj()
            .2
            .iter()
            .any(|b| matches!(b, Body::JournalClosed(_)))
    })
    .await;
    // Хаб ещё видит running; снимаем только пользовательскую паузу для позднего dispatch.
    sqlx::query("update queue_state set pause_reasons = '[]' where conversation_id = $1")
        .bind(fixture.conversation)
        .execute(&pool)
        .await
        .unwrap();
    let input = fixture.submit("late".into()).await;
    // Срок ожидания — общий у `until`: прежний внешний в 5 с ничего не проверял и под
    // нагрузкой кончался раньше, чем хаб успевал отложить доставку.
    until(
        "draining delivery is deferred without a receipt",
        async || {
            sqlx::query_scalar::<_, bool>(
                "select last_status = 'dispatch_deferred' from commands where id = $1",
            )
            .bind(input.command_id)
            .fetch_one(&pool)
            .await
            .unwrap_or(false)
        },
    )
    .await;
    assert_eq!(fixture.input_state(input.input_id).await, "queued");
    assert_eq!(fixture.slot().await, "free");
    assert!(fixture.cli_receipts(input.command_id).is_empty());
    let result: Value = sqlx::query_scalar("select result from commands where id = $1")
        .bind(input.command_id)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(result["reason"], "generation_closed");
    resume.send(()).unwrap();
    until("stop completed", async || fixture.command_done(stop).await).await;
    fixture.finish().await;
}

#[test]
fn wave_w_d2_runtime_socket_paths() {
    let root = tempfile::tempdir().unwrap();
    let children = [
        (
            "wave_w_runtime_child_short",
            "short",
            root.path().join("short"),
        ),
        (
            "wave_w_runtime_child_long",
            "long",
            root.path().join("long").join("r".repeat(100)),
        ),
    ]
    .map(|(test, case, runtime)| (test, "CANTERLOT_W_RUNTIME_CASE", case, runtime));
    run_runtime_children(&children, "runtime");
}

macro_rules! wave_w_runtime_children {
    ($($name:ident => $case:literal),*) => {$(
        #[tokio::test]
        #[ignore]
        async fn $name() {
            let pool = canterlot_hub::testkit::db().await;
            wave_w_runtime_child(pool, $case).await;
        }
    )*};
}
wave_w_runtime_children!(
    wave_w_runtime_child_short => "short",
    wave_w_runtime_child_long => "long"
);

async fn wave_w_runtime_child(pool: PgPool, case: &str) {
    let mut fixture = Fixture::new_with(&pool, "synthetic", &[], true, false).await;
    let started = executions::start(&pool, fixture.owner, fixture.conversation, Uuid::now_v7())
        .await
        .unwrap();
    fixture.execution = started.execution_id;
    fixture.start_command = started.command_id;
    if case == "short" {
        fixture.wait_state("running").await;
        let socket_dir =
            PathBuf::from(std::env::var_os("XDG_RUNTIME_DIR").unwrap()).join("canterlot");
        assert_eq!(
            fs::metadata(&socket_dir).unwrap().permissions().mode() & 0o777,
            0o700
        );
        let socket = socket_dir.join(format!("{}.sock", fixture.execution));
        assert!(socket.exists());
        assert!(!fixture.exec_dir().join("ipc.sock").exists());
        fixture.finish().await;
        assert!(!socket.exists());
    } else {
        fixture.wait_state("failed").await;
        let result: (String, Value) =
            sqlx::query_as("select delivery_state, result from commands where id = $1")
                .bind(started.command_id)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(
            result,
            ("completed".into(), json!({"rejected":"ipc_path_too_long"}))
        );
        let outcome: Option<String> =
            sqlx::query_scalar("select outcome from executions where id = $1")
                .bind(started.execution_id)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(outcome.as_deref(), Some("start_rejected"));
        assert!(fixture.guard.members().is_empty());
        assert!(matches!(
            control::request_stop_execution(
                &pool,
                fixture.owner,
                fixture.conversation,
                false,
                &Uuid::now_v7().to_string(),
                Uuid::now_v7()
            )
            .await
            .unwrap(),
            StopExecutionOutcome::NothingToStop
        ));
        let next = executions::start(&pool, fixture.owner, fixture.conversation, Uuid::now_v7())
            .await
            .unwrap();
        fixture.execution = next.execution_id;
        fixture.wait_state("failed").await;
        fixture.stop_worker().await;
    }
}

#[tokio::test]
async fn wave_w_data_reattach_discards_stale_sj_batches() {
    let pool = canterlot_hub::testkit::db().await;
    // Под нагрузкой подтверждения идут медленно: отказ по таймауту дал бы лишние
    // переподключения и ложно обвинил бы несвежие пакеты. Окно шире, а отказ хаба
    // переподключает сразу при любом окне, так что счёт по-прежнему ловит его.
    let timers = WorkerTimers {
        range_ack: Duration::from_secs(30),
        heartbeat_ack: Duration::from_secs(30),
        ..worker_timers()
    };
    let fixture =
        Fixture::new_full_with_timers(&pool, "synthetic", &[], false, true, None, timers).await;
    let paused = fixture.faults().pause_next(Point::BeforeSjCommit);
    let (script, expected) = bulk_answer(1200, false);
    let input = fixture.submit_script_file(&script).await;
    let resume = timeout(WAIT, paused).await.unwrap().unwrap();
    until("local backlog", async || {
        fixture
            .sj()
            .2
            .iter()
            .filter(|b| matches!(b, Body::BlockDelta(_)))
            .count()
            == 1200
    })
    .await;
    let hellos = fixture.session_probe.data_attaches();
    fixture.faults().fail_data(Code::Cancelled);
    resume.send(()).unwrap();
    fixture.assert_answer(&input, &expected, 1200).await;
    assert_eq!(
        fixture.session_probe.data_attaches(),
        hellos + 1,
        "stale batches forced another handshake"
    );
    fixture.finish().await;
}

#[tokio::test]
async fn wave_w_pre_attach_timeout_kills_own_child_and_rejects_start() {
    let pool = canterlot_hub::testkit::db().await;
    let mut fixture = Fixture::new_with(
        &pool,
        "synthetic",
        &[("CANTERLOT_FAULT_HOLD_AT", "before_attach")],
        false,
        false,
    )
    .await;
    let started = executions::start(&pool, fixture.owner, fixture.conversation, Uuid::now_v7())
        .await
        .unwrap();
    fixture.execution = started.execution_id;
    fixture.start_command = started.command_id;
    until("own supervisor spawned", async || {
        !fixture.guard.members().is_empty()
    })
    .await;
    let members = fixture.guard.members();
    assert_eq!(members.len(), 1);
    assert_eq!(process_observation(members[0]), Some((members[0], true)));
    fixture.wait_state("failed").await;
    let result: Value = sqlx::query_scalar("select result from commands where id = $1")
        .bind(started.command_id)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(result, json!({"rejected":"supervisor_start_failed"}));
    assert!(!same_process(members[0]));
    assert!(fixture.guard.members().is_empty());
    assert!(matches!(
        control::request_stop_execution(
            &pool,
            fixture.owner,
            fixture.conversation,
            false,
            &Uuid::now_v7().to_string(),
            Uuid::now_v7()
        )
        .await
        .unwrap(),
        StopExecutionOutcome::NothingToStop
    ));
    fixture.stop_worker().await;
}

/// Запись `Spawning` без сохранённой команды старта: CLI при ней не запускался, поэтому
/// исполнение проходит `owner_lost` и само выходит в `failed(supervisor_died)`.
#[tokio::test]
async fn wave_w_spawning_ownership_leaves_owner_lost_without_the_owner() {
    let pool = canterlot_hub::testkit::db().await;
    let mut fixture = Fixture::new_with(&pool, "synthetic", &[], false, false).await;
    fixture.stop_worker().await;
    let started = executions::start(&pool, fixture.owner, fixture.conversation, Uuid::now_v7())
        .await
        .unwrap();
    fixture.execution = started.execution_id;
    let mut store = WorkerStore::open(&fixture.config.data_dir).unwrap();
    store
        .ownership_mut()
        .unwrap()
        .append(canterlot_proto::worker::ipc::Ownership {
            execution_id: started.execution_id.to_string(),
            conversation_id: fixture.conversation.to_string(),
            generation: 1,
            phase: canterlot_proto::worker::ipc::OwnershipPhase::Spawning as i32,
            ..Default::default()
        })
        .unwrap();
    drop(store);
    fixture.start_worker().await;
    fixture.wait_state("failed").await;
    assert_eq!(fixture.outcome().await.as_deref(), Some("supervisor_died"));
    assert!(fixture.guard.members().is_empty());
    fixture.finish().await;
}

// Весь путь до PostgreSQL: разрыв потока и перезапуск воркера посреди хода OpenCode. Хаб хранит
// каждый блок один раз, текст целиком, без расхождений ревизий, а ввод ушёл один раз.
#[tokio::test]
async fn opencode_stream_cut_and_worker_restart_reach_the_hub_once() {
    let pool = canterlot_hub::testkit::db().await;
    let script = Script::from_capture("recovery", Some("cut_midturn"))
        .with_canterlot_mcp("connected")
        .with_recorded_models()
        .with_recorded_agents();
    let fake = opencode::Fake::new(script);
    let mut fixture = Fixture::new_full(
        &pool,
        "opencode",
        &[],
        false,
        false,
        Some(OpenCodeConfig {
            executable: fake.exe.clone(),
            owner_config: Some(fake.dir.path().join("owner-config")),
            providers: vec!["fake".into()],
            ..Default::default()
        }),
    )
    .await;
    sqlx::query("update conversations set model = 'fake/fake-1', effort = 'high' where id = $1")
        .bind(fixture.conversation)
        .execute(&pool)
        .await
        .unwrap();
    let started = executions::start(&pool, fixture.owner, fixture.conversation, Uuid::now_v7())
        .await
        .unwrap();
    fixture.execution = started.execution_id;
    fixture.start_command = started.command_id;
    fixture.wait_state("running").await;
    fixture.submit("начни".into()).await;
    until("first block", async || {
        fixture.event_count("block_started").await >= 1
    })
    .await;
    fixture.stop_worker().await;
    fixture.start_worker().await;
    let texts = async || -> Vec<(String, String)> {
        sqlx::query_as(
            "select state, coalesce(content, '') from blocks where execution_id = $1
             order by coalesce(content, '')",
        )
        .bind(fixture.execution)
        .fetch_all(&pool)
        .await
        .unwrap()
    };
    until("every block final", async || {
        let blocks = texts().await;
        blocks.len() == 5 && blocks.iter().all(|(state, _)| state == "final")
    })
    .await;
    let contents: Vec<String> = texts().await.into_iter().map(|(_, text)| text).collect();
    let call: Value = serde_json::from_str(&contents[0]).expect("the shell call keeps its input");
    assert_eq!(call["command"], "echo из разрыва");
    assert_eq!(call["description"], "x");
    assert!(
        call["cwd"].as_str().is_some_and(|dir| !dir.is_empty()),
        "the working directory is in the call"
    );
    assert_eq!(
        &contents[1..],
        ["думаю ", "из разрыва\n", "первый кусок", "после разрыва"]
    );
    let bad: i64 = sqlx::query_scalar(
        "select count(*) from events where kind in
         ('block_revision_gap','block_conflicting_final','journal_record_mismatch')",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(bad, 0);
    let prompts = fake
        .requests()
        .iter()
        .filter(|request| {
            request["method"] == "POST" && opencode::path_of(request).ends_with("/prompt")
        })
        .count();
    assert_eq!(prompts, 1, "no prompt is sent twice");
    fixture.finish().await;
}

// Поток данных общий для машины: запись одного разговора не должна держать другой.
#[tokio::test]
async fn nul_in_one_session_leaves_the_machine_stream_running() {
    let pool = canterlot_hub::testkit::db().await;
    let fixture = Fixture::new(&pool, "synthetic", &[]).await;
    let other = testkit::seed_conversation(&pool, fixture.owner, fixture.config.machine_id).await;
    sqlx::query("update conversations set workdir = $2 where id = $1")
        .bind(other)
        .bind(fixture.root.path().join("work").to_str().unwrap())
        .execute(&pool)
        .await
        .unwrap();
    let second = executions::start(&pool, fixture.owner, other, Uuid::now_v7())
        .await
        .unwrap();
    until("second execution running", async || {
        sqlx::query_scalar::<_, String>("select state from executions where id = $1")
            .bind(second.execution_id)
            .fetch_one(&pool)
            .await
            .unwrap()
            == "running"
    })
    .await;
    let (script, expected) = answer(3, 0);
    fixture
        .submit(json!({"synthetic":[{"delta":"a\u{0}b"}]}).to_string())
        .await;
    submit::submit_input(
        &pool,
        SubmitInput {
            owner_id: fixture.owner,
            conversation_id: other,
            idempotency_key: Uuid::now_v7().to_string(),
            content: vec![ContentBlock::Text { text: script }],
            received_at: chrono::Utc::now(),
            correlation_id: Uuid::now_v7(),
            origin: None,
        },
    )
    .await
    .unwrap();
    fixture.hub().dispatcher.trigger(other);
    let content = async |execution: Uuid| -> Option<String> {
        sqlx::query_scalar("select content from blocks where execution_id = $1 and state = 'final'")
            .bind(execution)
            .fetch_optional(&pool)
            .await
            .unwrap()
    };
    until("both answers final", async || {
        content(fixture.execution).await.is_some() && content(second.execution_id).await.is_some()
    })
    .await;
    assert_eq!(
        content(fixture.execution).await.as_deref(),
        Some("a\u{fffd}b")
    );
    assert!(content(second.execution_id).await.as_deref() == Some(expected.as_str()));
    let mismatches: i64 = sqlx::query_scalar(
        "select count(*) from events where execution_id = $1 and kind = 'block_checksum_mismatch'",
    )
    .bind(fixture.execution)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(mismatches, 0);
    control::request_stop_execution(
        &pool,
        fixture.owner,
        other,
        true,
        &Uuid::now_v7().to_string(),
        Uuid::now_v7(),
    )
    .await
    .unwrap();
    until("second execution stopped", async || {
        sqlx::query_scalar::<_, String>("select state from executions where id = $1")
            .bind(second.execution_id)
            .fetch_one(&pool)
            .await
            .unwrap()
            == "stopped"
    })
    .await;
    fixture.finish().await;
}

// Запись, которую база не примет и при повторе, останавливает своё исполнение, а не машину.
#[test]
fn refused_records_are_the_error_strings_of_the_hub() {
    use canterlot_hub::ingest::IngestError;
    let hub = [
        IngestError::UnknownRecord,
        IngestError::InvalidRecord,
        IngestError::RejectedValue,
        IngestError::ForeignJournal,
        IngestError::ForeignExecution,
        IngestError::JournalKindMismatch,
        IngestError::Execution,
    ]
    .map(|error| error.to_string());
    assert_eq!(hub, canterlot_worker::session::REFUSED_RECORDS);
}

#[tokio::test]
async fn refused_record_stops_its_execution_and_leaves_the_machine_stream_running() {
    let pool = canterlot_hub::testkit::db().await;
    let fixture = Fixture::new(&pool, "synthetic", &[]).await;
    let other = testkit::seed_conversation(&pool, fixture.owner, fixture.config.machine_id).await;
    sqlx::query("update conversations set workdir = $2 where id = $1")
        .bind(other)
        .bind(fixture.root.path().join("work").to_str().unwrap())
        .execute(&pool)
        .await
        .unwrap();
    let second = executions::start(&pool, fixture.owner, other, Uuid::now_v7())
        .await
        .unwrap();
    let state = async |execution: Uuid| -> String {
        sqlx::query_scalar("select state from executions where id = $1")
            .bind(execution)
            .fetch_one(&pool)
            .await
            .unwrap()
    };
    until("second execution running", async || {
        state(second.execution_id).await == "running"
    })
    .await;
    sqlx::raw_sql(
        "create function refuse_chunk() returns trigger language plpgsql as $$
         begin
           if new.text like '%неприемлемо%' then
             raise exception 'value' using errcode = '22023';
           end if;
           return new;
         end $$;
         create trigger refuse_chunk before insert on block_chunks
         for each row execute function refuse_chunk();",
    )
    .execute(&pool)
    .await
    .unwrap();
    fixture
        .submit(json!({"synthetic":[{"delta":"неприемлемо"}]}).to_string())
        .await;
    let (script, expected) = answer(3, 0);
    submit::submit_input(
        &pool,
        SubmitInput {
            owner_id: fixture.owner,
            conversation_id: other,
            idempotency_key: Uuid::now_v7().to_string(),
            content: vec![ContentBlock::Text { text: script }],
            received_at: chrono::Utc::now(),
            correlation_id: Uuid::now_v7(),
            origin: None,
        },
    )
    .await
    .unwrap();
    fixture.hub().dispatcher.trigger(other);
    until("refused execution stopped", async || {
        state(fixture.execution).await == "stopped"
    })
    .await;
    assert!(fixture.paused("fatal_error").await);
    until("journal of the refused execution closed", async || {
        sqlx::query_scalar::<_, bool>("select closed from journal_cursors where execution_id = $1")
            .bind(fixture.execution)
            .fetch_one(&pool)
            .await
            .unwrap()
    })
    .await;
    let content = async || -> Option<String> {
        sqlx::query_scalar("select content from blocks where execution_id = $1 and state = 'final'")
            .bind(second.execution_id)
            .fetch_optional(&pool)
            .await
            .unwrap()
    };
    until("answer of the other session final", async || {
        content().await.is_some()
    })
    .await;
    assert!(content().await.as_deref() == Some(expected.as_str()));
    let shown: i64 = sqlx::query_scalar(
        "select count(*) from events where execution_id = $1 and kind = 'adapter_diagnostic'
         and payload->>'kind' = 'journal_record_rejected'",
    )
    .bind(fixture.execution)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(shown, 1);
    control::request_stop_execution(
        &pool,
        fixture.owner,
        other,
        true,
        &Uuid::now_v7().to_string(),
        Uuid::now_v7(),
    )
    .await
    .unwrap();
    until("second execution stopped", async || {
        state(second.execution_id).await == "stopped"
    })
    .await;
    fixture.finish().await;
}
