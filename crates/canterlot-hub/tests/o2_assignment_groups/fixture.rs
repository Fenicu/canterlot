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
use canterlot_proto::worker::v1::{Command, control_down};
use chrono::{DateTime, Utc};
use serde_json::{Value, json};
use sqlx::PgPool;
use uuid::Uuid;

pub(super) const PRIMARY: &str = "opencode-go/beam-free";
pub(super) const ALTERNATE: &str = "opencode-go/deepseek-v4.1-flash";

pub(super) struct Fixture {
    pub pool: PgPool,
    pub parent: Caller,
    context: ToolContext,
    worker: FakeSession,
    workdir: tempfile::TempDir,
}

pub(super) fn id(answer: &Value, field: &str) -> Uuid {
    serde_json::from_value(answer[field].clone())
        .unwrap_or_else(|error| panic!("invalid {field} in {answer}: {error}"))
}

pub(super) fn routed(task_type: &str, task: u32) -> Value {
    json!({"route":{"task_type":task_type}, "plan_task":task, "brief":format!("Task {task}")})
}

impl Fixture {
    pub async fn new(pool: PgPool, parent_spawns: u32) -> Self {
        let seed = testkit::seed(&pool).await;
        let workdir = testkit::scratch_dir().unwrap();
        let root = workdir.path().to_str().unwrap();
        let registry = Registry::new(Default::default());
        let capabilities = [
            "pilot_v1",
            "instructions_v1",
            "session_tools_v1",
            "jobs_inplace_v1",
        ];
        let worker = testkit::fake_session(&registry, seed.machine_id, &capabilities, true);
        sqlx::query(
            "update machines set availability='available', capabilities=$2,
             allowed_roots=$3, limits_ok=true, jobs_max_running=2 where id=$1",
        )
        .bind(seed.machine_id)
        .bind(capabilities.to_vec())
        .bind(json!([root]))
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "insert into machine_harnesses(machine_id,harness,provider,title,permission_modes,models)
             values($1,'opencode','opencode','OpenCode','[\"bypass\"]',$2)",
        )
        .bind(seed.machine_id)
        .bind(json!([
            {"id":PRIMARY,"title":"Primary","efforts":["medium"]},
            {"id":ALTERNATE,"title":"Alternate","efforts":["medium"]}
        ]))
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "update conversations set title='Доска', harness='opencode', model=$2,
             effort='medium', permission_mode='bypass', workdir=$3, memory_domain='personal'
             where id=$1",
        )
        .bind(seed.conversation_id)
        .bind(PRIMARY)
        .bind(root)
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query("update owners set spawn_whitelist=$2 where id=$1")
            .bind(seed.owner_id)
            .bind(json!([
                {"harness":"opencode","model":PRIMARY},
                {"harness":"opencode","model":ALTERNATE}
            ]))
            .execute(&pool)
            .await
            .unwrap();
        let execution =
            executions::start(&pool, seed.owner_id, seed.conversation_id, Uuid::now_v7())
                .await
                .unwrap();

        Self {
            context: ToolContext {
                pool: pool.clone(),
                config: Arc::new(SessionToolsConfig {
                    parent_spawns,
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
            },
            pool,
            parent: Caller {
                owner_id: seed.owner_id,
                machine_id: seed.machine_id,
                conversation_id: seed.conversation_id,
                execution_id: execution.execution_id,
                call_id: Uuid::now_v7(),
            },
            worker,
            workdir,
        }
    }

    pub fn caller(&self) -> Caller {
        Caller {
            call_id: Uuid::now_v7(),
            ..self.parent
        }
    }

    pub async fn call(&self, caller: &Caller, tool: &str, args: Value) -> Value {
        session_tools::call(&self.context, caller, tool, args)
            .await
            .unwrap_or_else(|error| panic!("{tool}: {error:?}"))
    }

    pub async fn parent_call(&self, tool: &str, args: Value) -> Value {
        self.call(&self.caller(), tool, args).await
    }

    pub async fn plan(&self, count: u32) {
        let tasks: Vec<_> = (1..=count)
            .map(|n| json!({"title":format!("Пункт {n}")}))
            .collect();
        self.parent_call("plan.add", json!({"tasks":tasks})).await;
        for n in 1..=count {
            self.assert_task(n as i32, "waiting", None).await;
        }
    }

    pub async fn set_routes(&self, routes: &[(&str, &str)]) {
        let tasks: serde_json::Map<String, Value> = routes
            .iter()
            .map(|(name, model)| {
                (
                    name.to_string(),
                    json!({
                        "title":name,
                        "candidates":[{"harness":"opencode","model":model,"effort":"medium"}]
                    }),
                )
            })
            .collect();
        sqlx::query("update owners set routing_policy=$2 where id=$1")
            .bind(self.parent.owner_id)
            .bind(json!({
                "task_types":tasks,
                "max_parallel":{(format!("opencode/{PRIMARY}")):1},
                "unlimited_models":[PRIMARY, ALTERNATE]
            }))
            .execute(&self.pool)
            .await
            .unwrap();
    }

    pub async fn assert_task(&self, task: i32, state: &str, child: Option<Uuid>) {
        let actual: (String, Option<Uuid>) = sqlx::query_as(
            "select state,executor_conversation_id from plan_tasks
             where orchestrator_conversation_id=$1 and number=$2",
        )
        .bind(self.parent.conversation_id)
        .bind(task)
        .fetch_one(&self.pool)
        .await
        .unwrap();
        assert_eq!(actual, (state.to_owned(), child), "task {task}");
    }

    pub async fn queue(&self, queue_id: Uuid) -> spawn_queue::QueueRow {
        sqlx::query_as("select * from spawn_queue where parent_id=$1 and id=$2")
            .bind(self.parent.conversation_id)
            .bind(queue_id)
            .fetch_one(&self.pool)
            .await
            .unwrap()
    }

    pub async fn queue_events(&self, queue_id: Uuid) -> Vec<String> {
        sqlx::query_scalar(
            "select payload->>'state' from events where conversation_id=$1
             and kind='spawn_queue_changed' and payload->>'id'=$2 order by scope_seq",
        )
        .bind(self.parent.conversation_id)
        .bind(queue_id.to_string())
        .fetch_all(&self.pool)
        .await
        .unwrap()
    }

    pub async fn queue_notes(&self) -> Vec<Value> {
        sqlx::query_scalar(
            "select payload->'origin'->'event' from scheduled_jobs
             where conversation_id=$1 and payload->>'action'='note'
             and payload->'origin'->'event'->>'kind'='spawn_queue'",
        )
        .bind(self.parent.conversation_id)
        .fetch_all(&self.pool)
        .await
        .unwrap()
    }

    pub async fn commands(&self, kind: &str) -> Vec<CommandRow> {
        sqlx::query_as(
            "select cmd.* from commands cmd join conversations c on c.id=cmd.conversation_id
             where c.parent_conversation_id=$1 and cmd.kind=$2 order by cmd.created_at,cmd.id",
        )
        .bind(self.parent.conversation_id)
        .bind(kind)
        .fetch_all(&self.pool)
        .await
        .unwrap()
    }

    pub async fn take_command(&mut self, row: &CommandRow) -> Command {
        let registry = &self.context.registry;
        let claim = outbox::claim_for_send_with_capabilities(
            &self.pool,
            row,
            &registry.capabilities(row.machine_id),
        )
        .await
        .unwrap()
        .expect("pending command can leave the hub");
        assert!(
            claim.newly_claimed,
            "a new dispatch must have its own claim"
        );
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
            .expect("synthetic transport received the command");
        let Some(control_down::Msg::Command(command)) = frame.msg else {
            panic!("{frame:?}")
        };
        assert_eq!(command.command_id, row.id.to_string());
        assert_eq!(
            command.execution_id,
            row.execution_id
                .map(|id| id.to_string())
                .unwrap_or_default()
        );
        assert!(self.worker.commands.try_recv().is_err());
        command
    }

    pub async fn execution_state(&self, execution: Uuid) -> String {
        sqlx::query_scalar("select state from executions where id=$1")
            .bind(execution)
            .fetch_one(&self.pool)
            .await
            .unwrap()
    }

    pub async fn report_execution(
        &self,
        execution: Uuid,
        state: ExecutionState,
        outcome: Option<&str>,
    ) {
        executions::set_state(&self.pool, execution, state, outcome, Uuid::now_v7())
            .await
            .unwrap();
    }

    pub async fn due(&self, items: &[Uuid]) -> DateTime<Utc> {
        // Меняем только срок пробуждения. Порядок задаётся при принятии заявки.
        let now: DateTime<Utc> = sqlx::query_scalar("select clock_timestamp()")
            .fetch_one(&self.pool)
            .await
            .unwrap();
        let changed =
            sqlx::query("update spawn_queue set not_before=$2 where id=any($1) and state='queued'")
                .bind(items)
                .bind(now)
                .execute(&self.pool)
                .await
                .unwrap();
        assert_eq!(changed.rows_affected(), items.len() as u64);
        now
    }

    pub async fn dequeue(&self, queue_id: Uuid, now: DateTime<Utc>) -> Value {
        self.run_job(
            ClaimedJob {
                id: Uuid::now_v7(),
                kind: JobKind::SessionTask,
                owner_id: self.parent.owner_id,
                conversation_id: Some(self.parent.conversation_id),
                run_at: now,
                payload: json!({"action":"spawn_dequeue","queue_id":queue_id}),
                attempts: 0,
            },
            now,
        )
        .await
    }

    pub async fn run_job(&self, job: ClaimedJob, now: DateTime<Utc>) -> Value {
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
        let mut tx = self.pool.begin().await.unwrap();
        let outcome = jobs::run_in_tx(
            &mut tx,
            &job,
            now,
            Uuid::now_v7(),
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
            panic!("{outcome:?}")
        };
        value
    }

    pub fn job_args(&self) -> Value {
        json!({"shell":"true", "workdir":self.workdir.path(), "wait_seconds":0})
    }
}
