use std::{
    fs,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use canterlot_proto::worker::v1::{
    control_down::Msg as Down, control_up::Msg as Up, record_body::Body, *,
};
use canterlot_worker::{
    adapter::opencode::replay::{Reply, Route, Script},
    config::{self, WorkerConfig},
    machine::limits::LimitsSource,
    session::{ErrorKind, LimitsCache, SessionState, Worker, WorkerError},
};
use serde_json::json;
use tokio::{sync::watch, task::JoinHandle, time::timeout};
use uuid::Uuid;

use crate::{
    fake_exec::write_executable,
    process_guard::ProcessGuard,
    support::{Behavior, Observed, ProtocolHub},
};

const WAIT: Duration = Duration::from_secs(20);
pub const GO: &str = "opencode";
pub const CLAUDE: &str = "claude";
const MODEL: &str = "opencode-go/fixture-model";

pub fn window(provider: &str, account: &str, used: u32) -> LimitObservation {
    LimitObservation {
        provider: provider.into(),
        account: account.into(),
        window: LimitWindow::Weekly as i32,
        used_permille: used,
        data_confidence: LimitDataConfidence::Exact as i32,
        observed_machine_ms: 1_800_000_000_000,
        resets_at_ms: 1_800_086_400_000,
    }
}

// Обе машины читают worker.toml штатным загрузчиком. Вторая отличается
// наличием раздела и доказывает, что каталог действительно видит этот адрес.
fn config(base: &WorkerConfig, configured: bool) -> WorkerConfig {
    let root = &base.data_dir;
    let claude = write_executable(
        &root.join("fake-claude"),
        "#!/bin/sh\n[ \"$1\" = --version ] || exit 2\necho '2.1.332 (Claude Code)'\n",
        0o700,
    );
    let mut toml = format!(
        r#"
hub_url = "{url}"
ca_cert = {ca:?}
token_file = {token:?}
machine_id = "{machine}"
installation_id = "{installation}"
restore_generation = "{generation}"
data_dir = {root:?}

[claude_code]
account = "owner"
executable = {claude:?}
"#,
        url = base.hub_url,
        ca = base.ca_cert,
        token = base.token_file,
        machine = base.machine_id,
        installation = base.installation_id,
        generation = base.restore_generation,
    );
    if configured {
        let script_path = root.join("opencode-fixture.json");
        let script = Script {
            version: "opencode v2.1.4".into(),
            routes: vec![Route {
                method: "GET".into(),
                path: "/api/model".into(),
                replies: vec![Reply {
                    body: Some(json!({"data": [{
                        "id": "fixture-model",
                        "providerID": "opencode-go",
                        "name": "Fixture Model",
                        "capabilities": {"tools": true, "input": ["text"], "output": ["text"]},
                        "limit": {"context": 200000, "output": 8192}
                    }]})),
                    ..Default::default()
                }],
            }],
            ..Default::default()
        };
        fs::write(&script_path, serde_json::to_vec(&script).unwrap()).unwrap();
        let executable = write_executable(
            &root.join("opencode-fixture"),
            format!(
                "#!/bin/sh\nexec '{}' --script '{}' \"$@\"\n",
                env!("CARGO_BIN_EXE_fake-opencode"),
                script_path.display()
            ),
            0o700,
        );
        let owner_config = root.join("synthetic-opencode-config");
        fs::create_dir(&owner_config).unwrap();
        toml.push_str(&format!(
            r#"
[opencode]
account = "owner"
executable = {executable:?}
owner_config = {owner_config:?}
"#
        ));
    }
    let path = root.join("worker.toml");
    fs::write(&path, toml).unwrap();
    let mut parsed = config::load(&path).expect("fixture worker.toml must load");
    assert_eq!(parsed.opencode.is_some(), configured);
    parsed.secrets = base.secrets.clone();
    parsed.timers = base.timers.clone();
    parsed.timers.handshake = Duration::from_secs(5);
    parsed.timers.heartbeat_ack = Duration::from_secs(5);
    parsed.timers.range_ack = Duration::from_secs(5);
    parsed.execution.allowed_workdir_roots = vec![root.clone()];
    parsed.execution.supervisor_exe = Some(env!("CARGO_BIN_EXE_canterlot-worker").into());
    parsed
}

#[derive(Default)]
struct Counts {
    claude: AtomicUsize,
    go: AtomicUsize,
}

impl Counts {
    fn for_provider(&self, provider: &str) -> &AtomicUsize {
        match provider {
            CLAUDE => &self.claude,
            GO => &self.go,
            _ => panic!("unexpected limits provider {provider}"),
        }
    }
}

#[async_trait::async_trait]
impl LimitsSource for Counts {
    async fn poll(&self, provider: &str) -> Vec<LimitObservation> {
        self.for_provider(provider).fetch_add(1, Ordering::SeqCst);
        vec![window(provider, "", 310)]
    }

    async fn poll_idle(&self, _: &str) -> Vec<LimitObservation> {
        Vec::new()
    }
}

pub struct Rig {
    hub: ProtocolHub,
    state: watch::Receiver<SessionState>,
    pub cache: LimitsCache,
    source: Arc<Counts>,
    wire: Counts,
    configured: bool,
    connection: String,
    shutdown: watch::Sender<bool>,
    join: JoinHandle<Result<(), WorkerError>>,
    _guard: ProcessGuard,
}

impl Rig {
    pub async fn start(configured: bool, suppression: bool) -> Self {
        let mut capabilities = vec!["exec_v1", "pilot_v1", "run_outcome_v1"];
        if suppression {
            capabilities.extend(["go_usage_poll_v1", "go_legacy_suppression_v1"]);
        }
        let (hub, store) = ProtocolHub::start(Behavior {
            capabilities: capabilities.into_iter().map(str::to_owned).collect(),
            ..Default::default()
        })
        .await;
        let config = config(&hub.config, configured);
        let root = &config.data_dir;
        let guard = ProcessGuard::new(root);
        let runtime = root.join("runtime");
        let source = Arc::new(Counts::default());
        let worker = Worker::new(config, store)
            .with_runtime_dir(runtime)
            .with_limits_source(source.clone());
        let state = worker.state();
        let cache = worker.limits_cache();
        let (shutdown, rx) = watch::channel(false);
        let join = tokio::spawn(worker.run(rx));
        let mut rig = Self {
            hub,
            state,
            cache,
            source,
            wire: Counts::default(),
            configured,
            connection: String::new(),
            shutdown,
            join,
            _guard: guard,
        };
        rig.connected().await;
        rig
    }

    async fn connected(&mut self) {
        timeout(WAIT, async {
            while *self.state.borrow_and_update() != SessionState::Live {
                self.state.changed().await.expect("worker state channel");
            }
            let mut connection = None;
            loop {
                match self.hub.events.recv().await.expect("hub events") {
                    Observed::Hello(hello, _)
                        if hello.stream_kind == StreamKind::Control as i32 =>
                    {
                        assert!(connection.replace(hello.connection_id).is_none());
                    }
                    Observed::Control(frame) => {
                        let Some(Up::MachineReport(report)) = frame.msg else {
                            continue;
                        };
                        if !report
                            .harnesses
                            .iter()
                            .any(|h| h.provider == CLAUDE && h.account == "owner")
                        {
                            continue;
                        }
                        let opencode = report.harnesses.iter().find(|h| h.provider == GO);
                        if self.configured {
                            let Some(opencode) = opencode else { continue };
                            assert_eq!(opencode.account, "owner");
                            assert!(opencode.models.iter().any(|m| m.id == MODEL));
                        } else {
                            assert!(
                                opencode.is_none(),
                                "absent TOML section discovered OpenCode"
                            );
                        }
                        self.connection = connection.expect("control hello before report");
                        eprintln!(
                            "healthy machine report: connection={} configured_opencode={}",
                            self.connection, self.configured
                        );
                        break;
                    }
                    _ => {}
                }
            }
        })
        .await
        .expect("fixture did not establish a live connection with matching discovery");
    }

    pub fn connection(&self) -> &str {
        &self.connection
    }

    pub async fn send(&self, msg: Down) {
        timeout(WAIT, self.hub.send(ControlDown { msg: Some(msg) }))
            .await
            .expect("test hub must send the frame");
    }

    pub async fn snapshot(
        &self,
        provider: &str,
        account: &str,
        current: Vec<LimitObservation>,
        weekly_reserve_active: bool,
    ) {
        self.send(Down::LimitsSnapshot(LimitsSnapshot {
            provider: provider.into(),
            account: account.into(),
            current,
            weekly_reserve_active,
        }))
        .await;
    }

    pub async fn poll(&self, provider: &str, account: &str) {
        self.send(Down::PollLimits(PollLimits {
            provider: provider.into(),
            account: account.into(),
            owner_refresh: true,
        }))
        .await;
    }

    pub async fn poll_and_wait(&mut self, provider: &str, account: &str) {
        self.poll(provider, account).await;
        timeout(WAIT, async {
            loop {
                if let Observed::Control(frame) = self.live_event().await
                    && let Some(Up::LimitsReport(report)) = frame.msg
                    && report
                        .observations
                        .iter()
                        .any(|window| window.provider == provider)
                {
                    assert_eq!(report.observations, [window(provider, "owner", 310)]);
                    break;
                }
            }
        })
        .await
        .unwrap_or_else(|_| panic!("missing positive {provider} report after FIFO poll fence"));
    }

    pub fn calls(&self, provider: &str) -> usize {
        self.source.for_provider(provider).load(Ordering::SeqCst)
    }

    pub fn reports(&self, provider: &str) -> usize {
        self.wire.for_provider(provider).load(Ordering::SeqCst)
    }

    pub async fn healthy_claude(&mut self) {
        let calls = self.calls(CLAUDE);
        let reports = self.reports(CLAUDE);
        let expected = vec![window(CLAUDE, "owner", 420)];
        self.snapshot(CLAUDE, "owner", expected.clone(), true).await;
        self.poll_and_wait(CLAUDE, "owner").await;
        let cached = self.cache.get(CLAUDE).expect("healthy unrelated cache");
        assert_eq!(cached.observations, expected);
        assert!(cached.weekly_reserve_active);
        assert_eq!(self.calls(CLAUDE), calls + 1);
        assert_eq!(self.reports(CLAUDE), reports + 1);
    }

    async fn live_event(&mut self) -> Observed {
        loop {
            tokio::select! {
                biased;
                changed = self.state.changed() => {
                    changed.expect("worker state channel");
                    assert_eq!(*self.state.borrow_and_update(), SessionState::Live, "worker left its live connection");
                }
                event = self.hub.events.recv() => {
                    let event = event.expect("hub events channel");
                    match &event {
                        Observed::Hello(hello, _) => {
                            assert_ne!(hello.stream_kind, StreamKind::Control as i32, "unexpected control reconnect");
                        }
                        Observed::Control(frame) => {
                            if let Some(Up::LimitsReport(report)) = &frame.msg {
                                for observation in &report.observations {
                                    self.wire.for_provider(&observation.provider).fetch_add(1, Ordering::SeqCst);
                                }
                            }
                        }
                        _ => {}
                    }
                    return event;
                }
            }
        }
    }

    pub async fn expect_protocol_reconnect(&mut self, first: &str) {
        timeout(WAIT, async {
            loop {
                self.state.changed().await.expect("worker state channel");
                if let SessionState::Backoff { last_error } = *self.state.borrow_and_update() {
                    assert_eq!(last_error, ErrorKind::Protocol);
                    break;
                }
            }
        })
        .await
        .expect("foreign journal acknowledgement must fail the protocol");
        self.connected().await;
        assert_ne!(self.connection, first);
    }

    pub async fn ordinary_turn(&mut self) {
        timeout(WAIT, async {
            let execution = Uuid::now_v7().to_string();
            let conversation = Uuid::now_v7().to_string();
            let command = |kind| Command {
                command_id: Uuid::now_v7().to_string(),
                dispatch_attempt: 1,
                execution_id: execution.clone(),
                execution_generation: 1,
                kind: Some(kind),
            };
            let start = command(command::Kind::StartExecution(StartExecution {
                conversation_id: conversation.clone(),
                harness: "synthetic".into(),
                workdir: self.hub.config.data_dir.to_string_lossy().into_owned(),
                instructions: Some(Instructions {
                    mode: "clean".into(),
                    ..Default::default()
                }),
                ..Default::default()
            }));
            let input = command(command::Kind::DeliverInput(DeliverInput {
                input_id: Uuid::now_v7().to_string(),
                conversation_id: conversation,
                content: vec![ContentBlock {
                    block: Some(content_block::Block::Text(TextBlock {
                        text: "answer".into(),
                    })),
                }],
                ..Default::default()
            }));
            let stop = command(command::Kind::StopExecution(StopExecution::default()));
            let ids = [
                start.command_id.clone(),
                input.command_id.clone(),
                stop.command_id.clone(),
            ];
            self.send(Down::Command(start)).await;
            let mut input = Some(input);
            let mut stop = Some(stop);
            let mut stored = [0; 3];
            let (mut accepted, mut finished, mut stopped, mut closed) = (0, 0, 0, 0);
            let mut beats = 0;
            while stored.contains(&0) || closed == 0 || beats == 0 {
                let batch = match self.live_event().await {
                    Observed::Control(m) => match m.msg {
                        Some(Up::CjRecords(batch)) => batch,
                        Some(Up::Heartbeat(_)) => {
                            beats += 1;
                            continue;
                        }
                        _ => continue,
                    },
                    Observed::Data(m) => match m.msg {
                        Some(data_up::Msg::SjRecords(batch)) => batch,
                        _ => continue,
                    },
                    _ => continue,
                };
                for record in batch.records {
                    match record.body.unwrap().body.unwrap() {
                        Body::CommandStored(f) => {
                            if let Some(i) = ids.iter().position(|id| *id == f.command_id) {
                                stored[i] += 1;
                            }
                        }
                        Body::ExecutionState(f) if f.execution_id == execution => {
                            if f.state == "running"
                                && let Some(cmd) = input.take()
                            {
                                self.send(Down::Command(cmd)).await;
                            }
                            if f.state == "stopped" {
                                stopped += 1;
                            }
                        }
                        Body::InputAccepted(f) if f.command_id == ids[1] => accepted += 1,
                        Body::RunFinished(f) if f.input_command_id == ids[1] => {
                            assert_eq!(f.execution_id, execution);
                            assert_eq!(f.end, RunEnd::Completed as i32);
                            finished += 1;
                            if let Some(cmd) = stop.take() {
                                self.send(Down::Command(cmd)).await;
                            }
                        }
                        Body::JournalClosed(f) if f.execution_id == execution => closed += 1,
                        _ => {}
                    }
                }
            }
            assert_eq!(stored, [1; 3]);
            assert_eq!((accepted, finished, stopped, closed), (1, 1, 1, 1));
            eprintln!(
                "execution={execution} CJ stored={ids:?} SJ accepted+finished+stopped+closed once"
            );
        })
        .await
        .expect("ordinary input and stop must finish on the same connection");
    }

    pub async fn finish(self) {
        self.shutdown.send(true).unwrap();
        timeout(WAIT, self.join).await.unwrap().unwrap().unwrap();
    }
}
