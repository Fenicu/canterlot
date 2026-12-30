//! Автопинок и ожидание собственного `job_run`: промежуточный простой держит
//! только связанное задание разговора с итогом сообщением, без траты попыток.

use std::{sync::Arc, time::Duration};

use canterlot_hub::{
    activity::{self, Thresholds},
    config::{ActivityConfig, LimitsConfig, SchedulerConfig, SessionToolsConfig},
    crunch::JobOutcome,
    db,
    delivery::{
        dispatch::{DispatchOutcome, GateInputs, dispatch_next},
        receipts::{ApplyOutcome, InputReceipt, apply_input_receipt},
    },
    dispatcher::Dispatcher,
    executions,
    inplace_jobs::{self, facts},
    model::{ExecutionState, InputState},
    scheduler::{ClaimedJob, JobKind, Scheduler},
    session::Registry,
    session_tools::{
        self, Caller, ToolContext,
        settle::{self, SettleConfig, Settled},
        subs,
    },
    testkit,
};
use canterlot_proto::worker::v1::{JobFinished, JobOutcome as ProtoJobOutcome};
use chrono::{DateTime, TimeDelta, Utc};
use serde_json::{Value, json};
use sqlx::PgPool;
use uuid::Uuid;

const CAPS: [&str; 1] = ["jobs_inplace_v1"];

fn thresholds() -> Thresholds {
    Thresholds {
        stalled_generating: Duration::from_secs(300),
        stalled_tool: Duration::from_secs(1800),
        hung_generating: Duration::from_secs(600),
        hung_rescue: canterlot_hub::config::HungRescue::Auto,
        idle_quiet: Duration::from_secs(5),
        idle_background_max: Duration::from_secs(15 * 60),
    }
}

struct Fx {
    pool: PgPool,
    context: ToolContext,
    registry: Registry,
    owner: Uuid,
    machine: Uuid,
    parent: Uuid,
    child: Uuid,
    execution: executions::StartedExecution,
    _sessions: Vec<testkit::FakeSession>,
}

impl Fx {
    async fn new(pool: PgPool) -> Self {
        let seed = testkit::seed(&pool).await;
        let registry = Registry::new(Default::default());
        let sessions = vec![testkit::fake_session(
            &registry,
            seed.machine_id,
            &CAPS,
            true,
        )];
        sqlx::query(
            "update machines set availability='available',
               capabilities=array['jobs_inplace_v1'], allowed_roots='[\"/tmp\"]',
               accepts_remote_work=false, jobs_max_running=4 where id=$1",
        )
        .bind(seed.machine_id)
        .execute(&pool)
        .await
        .unwrap();
        let parent = seed.conversation_id;
        let child = testkit::seed_conversation(&pool, seed.owner_id, seed.machine_id).await;
        sqlx::query(
            "update conversations set parent_conversation_id=$2,spawn_depth=1,title='child',
               harness='claude_code',model='m',permission_mode='bypass',
               workdir='/tmp/w',memory_domain='personal' where id=$1",
        )
        .bind(child)
        .bind(parent)
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "update conversations set memory_domain='personal',permission_mode='bypass' where id=$1",
        )
        .bind(parent)
        .execute(&pool)
        .await
        .unwrap();
        let execution = executions::start(&pool, seed.owner_id, child, Uuid::now_v7())
            .await
            .unwrap();
        for state in [ExecutionState::Starting, ExecutionState::Running] {
            executions::set_state(&pool, execution.execution_id, state, None, Uuid::now_v7())
                .await
                .unwrap();
        }
        Self {
            context: ToolContext {
                memory: Default::default(),
                pool: pool.clone(),
                config: Arc::new(SessionToolsConfig::default()),
                limits: Arc::<LimitsConfig>::default(),
                settle: SettleConfig {
                    idle_quiet: Duration::from_secs(5),
                    idle_background_max: Duration::from_secs(15 * 60),
                    nudge_enabled: true,
                },
                alarms_enabled: true,
                nudge_enabled: true,
                routing_enabled: true,
                routing_stale: Duration::from_secs(1800),
                routing_queue_horizon: Duration::from_secs(6 * 3600),
                spawn_queue: Default::default(),
                guards: Default::default(),
                dispatcher: None,
                cloud: None,
                registry: registry.clone(),
                shutdown: tokio_util::sync::CancellationToken::new(),
            },
            registry,
            pool,
            owner: seed.owner_id,
            machine: seed.machine_id,
            parent,
            child,
            execution,
            _sessions: sessions,
        }
    }

    fn caller(&self) -> Caller {
        Caller {
            owner_id: self.owner,
            conversation_id: self.child,
            execution_id: self.execution.execution_id,
            machine_id: self.machine,
            call_id: Uuid::now_v7(),
        }
    }

    async fn prime_idle(&self, now: DateTime<Utc>) {
        sqlx::query("update executions set last_event_at=$2 where conversation_id=$1")
            .bind(self.child)
            .bind(now - TimeDelta::hours(1))
            .execute(&self.pool)
            .await
            .unwrap();
        self.refresh_at(now - TimeDelta::hours(1)).await;
    }

    async fn refresh_at(&self, now: DateTime<Utc>) {
        activity::refresh(&self.pool, self.child, now, &thresholds(), Uuid::now_v7())
            .await
            .unwrap();
    }

    async fn answer(&self, text: &str, at: DateTime<Utc>) {
        let command = Uuid::now_v7();
        sqlx::query(
            "insert into commands(id,machine_id,conversation_id,execution_id,execution_generation,
                                  kind,payload,delivery_state)
             values($1,$2,$3,$4,$5,'deliver_input','{}','completed')",
        )
        .bind(command)
        .bind(self.machine)
        .bind(self.child)
        .bind(self.execution.execution_id)
        .bind(self.execution.generation)
        .execute(&self.pool)
        .await
        .unwrap();
        sqlx::query(
            "insert into blocks(block_id,execution_id,conversation_id,kind,state,rev,content,
                                input_command_id,agent,model,created_seq,created_at,updated_at)
             values($1,$2,$3,'text','final',1,$4,$5,'main','m',
                    (select coalesce(max(created_seq),0)+1 from blocks where conversation_id=$3),
                    $6,$6)",
        )
        .bind(Uuid::now_v7())
        .bind(self.execution.execution_id)
        .bind(self.child)
        .bind(text)
        .bind(command)
        .bind(at)
        .execute(&self.pool)
        .await
        .unwrap();
    }

    async fn rule(&self, max_consecutive: i32, max_total: i32) {
        sqlx::query(
            "insert into nudge_rules(conversation_id,owner_id,set_by,notify_conversation_id,
                 idle_minutes,background_minutes,max_consecutive,max_total,state)
             values($1,$2,'owner',$3,3,10,$4,$5,'watching')",
        )
        .bind(self.child)
        .bind(self.owner)
        .bind(self.parent)
        .bind(max_consecutive)
        .bind(max_total)
        .execute(&self.pool)
        .await
        .unwrap();
    }

    async fn subscribe_parent(&self) {
        let mut tx = db::begin(&self.pool).await.unwrap();
        subs::subscribe_in_tx(&mut tx, self.owner, self.parent, self.child, 0)
            .await
            .unwrap();
        tx.commit().await.unwrap();
    }

    async fn parent_events(&self) -> i64 {
        sqlx::query_scalar(
            "select count(*) from scheduled_jobs
             where kind='session_task' and conversation_id=$1
               and payload->>'action'='event' and payload->>'target_id'=$2",
        )
        .bind(self.parent)
        .bind(self.child.to_string())
        .fetch_one(&self.pool)
        .await
        .unwrap()
    }

    async fn nudge_inputs(&self) -> i64 {
        sqlx::query_scalar(
            "select count(*) from inputs
             where conversation_id=$1 and origin->>'kind'='nudge'",
        )
        .bind(self.child)
        .fetch_one(&self.pool)
        .await
        .unwrap()
    }

    async fn run_job(&self) -> Uuid {
        let reply = session_tools::call(
            &self.context,
            &self.caller(),
            "job.run",
            json!({"workdir": "/tmp/w", "shell": "make", "title": "make", "wait_seconds": 0}),
        )
        .await
        .unwrap();
        serde_json::from_value(reply["job_id"].clone()).unwrap()
    }

    async fn finish_job(&self, id: Uuid, outcome: ProtoJobOutcome) {
        let fact = JobFinished {
            job_id: id.to_string(),
            attempt: 1,
            outcome: outcome as i32,
            exit_code: Some(0),
            duration_ms: 1000,
            log_bytes: 4,
            tail: b"done".to_vec(),
            truncated: false,
        };
        let machine = self.machine;
        db::in_tx(&self.pool, move |conn| {
            Box::pin(
                async move { facts::apply_finished(conn, machine, &fact, Uuid::now_v7()).await },
            )
        })
        .await
        .unwrap();
    }

    async fn job_state(&self, id: Uuid) -> String {
        let mut conn = self.pool.acquire().await.unwrap();
        inplace_jobs::load(&mut conn, id)
            .await
            .unwrap()
            .unwrap()
            .state
    }

    async fn deliver_result(&self, id: Uuid) -> JobOutcome {
        let claimed = ClaimedJob {
            id: Uuid::now_v7(),
            kind: JobKind::SessionTask,
            owner_id: self.owner,
            conversation_id: Some(self.child),
            run_at: Utc::now(),
            payload: json!({"action": "job_result", "job_id": id}),
            attempts: 0,
        };
        let thresholds = Thresholds::from(&ActivityConfig::default());
        let mut tx = self.pool.begin().await.unwrap();
        let outcome = session_tools::jobs::run_in_tx(
            &mut tx,
            &claimed,
            Utc::now(),
            Uuid::now_v7(),
            Some(&self.registry),
            &self.context.settle,
            &thresholds,
            None,
            None,
            &LimitsConfig::default(),
            Duration::from_secs(60),
        )
        .await
        .unwrap();
        tx.commit().await.unwrap();
        outcome
    }

    async fn result_input(&self, job_id: Uuid) -> Option<(Uuid, Uuid, String)> {
        sqlx::query_as(
            "select id,command_id,state from inputs
             where conversation_id=$1 and idempotency_key='note:job:'||$2",
        )
        .bind(self.child)
        .bind(job_id.to_string())
        .fetch_optional(&self.pool)
        .await
        .unwrap()
    }

    async fn mark_processed(&self, input_id: Uuid, text: &str) {
        sqlx::query("update inputs set state='accepted' where id=$1")
            .bind(input_id)
            .execute(&self.pool)
            .await
            .unwrap();
        self.mark_evidence(input_id, text).await;
    }

    async fn mark_evidence(&self, input_id: Uuid, text: &str) {
        let command_id: Uuid = sqlx::query_scalar("select command_id from inputs where id=$1")
            .bind(input_id)
            .fetch_one(&self.pool)
            .await
            .unwrap();
        sqlx::query(
            "insert into blocks(block_id,execution_id,conversation_id,kind,state,rev,content,
                                input_command_id,agent,model,created_seq,created_at,updated_at)
             values($1,$2,$3,'text','final',1,$4,$5,'main','m',
                    (select coalesce(max(created_seq),0)+1 from blocks where conversation_id=$3),
                    clock_timestamp()-interval '5 minutes',clock_timestamp()-interval '5 minutes')",
        )
        .bind(Uuid::now_v7())
        .bind(self.execution.execution_id)
        .bind(self.child)
        .bind(text)
        .bind(command_id)
        .execute(&self.pool)
        .await
        .unwrap();
    }

    async fn finished_turn_at(&self, at: DateTime<Utc>) {
        let command = Uuid::now_v7();
        sqlx::query(
            "insert into commands(id,machine_id,conversation_id,execution_id,execution_generation,
                                  kind,payload,delivery_state)
             values($1,$2,$3,$4,$5,'deliver_input','{}','completed')",
        )
        .bind(command)
        .bind(self.machine)
        .bind(self.child)
        .bind(self.execution.execution_id)
        .bind(self.execution.generation)
        .execute(&self.pool)
        .await
        .unwrap();
        sqlx::query(
            "insert into runs(input_command_id,execution_id,conversation_id,started_at,finished_at)
             values($1,$2,$3,$4,$4)",
        )
        .bind(command)
        .bind(self.execution.execution_id)
        .bind(self.child)
        .bind(at)
        .execute(&self.pool)
        .await
        .unwrap();
    }

    fn scheduler(&self) -> Scheduler {
        Scheduler::new(
            self.pool.clone(),
            Dispatcher::channel().0,
            SchedulerConfig::default(),
        )
    }
}

async fn rule_counters(fx: &Fx) -> (String, i32, i32) {
    sqlx::query_as("select state,consecutive,total from nudge_rules where conversation_id=$1")
        .bind(fx.child)
        .fetch_one(&fx.pool)
        .await
        .unwrap()
}

#[tokio::test]
async fn a_job_result_wait_holds_idle_without_spending_nudges() {
    let pool = canterlot_hub::testkit::db().await;
    let fx = Fx::new(pool).await;
    let now = Utc::now();
    fx.prime_idle(now).await;
    fx.answer("Still working.", now - TimeDelta::minutes(10))
        .await;
    fx.rule(3, 20).await;
    fx.subscribe_parent().await;
    let job = fx.run_job().await;
    assert!(!fx.job_state(job).await.is_empty());
    fx.refresh_at(now).await;
    assert_eq!(fx.parent_events().await, 0, "no intermediate finish");
    fx.scheduler()
        .tick(now + TimeDelta::minutes(5))
        .await
        .unwrap();
    assert_eq!(
        fx.nudge_inputs().await,
        0,
        "no nudge while waiting for the job"
    );
    let (state, consecutive, total) = rule_counters(&fx).await;
    assert_eq!(state, "watching");
    assert_eq!((consecutive, total), (0, 0));
}

#[tokio::test]
async fn an_armed_nudge_timer_rechecks_the_job_wait_after_restart() {
    let pool = canterlot_hub::testkit::db().await;
    let fx = Fx::new(pool).await;
    let now = Utc::now();
    fx.prime_idle(now).await;
    fx.answer("Still working.", now - TimeDelta::minutes(10))
        .await;
    fx.rule(3, 20).await;
    let _job = fx.run_job().await;
    fx.refresh_at(now).await;
    let since: DateTime<Utc> = sqlx::query_scalar(
        "select activity_since from conversation_derived where conversation_id=$1",
    )
    .bind(fx.child)
    .fetch_one(&fx.pool)
    .await
    .unwrap();
    let last_turn: Option<DateTime<Utc>> =
        sqlx::query_scalar("select max(finished_at) from runs where conversation_id=$1")
            .bind(fx.child)
            .fetch_one(&fx.pool)
            .await
            .unwrap();
    let fingerprint = settle::fingerprint(Settled::Idle, since, last_turn, None);
    let existing: Option<Uuid> = sqlx::query_scalar(
        "select id from scheduled_jobs
         where kind='session_task' and state='pending' and conversation_id=$1
           and payload->>'action'='nudge' and payload->>'fingerprint'=$2",
    )
    .bind(fx.child)
    .bind(&fingerprint)
    .fetch_optional(&fx.pool)
    .await
    .unwrap();
    let due = now + TimeDelta::minutes(4);
    if let Some(id) = existing {
        sqlx::query("update scheduled_jobs set run_at=$2 where id=$1")
            .bind(id)
            .bind(due)
            .execute(&fx.pool)
            .await
            .unwrap();
    } else {
        sqlx::query(
            "insert into scheduled_jobs(id,kind,owner_id,conversation_id,run_at,payload)
             values($1,'session_task',$2,$3,$4,$5)",
        )
        .bind(Uuid::now_v7())
        .bind(fx.owner)
        .bind(fx.child)
        .bind(due)
        .bind(json!({
            "action": "nudge",
            "rule_id": fx.child,
            "fingerprint": fingerprint,
            "signals": {"no_marker": true},
        }))
        .execute(&fx.pool)
        .await
        .unwrap();
    }
    sqlx::query(
        "update nudge_rules set state='pending', held_fingerprint=$2 where conversation_id=$1",
    )
    .bind(fx.child)
    .bind(&fingerprint)
    .execute(&fx.pool)
    .await
    .unwrap();
    // Новый планировщик — как после перезапуска хаба.
    fx.scheduler().tick(due).await.unwrap();
    assert_eq!(fx.nudge_inputs().await, 0);
    let (_, consecutive, total) = rule_counters(&fx).await;
    assert_eq!((consecutive, total), (0, 0));
}

#[tokio::test]
async fn a_terminal_result_delivery_failure_closes_the_wait_with_a_reason() {
    let pool = canterlot_hub::testkit::db().await;
    let fx = Fx::new(pool).await;
    let now = Utc::now();
    fx.prime_idle(now).await;
    fx.answer("Still working.", now - TimeDelta::minutes(10))
        .await;
    fx.subscribe_parent().await;
    let job = fx.run_job().await;
    fx.finish_job(job, ProtoJobOutcome::Succeeded).await;
    assert_eq!(fx.job_state(job).await, "succeeded");
    let (scheduled_id, payload): (Uuid, Value) = sqlx::query_as(
        "select id,payload from scheduled_jobs
         where kind='session_task' and conversation_id=$1
           and payload->>'action'='job_result' and payload->>'job_id'=$2
         order by created_at desc limit 1",
    )
    .bind(fx.child)
    .bind(job.to_string())
    .fetch_one(&fx.pool)
    .await
    .unwrap();
    sqlx::query("update scheduled_jobs set state='failed', failures=1, result=$2 where id=$1")
        .bind(scheduled_id)
        .bind(json!({"error": "invalid_content"}))
        .execute(&fx.pool)
        .await
        .unwrap();
    let (owner, child) = (fx.owner, fx.child);
    db::in_tx(&fx.pool, move |conn| {
        Box::pin(async move {
            session_tools::jobs::abandon_in_tx(conn, owner, Some(child), &payload, now).await
        })
    })
    .await
    .unwrap();
    let reason: Option<String> =
        sqlx::query_scalar("select result_close_reason from jobs where id=$1")
            .bind(job)
            .fetch_one(&fx.pool)
            .await
            .unwrap();
    assert!(
        reason
            .as_deref()
            .is_some_and(|reason| reason.contains("invalid_content")),
        "visible close reason: {reason:?}"
    );
    let status = session_tools::call(
        &fx.context,
        &fx.caller(),
        "job.status",
        json!({"job_id": job}),
    )
    .await
    .unwrap();
    assert_eq!(status["result_error"], json!(reason.unwrap()));
    fx.refresh_at(now + TimeDelta::seconds(30)).await;
    assert_eq!(fx.parent_events().await, 1, "the wait closes");
}

#[tokio::test]
async fn archival_closes_the_job_wait_without_leaking_output() {
    let pool = canterlot_hub::testkit::db().await;
    let fx = Fx::new(pool).await;
    let now = Utc::now();
    fx.prime_idle(now).await;
    fx.answer("Still working.", now - TimeDelta::minutes(10))
        .await;
    let job = fx.run_job().await;
    fx.finish_job(job, ProtoJobOutcome::Succeeded).await;
    sqlx::query("update conversations set archived_at=$2 where id=$1")
        .bind(fx.child)
        .bind(now)
        .execute(&fx.pool)
        .await
        .unwrap();
    fx.refresh_at(now + TimeDelta::seconds(10)).await;
    let reason: Option<String> =
        sqlx::query_scalar("select result_close_reason from jobs where id=$1")
            .bind(job)
            .fetch_one(&fx.pool)
            .await
            .unwrap();
    assert_eq!(reason.as_deref(), Some("archived"));
    let leaked: i64 = sqlx::query_scalar(
        "select count(*) from inputs where conversation_id=$1 and idempotency_key='note:job:'||$2::text",
    )
    .bind(fx.child)
    .bind(job)
    .fetch_one(&fx.pool)
    .await
    .unwrap();
    assert_eq!(leaked, 0);
}

#[tokio::test]
async fn results_are_handled_in_reverse_order_and_old_idle_is_not_replayed() {
    let pool = canterlot_hub::testkit::db().await;
    let fx = Fx::new(pool).await;
    let now = Utc::now();
    fx.prime_idle(now).await;
    fx.answer("Still working.", now - TimeDelta::minutes(10))
        .await;
    fx.subscribe_parent().await;
    let first = fx.run_job().await;
    let second = fx.run_job().await;
    fx.refresh_at(now).await;
    assert_eq!(fx.parent_events().await, 0);
    // Второе задание завершается и обрабатывается первым.
    fx.finish_job(second, ProtoJobOutcome::Succeeded).await;
    assert!(matches!(
        fx.deliver_result(second).await,
        JobOutcome::Done(_)
    ));
    let (input2, _, _) = fx.result_input(second).await.unwrap();
    fx.mark_processed(input2, "processed second").await;
    fx.refresh_at(now + TimeDelta::seconds(5)).await;
    assert_eq!(fx.parent_events().await, 0, "the first job still waits");
    fx.finish_job(first, ProtoJobOutcome::Succeeded).await;
    assert!(matches!(
        fx.deliver_result(first).await,
        JobOutcome::Done(_)
    ));
    let (input1, _, _) = fx.result_input(first).await.unwrap();
    fx.mark_processed(input1, "processed first").await;
    fx.refresh_at(now + TimeDelta::seconds(10)).await;
    assert_eq!(fx.parent_events().await, 0, "old idle is not replayed");
    fx.finished_turn_at(now + TimeDelta::seconds(20)).await;
    fx.refresh_at(now + TimeDelta::seconds(30)).await;
    assert_eq!(fx.parent_events().await, 1, "valid new activity resumes");
}

#[tokio::test]
async fn explicit_final_and_question_pass_the_job_wait() {
    let pool = canterlot_hub::testkit::db().await;
    let fx = Fx::new(pool).await;
    let now = Utc::now();
    fx.prime_idle(now).await;
    fx.answer("STATUS: DONE", now - TimeDelta::minutes(10))
        .await;
    fx.rule(3, 20).await;
    fx.subscribe_parent().await;
    let _job = fx.run_job().await;
    fx.refresh_at(now).await;
    fx.scheduler()
        .tick(now + TimeDelta::seconds(1))
        .await
        .unwrap();
    assert_eq!(
        fx.parent_events().await,
        1,
        "an explicit final is delivered"
    );

    let pool2 = canterlot_hub::testkit::db().await;
    let fq = Fx::new(pool2).await;
    fq.prime_idle(now).await;
    fq.answer("Which branch should I use?", now - TimeDelta::minutes(10))
        .await;
    fq.rule(3, 20).await;
    fq.subscribe_parent().await;
    let _job = fq.run_job().await;
    fq.refresh_at(now).await;
    fq.scheduler()
        .tick(now + TimeDelta::seconds(1))
        .await
        .unwrap();
    assert_eq!(fq.parent_events().await, 1, "a question is delivered");
}

#[tokio::test]
async fn board_waits_and_alarms_do_not_see_the_intermediate_idle() {
    let pool = canterlot_hub::testkit::db().await;
    let fx = Fx::new(pool).await;
    let now = Utc::now();
    fx.prime_idle(now).await;
    fx.answer("Still working.", now - TimeDelta::minutes(10))
        .await;
    fx.subscribe_parent().await;
    sqlx::query("insert into plan_boards(orchestrator_conversation_id,owner_id) values($1,$2)")
        .bind(fx.parent)
        .bind(fx.owner)
        .execute(&fx.pool)
        .await
        .unwrap();
    sqlx::query(
        "insert into plan_tasks(id,owner_id,orchestrator_conversation_id,number,title,state,
                                executor_conversation_id)
         values($1,$2,$3,1,'task','in_progress',$4)",
    )
    .bind(Uuid::now_v7())
    .bind(fx.owner)
    .bind(fx.parent)
    .bind(fx.child)
    .execute(&fx.pool)
    .await
    .unwrap();
    let _job = fx.run_job().await;
    fx.refresh_at(now).await;
    assert_eq!(fx.parent_events().await, 0);
    let task_state: String =
        sqlx::query_scalar("select state from plan_tasks where executor_conversation_id=$1")
            .bind(fx.child)
            .fetch_one(&fx.pool)
            .await
            .unwrap();
    assert_eq!(task_state, "in_progress");
    let current = {
        let mut conn = fx.pool.acquire().await.unwrap();
        subs::current_in_tx(&mut conn, fx.child, now, &fx.context.settle)
            .await
            .unwrap()
    };
    assert!(current.is_none(), "wait and alarm projection stay pending");
}

#[tokio::test]
async fn foreign_and_inline_jobs_do_not_hold_the_idle() {
    let pool = canterlot_hub::testkit::db().await;
    let fx = Fx::new(pool).await;
    let now = Utc::now();
    fx.prime_idle(now).await;
    fx.answer("Still working.", now - TimeDelta::minutes(10))
        .await;
    fx.subscribe_parent().await;
    // Задание другого разговора того же владельца.
    let other = testkit::seed_conversation(&fx.pool, fx.owner, fx.machine).await;
    sqlx::query(
        "insert into jobs(id,owner_id,conversation_id,domain,machine_id,workdir,shell,
                          timeout_seconds,state,delivery,call_id)
         values($1,$2,$3,'personal',$4,'/tmp/w','sleep 1',60,'running','message',$5)",
    )
    .bind(Uuid::now_v7())
    .bind(fx.owner)
    .bind(other)
    .bind(fx.machine)
    .bind(Uuid::now_v7())
    .execute(&fx.pool)
    .await
    .unwrap();
    // Завершённое inline-задание самого разговора.
    let inline = fx.run_job().await;
    sqlx::query("update jobs set delivery='inline' where id=$1")
        .bind(inline)
        .execute(&fx.pool)
        .await
        .unwrap();
    fx.finish_job(inline, ProtoJobOutcome::Succeeded).await;
    fx.refresh_at(now).await;
    fx.scheduler()
        .tick(now + TimeDelta::seconds(1))
        .await
        .unwrap();
    assert_eq!(fx.parent_events().await, 1);
}

#[tokio::test]
async fn counters_pair_total_attempts_with_max_total_and_series_with_max_consecutive() {
    let pool = canterlot_hub::testkit::db().await;
    let fx = Fx::new(pool).await;
    let now = Utc::now();
    fx.prime_idle(now).await;
    fx.answer("Still working.", now - TimeDelta::minutes(10))
        .await;
    fx.rule(3, 20).await;
    sqlx::query("update nudge_rules set consecutive=1,total=19 where conversation_id=$1")
        .bind(fx.child)
        .execute(&fx.pool)
        .await
        .unwrap();
    fx.refresh_at(now).await;
    fx.scheduler()
        .tick(now + TimeDelta::minutes(5))
        .await
        .unwrap();
    let origin: Value = sqlx::query_scalar(
        "select origin from inputs where conversation_id=$1 and origin->>'kind'='nudge'
         order by input_seq limit 1",
    )
    .bind(fx.child)
    .fetch_one(&fx.pool)
    .await
    .unwrap();
    assert_eq!(origin["attempt"], 20, "{origin}");
    assert_eq!(origin["max_total"], 20, "{origin}");
    assert_eq!(origin["consecutive"], 2, "{origin}");
    assert_eq!(origin["max_consecutive"], 3, "{origin}");
}
#[tokio::test]
async fn ambiguous_and_late_result_acceptance_holds_the_gap_and_never_replays_old_idle() {
    let pool = canterlot_hub::testkit::db().await;
    let fx = Fx::new(pool).await;
    let now = Utc::now();
    fx.prime_idle(now).await;
    fx.answer("Still working.", now - TimeDelta::minutes(10))
        .await;
    fx.subscribe_parent().await;
    let job = fx.run_job().await;
    fx.finish_job(job, ProtoJobOutcome::Succeeded).await;
    assert!(matches!(fx.deliver_result(job).await, JobOutcome::Done(_)));
    let (input, _, _) = fx.result_input(job).await.unwrap();
    sqlx::query("update inputs set state='acceptance_unconfirmed' where id=$1")
        .bind(input)
        .execute(&fx.pool)
        .await
        .unwrap();
    fx.refresh_at(now).await;
    assert_eq!(fx.parent_events().await, 0, "ambiguous receipt holds");
    sqlx::query("update inputs set state='accepted' where id=$1")
        .bind(input)
        .execute(&fx.pool)
        .await
        .unwrap();
    fx.refresh_at(now + TimeDelta::seconds(5)).await;
    assert_eq!(fx.parent_events().await, 0, "gap after acceptance holds");
    fx.mark_evidence(input, "processed late").await;
    fx.refresh_at(now + TimeDelta::seconds(10)).await;
    assert_eq!(fx.parent_events().await, 0, "old idle is not replayed");
    fx.finished_turn_at(now + TimeDelta::seconds(20)).await;
    fx.refresh_at(now + TimeDelta::seconds(30)).await;
    assert_eq!(fx.parent_events().await, 1, "new activity resumes");
}
async fn gate_idle(fx: &Fx, fingerprint: &str, now: DateTime<Utc>) -> bool {
    let mut tx = db::begin(&fx.pool).await.unwrap();
    let held =
        session_tools::nudge::gate_in_tx(&mut tx, fx.child, Settled::Idle, fingerprint, now, true)
            .await
            .unwrap();
    tx.commit().await.unwrap();
    held
}

async fn input_command(fx: &Fx, input: Uuid) -> (Uuid, Option<Uuid>) {
    sqlx::query_as(
        "select i.command_id, c.execution_id
         from inputs i join commands c on c.id=i.command_id where i.id=$1",
    )
    .bind(input)
    .fetch_one(&fx.pool)
    .await
    .unwrap()
}

async fn insert_open_run(fx: &Fx, input: Uuid, at: DateTime<Utc>) {
    let (command, execution) = input_command(fx, input).await;
    sqlx::query(
        "insert into runs(input_command_id,execution_id,conversation_id,started_at,finished_at)
         values($1,$2,$3,$4,null) on conflict (input_command_id) do nothing",
    )
    .bind(command)
    .bind(execution.unwrap_or(fx.execution.execution_id))
    .bind(fx.child)
    .bind(at)
    .execute(&fx.pool)
    .await
    .unwrap();
}

async fn result_handled(fx: &Fx, job: Uuid) -> bool {
    sqlx::query_scalar("select result_handled_at is not null from jobs where id=$1")
        .bind(job)
        .fetch_one(&fx.pool)
        .await
        .unwrap()
}

async fn result_close(fx: &Fx, job: Uuid) -> (Option<String>, Option<DateTime<Utc>>) {
    sqlx::query_as("select result_close_reason, result_closed_at from jobs where id=$1")
        .bind(job)
        .fetch_one(&fx.pool)
        .await
        .unwrap()
}

#[tokio::test]
async fn a_normal_acceptance_slot_and_unfinished_run_are_not_processing() {
    let pool = canterlot_hub::testkit::db().await;
    let fx = Fx::new(pool).await;
    let now = Utc::now();
    fx.prime_idle(now).await;
    fx.answer("Still working.", now - TimeDelta::minutes(10))
        .await;
    fx.subscribe_parent().await;
    let job = fx.run_job().await;
    fx.finish_job(job, ProtoJobOutcome::Succeeded).await;
    assert!(matches!(fx.deliver_result(job).await, JobOutcome::Done(_)));
    let (input, _, _) = fx.result_input(job).await.unwrap();
    let (command, _) = input_command(&fx, input).await;
    sqlx::query(
        "update commands set execution_id=$2, execution_generation=$3, dispatch_attempt=1,
                delivery_state='completed', last_status='accepted', last_status_rank=3
         where id=$1",
    )
    .bind(command)
    .bind(fx.execution.execution_id)
    .bind(fx.execution.generation)
    .execute(&fx.pool)
    .await
    .unwrap();
    sqlx::query("update inputs set state='accepted', agent_confirmed_at=$2 where id=$1")
        .bind(input)
        .bind(now)
        .execute(&fx.pool)
        .await
        .unwrap();
    sqlx::query(
        "update queue_state set run_slot='running', run_slot_input_id=$2,
                run_slot_attempt=null, run_slot_since=$3 where conversation_id=$1",
    )
    .bind(fx.child)
    .bind(input)
    .bind(now)
    .execute(&fx.pool)
    .await
    .unwrap();
    insert_open_run(&fx, input, now).await;
    assert!(gate_idle(&fx, "accepted-open-run", now).await);
    assert!(
        !result_handled(&fx, job).await,
        "acceptance alone is not processing"
    );
    assert_eq!(fx.parent_events().await, 0);
    assert_eq!(fx.nudge_inputs().await, 0);
}

#[tokio::test]
async fn a_late_receipt_with_started_unfinished_run_is_not_processing_either() {
    let pool = canterlot_hub::testkit::db().await;
    let fx = Fx::new(pool).await;
    let now = Utc::now();
    fx.prime_idle(now).await;
    fx.answer("Still working.", now - TimeDelta::minutes(10))
        .await;
    fx.subscribe_parent().await;
    let job = fx.run_job().await;
    fx.finish_job(job, ProtoJobOutcome::Succeeded).await;
    assert!(matches!(fx.deliver_result(job).await, JobOutcome::Done(_)));
    let (input, command, _) = fx.result_input(job).await.unwrap();
    let dispatched = dispatch_next(
        &fx.pool,
        fx.child,
        GateInputs {
            machine_available: true,
            machine_reconciled: true,
            session_capabilities: vec!["pilot_v1".into()],
        },
        Uuid::now_v7(),
    )
    .await
    .unwrap();
    assert_eq!(
        dispatched,
        DispatchOutcome::Dispatched {
            input_id: input,
            command_id: command,
            attempt: 1,
            machine_id: fx.machine,
            execution_id: fx.execution.execution_id,
            generation: fx.execution.generation,
        }
    );
    assert_eq!(
        apply_input_receipt(
            &fx.pool,
            command,
            1,
            InputReceipt::AcceptanceUndetermined,
            Uuid::now_v7(),
        )
        .await
        .unwrap(),
        ApplyOutcome::Applied {
            input_state: InputState::AcceptanceUnconfirmed
        }
    );
    assert_eq!(
        apply_input_receipt(&fx.pool, command, 1, InputReceipt::Accepted, Uuid::now_v7())
            .await
            .unwrap(),
        ApplyOutcome::Applied {
            input_state: InputState::Accepted
        }
    );
    let state: String = sqlx::query_scalar("select state from inputs where id=$1")
        .bind(input)
        .fetch_one(&fx.pool)
        .await
        .unwrap();
    assert_eq!(state, "accepted");
    insert_open_run(&fx, input, now).await;
    assert!(gate_idle(&fx, "late-open-run", now).await);
    assert!(
        !result_handled(&fx, job).await,
        "late acceptance alone is not processing"
    );
    assert_eq!(fx.parent_events().await, 0);
    assert_eq!(fx.nudge_inputs().await, 0);
}

#[tokio::test]
async fn only_the_input_commands_own_terminal_execution_counts_as_turn_failure() {
    let pool = canterlot_hub::testkit::db().await;
    let fx = Fx::new(pool).await;
    let now = Utc::now();
    fx.prime_idle(now).await;
    fx.answer("Still working.", now - TimeDelta::minutes(10))
        .await;
    let job = fx.run_job().await;
    fx.finish_job(job, ProtoJobOutcome::Succeeded).await;
    assert!(matches!(fx.deliver_result(job).await, JobOutcome::Done(_)));
    let (input, _, _) = fx.result_input(job).await.unwrap();
    let (command, _) = input_command(&fx, input).await;
    sqlx::query(
        "update commands set execution_id=$2, execution_generation=$3, dispatch_attempt=1,
                delivery_state='completed', last_status='accepted', last_status_rank=3
         where id=$1",
    )
    .bind(command)
    .bind(fx.execution.execution_id)
    .bind(fx.execution.generation)
    .execute(&fx.pool)
    .await
    .unwrap();
    sqlx::query("update inputs set state='accepted', agent_confirmed_at=$2 where id=$1")
        .bind(input)
        .bind(now)
        .execute(&fx.pool)
        .await
        .unwrap();
    sqlx::query(
        "update queue_state set run_slot='free', run_slot_input_id=null,
                run_slot_attempt=null, run_slot_since=$2 where conversation_id=$1",
    )
    .bind(fx.child)
    .bind(now)
    .execute(&fx.pool)
    .await
    .unwrap();
    // Чужое терминальное исполнение того же разговора не закрывает ожидание.
    let other = Uuid::now_v7();
    sqlx::query(
        "insert into executions(id,conversation_id,generation,state,outcome,updated_at)
         values($1,$2,(select coalesce(max(generation),0)+1 from executions where conversation_id=$2),
                'failed','other_failure',$3)",
    )
    .bind(other)
    .bind(fx.child)
    .bind(now + TimeDelta::seconds(1))
    .execute(&fx.pool)
    .await
    .unwrap();
    assert!(gate_idle(&fx, "foreign-terminal", now).await);
    assert!(
        !result_handled(&fx, job).await,
        "other execution does not count"
    );
    // Собственное исполнение команды сорвалось — ожидание закрыто как ошибка хода.
    sqlx::query(
        "update executions set state='failed', outcome='turn_failed', updated_at=$2 where id=$1",
    )
    .bind(fx.execution.execution_id)
    .bind(now + TimeDelta::seconds(2))
    .execute(&fx.pool)
    .await
    .unwrap();
    assert!(gate_idle(&fx, "foreign-terminal", now + TimeDelta::seconds(3)).await);
    assert!(
        result_handled(&fx, job).await,
        "matching turn failure counts"
    );
    let reservation: Option<(String, String)> = sqlx::query_as(
        "select fingerprint, state from job_wait_reservations where conversation_id=$1",
    )
    .bind(fx.child)
    .fetch_optional(&fx.pool)
    .await
    .unwrap();
    assert_eq!(
        reservation,
        Some(("foreign-terminal".to_owned(), "drained".to_owned())),
        "the old idle fingerprint stays suppressed and is drained"
    );
    assert!(gate_idle(&fx, "foreign-terminal", now + TimeDelta::seconds(4)).await);
    assert!(
        !gate_idle(&fx, "new-idle", now + TimeDelta::seconds(5)).await,
        "a distinct new idle passes after the reservation is drained"
    );
}

#[tokio::test]
async fn a_closed_result_is_not_delivered_after_unarchive() {
    let pool = canterlot_hub::testkit::db().await;
    let fx = Fx::new(pool).await;
    let now = Utc::now();
    fx.prime_idle(now).await;
    fx.answer("Still working.", now - TimeDelta::minutes(10))
        .await;
    fx.subscribe_parent().await;
    let job = fx.run_job().await;
    fx.finish_job(job, ProtoJobOutcome::Succeeded).await;
    sqlx::query("update conversations set archived_at=$2 where id=$1")
        .bind(fx.child)
        .bind(now)
        .execute(&fx.pool)
        .await
        .unwrap();
    fx.refresh_at(now + TimeDelta::seconds(5)).await;
    let closed = result_close(&fx, job).await;
    assert_eq!(closed.0.as_deref(), Some("archived"));
    assert!(closed.1.is_some());
    sqlx::query("update conversations set archived_at=null, memory_domain='work' where id=$1")
        .bind(fx.child)
        .execute(&fx.pool)
        .await
        .unwrap();
    let outcome = fx.deliver_result(job).await;
    assert!(
        matches!(outcome, JobOutcome::Cancelled("domain_mismatch")),
        "{outcome:?}"
    );
    assert!(fx.result_input(job).await.is_none(), "no result input");
    assert_eq!(result_close(&fx, job).await, closed);

    sqlx::query("update conversations set memory_domain='personal' where id=$1")
        .bind(fx.child)
        .execute(&fx.pool)
        .await
        .unwrap();
    let outcome = fx.deliver_result(job).await;
    assert!(
        matches!(outcome, JobOutcome::Cancelled("result_wait_closed")),
        "{outcome:?}"
    );
    assert!(
        fx.result_input(job).await.is_none(),
        "no output resubmission"
    );
    assert_eq!(result_close(&fx, job).await, closed);
    assert_eq!(
        sqlx::query_scalar::<_, i64>(
            "select count(*) from inputs where conversation_id=$1 and idempotency_key='note:job:'||$2",
        )
        .bind(fx.child)
        .bind(job.to_string())
        .fetch_one(&fx.pool)
        .await
        .unwrap(),
        0
    );

    // Отвязанный заказчик: отказ по принадлежности, а не раскрытие закрытого состояния.
    sqlx::query("update jobs set conversation_id=null where id=$1")
        .bind(job)
        .execute(&fx.pool)
        .await
        .unwrap();
    let outcome = fx.deliver_result(job).await;
    assert!(
        matches!(outcome, JobOutcome::Cancelled("not_the_caller")),
        "{outcome:?}"
    );
    assert!(fx.result_input(job).await.is_none(), "no result input");
    assert_eq!(result_close(&fx, job).await, closed);
}

#[sqlx::test(migrations = false)]
async fn upgrade_backfill_keeps_open_acceptance_and_closes_known_delivery_errors(
    pool: PgPool,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let old = sqlx::migrate::Migrator {
        migrations: canterlot_hub::db::MIGRATOR
            .iter()
            .filter(|migration| migration.version < 253)
            .cloned()
            .collect::<Vec<_>>()
            .into(),
        ..sqlx::migrate::Migrator::DEFAULT
    };
    old.run(&pool).await?;
    let seed = testkit::seed(&pool).await;
    let conversation = seed.conversation_id;
    sqlx::query(
        "insert into executions(id,conversation_id,generation,state) values($1,$2,$3,'running')",
    )
    .bind(Uuid::now_v7())
    .bind(conversation)
    .bind(1i64)
    .execute(&pool)
    .await?;
    let execution: Uuid = sqlx::query_scalar(
        "select id from executions where conversation_id=$1 order by generation desc limit 1",
    )
    .bind(conversation)
    .fetch_one(&pool)
    .await?;
    let make_job = |state: &'static str| {
        let pool = pool.clone();
        let owner = seed.owner_id;
        let machine = seed.machine_id;
        async move {
            let id = Uuid::now_v7();
            sqlx::query(
                "insert into jobs(id,owner_id,conversation_id,domain,machine_id,workdir,shell,
                                  timeout_seconds,state,delivery,call_id)
                 values($1,$2,$3,'personal',$4,'/tmp/w','make',60,$5,'message',$6)",
            )
            .bind(id)
            .bind(owner)
            .bind(conversation)
            .bind(machine)
            .bind(state)
            .bind(Uuid::now_v7())
            .execute(&pool)
            .await
            .unwrap();
            id
        }
    };
    let open_job = make_job("succeeded").await;
    let finished_job = make_job("succeeded").await;
    let failed_job = make_job("succeeded").await;
    let pending_job = make_job("succeeded").await;
    for (seq, job, finished) in [(1i64, open_job, false), (2, finished_job, true)] {
        let command = Uuid::now_v7();
        sqlx::query(
            "insert into commands(id,machine_id,conversation_id,execution_id,execution_generation,
                                  kind,payload,delivery_state)
             values($1,$2,$3,$4,1,'deliver_input','{}','completed')",
        )
        .bind(command)
        .bind(seed.machine_id)
        .bind(conversation)
        .bind(execution)
        .execute(&pool)
        .await?;
        let input = Uuid::now_v7();
        sqlx::query(
            "insert into inputs(id,conversation_id,owner_id,input_seq,idempotency_key,content,
                                state,command_id,received_at)
             values($1,$2,$3,$4,$5,'[]','accepted',$6,clock_timestamp())",
        )
        .bind(input)
        .bind(conversation)
        .bind(seed.owner_id)
        .bind(seq)
        .bind(format!("note:job:{job}"))
        .bind(command)
        .execute(&pool)
        .await?;
        sqlx::query(
            "insert into runs(input_command_id,execution_id,conversation_id,started_at,finished_at)
             values($1,$2,$3,$4,$5)",
        )
        .bind(command)
        .bind(execution)
        .bind(conversation)
        .bind(Utc::now())
        .bind(finished.then_some(Utc::now()))
        .execute(&pool)
        .await?;
    }
    let task = |state: &'static str, result: Value, job: Uuid| {
        let pool = pool.clone();
        let owner = seed.owner_id;
        async move {
            sqlx::query(
                "insert into scheduled_jobs(id,kind,owner_id,conversation_id,run_at,payload,state,result)
                 values($1,'session_task',$2,$3,clock_timestamp(),$4,$5,$6)",
            )
            .bind(Uuid::now_v7())
            .bind(owner)
            .bind(conversation)
            .bind(json!({"action":"job_result","job_id":job}))
            .bind(state)
            .bind(result)
            .execute(&pool)
            .await
            .unwrap();
        }
    };
    task("failed", json!({"error":"invalid_content"}), failed_job).await;
    task("pending", json!(null), pending_job).await;
    let input_count: i64 = sqlx::query_scalar("select count(*) from inputs")
        .fetch_one(&pool)
        .await?;
    let task_count: i64 = sqlx::query_scalar("select count(*) from scheduled_jobs")
        .fetch_one(&pool)
        .await?;
    canterlot_hub::db::MIGRATOR.run(&pool).await?;
    let row = |job: Uuid| {
        let pool = pool.clone();
        async move {
            sqlx::query_as::<_, (Option<chrono::DateTime<Utc>>, Option<chrono::DateTime<Utc>>, Option<String>)>(
                "select result_handled_at, result_closed_at, result_close_reason from jobs where id=$1",
            )
            .bind(job)
            .fetch_one(&pool)
            .await
            .unwrap()
        }
    };
    let (handled, closed, _) = row(open_job).await;
    assert!(
        handled.is_none() && closed.is_none(),
        "open accepted stays open"
    );
    let (handled, closed, _) = row(finished_job).await;
    assert!(
        handled.is_some() && closed.is_none(),
        "finished run is handled"
    );
    let (handled, closed, reason) = row(failed_job).await;
    assert!(
        handled.is_none() && closed.is_some(),
        "known failure closes"
    );
    let reason = reason.unwrap_or_default();
    assert!(reason.contains("invalid_content"), "{reason}");
    assert!(reason.len() <= 200, "bounded reason: {reason}");
    let (handled, closed, _) = row(pending_job).await;
    assert!(
        handled.is_none() && closed.is_none(),
        "pending delivery stays open"
    );
    assert_eq!(
        sqlx::query_scalar::<_, i64>("select count(*) from inputs")
            .fetch_one(&pool)
            .await?,
        input_count
    );
    assert_eq!(
        sqlx::query_scalar::<_, i64>("select count(*) from scheduled_jobs")
            .fetch_one(&pool)
            .await?,
        task_count
    );
    Ok(())
}
