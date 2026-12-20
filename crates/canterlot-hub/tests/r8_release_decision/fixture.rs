use std::{sync::Arc, time::Duration};

use canterlot_hub::{
    config::{SchedulerConfig, SessionToolsConfig},
    dispatcher::Dispatcher,
    executions, machine_info,
    outbox::{self, CommandRow, HandOff},
    scheduler::Scheduler,
    session::Registry,
    session_tools::{
        self, Caller, ToolContext,
        settle::SettleConfig,
        spawn_queue::QueueRow,
        whitelist::{self, WhitelistEntry},
    },
    testkit::{self, FakeSession},
};
use canterlot_proto::worker::v1::{DiskUsage, MachineMetrics, command, control_down};
use chrono::{DateTime, Utc};
use serde_json::{Value, json};
use sqlx::PgPool;
use uuid::Uuid;

const HARNESS: &str = "claude_code";
pub(super) const SELECTED: &str = "sonnet[1m]";
pub(super) const INDEPENDENT: &str = "haiku";

#[derive(Clone, Copy, Debug, Eq, PartialEq, sqlx::FromRow)]
pub(super) struct Issued {
    command: Uuid,
    child: Uuid,
    execution: Uuid,
    generation: i64,
    attempt: i32,
    claimed: bool,
}

pub(super) struct Fixture {
    context: ToolContext,
    parent: Caller,
    worker: FakeSession,
    _workdir: tempfile::TempDir,
}

pub(super) fn answer_id(answer: &Value, key: &str) -> Uuid {
    serde_json::from_value(answer[key].clone())
        .unwrap_or_else(|error| panic!("invalid {key} in {answer}: {error}"))
}

pub(super) fn request(model: &str) -> Value {
    json!({"harness": HARNESS, "model": model, "brief": "Synthetic assignment"})
}

impl Fixture {
    pub(super) async fn new(pool: PgPool) -> Self {
        let seed = testkit::seed(&pool).await;
        let workdir = testkit::scratch_dir().unwrap();
        let root = workdir.path().to_str().unwrap();
        let registry = Registry::new(Default::default());
        let capabilities = ["pilot_v1", "instructions_v1", "session_tools_v1"];
        let worker = testkit::fake_session(&registry, seed.machine_id, &capabilities, true);
        sqlx::query(
            "update machines set availability='available',capabilities=$2,
             allowed_roots=$3,limits_ok=true where id=$1",
        )
        .bind(seed.machine_id)
        .bind(capabilities.to_vec())
        .bind(json!([root]))
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "insert into machine_harnesses(machine_id,harness,provider,title,permission_modes,models)
             values($1,$2,'claude','Claude','[\"bypass\"]',$3)",
        )
        .bind(seed.machine_id)
        .bind(HARNESS)
        .bind(json!([
            {"id":SELECTED,"title":"Selected","efforts":["medium"]},
            {"id":INDEPENDENT,"title":"Independent","efforts":["none"]}
        ]))
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "update conversations set harness=$2,model=$3,effort='medium',
             permission_mode='bypass',workdir=$4,memory_domain='personal' where id=$1",
        )
        .bind(seed.conversation_id)
        .bind(HARNESS)
        .bind(SELECTED)
        .bind(root)
        .execute(&pool)
        .await
        .unwrap();
        let parent = executions::start(&pool, seed.owner_id, seed.conversation_id, Uuid::now_v7())
            .await
            .unwrap();
        Self {
            context: ToolContext {
                pool,
                config: Arc::new(SessionToolsConfig {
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
                routing_enabled: false,
                routing_stale: Duration::from_secs(1800),
                routing_queue_horizon: Duration::from_secs(21600),
                spawn_queue: Default::default(),
                guards: Default::default(),
                dispatcher: None,
                cloud: None,
                registry,
                shutdown: Default::default(),
            },
            parent: Caller {
                owner_id: seed.owner_id,
                machine_id: seed.machine_id,
                conversation_id: seed.conversation_id,
                execution_id: parent.execution_id,
                call_id: Uuid::nil(),
            },
            worker,
            _workdir: workdir,
        }
    }

    pub(super) fn caller(&self) -> Caller {
        Caller {
            call_id: Uuid::now_v7(),
            ..self.parent
        }
    }

    pub(super) async fn spawn(&self, caller: &Caller, args: &Value) -> Value {
        Box::pin(session_tools::call(
            &self.context,
            caller,
            "sessions.spawn",
            args.clone(),
        ))
        .await
        .unwrap()
    }

    pub(super) async fn replace_whitelist(&self, models: &[&str]) -> i64 {
        let entries: Vec<_> = models
            .iter()
            .map(|&model| WhitelistEntry {
                harness: HARNESS.to_owned(),
                model: model.to_owned(),
            })
            .collect();
        let mut tx = self.context.pool.begin().await.unwrap();
        let revision = whitelist::replace(
            &mut tx,
            self.parent.owner_id,
            Some(&entries),
            None,
            Uuid::now_v7(),
        )
        .await
        .unwrap();
        tx.commit().await.unwrap();
        revision
    }

    pub(super) async fn report_disk(&self, free_gb: u64) {
        let machine_time_ms: i64 = sqlx::query_scalar(
            "select greatest((extract(epoch from now()) * 1000)::bigint,
               (select machine_time_ms + 1 from machine_metrics where machine_id=$1))",
        )
        .bind(self.parent.machine_id)
        .fetch_one(&self.context.pool)
        .await
        .unwrap();
        let outcome = machine_info::apply_metrics(
            &self.context.pool,
            self.parent.owner_id,
            self.parent.machine_id,
            &MachineMetrics {
                machine_time_ms: machine_time_ms as u64,
                cpu_cores: 8,
                cpu_permille: 100,
                mem_total_bytes: 16_000_000_000,
                mem_available_bytes: 12_000_000_000,
                load1_centi: 40,
                disks: vec![DiskUsage {
                    label: "data".into(),
                    total_bytes: 100_000_000_000,
                    free_bytes: free_gb * 1_000_000_000,
                }],
                ..Default::default()
            },
            Uuid::now_v7(),
        )
        .await
        .unwrap();
        assert_eq!(outcome, machine_info::MetricsOutcome::Stored);
    }

    pub(super) async fn enqueue(&self, caller: &Caller, args: &Value) -> Uuid {
        let answer = self.spawn(caller, args).await;
        assert_eq!(answer["status"], "queued", "{answer}");
        assert_eq!(answer["reason"], "resources", "{answer}");
        assert!(answer["session_id"].is_null(), "{answer}");
        let id = answer_id(&answer, "queue_id");
        let row = self.queue(id, caller.call_id).await;
        assert_eq!(row.state, "queued");
        assert_eq!(row.child_id, None);
        assert!(row.detail["detail"].as_str().unwrap().contains("disk"));
        id
    }

    pub(super) async fn queue(&self, id: Uuid, call: Uuid) -> QueueRow {
        let row: QueueRow = sqlx::query_as("select * from spawn_queue where id=$1")
            .bind(id)
            .fetch_one(&self.context.pool)
            .await
            .unwrap();
        assert_eq!(row.call_id, call);
        assert_eq!(row.parent_id, self.parent.conversation_id);
        assert_eq!(row.owner_id, self.parent.owner_id);
        row
    }

    pub(super) async fn dequeue(&self, queue: Uuid) -> Value {
        let pool = &self.context.pool;
        let (job, due): (Uuid, DateTime<Utc>) = sqlx::query_as(
            "select id,run_at from scheduled_jobs
             where conversation_id=$1 and owner_id=$2 and state='pending' and kind='session_task'
               and payload=$3",
        )
        .bind(self.parent.conversation_id)
        .bind(self.parent.owner_id)
        .bind(json!({"action":"spawn_dequeue", "queue_id":queue}))
        .fetch_one(pool)
        .await
        .unwrap();
        // Продвигаем часы планировщика до времени уже записанного задания.
        let scheduler = Scheduler::new(
            pool.clone(),
            Dispatcher::channel().0,
            SchedulerConfig::default(),
        )
        .with_limits(self.context.registry.clone(), Default::default())
        .with_session_tools((*self.context.config).clone())
        .with_orchestrator(&Default::default());
        Box::pin(scheduler.tick(due)).await.unwrap();
        let (state, result): (String, Option<Value>) =
            sqlx::query_as("select state,result from scheduled_jobs where id=$1")
                .bind(job)
                .fetch_one(pool)
                .await
                .unwrap();
        assert_eq!(state, "fired", "{result:?}");
        let (queue_state, queue_result): (String, Option<Value>) =
            sqlx::query_as("select state,result from spawn_queue where id=$1")
                .bind(queue)
                .fetch_one(pool)
                .await
                .unwrap();
        println!(
            "queue={queue} scheduler_job={job} result={result:?} queue_state={queue_state} queue_result={queue_result:?}"
        );
        result.expect("fired dequeue result")
    }

    pub(super) async fn assert_approval(&self, call: Uuid, approval: Uuid) {
        let approvals: Vec<(Uuid, String, Option<Uuid>)> = sqlx::query_as(
            "select id,state,winner_decision_id from requests
             where conversation_id=$1 and native_request_id=$2",
        )
        .bind(self.parent.conversation_id)
        .bind(format!("spawn:{call}"))
        .fetch_all(&self.context.pool)
        .await
        .unwrap();
        assert_eq!(approvals, [(approval, "open".to_owned(), None)]);
    }

    pub(super) async fn start_independent(&mut self) -> Issued {
        let caller = self.caller();
        let control = self.spawn(&caller, &request(INDEPENDENT)).await;
        assert_eq!(control["status"], "started", "{control}");
        let child = answer_id(&control, "session_id");
        self.take_start(child, INDEPENDENT, &format!("agent:{}", caller.call_id))
            .await
    }

    pub(super) async fn take_start(&mut self, child: Uuid, model: &str, input_key: &str) -> Issued {
        let pool = &self.context.pool;
        let rows: Vec<CommandRow> = sqlx::query_as(
            "select * from commands where conversation_id=$1 and kind='start_execution'",
        )
        .bind(child)
        .fetch_all(pool)
        .await
        .unwrap();
        assert_eq!(rows.len(), 1, "one committed start for {child}");
        let row = &rows[0];
        let execution = row.execution_id.unwrap();
        let generation = row.execution_generation.unwrap();
        assert_eq!(row.machine_id, self.parent.machine_id);
        let keys: Vec<String> = sqlx::query_scalar(
            "select idempotency_key from inputs where conversation_id=$1 and owner_id=$2",
        )
        .bind(child)
        .bind(self.parent.owner_id)
        .fetch_all(pool)
        .await
        .unwrap();
        assert_eq!(keys, [input_key]);

        let registry = &self.context.registry;
        let claim = outbox::claim_for_send_with_capabilities(
            pool,
            row,
            &registry.capabilities(row.machine_id),
        )
        .await
        .unwrap()
        .expect("committed start is dispatchable");
        assert!(claim.newly_claimed);
        let frame = outbox::to_proto_for_session(&claim.row, registry).unwrap();
        let sender = registry.command_sender(row.machine_id).unwrap();
        assert!(matches!(
            outbox::hand_off(pool, &claim.row, frame, &sender, claim.newly_claimed).await,
            HandOff::Sent
        ));
        let frame = self
            .worker
            .commands
            .try_recv()
            .expect("worker received a start");
        let Some(control_down::Msg::Command(frame)) = frame.msg else {
            panic!("{frame:?}")
        };
        assert_eq!(frame.command_id, row.id.to_string());
        assert_eq!(frame.execution_id, execution.to_string());
        assert_eq!(frame.execution_generation, generation as u64);
        assert_eq!(frame.dispatch_attempt, claim.row.dispatch_attempt as u32);
        let Some(command::Kind::StartExecution(start)) = frame.kind else {
            panic!("{frame:?}")
        };
        assert_eq!(start.conversation_id, child.to_string());
        assert_eq!(start.model, model);
        println!(
            "{input_key} handed off command={} child={child} execution={execution} generation={generation} attempt={}",
            row.id, frame.dispatch_attempt
        );
        Issued {
            command: row.id,
            child,
            execution,
            generation,
            attempt: claim.row.dispatch_attempt,
            claimed: true,
        }
    }

    pub(super) async fn assert_starts(&mut self, expected: &[Issued]) {
        let pool = &self.context.pool;
        let parent = self.parent.conversation_id;
        let counts: (i64, i64) = sqlx::query_as(
            "select count(distinct c.id),count(e.id) from conversations c
             left join executions e on e.conversation_id=c.id where c.parent_conversation_id=$1",
        )
        .bind(parent)
        .fetch_one(pool)
        .await
        .unwrap();
        assert_eq!(counts, (expected.len() as i64, expected.len() as i64));
        let mut actual: Vec<Issued> = sqlx::query_as(
            "select cmd.id as command, c.id as child, cmd.execution_id as execution,
                    cmd.execution_generation as generation, cmd.dispatch_attempt as attempt,
                    cmd.dispatch_claimed_at is not null as claimed
             from commands cmd join conversations c on c.id=cmd.conversation_id
             where c.parent_conversation_id=$1 and cmd.kind='start_execution'",
        )
        .bind(parent)
        .fetch_all(pool)
        .await
        .unwrap();
        actual.sort_by_key(|row| row.command);
        let mut expected = expected.to_vec();
        expected.sort_by_key(|row| row.command);
        assert_eq!(actual, expected);
        assert!(
            self.worker.commands.try_recv().is_err(),
            "unexpected worker frame"
        );
    }
}
