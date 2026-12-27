#![forbid(unsafe_code)]

//! Боевой путь запуска OpenCode: конфигурация воркера из TOML, `ExecutionManager` с
//! `configure_adapters`, настоящий супервизор, спека на диске с `deny_unknown_fields`
//! и `fake-opencode` как CLI. Именно этот путь не исполнялся тестами, когда
//! `exec/manager.rs` падал из-за пропущенной настройки адаптеров.

use canterlot_proto::worker::v1::{
    Command, CompactSession, CompactionState, ContentBlock, DeliverDecision, DeliverInput,
    Instructions, Interrupt, InterruptState, SettingsOverride, StartExecution, StopExecution,
    TextBlock, command::Kind, content_block, record_body::Body,
};
use canterlot_worker::{
    adapter::opencode::replay::{Reply, Script, Step},
    config::WorkerConfig,
    exec::{ExecutionManager, SjRelay},
    session_store::StoreThread,
    store::{Accept, WorkerStore},
};
use rustix::process::{Pid, Signal, kill_process};
use serde_json::{Value, json};
use std::{
    collections::{HashMap, HashSet},
    fs,
    path::PathBuf,
    time::Duration,
};
use tempfile::TempDir;
use tokio::{sync::mpsc, time::timeout};
use uuid::Uuid;

#[path = "support/process_guard.rs"]
mod process_guard;
use process_guard::ProcessGuard;

use crate::opencode;
use opencode::{Fake, find, path_of};

const WAIT: Duration = Duration::from_secs(20);

fn ready() -> Script {
    Script::from_capture("start_stream", None)
        .with_canterlot_mcp("connected")
        .with_recorded_models()
}

struct Env {
    guard: ProcessGuard,
    fake: Option<Fake>,
    config: WorkerConfig,
    root: TempDir,
    work: PathBuf,
    thread: Option<StoreThread>,
    manager: Option<ExecutionManager>,
    runtime: TempDir,
    relay: mpsc::Receiver<SjRelay>,
    bodies: Vec<Body>,
    seen: HashSet<(Uuid, u64)>,
    committed: HashMap<Uuid, u64>,
    execution: Uuid,
    conversation: Uuid,
}

impl Drop for Env {
    fn drop(&mut self) {
        drop(self.manager.take());
    }
}

fn worker_toml(root: &std::path::Path, work: &std::path::Path, table: &str) -> String {
    let id = Uuid::now_v7();
    format!(
        r#"
hub_url = "https://hub.test"
ca_cert = "{root}/ca.pem"
token_file = "{root}/token"
machine_id = "{id}"
installation_id = "{id}"
restore_generation = "{id}"
data_dir = "{root}/store"

[execution]
allowed_workdir_roots = ["{work}"]
supervisor_exe = "{exe}"
spawn_timeout = "10s"

[execution.supervisor]
stop_grace = "1s"
stop_retry = "200ms"

{table}
"#,
        root = root.display(),
        work = work.display(),
        exe = env!("CARGO_BIN_EXE_canterlot-worker"),
    )
}

impl Env {
    async fn new(script: Option<Script>) -> Self {
        Self::with_fake(script.map(Fake::new)).await
    }

    async fn with_fake(fake: Option<Fake>) -> Self {
        let root = TempDir::new().unwrap();
        let work = root.path().join("work");
        fs::create_dir(&work).unwrap();
        let table = fake.as_ref().map_or(String::new(), |fake| {
            format!(
                "[opencode]\nexecutable = \"{}\"\nowner_config = \"{}\"\n",
                fake.exe.display(),
                root.path().join("owner-config").display()
            )
        });
        let config: WorkerConfig =
            toml::from_str(&worker_toml(root.path(), &work, &table)).unwrap();
        let thread = StoreThread::new(WorkerStore::open(&root.path().join("store")).unwrap());
        let (sender, relay) = mpsc::channel(64);
        let runtime = tempfile::Builder::new()
            .prefix("cl-rt-")
            .tempdir_in("/tmp")
            .unwrap();
        let manager = ExecutionManager::new_with_runtime_dir(
            config.execution.clone(),
            thread.client(),
            sender,
            Some(runtime.path().to_path_buf()),
        );
        manager.configure_adapters(
            config.claude_code.clone(),
            config.codex.clone(),
            config.opencode.clone(),
            config.pi.clone(),
        );
        Self {
            guard: ProcessGuard::new(root.path()),
            fake,
            config,
            root,
            work,
            thread: Some(thread),
            manager: Some(manager),
            runtime,
            relay,
            bodies: Vec::new(),
            seen: HashSet::new(),
            committed: HashMap::new(),
            execution: Uuid::now_v7(),
            conversation: Uuid::now_v7(),
        }
    }

    // Служба умирает и поднимается заново, сопровождение остаётся.
    async fn restart_worker(&mut self) {
        self.manager.take().unwrap().shutdown().await;
        self.thread.take().unwrap().close().await.unwrap();
        let thread = StoreThread::new(WorkerStore::open(&self.root.path().join("store")).unwrap());
        let (sender, relay) = mpsc::channel(64);
        let manager = ExecutionManager::new_with_runtime_dir(
            self.config.execution.clone(),
            thread.client(),
            sender,
            Some(self.runtime.path().to_path_buf()),
        );
        manager.configure_adapters(
            self.config.claude_code.clone(),
            self.config.codex.clone(),
            self.config.opencode.clone(),
            self.config.pi.clone(),
        );
        assert_eq!(
            manager.startup_verify().await.unwrap(),
            vec![self.execution]
        );
        self.thread = Some(thread);
        self.manager = Some(manager);
        self.relay = relay;
        self.manager().on_hub_session(self.committed.clone());
    }

    // Новое исполнение той же сессии. Каталог старого хаб отпускает, когда группа пуста; здесь
    // свой каталог хранилища: проверяется запуск адаптера, а не снятие `owner_lost`.
    async fn resume_as_new_execution(&mut self, script: Script, native: &str) {
        self.fake().rewrite(script);
        self.manager.take().unwrap().shutdown().await;
        self.thread.take().unwrap().close().await.unwrap();
        let store = self.root.path().join("store");
        fs::rename(&store, self.root.path().join("store-dead")).unwrap();
        let thread = StoreThread::new(WorkerStore::open(&store).unwrap());
        let (sender, relay) = mpsc::channel(64);
        let manager = ExecutionManager::new_with_runtime_dir(
            self.config.execution.clone(),
            thread.client(),
            sender,
            Some(self.runtime.path().to_path_buf()),
        );
        manager.configure_adapters(
            self.config.claude_code.clone(),
            self.config.codex.clone(),
            self.config.opencode.clone(),
            self.config.pi.clone(),
        );
        self.thread = Some(thread);
        self.manager = Some(manager);
        self.relay = relay;
        self.execution = Uuid::now_v7();
        self.seen.clear();
        self.committed.clear();
        self.manager().on_hub_session(self.committed.clone());
        let mut start = self.start_command("bypass");
        if let Some(Kind::StartExecution(start)) = start.kind.as_mut() {
            start.native_conversation_id = native.to_owned();
        }
        self.send(start).await;
    }

    fn fake(&self) -> &Fake {
        self.fake.as_ref().unwrap()
    }

    fn manager(&self) -> &ExecutionManager {
        self.manager.as_ref().unwrap()
    }

    fn command(&self, id: Uuid, kind: Kind) -> Command {
        Command {
            command_id: id.to_string(),
            dispatch_attempt: 1,
            execution_id: self.execution.to_string(),
            execution_generation: 1,
            kind: Some(kind),
        }
    }

    async fn send(&self, command: Command) {
        let copy = command.clone();
        let accept = self
            .thread
            .as_ref()
            .unwrap()
            .call(move |store| Ok(store.as_mut().unwrap().accept_command(&copy)?))
            .await
            .unwrap();
        assert!(matches!(accept, Accept::Stored { .. }), "{accept:?}");
        self.manager().handle(command, accept).await.unwrap();
    }

    fn start_command(&self, mode: &str) -> Command {
        self.command(
            Uuid::now_v7(),
            Kind::StartExecution(StartExecution {
                conversation_id: self.conversation.to_string(),
                harness: "opencode".into(),
                workdir: self.work.to_string_lossy().into_owned(),
                model: "fake/fake-1".into(),
                effort: "high".into(),
                permission_mode: mode.into(),
                instructions: Some(Instructions {
                    mode: "clean".into(),
                    ..Default::default()
                }),
                capabilities: vec!["pilot_v1".into(), "todo_v1".into(), "compact_v1".into()],
                ..Default::default()
            }),
        )
    }

    async fn start(&mut self, mode: &str) {
        self.manager().on_hub_session(self.committed.clone());
        self.send(self.start_command(mode)).await;
    }

    async fn deliver(&self, text: &str) -> Uuid {
        self.deliver_with(text, None).await
    }

    async fn deliver_with(&self, text: &str, settings: Option<SettingsOverride>) -> Uuid {
        let id = Uuid::now_v7();
        self.send(self.command(
            id,
            Kind::DeliverInput(DeliverInput {
                input_id: Uuid::now_v7().to_string(),
                conversation_id: self.conversation.to_string(),
                content: vec![ContentBlock {
                    block: Some(content_block::Block::Text(TextBlock { text: text.into() })),
                }],
                settings,
                merge_branches: Vec::new(),
                direct_owner_input: false,
            }),
        ))
        .await;
        id
    }

    /// Следующая пачка журнала; `false` — канал закрыт, больше ничего не придёт.
    async fn pump(&mut self) -> bool {
        match self.relay.recv().await {
            Some(batch) => {
                let mut last = 0;
                for record in batch.records {
                    last = last.max(record.seq);
                    if self.seen.insert((batch.journal_id, record.seq)) {
                        self.bodies.push(record.body.unwrap().body.unwrap());
                    }
                }
                let entry = self.committed.entry(batch.journal_id).or_default();
                *entry = (*entry).max(last);
                self.manager().on_sj_ack(batch.journal_id, last);
                true
            }
            None => false,
        }
    }

    // Молчание журнала до срока не конец: на старте адаптера супервизор ничего не отдаёт,
    // пока сервер не ответит, а под fsync соседей на общем диске это секунды.
    async fn wait(&mut self, what: &str, wanted: impl Fn(&[Body]) -> bool) {
        self.wait_within(WAIT, what, wanted).await;
    }

    async fn wait_within(&mut self, limit: Duration, what: &str, wanted: impl Fn(&[Body]) -> bool) {
        let outcome = timeout(limit, async {
            while !wanted(&self.bodies) {
                if !self.pump().await {
                    return false;
                }
            }
            true
        })
        .await;
        assert!(
            outcome.unwrap_or(false),
            "timed out waiting for: {what}; bodies: {:?}; logs: {}",
            self.bodies.iter().map(describe).collect::<Vec<_>>(),
            self.logs()
        );
    }

    fn logs(&self) -> String {
        let mut text = String::new();
        if let Ok(entries) = fs::read_dir(self.root.path().join("store/executions")) {
            for entry in entries.flatten() {
                text +=
                    &fs::read_to_string(entry.path().join("supervisor.log")).unwrap_or_default();
            }
        }
        text
    }

    async fn wait_running(&mut self) {
        self.wait_running_within(WAIT).await;
    }

    async fn wait_running_within(&mut self, limit: Duration) {
        self.wait_within(limit, "running", |bodies| {
            bodies
                .iter()
                .any(|body| matches!(body, Body::ExecutionState(f) if f.state == "running"))
        })
        .await;
    }

    async fn wait_finished(&mut self, command: Uuid) {
        self.wait("run finished", |bodies| {
            bodies.iter().any(|body| {
                matches!(body, Body::RunFinished(f) if f.input_command_id == command.to_string())
            })
        })
        .await;
    }

    fn exec_dir(&self) -> PathBuf {
        self.root
            .path()
            .join("store/executions")
            .join(self.execution.to_string())
    }

    fn decide(&self, request: &str, kind: &str, payload: &Value) -> Command {
        self.command(
            Uuid::now_v7(),
            Kind::DeliverDecision(DeliverDecision {
                request_id: request.to_owned(),
                decision_id: Uuid::now_v7().to_string(),
                generation: 1,
                kind: kind.to_owned(),
                decision_payload_json: payload.to_string().into_bytes(),
            }),
        )
    }

    async fn wait_request(&mut self) -> (String, Value) {
        self.wait("request opened", |bodies| {
            bodies
                .iter()
                .any(|body| matches!(body, Body::RequestOpened(_)))
        })
        .await;
        self.bodies
            .iter()
            .find_map(|body| match body {
                Body::RequestOpened(f) => Some((
                    f.request_id.clone(),
                    serde_json::from_slice(&f.payload_json).unwrap(),
                )),
                _ => None,
            })
            .unwrap()
    }

    fn replies(&self) -> Vec<Value> {
        self.fake()
            .requests()
            .into_iter()
            .filter(|request| path_of(request).ends_with("/reply"))
            .collect()
    }

    async fn stop(&mut self) {
        let stop = self.command(
            Uuid::now_v7(),
            Kind::StopExecution(StopExecution { force: false }),
        );
        self.send(stop).await;
        self.wait("closed", |bodies| {
            bodies
                .iter()
                .any(|body| matches!(body, Body::JournalClosed(_)))
        })
        .await;
    }
}

fn describe(body: &Body) -> String {
    match body {
        Body::ExecutionState(f) => format!("execution_state({},{})", f.state, f.outcome),
        Body::AcceptanceUnconfirmed(f) => format!("acceptance_unconfirmed({})", f.reason),
        Body::AdapterDiagnostic(f) => format!("adapter_diagnostic({})", f.event_type),
        Body::PhaseChanged(f) => format!("phase({})", f.phase),
        Body::BlockStarted(f) => format!("block_started({})", f.kind),
        Body::BlockFinal(_) => "block_final".into(),
        Body::BlockDelta(_) => "block_delta".into(),
        Body::RunFinished(_) => "run_finished".into(),
        Body::RequestOpened(f) => format!("request_opened({})", f.kind),
        Body::RequestClosed(f) => format!("request_closed({})", f.reason),
        Body::DecisionApplied(_) => "decision_applied".into(),
        Body::DecisionNotApplied(f) => format!("decision_not_applied({})", f.reason),
        Body::DecisionUnconfirmed(_) => "decision_unconfirmed".into(),
        Body::InputAccepted(_) => "input_accepted".into(),
        Body::InputRejected(f) => format!("input_rejected({})", f.reason),
        Body::JournalClosed(_) => "journal_closed".into(),
        _ => "other".into(),
    }
}

#[tokio::test]
async fn start_without_the_table_is_refused_by_the_worker() {
    let mut env = Env::new(None).await;
    env.start("bypass").await;
    let thread = env.thread.as_ref().unwrap();
    timeout(WAIT, async {
        loop {
            let rejected = thread
                .call(|store| {
                    Ok(store
                        .as_ref()
                        .unwrap()
                        .cj_records_from(1, usize::MAX)?
                        .into_iter()
                        .filter_map(|record| record.body.and_then(|body| body.body))
                        .any(|body| {
                            matches!(body, Body::CommandRejected(f) if f.reason == "harness_unavailable")
                        }))
                })
                .await
                .unwrap();
            if rejected {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("harness_unavailable");
    env.guard.cleanup();
}

#[tokio::test]
async fn start_execution_reaches_running_through_a_real_supervisor() {
    let mut script = ready();
    let prompt = script
        .steps
        .iter()
        .rposition(|step| step.expected_path().is_some())
        .unwrap();
    script.steps.truncate(prompt);
    let mut env = Env::new(Some(script)).await;
    env.start("bypass").await;
    env.wait_running().await;
    let spec = fs::read_to_string(env.exec_dir().join("spec.toml")).unwrap();
    assert!(spec.contains("[opencode]"), "{spec}");
    let requests = env.fake().requests();
    let create = find(&requests, "POST", "/api/session").expect("session.create");
    assert_eq!(
        create["body"]["location"]["directory"],
        env.work.to_str().unwrap()
    );
    assert_eq!(path_of(&requests[0]), "/api/event");
    assert_eq!(
        env.fake().boot()["env"]["OPENCODE_CONFIG_DIR"],
        env.exec_dir().join("opencode-config").to_str().unwrap()
    );
    env.stop().await;
    env.fake().wait_gone().await;
}

// Пока адаптер запускается, супервизор не отдаёт журнал вовсе: строка готовности, проверка
// версии и создание сессии идут внутри одного шага, и fsync соседних тестов на общем диске
// растягивает этот шаг на секунды. Молчание короче срока ожидания провалом не считается.
#[tokio::test]
async fn slow_server_start_within_the_deadline_still_reaches_running() {
    let mut script = ready();
    let prompt = script
        .steps
        .iter()
        .rposition(|step| step.expected_path().is_some())
        .unwrap();
    script.steps.truncate(prompt);
    // Дольше прежних 5 с тишины; срок ожидания сверх задержки тот же, что у остальных.
    let delay = Duration::from_secs(6);
    let mut env = Env::with_fake(Some(Fake::slow_serve(script, delay))).await;
    env.start("bypass").await;
    env.wait_running_within(WAIT + delay).await;
    env.stop().await;
    env.fake().wait_gone().await;
}

// Смена пресета идёт через настоящий супервизор: файл меняется, сервер тот же, а текст
// пресета не попадает ни в журнал сопровождения, ни в спеку на диске.
#[tokio::test]
async fn preset_change_through_the_supervisor_keeps_the_server_and_the_text_private() {
    let mut env = Env::new(Some(ready())).await;
    env.start("bypass").await;
    env.wait_running().await;
    let pids = env.fake().pids();
    let settings = SettingsOverride {
        instructions: Some(Instructions {
            mode: "preset".into(),
            text: "тайный текст пресета".into(),
            preset_id: Uuid::now_v7().to_string(),
            revision: 3,
            title: "Пресет".into(),
        }),
        ..Default::default()
    };
    let command = env.deliver_with("Привет", Some(settings)).await;
    env.wait_finished(command).await;
    let agents = env.exec_dir().join("opencode-config/AGENTS.md");
    assert_eq!(fs::read_to_string(agents).unwrap(), "тайный текст пресета");
    assert_eq!(env.fake().pids(), pids, "no restart");
    assert!(!env.logs().contains("тайный"));
    let spec = fs::read_to_string(env.exec_dir().join("spec.toml")).unwrap();
    assert!(!spec.contains("тайный"));
    env.stop().await;
    env.fake().wait_gone().await;
}

// Команда реле из конфигурации запуска — настоящий `mcp-relay` воркера, а брокер живёт в
// супервизоре: именно это соединение открывает сервер OpenCode. Реле запускает двойник
// сервера, как настоящий OpenCode: сокет обслуживает только дерево своего сопровождения.
#[tokio::test]
async fn relay_from_the_boot_config_reaches_the_broker_of_the_supervisor() {
    use tokio::io::AsyncBufReadExt as _;
    let (_replies, reply, script) = limits_mcp_call(json!(1));
    let mut env = Env::new(Some(script)).await;
    env.start("bypass").await;
    env.wait_running().await;
    let boot = env.fake().boot();
    let content: Value =
        serde_json::from_str(boot["env"]["OPENCODE_CONFIG_CONTENT"].as_str().unwrap()).unwrap();
    let server = &content["mcp"]["servers"]["canterlot"];
    assert_eq!(server["codemode"], false);
    // OpenCode запускает локальный сервер с его `environment`: там секрет сокета.
    assert!(
        server["environment"]
            .as_object()
            .unwrap()
            .contains_key("CANTERLOT_MCP_SECRET"),
        "{server}"
    );
    let mut line = String::new();
    timeout(WAIT, tokio::io::BufReader::new(reply).read_line(&mut line))
        .await
        .expect("the relay answers in time")
        .unwrap();
    let answer: Value = serde_json::from_str(&line)
        .unwrap_or_else(|_| panic!("the relay of the server must be served, got {line:?}"));
    assert_eq!(
        answer["result"]["content"][0]["text"],
        "no limit data yet in this session"
    );
    env.stop().await;
    env.fake().wait_gone().await;
}

fn limits_mcp_call(rpc_id: Value) -> (TempDir, tokio::net::unix::pipe::Receiver, Script) {
    let replies = TempDir::new().unwrap();
    let reply_to = replies.path().join("mcp-reply");
    assert!(
        std::process::Command::new("mkfifo")
            .arg(&reply_to)
            .status()
            .unwrap()
            .success()
    );
    // Канал открыт на чтение и запись: двойник пишет в него, не дожидаясь читателя.
    let reply = tokio::net::unix::pipe::OpenOptions::new()
        .read_write(true)
        .open_receiver(&reply_to)
        .unwrap();
    let mut script = ready();
    script.mcp_call = Some(canterlot_worker::adapter::opencode::replay::McpCall {
        request: json!({
            "jsonrpc": "2.0", "id": rpc_id, "method": "tools/call",
            "params": {"name": "canterlot_limits", "arguments": {}},
        }),
        reply_to,
    });
    (replies, reply, script)
}

// Подменяется только сетевой переход к диспетчеру. Авторизацию и выбор
// исполнения по токену по-прежнему проверяет сам хаб.
struct InProcessLimitsCaller {
    hub: canterlot_hub::grpc::HubGrpc,
    token: String,
    responses: mpsc::UnboundedSender<(
        canterlot_proto::worker::v1::AgentCallRequest,
        canterlot_proto::worker::v1::AgentCallResponse,
    )>,
}

#[async_trait::async_trait]
impl canterlot_worker::exec::AgentCaller for InProcessLimitsCaller {
    async fn call(
        &self,
        body: canterlot_proto::worker::v1::AgentCallRequest,
    ) -> Result<canterlot_proto::worker::v1::AgentCallResponse, tonic::Status> {
        use canterlot_proto::worker::v1::worker_data_server::WorkerData;

        let mut request = tonic::Request::new(body.clone());
        request.metadata_mut().insert(
            "authorization",
            format!("Bearer {}", self.token).parse().unwrap(),
        );
        let response = self.hub.agent_call(request).await?.into_inner();
        self.responses.send((body, response.clone())).unwrap();
        Ok(response)
    }
}

async fn seed_named_go_report(pool: &sqlx::PgPool, owner: Uuid, machine: Uuid) {
    sqlx::query(
        "with revisions as (
             insert into go_account_revisions(machine_id,account,revision)
             values ($2,'go-fresh',1),($2,'go-stale',1) returning *
         ), sources as (
             insert into go_profile_sources
                 (machine_id,account,profile_id,binding_revision,source_state,account_revision,
                  connection_id,restore_generation)
             select machine_id,account,gen_random_uuid(),gen_random_uuid(),'ready',revision,
                    gen_random_uuid(),restore_generation from revisions cross join installation
             returning *
         )
         insert into quota_pair_lifecycle
             (owner_id,provider,account,mode,origin,converted_at,confirmation_id,polling_machine_id)
         select $1,'opencode',account,'named','fresh',now(),gen_random_uuid(),machine_id
         from sources",
    )
    .bind(owner)
    .bind(machine)
    .execute(pool)
    .await
    .unwrap();
    // Триггер ставит время активации при вставке. Для замеров в прошлом
    // переносим начало той же активации без смены эпохи.
    sqlx::query(
        "update quota_pair_lifecycle set activation_established_at=now()-interval '1 day'
         where owner_id=$1",
    )
    .bind(owner)
    .execute(pool)
    .await
    .unwrap();

    // У свежей подписки короткое окно уже сброшено. У второй истёк
    // срок свежести всего замера, а причина сбоя оказалась неизвестной.
    sqlx::query(
        "with samples(account, age, rolling, weekly, monthly, failure) as (
             values ('go-fresh', interval '5 min', 20, 99, 40, 'wire_unauthorized'),
                    ('go-stale', interval '1 hour', 35, 25, 10, 'synthetic-internal-detail')
         ), readings as (
             insert into go_usage_snapshots
                 (id,owner_id,account,source_machine_id,connection_id,restore_generation,
                  profile_id,binding_revision,attempt,hub_started_at,worker_fetched_at,
                  hub_received_at,completion_boundary,rolling_status,rolling_percent,
                  rolling_resets_at,weekly_status,weekly_percent,weekly_resets_at,monthly_status,
                  monthly_percent,monthly_resets_at,poll_kind,activation_epoch,confirmation_id,
                  source_revision)
             select gen_random_uuid(),p.owner_id,p.account,s.machine_id,s.connection_id,
                    s.restore_generation,s.profile_id,s.binding_revision,1,now()-v.age,
                    now()-v.age+interval '1 min',now()-v.age+interval '1 min',0,
                    'ok',v.rolling,now()-v.age+interval '3 min',
                    case when v.weekly=99 then 'rate_limited' else 'ok' end,
                    v.weekly,now()+interval '1 day','ok',v.monthly,now()+interval '20 days',
                    'named',p.activation_epoch,p.confirmation_id,s.account_revision
             from quota_pair_lifecycle p
             join go_profile_sources s on s.machine_id=p.polling_machine_id and s.account=p.account
             join samples v on v.account=p.account
             where p.owner_id=$1
             returning *
         )
         insert into go_usage_poll_state
             (owner_id,account,source_machine_id,source_profile_id,source_binding_revision,
              latest_attempt,last_success_attempt,last_success_fetched_at,last_success_received_at,
              last_failure_at,last_failure_attempt,last_failure_code,attempt_provenance_attempt,
              attempt_poll_kind,attempt_activation_epoch,attempt_confirmation_id,
              attempt_source_revision)
         select owner_id,account,source_machine_id,profile_id,binding_revision,2,1,
                worker_fetched_at,hub_received_at,now()-interval '1 min',2,failure,2,
                'named',activation_epoch,confirmation_id,source_revision
         from readings join samples using (account)",
    )
    .bind(owner)
    .execute(pool)
    .await
    .unwrap();

    sqlx::query(
        "insert into provider_status(provider,level,url,fetched_at,expires_at,checked_at,changed_at)
         values('opencode','degraded','https://status.example.test',now(),
                now()+interval '1 hour',now(),now())",
    )
    .execute(pool)
    .await
    .unwrap();
}

#[tokio::test]
async fn authenticated_named_go_limits_reach_opencode_mcp() {
    use canterlot_hub::{config::HubTimers, grpc::HubGrpc, machines, testkit};
    use prost::Message as _;
    use std::sync::Arc;
    use tokio::io::AsyncBufReadExt as _;

    let pool = testkit::db().await;
    let (deps, _hub_dir) =
        testkit::test_app_deps(pool.clone(), testkit::test_http_config(), None).await;
    let owner = deps.installation.owner_id;
    let hub = HubGrpc::new(
        pool.clone(),
        deps.registry,
        deps.installation,
        HubTimers::default(),
    );
    let machine = machines::add(&pool, owner, "synthetic-go-reader")
        .await
        .unwrap();
    seed_named_go_report(&pool, owner, machine.machine_id).await;

    let rpc_id = json!("named-go-limits");
    let (_replies, reply, script) = limits_mcp_call(rpc_id.clone());
    let mut env = Env::new(Some(script)).await;
    env.conversation = testkit::seed_conversation(&pool, owner, machine.machine_id).await;
    sqlx::query(
        "insert into executions(id,conversation_id,generation,state) values($1,$2,1,'running')",
    )
    .bind(env.execution)
    .bind(env.conversation)
    .execute(&pool)
    .await
    .unwrap();

    let (responses, mut observed) = mpsc::unbounded_channel();
    env.manager()
        .set_agent_caller(Some(Arc::new(InProcessLimitsCaller {
            hub,
            token: machine.token,
            responses,
        })));
    env.start("bypass").await;
    env.wait_running().await;
    let mut line = String::new();
    timeout(WAIT, tokio::io::BufReader::new(reply).read_line(&mut line))
        .await
        .expect("MCP reply timed out")
        .unwrap();
    env.stop().await;
    env.fake().wait_gone().await;

    let (request, response) = observed
        .try_recv()
        .expect("authenticated limits.report response");
    assert_eq!(request.execution_id, env.execution.to_string());
    assert_eq!(request.generation, 1);
    assert_eq!(request.tool, "limits.report");
    assert_eq!(
        serde_json::from_str::<Value>(&request.arguments_json).unwrap(),
        json!({"provider":"opencode"})
    );
    assert!(response.error_code.is_empty(), "{}", response.error_message);
    assert!(response.error_message.is_empty());

    // Размер protobuf-ответа с двумя строками для сравнения с лимитом канала.
    let bytes = response.encoded_len();
    assert!(
        bytes <= canterlot_proto::limits::MAX_MESSAGE_BYTES,
        "{bytes} bytes"
    );
    let report: Value = serde_json::from_str(&response.result_json).unwrap();
    let text = report["text"].as_str().unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(&line).unwrap(),
        json!({"jsonrpc":"2.0","id":rpc_id,"result":{"content":[{"type":"text","text":text}]}})
    );

    let mut accounts = text.lines().filter(|line| line.starts_with("Go · "));
    for (account, historical, remaining, failure) in [
        (
            "go-fresh",
            [true, false, false],
            [80, 1, 60],
            "unauthorized",
        ),
        ("go-stale", [true; 3], [65, 75, 90], "unavailable"),
    ] {
        let line = accounts.next().expect("named Go account");
        assert!(line.starts_with(&format!("Go · {account}: ")), "{line}");
        let reading = report["providers"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["account"] == account)
            .unwrap();
        // Оба замера сохранены после сбоя. Срок сброса прошёл только у коротких окон.
        for (((label, key, reset), historical), remaining) in [
            ("five-hour", "five_hour", "reset already passed at"),
            ("weekly", "weekly", "reset at"),
            ("monthly", "monthly", "reset at"),
        ]
        .into_iter()
        .zip(historical)
        .zip(remaining)
        {
            let at = reading["subscription"][key]["resets_at"].as_str().unwrap();
            let history = if historical { " (historical)" } else { "" };
            assert!(
                line.contains(&format!(
                    "{label} window had {remaining}% remaining{history}, {reset} {at}"
                )),
                "{line}"
            );
        }
        let fresh = account == "go-fresh";
        assert_eq!(line.contains(", rate limited"), fresh, "{line}");
        assert_eq!(
            line.matches("at the average pace").count(),
            if fresh { 2 } else { 0 },
            "{line}"
        );
        let subscription = &reading["subscription"];
        let observed_at = subscription["observed_at"].as_str().unwrap();
        let failure_at = subscription["last_failure_at"].as_str().unwrap();
        assert!(
            line.contains(&format!("observed at {observed_at}")),
            "{line}"
        );
        assert!(
            line.contains(&format!("refresh failed at {failure_at} ({failure})")),
            "{line}"
        );
        assert!(line.contains("last good reading retained"), "{line}");
    }
    assert!(accounts.next().is_none(), "{text}");
    assert_eq!(
        text.matches("OpenCode status: degraded performance")
            .count(),
        1,
        "{text}"
    );
    for private in [
        "synthetic-go-reader",
        &machine.machine_id.to_string(),
        "wire_unauthorized",
        "synthetic-internal-detail",
    ] {
        assert!(
            !line.contains(private),
            "internal metadata in the MCP reply"
        );
    }
}

fn recorded(scenario: &str) -> Script {
    Script::from_capture("recovery", Some(scenario))
        .with_canterlot_mcp("connected")
        .with_recorded_models()
        .with_recorded_agents()
}

// Картинка из результата инструмента проходит подготовку супервизора: копия в каталоге
// исполнения, тип по сигнатуре, байты не в журнале.
#[tokio::test]
async fn picture_the_agent_read_reaches_the_media_directory() {
    let mut env = Env::new(Some(recorded("image_read"))).await;
    env.start("bypass").await;
    env.wait_running().await;
    let command = env.deliver("look").await;
    env.wait_finished(command).await;
    let media = env.exec_dir().join("media");
    let deadline = std::time::Instant::now() + WAIT;
    let copy = loop {
        let found = fs::read_dir(&media)
            .into_iter()
            .flatten()
            .flatten()
            .find(|entry| !entry.file_name().to_string_lossy().starts_with('.'));
        if let Some(found) = found {
            break found.path();
        }
        assert!(std::time::Instant::now() < deadline, "{}", env.logs());
        tokio::time::sleep(Duration::from_millis(20)).await;
    };
    assert!(fs::read(copy).unwrap().starts_with(b"\x89PNG"));
    assert!(!env.logs().contains("iVBORw0KGgo"));
    env.stop().await;
    env.fake().wait_gone().await;
}

// Длинный вывод инструмента с кириллицей: дельты режутся по границам букв, а хаб собирает
// из них тот же текст, что в контрольной сумме финала.
#[tokio::test]
async fn long_tool_output_survives_the_block_limits() {
    let text = "вывод команды\n".repeat(16 * 1024);
    let mut script = Script::from_capture("tools", None)
        .with_canterlot_mcp("connected")
        .with_recorded_models()
        .with_recorded_agents();
    let event = script
        .steps
        .iter_mut()
        .filter_map(|step| match step {
            Step::Emit { events } => Some(events),
            _ => None,
        })
        .flatten()
        .find(|event| event["type"] == "session.tool.success")
        .unwrap();
    // Запись настоящая, заменён только текст результата: столько в захвате нет.
    event["data"]["content"] = json!([{"type": "text", "text": text}]);
    let mut env = Env::new(Some(script)).await;
    env.start("bypass").await;
    env.wait_running().await;
    let command = env.deliver("x").await;
    env.wait_finished(command).await;
    let block = env
        .bodies
        .iter()
        .find_map(|body| match body {
            Body::BlockFinal(block) if block.text_omitted => Some(block.block_id.clone()),
            _ => None,
        })
        .expect("omitted final");
    let joined: String = env
        .bodies
        .iter()
        .filter_map(|body| match body {
            Body::BlockDelta(delta) if delta.block_id == block => Some(delta.append.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(joined, text);
    env.stop().await;
    env.fake().wait_gone().await;
}

/// Что собрал бы хаб из журнала: один старт и один финал на блок, дельты равны финалу.
fn assert_each_block_once(bodies: &[Body]) -> Vec<String> {
    let mut started: HashMap<&str, usize> = HashMap::new();
    let mut deltas: HashMap<&str, String> = HashMap::new();
    let mut finals: HashMap<&str, Vec<&str>> = HashMap::new();
    for body in bodies {
        match body {
            Body::BlockStarted(block) => *started.entry(&block.block_id).or_default() += 1,
            Body::BlockDelta(block) => deltas
                .entry(&block.block_id)
                .or_default()
                .push_str(&block.append),
            Body::BlockFinal(block) => finals.entry(&block.block_id).or_default().push(&block.text),
            _ => {}
        }
    }
    let mut texts = Vec::new();
    for (id, count) in &started {
        assert_eq!(*count, 1, "{id}");
        let last = finals.get(id).expect("block without a final");
        assert_eq!(last.len(), 1, "{id}: {last:?}");
        if let Some(streamed) = deltas.get(id) {
            assert_eq!(streamed, last[0], "{id}");
        }
        texts.push(last[0].to_owned());
    }
    texts.sort();
    texts
}

fn prompts(env: &Env) -> usize {
    env.fake()
        .requests()
        .iter()
        .filter(|request| request["method"] == "POST" && path_of(request).ends_with("/prompt"))
        .count()
}

// Вызов команды несёт вход, а не только команду: папка и описание видны и после разрыва.
fn cut_midturn_blocks(blocks: &[String]) {
    let call: Value = serde_json::from_str(&blocks[0]).expect("the shell call keeps its input");
    assert_eq!(call["command"], "echo из разрыва");
    assert_eq!(call["description"], "x");
    assert!(
        call["cwd"].as_str().is_some_and(|dir| !dir.is_empty()),
        "the working directory is in the call"
    );
    assert_eq!(
        &blocks[1..],
        ["думаю ", "из разрыва\n", "первый кусок", "после разрыва"]
    );
}

// Разрыв потока под настоящим супервизором: журнал получает каждый блок один раз.
#[tokio::test]
async fn stream_cut_through_the_supervisor_keeps_every_block_once() {
    let mut env = Env::new(Some(recorded("cut_midturn"))).await;
    env.start("bypass").await;
    env.wait_running().await;
    let command = env.deliver("начни").await;
    env.wait_finished(command).await;
    cut_midturn_blocks(&assert_each_block_once(&env.bodies));
    assert_eq!(prompts(&env), 1);
    env.stop().await;
    env.fake().wait_gone().await;
}

// Перезапуск воркера не задевает сопровождение: тот же сервер, ход доходит до конца, журнал
// докатывается без повторов, а ввод ушёл один раз.
#[tokio::test]
async fn worker_restart_keeps_the_server_and_every_block_once() {
    let mut env = Env::new(Some(recorded("cut_midturn"))).await;
    env.start("bypass").await;
    env.wait_running().await;
    let pids = env.fake().pids();
    let command = env.deliver("начни").await;
    env.wait("first block", |bodies| {
        bodies
            .iter()
            .any(|body| matches!(body, Body::BlockStarted(_)))
    })
    .await;
    env.restart_worker().await;
    env.wait_finished(command).await;
    assert_eq!(env.fake().pids(), pids, "the same server");
    cut_midturn_blocks(&assert_each_block_once(&env.bodies));
    assert_eq!(prompts(&env), 1);
    env.stop().await;
    env.fake().wait_gone().await;
}

fn parent_of(pid: u32) -> u32 {
    let stat = fs::read_to_string(format!("/proc/{pid}/stat")).unwrap();
    stat[stat.rfind(')').unwrap() + 2..]
        .split_whitespace()
        .nth(1)
        .unwrap()
        .parse()
        .unwrap()
}

// Смерть супервизора: сервер уходит по stdin, а новое исполнение той же сессии находит в
// проекции всё, что журнал не получил, и закрывает оборванный вызов. Ввод не повторяется.
#[tokio::test]
async fn supervisor_crash_loses_no_block_and_sends_no_prompt_again() {
    let first = Script::first_boot("recovery", Some("eof_mid_tool"))
        .with_canterlot_mcp("connected")
        .with_recorded_models()
        .with_recorded_agents();
    let mut env = Env::new(Some(first)).await;
    env.start("bypass").await;
    env.wait_running().await;
    let command = env.deliver("запусти").await;
    env.wait("tool call", |bodies| {
        bodies.iter().any(|body| {
            matches!(
                body,
                Body::BlockStarted(block) if block.kind == "tool_call"
            )
        })
    })
    .await;
    let server = env.fake().pids()[0];
    let supervisor = parent_of(server);
    kill_process(
        Pid::from_raw(i32::try_from(supervisor).unwrap()).unwrap(),
        Signal::KILL,
    )
    .unwrap();
    env.fake().wait_gone().await;
    let before = env.bodies.clone();
    assert!(
        !before
            .iter()
            .any(|body| matches!(body, Body::RunFinished(_))),
        "the turn never ended"
    );
    let native = before
        .iter()
        .find_map(|body| match body {
            Body::ExecutionState(fact) if !fact.native_conversation_id.is_empty() => {
                Some(fact.native_conversation_id.clone())
            }
            _ => None,
        })
        .unwrap();
    // Запись знает свой идентификатор сессии, а этот создал адаптер.
    let text = serde_json::to_string(&recorded("eof_mid_tool")).unwrap();
    let mut resume: Script =
        serde_json::from_str(&text.replace("ses_0190cafe000070008000000000000001", &native))
            .unwrap();
    resume.set_route(
        "PATCH",
        &format!("/api/session/{native}"),
        vec![Reply {
            status: 204,
            ..Default::default()
        }],
    );
    resume.set_route(
        "POST",
        &format!("/api/session/{native}/model"),
        vec![Reply {
            status: 204,
            ..Default::default()
        }],
    );
    env.resume_as_new_execution(resume, &native).await;
    env.wait_running().await;
    env.wait("orphan closed", |bodies| {
        bodies.iter().any(|body| {
            matches!(
                body,
                Body::BlockFinal(block) if block.summary.ends_with(", interrupted")
            )
        })
    })
    .await;
    let texts: Vec<String> = env
        .bodies
        .iter()
        .filter_map(|body| match body {
            Body::BlockFinal(block) => Some(block.text.clone()),
            _ => None,
        })
        .collect();
    assert!(texts.iter().any(|text| text == "до команды"), "{texts:?}");
    assert_eq!(prompts(&env), 1, "{command}");
    env.stop().await;
    env.fake().wait_gone().await;
}

// Смерть супервизора закрывает stdin, и сервер уходит сам.
#[tokio::test]
async fn dead_supervisor_releases_the_server_through_the_stdin_lease() {
    let mut script = ready();
    let prompt = script
        .steps
        .iter()
        .rposition(|step| step.expected_path().is_some())
        .unwrap();
    script.steps.truncate(prompt);
    let mut env = Env::new(Some(script)).await;
    env.start("bypass").await;
    env.wait_running().await;
    assert!(!env.fake().pids().is_empty());
    for member in env.guard.members() {
        kill_process(
            Pid::from_raw(i32::try_from(member.0).unwrap()).unwrap(),
            Signal::KILL,
        )
        .unwrap();
    }
    env.fake().wait_gone().await;
}

// Сквозной ход по боевому пути: start_execution, ввод на кириллице, блоки и конец хода.
#[tokio::test]
async fn start_execution_to_a_finished_turn() {
    let mut env = Env::new(Some(ready())).await;
    env.start("bypass").await;
    env.wait_running().await;
    let input = env.deliver("Скажи привет").await;
    env.wait_finished(input).await;
    let text: Vec<_> = env
        .bodies
        .iter()
        .filter_map(|body| match body {
            Body::BlockFinal(f) if f.text == "Hello world" => Some(f.block_id.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(
        text.len(),
        1,
        "{:?}",
        env.bodies.iter().map(describe).collect::<Vec<_>>()
    );
    assert!(
        env.bodies.iter().any(
            |body| matches!(body, Body::InputAccepted(f) if f.command_id == input.to_string())
        )
    );
    let Some(Body::RunFinished(run)) = env
        .bodies
        .iter()
        .find(|body| matches!(body, Body::RunFinished(_)))
    else {
        unreachable!();
    };
    assert_eq!(run.usage[0].model, "fake/fake-1");
    assert_eq!(run.usage[0].agent, "orchestrator");
    assert_eq!(run.usage[0].input_tokens, 70);
    assert_eq!(run.usage[0].output_tokens, 20);
    assert_eq!(run.usage[0].cache_read_tokens, 30);
    assert_eq!(run.context_tokens, 100);
    assert_eq!(run.context_window_tokens, 200_000);
    let requests = env.fake().requests();
    let prompt = find(&requests, "POST", "/prompt").unwrap();
    assert_eq!(prompt["body"]["text"], "Скажи привет");
    assert_eq!(prompt["body"]["delivery"], "queue");
    env.stop().await;
    env.fake().wait_gone().await;
}

// Инструменты по боевому пути: блоки, статус выхода и пометка в журнале.
#[tokio::test]
async fn tools_reach_the_journal_with_exit_status_and_mark() {
    let script = Script::from_capture("tools", None)
        .with_canterlot_mcp("connected")
        .with_recorded_models()
        .with_recorded_agents();
    let mut env = Env::new(Some(script)).await;
    env.start("owner").await;
    env.wait_running().await;
    let input = env.deliver("run tools").await;
    env.wait_finished(input).await;
    let tools: Vec<_> = env
        .bodies
        .iter()
        .filter_map(|body| match body {
            Body::BlockStarted(f) if f.kind == "tool_call" => Some(f),
            _ => None,
        })
        .collect();
    assert_eq!(tools.len(), 7);
    // Начало уходит по готовности входа без пометки: время честное.
    assert!(tools.iter().all(|tool| tool.approved_by.is_empty()));
    let results: Vec<_> = env
        .bodies
        .iter()
        .filter_map(|body| match body {
            Body::BlockStarted(f) if f.kind == "tool_result" => Some(f),
            _ => None,
        })
        .collect();
    assert_eq!(results.len(), 7);
    assert!(results.iter().all(|tool| tool.approved_by == "cli_policy"));
    assert!(env.bodies.iter().any(|body| matches!(
        body,
        Body::BlockFinal(f) if f.summary == "shell: exit 3, exit 3"
    )));
    env.stop().await;
    env.fake().wait_gone().await;
}

// Субагенты по боевому пути: дорожки потомков в журнале, расход под именем агента,
// фоновый потомок живёт дольше периода родителя.
#[tokio::test]
async fn subagent_blocks_reach_the_journal_in_their_lanes() {
    let script = Script::from_capture("subagent", None)
        .with_canterlot_mcp("connected")
        .with_recorded_models()
        .with_recorded_agents();
    let mut env = Env::new(Some(script)).await;
    env.start("bypass").await;
    env.wait_running().await;
    let input = env.deliver("delegate").await;
    env.wait("the run after the background child", |bodies| {
        bodies
            .iter()
            .filter(|body| matches!(body, Body::RunFinished(_)))
            .count()
            >= 2
    })
    .await;
    let blocks: Vec<_> = env
        .bodies
        .iter()
        .filter_map(|body| match body {
            Body::BlockStarted(fact) => Some(fact),
            _ => None,
        })
        .collect();
    let calls: Vec<_> = blocks
        .iter()
        .filter(|block| block.tool_name == "subagent")
        .collect();
    assert_eq!(calls.len(), 2);
    let lane = |agent: &str| -> Vec<_> {
        blocks
            .iter()
            .filter(|block| block.agent == agent && block.kind != "tool_result")
            .collect()
    };
    assert_eq!(lane("general").len(), 3, "reasoning, shell, text");
    assert!(
        lane("general")
            .iter()
            .all(|block| block.parent_block_id == calls[0].block_id)
    );
    assert_eq!(lane("explore").len(), 1);
    assert_eq!(lane("explore")[0].parent_block_id, calls[1].block_id);
    let first = env
        .bodies
        .iter()
        .find_map(|body| match body {
            Body::RunFinished(fact) if fact.input_command_id == input.to_string() => Some(fact),
            _ => None,
        })
        .unwrap();
    let general = first
        .usage
        .iter()
        .find(|line| line.agent == "general")
        .expect("usage of the child");
    assert_eq!(general.input_tokens, 140);
    env.stop().await;
    env.fake().wait_gone().await;
}

// Список задач по боевому пути: запись журнала с отменённым пунктом и включённый флаг.
#[tokio::test]
async fn todo_list_reaches_the_journal_and_the_flag_reaches_the_server() {
    let script = Script::from_capture("todo", None)
        .with_canterlot_mcp("connected")
        .with_recorded_models()
        .with_recorded_agents();
    let mut env = Env::new(Some(script)).await;
    env.start("bypass").await;
    env.wait_running().await;
    let input = env.deliver("plan").await;
    env.wait_finished(input).await;
    let lists: Vec<_> = env
        .bodies
        .iter()
        .filter_map(|body| match body {
            Body::TodoUpdated(fact) => Some(fact),
            _ => None,
        })
        .collect();
    assert_eq!(lists.len(), 2, "{}", env.logs());
    assert_eq!(lists[1].lane_block_id, "");
    assert_eq!(
        lists[1].items[1].status,
        canterlot_proto::worker::v1::TodoStatus::Cancelled as i32
    );
    let boot = env.fake().boot();
    let config: Value =
        serde_json::from_str(boot["env"]["OPENCODE_CONFIG_CONTENT"].as_str().unwrap()).unwrap();
    assert_eq!(config["experimental"]["todo"], true);
    env.stop().await;
    env.fake().wait_gone().await;
}

// Застрявшая сессия по боевому пути: факт в журнале, команда сжатия, итог, ввод один раз.
#[tokio::test]
async fn stuck_session_and_compaction_go_through_the_supervisor() {
    let script = opencode::stuck_compaction_script();
    let mut env = Env::new(Some(script)).await;
    env.start("bypass").await;
    env.wait_running().await;
    let one = env.deliver("one").await;
    env.wait_finished(one).await;
    assert!(
        !env.bodies
            .iter()
            .any(|body| matches!(body, Body::SessionStuck(_)))
    );
    let two = env.deliver("two").await;
    env.wait_finished(two).await;
    env.wait("stuck fact", |bodies| {
        bodies
            .iter()
            .any(|body| matches!(body, Body::SessionStuck(_)))
    })
    .await;
    let diagnostics: Vec<_> = env
        .bodies
        .iter()
        .filter_map(|body| match body {
            Body::AdapterDiagnostic(fact) => Some(fact.event_type.clone()),
            _ => None,
        })
        .collect();
    assert!(
        diagnostics
            .iter()
            .any(|kind| kind == "provider_invalid_request")
    );
    assert!(diagnostics.iter().any(|kind| kind == "session_stuck"));
    let command = Uuid::now_v7();
    env.send(env.command(command, Kind::CompactSession(CompactSession {})))
        .await;
    env.wait("compaction finished", |bodies| {
        bodies.iter().any(|body| {
            matches!(body, Body::CompactionStatus(fact)
                if fact.command_id == command.to_string()
                    && fact.state == CompactionState::Completed as i32)
        })
    })
    .await;
    let three = env.deliver("three").await;
    env.wait_finished(three).await;
    assert_eq!(prompts(&env), 3);
    assert!(!env.logs().contains("invalid parameters"));
    env.stop().await;
    env.fake().wait_gone().await;
}

// Команда сжатия посреди хода: сервер её не видит, владелец получает итог.
#[tokio::test]
async fn compaction_during_a_turn_is_not_applicable() {
    let script = Script::from_capture("interrupt", None)
        .first_run()
        .with_canterlot_mcp("connected")
        .with_recorded_models()
        .with_recorded_agents();
    let mut env = Env::new(Some(script)).await;
    env.start("bypass").await;
    env.wait_running().await;
    let input = env.deliver("hang").await;
    env.wait("input accepted", |bodies| {
        bodies.iter().any(|body| {
            matches!(body, Body::InputAccepted(fact) if fact.command_id == input.to_string())
        })
    })
    .await;
    env.wait("run active", |bodies| {
        bodies
            .iter()
            .any(|body| matches!(body, Body::PhaseChanged(_)))
    })
    .await;
    let command = Uuid::now_v7();
    env.send(env.command(command, Kind::CompactSession(CompactSession {})))
        .await;
    env.wait("compaction refused", |bodies| {
        bodies.iter().any(|body| {
            matches!(body, Body::CompactionStatus(fact)
                if fact.state == CompactionState::NotApplicable as i32)
        })
    })
    .await;
    assert!(find(&env.fake().requests(), "POST", "/compact").is_none());
    env.stop().await;
    env.fake().wait_gone().await;
}

// Отказ запуска без текста разговора: владелец видит, на каком шаге остановилось.
#[tokio::test]
async fn failed_start_names_its_step_in_a_diagnostic() {
    let mut script = ready();
    for step in &mut script.steps {
        if let Step::Expect { path, reply, .. } = step
            && path == "/api/session"
        {
            reply.status = 500;
            reply.body = Some(json!({"_tag": "Internal"}));
        }
    }
    let mut env = Env::new(Some(script)).await;
    env.start("bypass").await;
    env.wait("failed execution", |bodies| {
        bodies
            .iter()
            .any(|body| matches!(body, Body::ExecutionState(fact) if fact.state == "failed"))
    })
    .await;
    assert!(env.bodies.iter().any(|body| matches!(
        body,
        Body::AdapterDiagnostic(fact)
            if fact.kind == "start_failed" && fact.event_type == "session_create_failed"
    )));
    env.fake().wait_gone().await;
}

fn permission_turn() -> Script {
    Script::from_capture("permissions", None)
        .first_run()
        .without_replies(404)
        .with_canterlot_mcp("connected")
        .with_recorded_models()
        .with_recorded_agents()
}

fn allow() -> Value {
    json!({"kind": "permission", "behavior": "allow", "message": null})
}

// Режим `ask` по боевому пути: карточка в журнале, решение владельца, один ответ серверу.
#[tokio::test]
async fn ask_reaches_the_owner_and_the_decision_goes_once() {
    let mut env = Env::new(Some(permission_turn())).await;
    env.start("ask").await;
    env.wait_running().await;
    let input = env.deliver("запусти").await;
    let (request, payload) = env.wait_request().await;
    assert_eq!(payload["command"], "echo one > one.txt");
    assert!(env.replies().is_empty());
    let decision = env.decide(&request, "permission", &allow());
    env.send(decision.clone()).await;
    env.wait("decision applied", |bodies| {
        bodies
            .iter()
            .any(|body| matches!(body, Body::DecisionApplied(_)))
    })
    .await;
    // Хаб не получил подтверждения и шлёт ту же команду ещё раз.
    let copy = decision.clone();
    let accept = env
        .thread
        .as_ref()
        .unwrap()
        .call(move |store| Ok(store.as_mut().unwrap().accept_command(&copy)?))
        .await
        .unwrap();
    assert!(matches!(accept, Accept::Duplicate), "{accept:?}");
    env.manager().handle(decision, accept).await.unwrap();
    // Другая команда с тем же запросом: второе решение владельца. Причина отказа зависит от
    // того, записал ли супервизор подтверждение хаба (раз в 500 мс): до записи он помнит
    // переданное решение (`already_transmitted`), после — отвеченный запрос уже забыт
    // (`request_closed`). Хабу обе значат одно: это решение не применено.
    let second = env.decide(&request, "permission", &allow());
    let Some(Kind::DeliverDecision(DeliverDecision {
        decision_id: second_id,
        ..
    })) = second.kind.clone()
    else {
        unreachable!()
    };
    env.send(second).await;
    env.wait("second decision refused", |bodies| {
        bodies.iter().any(|body| {
            matches!(body, Body::DecisionNotApplied(f)
                if f.decision_id == second_id
                    && (f.reason == "already_transmitted" || f.reason == "request_closed"))
        })
    })
    .await;
    env.wait_finished(input).await;
    let replies = env.replies();
    assert_eq!(replies.len(), 1, "{replies:?}");
    assert_eq!(replies[0]["body"], json!({"decision": "once"}));
    let applied: Vec<_> = env
        .bodies
        .iter()
        .filter_map(|body| match body {
            Body::DecisionApplied(f) => Some(f),
            _ => None,
        })
        .collect();
    assert_eq!(applied.len(), 1, "{applied:?}");
    assert_ne!(applied[0].decision_id, second_id);
    assert_eq!(applied[0].proof_kind, "opencode_reply_accepted");
    env.stop().await;
    env.fake().wait_gone().await;
}

// Карточка больше потолка журнала: владелец видит превью, решение идёт по настоящему запросу.
#[tokio::test]
async fn oversized_request_works_through_the_truncated_preview() {
    let mut script = permission_turn();
    let huge = "щ".repeat(300_000);
    for step in &mut script.steps {
        if let Step::Emit { events } = step {
            for event in events {
                if event["type"] == "permission.asked" {
                    event["data"]["action"] = "edit".into();
                    event["data"]["metadata"] = json!({"files": [
                        {"file": "большой.txt", "patch": huge, "status": "modified"},
                    ]});
                }
            }
        }
    }
    let mut env = Env::new(Some(script)).await;
    env.start("ask").await;
    env.wait_running().await;
    let input = env.deliver("правка").await;
    let (request, payload) = env.wait_request().await;
    assert_eq!(payload["truncated"], true);
    assert_eq!(payload["changes"][0]["path"], "большой.txt");
    assert!(payload["changes"][0]["diff"].as_str().unwrap().len() < huge.len());
    env.send(env.decide(&request, "permission", &allow())).await;
    env.wait_finished(input).await;
    assert_eq!(env.replies().len(), 1);
    env.stop().await;
    env.fake().wait_gone().await;
}

// Запрос, который супервизор не журналирует: отказ с текстом, ход идёт дальше.
#[tokio::test]
async fn request_the_journal_cannot_hold_is_refused_with_a_message() {
    let mut script = permission_turn();
    let long = format!("per_{}", "a".repeat(1100));
    for step in &mut script.steps {
        match step {
            Step::Emit { events } => {
                for event in events {
                    if event["type"] == "permission.asked" {
                        event["data"]["id"] = long.clone().into();
                    }
                }
            }
            Step::Expect { path, reply, .. } if path.ends_with("/reply") => {
                let session = path.split("/permission/").next().unwrap().to_owned();
                *path = format!("{session}/permission/{long}/reply");
                *reply = Reply {
                    status: 204,
                    ..Default::default()
                };
            }
            _ => {}
        }
    }
    let mut env = Env::new(Some(script)).await;
    env.start("ask").await;
    env.wait_running().await;
    let input = env.deliver("запусти").await;
    env.wait_finished(input).await;
    let replies = env.replies();
    assert_eq!(replies.len(), 1, "{replies:?}");
    assert_eq!(replies[0]["body"]["decision"], "reject");
    assert!(
        replies[0]["body"]["message"]
            .as_str()
            .is_some_and(|message| !message.is_empty())
    );
    assert!(
        !env.bodies
            .iter()
            .any(|body| matches!(body, Body::RequestOpened(_)))
    );
    env.stop().await;
    env.fake().wait_gone().await;
}

// Смена режима приходит с вводом хаба и уходит на сервер раньше него.
#[tokio::test]
async fn mode_change_from_the_hub_reaches_the_server_before_the_input() {
    let mut script = ready();
    let session = script
        .steps
        .iter()
        .find_map(|step| match step {
            Step::Expect { reply, .. } => reply
                .body
                .as_ref()
                .and_then(|body| body.pointer("/data/id"))
                .and_then(Value::as_str)
                .map(str::to_owned),
            _ => None,
        })
        .unwrap();
    script.set_route(
        "PATCH",
        &format!("/api/session/{session}"),
        vec![Reply {
            status: 204,
            ..Default::default()
        }],
    );
    let mut env = Env::new(Some(script)).await;
    env.start("bypass").await;
    env.wait_running().await;
    let input = env
        .deliver_with(
            "дальше только чтение",
            Some(SettingsOverride {
                permission_mode: "read_only".into(),
                ..Default::default()
            }),
        )
        .await;
    env.wait_finished(input).await;
    let requests = env.fake().requests();
    let rules = requests
        .iter()
        .position(|request| request["method"] == "PATCH")
        .expect("rules");
    let prompt = requests
        .iter()
        .position(|request| path_of(request).ends_with("/prompt"))
        .unwrap();
    assert!(rules < prompt, "{requests:?}");
    assert_eq!(requests[rules]["body"]["permissions"][0]["effect"], "deny");
    env.stop().await;
    env.fake().wait_gone().await;
}

fn question_turn() -> Script {
    Script::from_capture("question", None)
        .first_run()
        .without_replies(409)
        .with_canterlot_mcp("connected")
        .with_recorded_models()
        .with_recorded_agents()
}

fn answer() -> Value {
    json!({"kind": "question", "answers": {"q0": "Blue", "q1": ["A", "B"]}})
}

// Вопрос по боевому пути: карточка, ответ и фаза ожидания в журнале.
#[tokio::test]
async fn question_goes_through_the_supervisor_once() {
    let mut env = Env::new(Some(question_turn())).await;
    env.start("bypass").await;
    env.wait_running().await;
    let input = env.deliver("спроси").await;
    let (request, payload) = env.wait_request().await;
    assert_eq!(payload["questions"][1]["multi_select"], true);
    env.wait("awaiting answer", |bodies| {
        bodies
            .iter()
            .any(|body| matches!(body, Body::PhaseChanged(f) if f.phase == "awaiting_answer"))
    })
    .await;
    env.send(env.decide(&request, "question", &answer())).await;
    env.wait_finished(input).await;
    env.send(env.decide(&request, "question", &answer())).await;
    env.wait("second answer refused", |bodies| {
        bodies.iter().any(|body| {
            matches!(body, Body::DecisionNotApplied(f)
                if f.reason == "already_transmitted" || f.reason == "request_closed")
        })
    })
    .await;
    let replies = env.replies();
    assert_eq!(replies.len(), 1, "{replies:?}");
    assert_eq!(
        replies[0]["body"],
        json!({"answer": {"q0": "Blue", "q1": ["A", "B"]}})
    );
    env.stop().await;
    env.fake().wait_gone().await;
}

// Вопрос больше потолка журнала: подписи вариантов целы, ответ сверяется по ним.
#[tokio::test]
async fn oversized_question_keeps_labels_in_the_preview() {
    let mut script = question_turn();
    let huge = "щ".repeat(300_000);
    for step in &mut script.steps {
        if let Step::Emit { events } = step {
            for event in events {
                if event["type"] == "form.created" {
                    event["data"]["form"]["fields"][0]["description"] = huge.clone().into();
                }
            }
        }
    }
    let mut env = Env::new(Some(script)).await;
    env.start("bypass").await;
    env.wait_running().await;
    let input = env.deliver("спроси").await;
    let (request, payload) = env.wait_request().await;
    assert_eq!(payload["truncated"], true);
    assert_eq!(payload["questions"][0]["options"][0]["label"], "Blue");
    env.send(env.decide(&request, "question", &answer())).await;
    env.wait_finished(input).await;
    assert_eq!(env.replies().len(), 1);
    env.stop().await;
    env.fake().wait_gone().await;
}

fn session_id(script: &Script) -> String {
    script
        .steps
        .iter()
        .find_map(|step| match step {
            Step::Expect { reply, .. } => reply
                .body
                .as_ref()
                .and_then(|body| body.pointer("/data/id"))
                .and_then(Value::as_str)
                .map(str::to_owned),
            _ => None,
        })
        .unwrap()
}

fn interrupt_state(body: &Body, command: Uuid, wanted: InterruptState) -> bool {
    matches!(body, Body::InterruptStatus(f)
        if f.command_id == command.to_string() && f.state == i32::from(wanted))
}

// Прерывание по боевому пути: карточка закрыта, ход закончен, статус дошёл до конца.
#[tokio::test]
async fn interrupt_goes_through_the_supervisor() {
    let script = Script::from_capture("interrupt", None)
        .first_run()
        .with_canterlot_mcp("connected")
        .with_recorded_models()
        .with_recorded_agents();
    let mut env = Env::new(Some(script)).await;
    env.start("bypass").await;
    env.wait_running().await;
    let input = env.deliver("hang").await;
    env.wait("accepted", |bodies| {
        bodies
            .iter()
            .any(|body| matches!(body, Body::InputAccepted(_)))
    })
    .await;
    let stop = Uuid::now_v7();
    env.send(env.command(stop, Kind::Interrupt(Interrupt::default())))
        .await;
    env.wait("interrupt completed", |bodies| {
        bodies
            .iter()
            .any(|body| interrupt_state(body, stop, InterruptState::Completed))
    })
    .await;
    assert!(env.bodies.iter().any(|body| matches!(
        body,
        Body::RunFinished(f) if f.input_command_id == input.to_string()
    )));
    env.stop().await;
    env.fake().wait_gone().await;
}

/// Ход, затем запуск без ввода, который ждёт прерывания.
fn autonomous_script() -> Script {
    let mut script = Script::from_capture("start_stream", None)
        .with_canterlot_mcp("connected")
        .with_recorded_models();
    let session = session_id(&script);
    script.steps.push(Step::Stall { ms: 100 });
    script.steps.push(Step::Emit {
        events: vec![
            json!({"type": "session.execution.started", "data": {"sessionID": session}}),
            json!({"type": "session.step.started", "data": {
                "sessionID": session, "assistantMessageID": "msg_auto", "agent": "build",
                "model": {"id": "fake-1", "providerID": "fake"}}}),
            json!({"type": "session.step.ended", "data": {
                "sessionID": session, "assistantMessageID": "msg_auto", "finish": "stop",
                "tokens": {"input": 7, "output": 2, "reasoning": 0,
                           "cache": {"read": 0, "write": 0}}}}),
        ],
    });
    script.steps.push(Step::Expect {
        method: "POST".into(),
        path: format!("/api/session/{session}/interrupt"),
        reply: Reply {
            body: Some(json!({"interrupted": true})),
            ..Default::default()
        },
        bind: Default::default(),
    });
    script.steps.push(Step::Emit {
        events: vec![json!({"type": "session.execution.interrupted",
            "data": {"sessionID": session, "reason": "user"}})],
    });
    script
}

// Запуск без ввода тратит лимит: для супервизора он ход, значит его можно прервать, а
// следующий ввод ждёт его конца.
#[tokio::test]
async fn autonomous_run_is_a_turn_for_the_supervisor() {
    let mut env = Env::new(Some(autonomous_script())).await;
    env.start("bypass").await;
    env.wait_running().await;
    let input = env.deliver("первый").await;
    env.wait_finished(input).await;
    env.wait("second phase", |bodies| {
        bodies
            .iter()
            .filter(|body| matches!(body, Body::PhaseChanged(f) if f.phase == "generating"))
            .count()
            >= 2
    })
    .await;
    let stop = Uuid::now_v7();
    env.send(env.command(stop, Kind::Interrupt(Interrupt::default())))
        .await;
    env.wait("interrupt completed", |bodies| {
        bodies
            .iter()
            .any(|body| interrupt_state(body, stop, InterruptState::Completed))
    })
    .await;
    let finished: Vec<_> = env
        .bodies
        .iter()
        .filter_map(|body| match body {
            Body::RunFinished(f) => Some(f),
            _ => None,
        })
        .collect();
    assert_eq!(finished.len(), 2);
    assert_eq!(finished[1].input_command_id, input.to_string());
    assert!(!finished[0].adopted);
    assert!(finished[1].adopted);
    assert_eq!(finished[1].usage[0].input_tokens, 7);
    env.stop().await;
    env.fake().wait_gone().await;
}

// Смена модели и усилия с вводом хаба: запрос раньше ввода, в формате `Model.Ref`.
#[tokio::test]
async fn model_change_from_the_hub_reaches_the_server_before_the_input() {
    let mut script = ready();
    let session = session_id(&script);
    script.set_route(
        "POST",
        &format!("/api/session/{session}/model"),
        vec![Reply {
            status: 204,
            ..Default::default()
        }],
    );
    let mut env = Env::new(Some(script)).await;
    env.start("bypass").await;
    env.wait_running().await;
    let input = env
        .deliver_with(
            "другой моделью",
            Some(SettingsOverride {
                model: "opencode/flint-40b-free".into(),
                effort: "max".into(),
                ..Default::default()
            }),
        )
        .await;
    env.wait_finished(input).await;
    let requests = env.fake().requests();
    let model = requests
        .iter()
        .position(|request| request["method"] == "POST" && path_of(request).ends_with("/model"))
        .expect("model change");
    let prompt = requests
        .iter()
        .position(|request| path_of(request).ends_with("/prompt"))
        .unwrap();
    assert!(model < prompt, "{requests:?}");
    assert_eq!(
        requests[model]["body"],
        json!({"model": {"id": "flint-40b-free", "providerID": "opencode", "variant": "max"}})
    );
    env.stop().await;
    env.fake().wait_gone().await;
}
