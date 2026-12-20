use std::{sync::Arc, time::Duration};

use canterlot_hub::{
    activity::Thresholds,
    config::{ActivityConfig, SessionToolsConfig},
    crunch::JobOutcome,
    executions, machine_info,
    outbox::{self, CommandRow, HandOff},
    scheduler::{ClaimedJob, JobKind},
    session::Registry,
    session_tools::{
        self, Caller, ToolContext, ToolError, jobs, settle::SettleConfig, spawn_queue,
    },
    testkit::{self, FakeSession},
};
use canterlot_proto::worker::v1::{DiskUsage, MachineMetrics, command, control_down};
use chrono::{DateTime, Utc};
use serde_json::{Value, json};
use sqlx::PgPool;
use uuid::Uuid;

pub(super) const METERED: &str = "opencode-go/deepseek-v4.1-flash";
pub(super) const INDEPENDENT: &str = "opencode-go/beam-free";

pub(super) struct Fixture {
    context: ToolContext,
    parent: Caller,
    worker: FakeSession,
    delivered: Vec<Uuid>,
    _workdir: tempfile::TempDir,
}

pub(super) fn id(answer: &Value, key: &str) -> Uuid {
    serde_json::from_value(answer[key].clone())
        .unwrap_or_else(|error| panic!("invalid {key} in {answer}: {error}"))
}

pub(super) fn routed(task_type: &str) -> Value {
    json!({"route":{"task_type":task_type}, "brief":"Synthetic assignment"})
}

impl Fixture {
    pub async fn new(pool: PgPool) -> Self {
        let seed = testkit::seed(&pool).await;
        let workdir = testkit::scratch_dir().unwrap();
        let root = workdir.path().to_str().unwrap();
        let capabilities = ["pilot_v1", "instructions_v1", "session_tools_v1"];
        let registry = Registry::new(Default::default());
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
             values($1,'opencode','opencode','OpenCode','[\"bypass\"]',$2)",
        )
        .bind(seed.machine_id)
        .bind(json!([
            {"id":METERED,"title":"Metered","efforts":["medium"]},
            {"id":INDEPENDENT,"title":"Independent","efforts":["medium"]}
        ]))
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "update conversations set harness='opencode',model=$2,effort='medium',
             permission_mode='bypass',workdir=$3,memory_domain='personal' where id=$1",
        )
        .bind(seed.conversation_id)
        .bind(METERED)
        .bind(root)
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query("update owners set routing_policy=$2 where id=$1")
            .bind(seed.owner_id)
            .bind(json!({
                "task_types":{
                    "metered":{"title":"Metered","candidates":[{"harness":"opencode","model":METERED,"effort":"medium"}]},
                    "independent":{"title":"Independent","candidates":[{"harness":"opencode","model":INDEPENDENT,"effort":"medium"}]}
                },
                "providers":{"opencode":{"max_weekly_percent":80}},
                "unknown_limits":"skip",
                "unlimited_models":[INDEPENDENT]
            }))
            .execute(&pool)
            .await
            .unwrap();
        let execution =
            executions::start(&pool, seed.owner_id, seed.conversation_id, Uuid::now_v7())
                .await
                .unwrap();
        let f = Self {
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
            parent: Caller {
                owner_id: seed.owner_id,
                machine_id: seed.machine_id,
                conversation_id: seed.conversation_id,
                execution_id: execution.execution_id,
                call_id: Uuid::now_v7(),
            },
            worker,
            delivered: Vec::new(),
            _workdir: workdir,
        };
        f.whitelist(&[METERED, INDEPENDENT]).await;
        f.quota(100, false).await;
        f.disk(90).await;
        f
    }

    pub fn caller(&self) -> Caller {
        Caller {
            call_id: Uuid::now_v7(),
            ..self.parent
        }
    }

    pub async fn call(&self, caller: &Caller, tool: &str, args: Value) -> Result<Value, ToolError> {
        session_tools::call(&self.context, caller, tool, args).await
    }

    pub async fn preview(&self, task_type: &str) -> Result<Value, ToolError> {
        self.call(
            &self.caller(),
            "routing.preview",
            json!({"task_type":task_type}),
        )
        .await
    }

    pub async fn spawn(&self, args: Value) -> Value {
        self.call(&self.caller(), "sessions.spawn", args)
            .await
            .unwrap()
    }

    pub async fn whitelist(&self, models: &[&str]) {
        let entries: Vec<_> = models
            .iter()
            .map(|model| json!({"harness":"opencode","model":model}))
            .collect();
        sqlx::query("update owners set spawn_whitelist=$2 where id=$1")
            .bind(self.parent.owner_id)
            .bind(json!(entries))
            .execute(&self.context.pool)
            .await
            .unwrap();
    }

    pub async fn quota(&self, used_permille: i32, paused: bool) {
        sqlx::query(
            "insert into provider_limits(provider,weekly_used_permille,weekly_observed_at,
              weekly_resets_at,weekly_reserve_active,weekly_reserve_resets_at)
             values('opencode',$1,now(),now()+interval '2 hours',$2,
              case when $2 then now()+interval '2 hours' end)
             on conflict(provider,account) do update set
               weekly_used_permille=excluded.weekly_used_permille,
               weekly_observed_at=excluded.weekly_observed_at,
               weekly_resets_at=excluded.weekly_resets_at,
               weekly_reserve_active=excluded.weekly_reserve_active,
               weekly_reserve_resets_at=excluded.weekly_reserve_resets_at",
        )
        .bind(used_permille)
        .bind(paused)
        .execute(&self.context.pool)
        .await
        .unwrap();
    }

    pub async fn disk(&self, free_gb: u64) {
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

    pub async fn queue(&self, queue_id: Uuid) -> spawn_queue::QueueRow {
        sqlx::query_as("select * from spawn_queue where parent_id=$1 and id=$2")
            .bind(self.parent.conversation_id)
            .bind(queue_id)
            .fetch_one(&self.context.pool)
            .await
            .unwrap()
    }

    async fn child_starts(&self) -> Vec<CommandRow> {
        sqlx::query_as(
            "select cmd.* from commands cmd join conversations c on c.id=cmd.conversation_id
             where c.parent_conversation_id=$1 and cmd.kind='start_execution'",
        )
        .bind(self.parent.conversation_id)
        .fetch_all(&self.context.pool)
        .await
        .unwrap()
    }

    pub async fn assert_issued(&mut self, children: &[(Uuid, &str)]) {
        let pool = &self.context.pool;
        let commands = self.child_starts().await;
        let counts: (i64, i64) = sqlx::query_as(
            "select count(distinct c.id),count(e.id) from conversations c
             left join executions e on e.conversation_id=c.id where c.parent_conversation_id=$1",
        )
        .bind(self.parent.conversation_id)
        .fetch_one(pool)
        .await
        .unwrap();
        assert_eq!(counts, (children.len() as i64, children.len() as i64));
        assert_eq!(commands.len(), children.len(), "child start commands");

        // Сопоставляем запись выдачи и фактический кадр транспорта. Уже выданные
        // команды в последующих срезах остаются в журнале.
        for &(child, model) in children {
            let row = commands
                .iter()
                .find(|row| row.conversation_id == Some(child))
                .expect("one recorded command for the child");
            if self.delivered.contains(&row.id) {
                continue;
            }
            let registry = &self.context.registry;
            let claim = outbox::claim_for_send_with_capabilities(
                pool,
                row,
                &registry.capabilities(row.machine_id),
            )
            .await
            .unwrap()
            .expect("pending command may leave the hub");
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
            assert_eq!(frame.execution_id, row.execution_id.unwrap().to_string());
            let Some(command::Kind::StartExecution(start)) = frame.kind else {
                panic!("{frame:?}")
            };
            assert_eq!(start.conversation_id, child.to_string());
            assert_eq!(start.model, model);
            self.delivered.push(row.id);
        }
        let claimed: i64 = sqlx::query_scalar(
            "select count(*) from commands where id=any($1) and dispatch_claimed_at is not null",
        )
        .bind(&self.delivered)
        .fetch_one(pool)
        .await
        .unwrap();
        assert_eq!(claimed as usize, children.len(), "recorded dispatch claims");
        assert!(
            self.worker.commands.try_recv().is_err(),
            "unexpected worker frame"
        );
    }

    fn runtime(&self) -> spawn_queue::Runtime<'_> {
        spawn_queue::Runtime {
            registry: Some(&self.context.registry),
            session_tools: &self.context.config,
            spawn_queue: &self.context.spawn_queue,
            guards: &self.context.guards,
            routing_enabled: self.context.routing_enabled,
            routing_stale: self.context.routing_stale,
            routing_queue_horizon: self.context.routing_queue_horizon,
            limits: Some((*self.context.limits).clone()),
        }
    }

    pub async fn tick(&self, queue_id: Uuid) -> Value {
        // Продвигаем срок обработчика, сохраняя исходные допуск и порядок.
        let now: DateTime<Utc> = sqlx::query_scalar(
            "update spawn_queue set not_before=now() where id=$1 and state='queued'
             returning not_before",
        )
        .bind(queue_id)
        .fetch_one(&self.context.pool)
        .await
        .unwrap();
        let mut tx = self.context.pool.begin().await.unwrap();
        let job = ClaimedJob {
            id: Uuid::now_v7(),
            kind: JobKind::SessionTask,
            owner_id: self.parent.owner_id,
            conversation_id: Some(self.parent.conversation_id),
            run_at: now,
            payload: json!({"action":"spawn_dequeue","queue_id":queue_id}),
            attempts: 0,
        };
        let outcome = jobs::run_in_tx(
            &mut tx,
            &job,
            now,
            Uuid::now_v7(),
            Some(&self.context.registry),
            &self.context.settle,
            &Thresholds::from(&ActivityConfig::default()),
            Some(&self.runtime()),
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

    pub async fn start_now(&self, queue_id: Uuid) -> spawn_queue::StartNowOutcome {
        let mut tx = self.context.pool.begin().await.unwrap();
        let now: DateTime<Utc> = sqlx::query_scalar("select now()")
            .fetch_one(&mut *tx)
            .await
            .unwrap();
        let result = spawn_queue::start_now_in_tx(
            &mut tx,
            &self.runtime(),
            self.parent.owner_id,
            self.parent.conversation_id,
            queue_id,
            Uuid::now_v7(),
            now,
        )
        .await
        .unwrap();
        tx.commit().await.unwrap();
        result
    }
}
