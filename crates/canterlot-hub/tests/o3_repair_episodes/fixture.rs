use std::{sync::Arc, time::Duration};

use canterlot_hub::{
    activity::Thresholds,
    config::{ActivityConfig, SessionToolsConfig},
    crunch::JobOutcome,
    executions,
    model::ExecutionState,
    outbox::{self, CommandRow, HandOff},
    scheduler::{ClaimedJob, JobKind},
    session::Registry,
    session_tools::{self, Caller, ToolContext, jobs, settle::SettleConfig, spawn_queue},
    testkit::{self, FakeSession},
};
use canterlot_proto::worker::v1::{command, control_down};
use chrono::{DateTime, Utc};
use serde_json::{Value, json};
use sqlx::PgPool;
use uuid::Uuid;

const WORK: &str = "opencode-go/beam-free";
const SIBLING: &str = "opencode-go/deepseek-v4.1-flash";

pub(super) fn spawn_args(route: &str, number: i32) -> Value {
    json!({
        "route": {"task_type": route},
        "plan_task": number,
        "brief": "Run the task's checks in the synthetic project",
        "subscribe": false
    })
}

pub(super) fn id(value: &Value, field: &str) -> Uuid {
    serde_json::from_value(value[field].clone())
        .unwrap_or_else(|error| panic!("Expected UUID at {field} in {value}: {error}"))
}

#[derive(Debug, PartialEq, sqlx::FromRow)]
pub(super) struct Task {
    pub id: Uuid,
    pub orchestrator_conversation_id: Uuid,
    pub number: i32,
    pub title: String,
    pub state: String,
    pub executor_conversation_id: Option<Uuid>,
    pub attempts: i32,
    pub revision: i64,
    pub findings: Value,
}

pub(super) struct Fixture {
    pub pool: PgPool,
    pub board: Caller,
    context: ToolContext,
    worker: FakeSession,
    workdir: tempfile::TempDir,
}

impl Fixture {
    pub async fn new(pool: PgPool) -> Self {
        let seed = testkit::seed(&pool).await;
        let workdir = testkit::scratch_dir().unwrap();
        let caps = ["pilot_v1", "instructions_v1", "session_tools_v1"];
        let registry = Registry::new(Default::default());
        let worker = testkit::fake_session(&registry, seed.machine_id, &caps, true);
        sqlx::query(
            "update machines set availability='available', capabilities=$2,
             allowed_roots=$3, limits_ok=true where id=$1",
        )
        .bind(seed.machine_id)
        .bind(caps.to_vec())
        .bind(json!([workdir.path()]))
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "insert into machine_harnesses(machine_id,harness,provider,title,permission_modes,models)
             values($1,'opencode','opencode','OpenCode','[\"bypass\"]',$2)",
        )
        .bind(seed.machine_id)
        .bind(json!([
            {"id": WORK, "title": "Work", "efforts": ["medium"]},
            {"id": SIBLING, "title": "Sibling", "efforts": ["medium"]}
        ]))
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query("update owners set spawn_whitelist=$2, routing_policy=$3 where id=$1")
            .bind(seed.owner_id)
            .bind(json!([
                {"harness": "opencode", "model": WORK},
                {"harness": "opencode", "model": SIBLING}
            ]))
            .bind(json!({
                "task_types": {
                    "repair": {"title": "Repair", "candidates": [
                        {"harness": "opencode", "model": WORK, "effort": "medium"}
                    ]},
                    "sibling": {"title": "Sibling", "candidates": [
                        {"harness": "opencode", "model": SIBLING, "effort": "medium"}
                    ]}
                },
                "max_parallel": {(format!("opencode/{WORK}")): 1},
                "unlimited_models": [WORK, SIBLING]
            }))
            .execute(&pool)
            .await
            .unwrap();
        let context = ToolContext {
            pool: pool.clone(),
            config: Arc::new(SessionToolsConfig {
                parent_spawns: 10,
                spawn_stagger: Duration::ZERO,
                ..Default::default()
            }),
            memory: Default::default(),
            limits: Default::default(),
            settle: SettleConfig {
                idle_quiet: Duration::from_secs(5),
                idle_background_max: Duration::from_secs(900),
                nudge_enabled: true,
            },
            alarms_enabled: true,
            nudge_enabled: true,
            routing_enabled: true,
            routing_stale: Duration::from_secs(1800),
            routing_queue_horizon: Duration::from_secs(21600),
            spawn_queue: Default::default(),
            guards: Default::default(),
            dispatcher: None,
            cloud: None,
            registry,
            shutdown: Default::default(),
        };
        let mut fixture = Self {
            pool,
            board: Caller {
                owner_id: seed.owner_id,
                machine_id: seed.machine_id,
                conversation_id: seed.conversation_id,
                execution_id: Uuid::nil(),
                call_id: Uuid::nil(),
            },
            context,
            worker,
            workdir: workdir,
        };
        fixture.board = fixture.start_board(seed.conversation_id).await;
        fixture
    }

    pub async fn start_board(&self, conversation: Uuid) -> Caller {
        sqlx::query(
            "update conversations set harness='opencode', model=$2, effort='medium',
             permission_mode='bypass', workdir=$3, memory_domain='personal' where id=$1",
        )
        .bind(conversation)
        .bind(WORK)
        .bind(self.workdir.path().to_str().unwrap())
        .execute(&self.pool)
        .await
        .unwrap();
        let execution = executions::start(
            &self.pool,
            self.board.owner_id,
            conversation,
            Uuid::now_v7(),
        )
        .await
        .unwrap();
        self.report(execution.execution_id, ExecutionState::Starting, None)
            .await;
        self.report(execution.execution_id, ExecutionState::Running, None)
            .await;
        Caller {
            conversation_id: conversation,
            execution_id: execution.execution_id,
            ..self.board
        }
    }

    pub async fn call(&self, caller: Caller, name: &str, args: Value) -> Value {
        session_tools::call(&self.context, &caller, name, args)
            .await
            .unwrap_or_else(|error| panic!("{name} failed: {error:?}"))
    }

    pub async fn act(&self, caller: Caller, name: &str, args: Value) -> Value {
        self.call(
            Caller {
                call_id: Uuid::now_v7(),
                ..caller
            },
            name,
            args,
        )
        .await
    }

    pub async fn task(&self, board: Caller, number: i32) -> Task {
        sqlx::query_as(
            "select id,orchestrator_conversation_id,number,title,state,
             executor_conversation_id,attempts,revision,findings from plan_tasks
             where orchestrator_conversation_id=$1 and number=$2",
        )
        .bind(board.conversation_id)
        .bind(number)
        .fetch_one(&self.pool)
        .await
        .unwrap()
    }

    pub async fn child_starts(&self) -> Vec<CommandRow> {
        sqlx::query_as(
            "select cmd.* from commands cmd join conversations c on c.id=cmd.conversation_id
             where c.owner_id=$1 and c.parent_conversation_id is not null
               and cmd.kind='start_execution' order by cmd.created_at,cmd.id",
        )
        .bind(self.board.owner_id)
        .fetch_all(&self.pool)
        .await
        .unwrap()
    }

    pub async fn take_start(&mut self, child: Uuid, generation: i64, route: &str) -> Uuid {
        let starts = self.child_starts().await;
        let candidates: Vec<_> = starts
            .iter()
            .filter(|row| {
                row.conversation_id == Some(child) && row.execution_generation == Some(generation)
            })
            .collect();
        assert_eq!(
            candidates.len(),
            1,
            "start commands for {child}/{generation}"
        );
        let row = candidates[0];
        let registry = &self.context.registry;
        let claim = outbox::claim_for_send_with_capabilities(
            &self.pool,
            row,
            &registry.capabilities(row.machine_id),
        )
        .await
        .unwrap()
        .expect("committed start is dispatchable");
        assert!(claim.newly_claimed);
        let command = outbox::to_proto_for_session(&claim.row, registry).unwrap();
        let sender = registry.command_sender(row.machine_id).unwrap();
        assert!(matches!(
            outbox::hand_off(
                &self.pool,
                &claim.row,
                command,
                &sender,
                claim.newly_claimed
            )
            .await,
            HandOff::Sent
        ));
        let frame = self
            .worker
            .commands
            .try_recv()
            .expect("worker received a start");
        let Some(control_down::Msg::Command(frame)) = frame.msg else {
            panic!("Expected command, got {frame:?}");
        };
        let execution = row.execution_id.unwrap();
        assert_eq!(frame.command_id, row.id.to_string());
        assert_eq!(frame.execution_id, execution.to_string());
        let Some(command::Kind::StartExecution(start)) = frame.kind else {
            panic!("Expected StartExecution, got {:?}", frame.kind);
        };
        assert_eq!(start.conversation_id, child.to_string());
        let expected_model = if route == "repair" { WORK } else { SIBLING };
        assert_eq!(start.model, expected_model);
        self.no_frames();
        self.report(execution, ExecutionState::Starting, None).await;
        self.report(execution, ExecutionState::Running, None).await;
        execution
    }

    pub fn no_frames(&mut self) {
        assert!(matches!(
            self.worker.commands.try_recv(),
            Err(tokio::sync::mpsc::error::TryRecvError::Empty)
        ));
    }

    pub async fn report(&self, execution: Uuid, state: ExecutionState, outcome: Option<&str>) {
        executions::set_state(&self.pool, execution, state, outcome, Uuid::now_v7())
            .await
            .unwrap();
    }

    pub async fn stop(&self, execution: Uuid, reason: &str) {
        self.report(execution, ExecutionState::Stopping, None).await;
        self.report(execution, ExecutionState::Stopped, Some(reason))
            .await;
    }

    pub async fn resume(&self, conversation: Uuid, key: &str) -> executions::StartedExecution {
        executions::start_with_key(
            &self.pool,
            self.board.owner_id,
            conversation,
            key,
            (true, false),
            Uuid::now_v7(),
            #[cfg(feature = "fault-injection")]
            &Default::default(),
        )
        .await
        .unwrap()
    }

    pub async fn due(&self, queue: Uuid) -> DateTime<Utc> {
        // Ускоряем только пробуждение планировщика, сохраняя исходную заявку.
        sqlx::query_scalar(
            "update spawn_queue set not_before=clock_timestamp()
             where id=$1 and state='queued' returning not_before",
        )
        .bind(queue)
        .fetch_one(&self.pool)
        .await
        .unwrap()
    }

    pub async fn wake(&self, queue: Uuid, now: DateTime<Utc>) -> Value {
        let runtime = spawn_queue::Runtime {
            registry: Some(&self.context.registry),
            session_tools: &self.context.config,
            spawn_queue: &self.context.spawn_queue,
            guards: &self.context.guards,
            routing_enabled: true,
            routing_stale: self.context.routing_stale,
            routing_queue_horizon: self.context.routing_queue_horizon,
            limits: Some((*self.context.limits).clone()),
        };
        let job = ClaimedJob {
            id: Uuid::now_v7(),
            kind: JobKind::SessionTask,
            owner_id: self.board.owner_id,
            conversation_id: Some(self.board.conversation_id),
            run_at: now,
            payload: json!({"action": "spawn_dequeue", "queue_id": queue}),
            attempts: 0,
        };
        let mut tx = self.pool.begin().await.unwrap();
        let outcome = jobs::run_in_tx(
            &mut tx,
            &job,
            now,
            job.id,
            Some(&self.context.registry),
            &self.context.settle,
            &Thresholds::from(&ActivityConfig::default()),
            Some(&runtime),
            None,
            &self.context.limits,
            Duration::from_secs(60),
        )
        .await
        .unwrap();
        tx.commit().await.unwrap();
        let JobOutcome::Done(value) = outcome else {
            panic!("Expected a settled scheduler step, got {outcome:?}");
        };
        value
    }

    pub async fn queue(&self, id: Uuid) -> spawn_queue::QueueRow {
        sqlx::query_as("select * from spawn_queue where id=$1")
            .bind(id)
            .fetch_one(&self.pool)
            .await
            .unwrap()
    }
}
