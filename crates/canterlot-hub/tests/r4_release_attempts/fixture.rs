use std::{sync::Arc, time::Duration};

use canterlot_hub::{
    activity::{self, Thresholds},
    blocks,
    config::{ActivityConfig, SessionToolsConfig},
    delivery::dispatch::{DispatchOutcome, GateInputs, dispatch_next},
    executions, http,
    ingest::{Ingest, IngestOutcome, JournalKind},
    outbox::{self, CommandRow, HandOff},
    scheduler::Scheduler,
    session_tools::{self, Caller, ToolContext, ToolError, spawn_queue::QueueRow},
    testkit::{self, FakeSession, TestClient, TestResponse},
};
use canterlot_proto::worker::v1::{
    BlockFinal, BlockStarted, Command, CommandStored, ExecutionState, InputAccepted,
    InputTransmissionStarted, JournalOpened, JournalRecord, JournalRecords, RecordBody, RunEnd,
    RunFinished, command, control_down, record_body::Body,
};
use chrono::{DateTime, TimeDelta, Utc};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use sqlx::PgPool;
use uuid::Uuid;

const CAPABILITIES: &[&str] = &["pilot_v1", "instructions_v1", "session_tools_v1"];
const MODEL: &str = "opencode-go/beam-free";

pub(super) struct Fixture {
    pub pool: PgPool,
    pub parent: Caller,
    context: ToolContext,
    client: TestClient,
    scheduler: Scheduler,
    worker: FakeSession,
    _directory: tempfile::TempDir,
}

pub(super) struct Delegate {
    pub conversation: Uuid,
    pub execution: Uuid,
    pub generation: u64,
    pub start: Uuid,
    pub input: Uuid,
    pub input_command: Uuid,
    journal: Uuid,
    seq: u64,
}

pub(super) struct Turn {
    pub command: Uuid,
    pub attempt: u32,
}

pub(super) fn id(value: &Value, field: &str) -> Uuid {
    serde_json::from_value(value[field].clone())
        .unwrap_or_else(|error| panic!("invalid {field} in {value}: {error}"))
}

impl Fixture {
    pub async fn new(pool: PgPool, queue_by_pair: bool) -> Self {
        let (deps, directory) =
            testkit::test_app_deps(pool.clone(), testkit::test_http_config(), None).await;
        let owner = deps.installation.owner_id;
        let machine = Uuid::now_v7();
        let root = directory.path().to_str().unwrap();
        sqlx::query(
            "insert into machines(id,owner_id,name,availability,capabilities,allowed_roots,limits_ok)
             values($1,$2,'synthetic','available',$3,$4,true)",
        )
        .bind(machine)
        .bind(owner)
        .bind(CAPABILITIES.to_vec())
        .bind(json!([root]))
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query("insert into machine_credentials(machine_id,token_sha256) values($1,$2)")
            .bind(machine)
            .bind(Sha256::digest(machine.as_bytes()).as_slice())
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query(
            "insert into machine_harnesses(machine_id,harness,provider,title,permission_modes,models)
             values($1,'opencode','opencode','OpenCode','[\"bypass\"]',$2)",
        )
        .bind(machine)
        .bind(json!([{"id": MODEL, "title": "Synthetic", "efforts": ["medium"]}]))
        .execute(&pool)
        .await
        .unwrap();

        let parent = testkit::seed_conversation(&pool, owner, machine).await;
        sqlx::query(
            "update conversations set harness='opencode', model=$2, effort='medium',
               permission_mode='bypass', workdir=$3, memory_domain='personal' where id=$1",
        )
        .bind(parent)
        .bind(MODEL)
        .bind(root)
        .execute(&pool)
        .await
        .unwrap();
        let parallel = if queue_by_pair { 1 } else { 6 };
        sqlx::query("update owners set spawn_whitelist=$2,routing_policy=$3 where id=$1")
            .bind(owner)
            .bind(json!([{"harness": "opencode", "model": MODEL}]))
            .bind(json!({
                "task_types": {
                    "review": {
                        "title": "Review",
                        "candidates": [{"harness": "opencode", "model": MODEL, "effort": "medium"}]
                    }
                },
                "max_parallel": {(format!("opencode/{MODEL}")): parallel},
                "unlimited_models": [MODEL]
            }))
            .execute(&pool)
            .await
            .unwrap();

        let execution = executions::start(&pool, owner, parent, Uuid::now_v7())
            .await
            .unwrap();
        let config = SessionToolsConfig {
            spawn_stagger: Duration::ZERO,
            ..Default::default()
        };
        let scheduler = deps.scheduler.clone().with_session_tools(config.clone());
        let registry = deps.registry.clone();
        let worker = testkit::fake_session(&registry, machine, CAPABILITIES, true);
        let context = ToolContext {
            pool: pool.clone(),
            registry,
            config: Arc::new(config),
            memory: Default::default(),
            limits: Default::default(),
            settle: Default::default(),
            alarms_enabled: true,
            nudge_enabled: false,
            routing_enabled: true,
            routing_stale: Duration::from_secs(1800),
            routing_queue_horizon: Duration::from_secs(21600),
            spawn_queue: Default::default(),
            guards: Default::default(),
            dispatcher: None,
            cloud: None,
            shutdown: Default::default(),
        };
        Self {
            pool,
            parent: Caller {
                owner_id: owner,
                machine_id: machine,
                conversation_id: parent,
                execution_id: execution.execution_id,
                call_id: Uuid::now_v7(),
            },
            context,
            client: TestClient::in_process(http::router(http::AppState::new(deps))).as_owner(),
            scheduler,
            worker,
            _directory: directory,
        }
    }

    pub fn caller(&self) -> Caller {
        Caller {
            call_id: Uuid::now_v7(),
            ..self.parent
        }
    }

    pub async fn call_from(
        &self,
        caller: &Caller,
        tool: &str,
        args: Value,
    ) -> Result<Value, ToolError> {
        session_tools::call(&self.context, caller, tool, args).await
    }

    pub async fn call(&self, tool: &str, args: Value) -> Value {
        self.call_from(&self.caller(), tool, args)
            .await
            .unwrap_or_else(|error| panic!("{tool}: {error:?}"))
    }

    pub async fn add(&self, title: &str) -> Value {
        self.call("plan.add", json!({"tasks":[{"title":title}]}))
            .await["tasks"][0]
            .clone()
    }

    pub async fn task(&self, number: i32) -> Value {
        let answer = self.call("plan.list", json!({"number":number})).await;
        let [task] = answer["tasks"].as_array().unwrap().as_slice() else {
            panic!("expected one task: {answer}");
        };
        let owner = self
            .client
            .send(
                axum::http::Method::GET,
                &format!("/api/v1/plan?orchestrator={}", self.parent.conversation_id),
                None,
                None,
            )
            .await;
        assert_eq!(owner.status, 200, "{:?}", owner.body);
        let owner: Value = owner.json();
        assert_eq!(
            owner["tasks"]
                .as_array()
                .unwrap()
                .iter()
                .find(|row| row["number"] == number),
            Some(task),
            "owner board and plan.list differ"
        );
        task.clone()
    }

    pub async fn edits(&self, task: Uuid) -> Vec<Value> {
        sqlx::query_scalar(
            "select payload->'task' from events where kind='plan_task_changed'
             and payload->'task'->>'id'=$1 order by scope_seq",
        )
        .bind(task.to_string())
        .fetch_all(&self.pool)
        .await
        .unwrap()
    }

    pub fn spawn_args(number: i32, brief: &str) -> Value {
        json!({
            "route": {"task_type": "review"},
            "plan_task": number,
            "brief": brief,
            "isolated": false,
            "subscribe": false
        })
    }

    pub async fn spawn(&self, number: i32, brief: &str) -> Uuid {
        let reply = self
            .call("sessions.spawn", Self::spawn_args(number, brief))
            .await;
        assert_eq!(reply["status"], "started", "{reply}");
        assert_eq!(
            reply["plan_task"],
            json!({"number": number, "linked": true})
        );
        id(&reply, "session_id")
    }

    pub async fn queue(&self, queue: Uuid) -> QueueRow {
        sqlx::query_as("select * from spawn_queue where parent_id=$1 and id=$2")
            .bind(self.parent.conversation_id)
            .bind(queue)
            .fetch_one(&self.pool)
            .await
            .unwrap()
    }

    pub async fn queue_events(&self, queue: Uuid) -> Vec<String> {
        sqlx::query_scalar(
            "select payload->>'state' from events where conversation_id=$1
             and kind='spawn_queue_changed' and payload->>'id'=$2 order by scope_seq",
        )
        .bind(self.parent.conversation_id)
        .bind(queue.to_string())
        .fetch_all(&self.pool)
        .await
        .unwrap()
    }

    pub async fn starts(&self) -> Vec<(Uuid, Uuid, Uuid)> {
        sqlx::query_as(
            "select cmd.id,cmd.conversation_id,cmd.execution_id from commands cmd
             join conversations c on c.id=cmd.conversation_id
             where c.parent_conversation_id=$1 and cmd.kind='start_execution' order by cmd.id",
        )
        .bind(self.parent.conversation_id)
        .fetch_all(&self.pool)
        .await
        .unwrap()
    }

    pub async fn prepared(&self, conversation: Uuid) -> Delegate {
        let (start, execution, generation, input, input_command, state): (
            Uuid,
            Uuid,
            i64,
            Uuid,
            Uuid,
            String,
        ) = sqlx::query_as(
            "select cmd.id,e.id,e.generation,i.id,i.command_id,e.state from commands cmd
                 join executions e on e.id=cmd.execution_id
                 join inputs i on i.conversation_id=cmd.conversation_id
                 where cmd.conversation_id=$1 and cmd.kind='start_execution'",
        )
        .bind(conversation)
        .fetch_one(&self.pool)
        .await
        .unwrap();
        assert_eq!(state, "created");
        Delegate {
            conversation,
            execution,
            generation: generation.try_into().unwrap(),
            start,
            input,
            input_command,
            journal: Uuid::now_v7(),
            seq: 0,
        }
    }

    pub async fn hand_off(&mut self, id: Uuid) -> Command {
        let row: CommandRow = sqlx::query_as("select * from commands where id=$1")
            .bind(id)
            .fetch_one(&self.pool)
            .await
            .unwrap();
        let registry = &self.context.registry;
        let claim = outbox::claim_for_send_with_capabilities(
            &self.pool,
            &row,
            &registry.capabilities(row.machine_id),
        )
        .await
        .unwrap()
        .expect("the hub permits dispatch to the synthetic worker");
        assert!(claim.newly_claimed);
        let sender = registry.command_sender(row.machine_id).unwrap();
        let frame = outbox::to_proto_for_session(&claim.row, registry).unwrap();
        assert!(matches!(
            outbox::hand_off(&self.pool, &claim.row, frame, &sender, true).await,
            HandOff::Sent
        ));
        let Some(control_down::Msg::Command(frame)) = self.worker.commands.try_recv().unwrap().msg
        else {
            panic!("worker did not receive a command frame");
        };
        assert_eq!(frame.command_id, id.to_string());
        assert_eq!(
            frame.execution_id,
            claim.row.execution_id.unwrap().to_string()
        );
        assert_eq!(
            frame.execution_generation,
            claim.row.execution_generation.unwrap() as u64
        );
        assert!(self.worker.commands.try_recv().is_err());
        frame
    }

    pub async fn running(&mut self, delegate: &mut Delegate) {
        let frame = self.hand_off(delegate.start).await;
        let Some(command::Kind::StartExecution(start)) = frame.kind else {
            panic!("{frame:?}");
        };
        assert_eq!(start.conversation_id, delegate.conversation.to_string());
        assert_eq!(start.model, MODEL);
        assert_eq!(self.input_state(delegate).await, "queued");
        let facts = [
            Body::JournalOpened(JournalOpened {
                execution_id: delegate.execution.to_string(),
                generation: delegate.generation,
                supervisor_protocol_version: 1,
            }),
            delegate.status("starting", ""),
            delegate.status("running", ""),
        ];
        self.record(delegate, facts).await;
        assert_eq!(self.execution_state(delegate).await, "running");
    }

    pub async fn deliver(&mut self, delegate: &Delegate) -> Turn {
        let gate = GateInputs {
            machine_available: true,
            machine_reconciled: true,
            session_capabilities: CAPABILITIES
                .iter()
                .map(|value| (*value).to_owned())
                .collect(),
        };
        let outcome = dispatch_next(&self.pool, delegate.conversation, gate, Uuid::now_v7())
            .await
            .unwrap();
        let DispatchOutcome::Dispatched {
            input_id,
            command_id,
            attempt,
            machine_id,
            execution_id,
            generation,
        } = outcome
        else {
            panic!("expected dispatch of the spawn brief: {outcome:?}");
        };
        assert_eq!(input_id, delegate.input);
        assert_eq!(command_id, delegate.input_command);
        assert_eq!(execution_id, delegate.execution);
        assert_eq!(generation as u64, delegate.generation);
        assert_eq!(machine_id, self.parent.machine_id);
        assert_eq!(self.input_state(delegate).await, "dispatched");
        let frame = self.hand_off(command_id).await;
        let Some(command::Kind::DeliverInput(input)) = frame.kind else {
            panic!("{frame:?}");
        };
        assert_eq!(input.input_id, input_id.to_string());
        assert_eq!(input.conversation_id, delegate.conversation.to_string());
        assert_eq!(frame.dispatch_attempt, attempt as u32);
        assert_eq!(self.input_state(delegate).await, "dispatched");
        Turn {
            command: command_id,
            attempt: frame.dispatch_attempt,
        }
    }

    pub async fn input_state(&self, delegate: &Delegate) -> String {
        let (state, actual): (String, Option<Uuid>) = sqlx::query_as(
            "select state,command_id from inputs where id=$1 and conversation_id=$2",
        )
        .bind(delegate.input)
        .bind(delegate.conversation)
        .fetch_one(&self.pool)
        .await
        .unwrap();
        assert_eq!(actual, Some(delegate.input_command));
        state
    }

    pub async fn receipts(&self, delegate: &mut Delegate, turn: &Turn) {
        let at = self.clock().await.timestamp_millis() as u64;
        let command = turn.command.to_string();
        self.record(
            delegate,
            [Body::CommandStored(CommandStored {
                command_id: command.clone(),
                dispatch_attempt: turn.attempt,
                machine_time_ms: at,
            })],
        )
        .await;
        assert_eq!(self.input_state(delegate).await, "on_machine");

        self.record(
            delegate,
            [Body::TransmissionStarted(InputTransmissionStarted {
                command_id: command.clone(),
                dispatch_attempt: turn.attempt,
                machine_time_ms: at,
            })],
        )
        .await;
        assert_eq!(self.input_state(delegate).await, "transmitting");

        let accepted = self
            .record(
                delegate,
                [Body::InputAccepted(InputAccepted {
                    command_id: command,
                    dispatch_attempt: turn.attempt,
                    machine_time_ms: at,
                    fork_cut: None,
                })],
            )
            .await;
        assert_eq!(self.input_state(delegate).await, "accepted");
        self.replay(&accepted).await;
    }

    pub async fn report(&self, delegate: &mut Delegate, turn: &Turn, text: &str) -> Uuid {
        let block = Uuid::now_v7();
        let at = self.clock().await.timestamp_millis() as u64;
        let batch = self
            .record(
                delegate,
                [
                    Body::BlockStarted(BlockStarted {
                        block_id: block.to_string(),
                        kind: "text".into(),
                        input_command_id: turn.command.to_string(),
                        agent: "orchestrator".into(),
                        model: MODEL.into(),
                        main_assistant_text: true,
                        ..Default::default()
                    }),
                    Body::BlockFinal(BlockFinal {
                        block_id: block.to_string(),
                        rev: 1,
                        text: text.into(),
                        checksum: blocks::checksum(text),
                        ..Default::default()
                    }),
                    Body::RunFinished(RunFinished {
                        execution_id: delegate.execution.to_string(),
                        input_command_id: turn.command.to_string(),
                        duration_ms: 1000,
                        machine_time_ms: at,
                        end: RunEnd::Completed as i32,
                        ..Default::default()
                    }),
                ],
            )
            .await;
        self.replay(&batch).await;
        self.assert_report(delegate, turn, block, text).await;
        block
    }

    pub async fn assert_report(&self, delegate: &Delegate, turn: &Turn, block: Uuid, text: &str) {
        let matches: Vec<(Uuid, String, String, i32)> = sqlx::query_as(
            "select b.block_id,b.content,b.state,r.finish_count from runs r join blocks b
             on b.execution_id=r.execution_id and b.input_command_id=r.input_command_id
             where r.conversation_id=$1 and r.execution_id=$2 and r.input_command_id=$3
               and r.finished_at is not null and b.kind='text'",
        )
        .bind(delegate.conversation)
        .bind(delegate.execution)
        .bind(turn.command)
        .fetch_all(&self.pool)
        .await
        .unwrap();
        assert_eq!(matches, [(block, text.to_owned(), "final".into(), 1)]);
    }

    pub async fn settle(&self, delegate: &Delegate) -> DateTime<Utc> {
        // Время конца синтетического хода считается от его начала и записанной длительности.
        let (at, slot): (DateTime<Utc>, String) = sqlx::query_as(
            "select greatest(clock_timestamp(),r.finished_at,e.last_event_at),q.run_slot
             from runs r join executions e on e.id=r.execution_id
             join queue_state q on q.conversation_id=r.conversation_id
             where r.input_command_id=$1 and e.id=$2 and r.finished_at is not null",
        )
        .bind(delegate.input_command)
        .bind(delegate.execution)
        .fetch_one(&self.pool)
        .await
        .unwrap();
        assert_eq!(
            slot, "free",
            "the completed turn must release its input slot"
        );
        let quiet = TimeDelta::from_std(ActivityConfig::default().idle_quiet).unwrap();
        let quiet_at = at + quiet;
        self.refresh_at(delegate, at).await;
        self.refresh_at(delegate, quiet_at).await;
        quiet_at
    }

    pub async fn refresh_at(&self, delegate: &Delegate, now: DateTime<Utc>) {
        activity::refresh_with_metrics(
            &self.pool,
            delegate.conversation,
            now,
            &Thresholds::from(&ActivityConfig::default()),
            Duration::from_secs(60),
            false,
            Uuid::now_v7(),
        )
        .await
        .unwrap();
    }

    pub async fn execution_state(&self, delegate: &Delegate) -> String {
        sqlx::query_scalar("select state from executions where id=$1 and generation=$2")
            .bind(delegate.execution)
            .bind(delegate.generation as i64)
            .fetch_one(&self.pool)
            .await
            .unwrap()
    }

    pub async fn clock(&self) -> DateTime<Utc> {
        sqlx::query_scalar("select clock_timestamp()")
            .fetch_one(&self.pool)
            .await
            .unwrap()
    }

    pub async fn tick(&self, at: DateTime<Utc>) {
        // Отложенный запуск вкладывает будущую операцию создания сессии в тик.
        Box::pin(self.scheduler.tick(at)).await.unwrap();
    }

    pub async fn cleanup(&self, conversation: Uuid) -> Vec<(Uuid, String, DateTime<Utc>)> {
        sqlx::query_as(
            "select id,state,run_at from scheduled_jobs where conversation_id=$1
             and kind='session_task' and payload->>'action'='cleanup' order by id",
        )
        .bind(conversation)
        .fetch_all(&self.pool)
        .await
        .unwrap()
    }

    pub async fn command_ids(&self, conversation: Uuid, kind: &str) -> Vec<Uuid> {
        sqlx::query_scalar(
            "select id from commands where conversation_id=$1 and kind=$2 order by id",
        )
        .bind(conversation)
        .bind(kind)
        .fetch_all(&self.pool)
        .await
        .unwrap()
    }

    pub async fn record<const N: usize>(
        &self,
        delegate: &mut Delegate,
        facts: [Body; N],
    ) -> JournalRecords {
        let batch = JournalRecords {
            journal_id: delegate.journal.to_string(),
            records: facts
                .into_iter()
                .map(|body| {
                    delegate.seq += 1;
                    JournalRecord {
                        seq: delegate.seq,
                        body: Some(RecordBody { body: Some(body) }),
                    }
                })
                .collect(),
        };
        self.replay(&batch).await;
        batch
    }

    async fn replay(&self, batch: &JournalRecords) {
        let machine = self.parent.machine_id;
        let outcome = Ingest::new(self.pool.clone())
            .apply_batch(
                machine,
                &Sha256::digest(machine.as_bytes()),
                JournalKind::Sj,
                batch,
            )
            .await
            .unwrap();
        assert_eq!(
            outcome,
            IngestOutcome::Committed {
                up_to_seq: batch.records.last().unwrap().seq
            }
        );
    }

    pub async fn marks(&self, conversation: Uuid) -> (bool, bool) {
        sqlx::query_as(
            "select archived_at is not null,accepted_at is not null from conversations where id=$1",
        )
        .bind(conversation)
        .fetch_one(&self.pool)
        .await
        .unwrap()
    }

    pub async fn http(
        &self,
        method: axum::http::Method,
        path: &str,
        key: Option<&str>,
        body: Option<Value>,
    ) -> TestResponse {
        self.client.send(method, path, key, body).await
    }

    pub async fn accept(&self, conversation: Uuid, key: &str) -> Value {
        let response = self
            .http(
                axum::http::Method::POST,
                &format!("/api/v1/conversations/{conversation}/accept"),
                Some(key),
                Some(json!({})),
            )
            .await;
        assert_eq!(response.status, 200, "{:?}", response.body);
        response.json()
    }
}

impl Delegate {
    pub fn status(&self, state: &str, outcome: &str) -> Body {
        Body::ExecutionState(ExecutionState {
            execution_id: self.execution.to_string(),
            generation: self.generation,
            state: state.into(),
            outcome: outcome.into(),
            ..Default::default()
        })
    }
}
