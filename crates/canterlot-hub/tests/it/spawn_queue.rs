//! Очередь запусков C2: постановка, задание `spawn_dequeue`, отмена, страж, сроки.

use std::sync::Arc;

use axum::http::Method;
use canterlot_hub::{
    activity::Thresholds,
    config::{ActivityConfig, LimitsConfig, SchedulerConfig, SessionToolsConfig},
    crunch::JobOutcome,
    dispatcher::Dispatcher,
    http,
    requests::{self, DecisionResult},
    scheduler::{ClaimedJob, JobKind, Scheduler},
    session::Registry,
    session_tools::{
        self, Caller, TOOLS, ToolContext, ToolErrorCode as Code, jobs, settle::SettleConfig,
        spawn_queue,
    },
    testkit::{self, FakeSession, TestClient},
};
use canterlot_proto::requests::{DecisionPayload, PermissionBehavior};
use chrono::{DateTime, Utc};
use serde_json::{Value, json};
use sqlx::PgPool;
use uuid::Uuid;

use crate::support::locks::{assert_free, pid, waiting_behind};

const CAPABILITIES: [&str; 3] = ["pilot_v1", "instructions_v1", "session_tools_v1"];

struct Fx {
    pool: PgPool,
    context: ToolContext,
    owner: Uuid,
    machine: Uuid,
    parent: Uuid,
    execution: Uuid,
    session: Option<FakeSession>,
}

fn model(id: &str, efforts: &[&str]) -> Value {
    json!({"id": id, "title": id, "efforts": efforts})
}

async fn catalog(pool: &PgPool, machine: Uuid, harness: &str, provider: &str, models: Value) {
    sqlx::query(
        "insert into machine_harnesses(machine_id,harness,provider,title,images,settings_midsession,
                                       permission_modes,models,settings_midsession_effort)
         values($1,$2,$3,$2,true,true,'[\"owner\",\"ask\",\"bypass\",\"read_only\"]',$4,true)",
    )
    .bind(machine)
    .bind(harness)
    .bind(provider)
    .bind(models)
    .execute(pool)
    .await
    .unwrap();
}

async fn catalog_account(
    pool: &PgPool,
    machine: Uuid,
    harness: &str,
    provider: &str,
    account: &str,
    models: Value,
) {
    sqlx::query(
        "insert into machine_harnesses(machine_id,harness,provider,title,account,images,
                                       settings_midsession,permission_modes,models,
                                       settings_midsession_effort)
         values($1,$2,$3,$2,$4,true,true,'[\"owner\",\"ask\",\"bypass\",\"read_only\"]',$5,true)
         on conflict(machine_id,harness) do update set
           provider=excluded.provider,account=excluded.account,models=excluded.models,
           permission_modes=excluded.permission_modes",
    )
    .bind(machine)
    .bind(harness)
    .bind(provider)
    .bind(account)
    .bind(models)
    .execute(pool)
    .await
    .unwrap();
}

impl Fx {
    async fn new(pool: PgPool) -> Self {
        // Фикстуры создают детей вплотную: пауза запусков включается только там,
        // где её проверяют, чтобы не менять смысл старых сценариев очереди.
        Self::with_config(pool, no_stagger()).await
    }

    async fn with_config(pool: PgPool, config: SessionToolsConfig) -> Self {
        let seed = testkit::seed(&pool).await;
        let registry = Registry::new(Default::default());
        let session = testkit::fake_session(&registry, seed.machine_id, &CAPABILITIES, true);
        for (harness, provider, models) in [
            (
                "opencode",
                "opencode",
                json!([
                    model(
                        "opencode-go/deepseek-v4.1-flash",
                        &["low", "medium", "high"]
                    ),
                    model("opencode-go/beam-free", &["low", "medium"]),
                ]),
            ),
            (
                "claude_code",
                "claude",
                json!([model("opus[1m]", &["low", "medium", "high"])]),
            ),
        ] {
            catalog(&pool, seed.machine_id, harness, provider, models).await;
        }
        sqlx::query(
            "update machines set availability='available',capabilities=array['pilot_v1'],limits_ok=true,
               allowed_roots='[\"/tmp\"]',worktree_root='/data/worktrees' where id=$1",
        )
        .bind(seed.machine_id)
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "update conversations set title='Родитель',harness='opencode',model='opencode-go/beam-free',
               effort='medium',permission_mode='bypass',workdir='/tmp/w',memory_domain='personal' where id=$1",
        )
        .bind(seed.conversation_id)
        .execute(&pool)
        .await
        .unwrap();
        let started = canterlot_hub::executions::start(
            &pool,
            seed.owner_id,
            seed.conversation_id,
            Uuid::now_v7(),
        )
        .await
        .unwrap();
        sqlx::query("update owners set spawn_whitelist=$2 where id=$1")
            .bind(seed.owner_id)
            .bind(json!([
                {"harness":"opencode","model":"opencode-go/deepseek-v4.1-flash"},
                {"harness":"opencode","model":"opencode-go/beam-free"},
                {"harness":"claude_code","model":"opus[1m]"},
            ]))
            .execute(&pool)
            .await
            .unwrap();
        let (_dispatcher, _) = Dispatcher::channel();
        Self {
            context: ToolContext {
                memory: Default::default(),
                pool: pool.clone(),
                config: Arc::new(config),
                limits: Default::default(),
                settle: SettleConfig {
                    idle_quiet: std::time::Duration::from_secs(5),
                    idle_background_max: std::time::Duration::from_secs(15 * 60),
                    nudge_enabled: true,
                },
                alarms_enabled: true,
                nudge_enabled: true,
                routing_enabled: true,
                routing_stale: std::time::Duration::from_secs(1800),
                routing_queue_horizon: std::time::Duration::from_secs(6 * 3600),
                spawn_queue: Default::default(),
                guards: Default::default(),
                dispatcher: None,
                cloud: None,
                registry,
                shutdown: tokio_util::sync::CancellationToken::new(),
            },
            pool,
            owner: seed.owner_id,
            machine: seed.machine_id,
            parent: seed.conversation_id,
            execution: started.execution_id,
            session: Some(session),
        }
    }

    fn caller(&self) -> Caller {
        self.caller_with(Uuid::now_v7())
    }

    fn caller_with(&self, call_id: Uuid) -> Caller {
        Caller {
            owner_id: self.owner,
            conversation_id: self.parent,
            execution_id: self.execution,
            machine_id: self.machine,
            call_id,
        }
    }

    async fn call(&self, tool: &str, args: Value) -> Result<Value, session_tools::ToolError> {
        session_tools::call(&self.context, &self.caller(), tool, args).await
    }

    async fn spawn_direct(&self) -> Result<Value, session_tools::ToolError> {
        self.call(
            "sessions.spawn",
            json!({"harness":"opencode","model":"opencode-go/beam-free","brief":"b"}),
        )
        .await
    }

    /// Запуск вне белого списка ждёт решения владельца карточкой `spawn_approval`.
    async fn spawn_pending(&self) -> Uuid {
        sqlx::query("update owners set spawn_whitelist=$2 where id=$1")
            .bind(self.owner)
            .bind(json!([{"harness":"opencode","model":"opencode-go/beam-free"}]))
            .execute(&self.pool)
            .await
            .unwrap();
        let answer = self
            .call(
                "sessions.spawn",
                json!({
                    "harness":"opencode",
                    "model":"opencode-go/deepseek-v4.1-flash",
                    "brief":"b"
                }),
            )
            .await
            .unwrap();
        assert_eq!(answer["status"], "pending_approval", "{answer}");
        serde_json::from_value(answer["request_id"].clone()).unwrap()
    }

    async fn children(&self) -> i64 {
        sqlx::query_scalar("select count(*) from conversations where parent_conversation_id=$1")
            .bind(self.parent)
            .fetch_one(&self.pool)
            .await
            .unwrap()
    }

    async fn run_job(&self, payload: Value) -> JobOutcome {
        let job = ClaimedJob {
            id: Uuid::now_v7(),
            kind: JobKind::SessionTask,
            owner_id: self.owner,
            conversation_id: Some(self.parent),
            run_at: Utc::now(),
            payload,
            attempts: 0,
        };
        let runtime = spawn_queue::Runtime {
            registry: Some(&self.context.registry),
            session_tools: &self.context.config,
            spawn_queue: &self.context.spawn_queue,
            guards: &self.context.guards,
            routing_enabled: self.context.routing_enabled,
            routing_stale: self.context.routing_stale,
            routing_queue_horizon: self.context.routing_queue_horizon,
        };
        let thresholds = Thresholds::from(&ActivityConfig::default());
        let mut tx = self.pool.begin().await.unwrap();
        let outcome = jobs::run_in_tx(
            &mut tx,
            &job,
            Utc::now(),
            Uuid::now_v7(),
            Some(&self.context.registry),
            &self.context.settle,
            &thresholds,
            Some(&runtime),
            None,
            &LimitsConfig::default(),
            std::time::Duration::from_secs(60),
        )
        .await
        .unwrap();
        tx.commit().await.unwrap();
        outcome
    }

    async fn runtime_call(
        &self,
        queue_id: Uuid,
        start_now: bool,
    ) -> Result<spawn_queue::StartNowOutcome, session_tools::ToolError> {
        let runtime = spawn_queue::Runtime {
            registry: Some(&self.context.registry),
            session_tools: &self.context.config,
            spawn_queue: &self.context.spawn_queue,
            guards: &self.context.guards,
            routing_enabled: self.context.routing_enabled,
            routing_stale: self.context.routing_stale,
            routing_queue_horizon: self.context.routing_queue_horizon,
        };
        let mut tx = self.pool.begin().await.unwrap();
        let result = if start_now {
            spawn_queue::start_now_in_tx(
                &mut tx,
                &runtime,
                self.owner,
                self.parent,
                queue_id,
                Uuid::now_v7(),
                Utc::now(),
            )
            .await
        } else {
            unreachable!()
        };
        tx.commit().await.unwrap();
        result
    }

    async fn run_dequeue(&self, queue_id: Uuid, now: DateTime<Utc>) -> JobOutcome {
        self.run_dequeue_for(self.parent, queue_id, now).await
    }

    async fn run_dequeue_for(
        &self,
        parent: Uuid,
        queue_id: Uuid,
        now: DateTime<Utc>,
    ) -> JobOutcome {
        let job = ClaimedJob {
            id: Uuid::now_v7(),
            kind: JobKind::SessionTask,
            owner_id: self.owner,
            conversation_id: Some(parent),
            run_at: now,
            payload: json!({"action":"spawn_dequeue","queue_id":queue_id}),
            attempts: 0,
        };
        let runtime = spawn_queue::Runtime {
            registry: Some(&self.context.registry),
            session_tools: &self.context.config,
            spawn_queue: &self.context.spawn_queue,
            guards: &self.context.guards,
            routing_enabled: self.context.routing_enabled,
            routing_stale: self.context.routing_stale,
            routing_queue_horizon: self.context.routing_queue_horizon,
        };
        let thresholds = Thresholds::from(&ActivityConfig::default());
        let mut tx = self.pool.begin().await.unwrap();
        let outcome = jobs::run_in_tx(
            &mut tx,
            &job,
            now,
            Uuid::now_v7(),
            Some(&self.context.registry),
            &self.context.settle,
            &thresholds,
            Some(&runtime),
            None,
            &canterlot_hub::config::LimitsConfig::default(),
            std::time::Duration::from_secs(60),
        )
        .await
        .unwrap();
        tx.commit().await.unwrap();
        outcome
    }
}

async fn child_of(pool: &PgPool, parent: Uuid, harness: &str, model: &str, state: &str) -> Uuid {
    let id = Uuid::now_v7();
    sqlx::query(
        "insert into conversations(id,owner_id,machine_id,harness,workdir,model,effort,parent_conversation_id,spawn_depth,memory_domain)
         values($1,(select owner_id from conversations where id=$2),$3,$4,'/tmp/w',$5,'high',$2,1,
                (select memory_domain from conversations where id=$2))",
    )
    .bind(id)
    .bind(parent)
    .bind(sqlx::query_scalar::<_, Uuid>("select machine_id from conversations where id=$1").bind(parent).fetch_one(pool).await.unwrap())
    .bind(harness)
    .bind(model)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query("insert into queue_state(conversation_id) values($1) on conflict do nothing")
        .bind(id)
        .execute(pool)
        .await
        .unwrap();
    sqlx::query(
        "insert into conversation_derived(conversation_id,activity_state,queue_queued) values($1,$2,0)",
    )
    .bind(id)
    .bind(state)
    .execute(pool)
    .await
    .unwrap();
    id
}

/// Десять запусков в окне частоты: одиннадцатый встаёт в очередь.
async fn fill_rate(pool: &PgPool, parent: Uuid) {
    for _ in 0..10 {
        child_of(pool, parent, "opencode", "opencode-go/beam-free", "idle").await;
    }
}

async fn queue_row(
    pool: &PgPool,
    id: Uuid,
) -> (String, String, Value, Option<Uuid>, DateTime<Utc>) {
    sqlx::query_as("select state,reason,detail,child_id,not_before from spawn_queue where id=$1")
        .bind(id)
        .fetch_one(pool)
        .await
        .unwrap()
}

/// Сохранённые аргументы элемента очереди: очередь видит канонический маршрут.
async fn queue_args(pool: &PgPool, id: Uuid) -> Value {
    sqlx::query_scalar("select spec->'args' from spawn_queue where id=$1")
        .bind(id)
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn make_due(pool: &PgPool, id: Uuid) {
    sqlx::query("update spawn_queue set not_before=now()-interval '1 second' where id=$1")
        .bind(id)
        .execute(pool)
        .await
        .unwrap();
}

async fn notes_for(pool: &PgPool, parent: Uuid) -> Vec<String> {
    sqlx::query_scalar(
        "select payload->>'text' from scheduled_jobs
          where conversation_id=$1 and payload->>'action'='note' and payload->>'text' like '%Queued spawn%'",
    )
    .bind(parent)
    .fetch_all(pool)
    .await
    .unwrap()
}

async fn low_disk(pool: &PgPool, machine: Uuid) {
    sqlx::query(
        "insert into machine_metrics(machine_id,machine_time_ms,cpu_cores,cpu_permille,
              mem_total_bytes,mem_available_bytes,load1_centi,load5_centi,load15_centi,disks,executions,observed_at)
         values($1,0,8,100,16000000000,12000000000,40,40,40,
           '[{\"mount\":\"/\",\"total_bytes\":100000000000,\"free_bytes\":12000000000}]'::jsonb,'[]',now())
         on conflict (machine_id) do update set machine_time_ms=0,cpu_cores=8,cpu_permille=100,
           mem_total_bytes=16000000000,mem_available_bytes=12000000000,load1_centi=40,load5_centi=40,load15_centi=40,
           disks='[{\"mount\":\"/\",\"total_bytes\":100000000000,\"free_bytes\":12000000000}]'::jsonb,
           executions='[]'::jsonb,observed_at=now()",
    )
    .bind(machine)
    .execute(pool)
    .await
    .unwrap();
}

#[tokio::test]
async fn eleventh_spawn_queues_and_the_job_starts_it_with_one_note() {
    let pool = canterlot_hub::testkit::db().await;
    let f = Fx::new(pool).await;
    fill_rate(&f.pool, f.parent).await;
    let answer = f.spawn_direct().await.unwrap();
    assert_eq!(answer["status"], "queued", "{answer}");
    assert_eq!(answer["reason"], "rate", "{answer}");
    assert_eq!(answer["position"], 1, "{answer}");
    assert!(
        answer["detail"]
            .as_str()
            .unwrap()
            .contains("10 spawns in the last hour"),
        "{answer}"
    );
    let queue_id: Uuid = serde_json::from_value(answer["queue_id"].clone()).unwrap();

    // Окно частоты освободилось: задание запускает элемент.
    sqlx::query(
        "update conversations set created_at=now()-interval '61 minutes'
          where parent_conversation_id=$1",
    )
    .bind(f.parent)
    .execute(&f.pool)
    .await
    .unwrap();
    make_due(&f.pool, queue_id).await;
    let outcome = f.run_dequeue(queue_id, Utc::now()).await;
    assert!(matches!(outcome, JobOutcome::Done(_)), "{outcome:?}");
    let (state, _reason, _detail, child, _not_before) = queue_row(&f.pool, queue_id).await;
    assert_eq!(state, "started");
    let child = child.expect("child id");
    let (harness, model): (String, String) =
        sqlx::query_as("select harness,model from conversations where id=$1")
            .bind(child)
            .fetch_one(&f.pool)
            .await
            .unwrap();
    assert_eq!(harness, "opencode");
    assert_eq!(model, "opencode-go/beam-free");
    let notes = notes_for(&f.pool, f.parent).await;
    assert_eq!(notes.len(), 1, "exactly one note: {notes:?}");
    assert!(notes[0].contains("Queued spawn q-"), "{}", notes[0]);

    // ── Повтор вызова с тем же call_id возвращает тот же элемент ──
    fill_rate(&f.pool, f.parent).await;
    let call_id = Uuid::now_v7();
    let first = session_tools::call(
        &f.context,
        &f.caller_with(call_id),
        "sessions.spawn",
        json!({"harness":"opencode","model":"opencode-go/beam-free","brief":"b"}),
    )
    .await
    .unwrap();
    let second = session_tools::call(
        &f.context,
        &f.caller_with(call_id),
        "sessions.spawn",
        json!({"harness":"opencode","model":"opencode-go/beam-free","brief":"b"}),
    )
    .await
    .unwrap();
    assert_eq!(first["status"], "queued", "{first}");
    assert_eq!(first["queue_id"], second["queue_id"]);
    assert_eq!(second["position"], 1);
}

/// «Кранч» родителя читается при создании ребёнка, а не при постановке в очередь.
#[tokio::test]
async fn a_queued_spawn_takes_the_parent_crunch_at_creation_not_at_enqueue() {
    let pool = canterlot_hub::testkit::db().await;
    let f = Fx::new(pool).await;
    sqlx::query(
        "update conversations set crunch_enabled=true,crunch_resume_text='Текст при постановке'
          where id=$1",
    )
    .bind(f.parent)
    .execute(&f.pool)
    .await
    .unwrap();
    fill_rate(&f.pool, f.parent).await;
    let answer = f.spawn_direct().await.unwrap();
    assert_eq!(answer["status"], "queued", "{answer}");
    let queue_id: Uuid = serde_json::from_value(answer["queue_id"].clone()).unwrap();

    // Родитель меняет «кранч», пока элемент ждёт.
    sqlx::query(
        "update conversations set crunch_enabled=true,crunch_resume_text='Текст к моменту старта'
          where id=$1",
    )
    .bind(f.parent)
    .execute(&f.pool)
    .await
    .unwrap();
    sqlx::query(
        "update conversations set created_at=now()-interval '61 minutes'
          where parent_conversation_id=$1",
    )
    .bind(f.parent)
    .execute(&f.pool)
    .await
    .unwrap();
    make_due(&f.pool, queue_id).await;
    let outcome = f.run_dequeue(queue_id, Utc::now()).await;
    assert!(matches!(outcome, JobOutcome::Done(_)), "{outcome:?}");
    let (state, _reason, _detail, child, _not_before) = queue_row(&f.pool, queue_id).await;
    assert_eq!(state, "started");
    let child = child.expect("child id");
    let (enabled, text): (bool, Option<String>) =
        sqlx::query_as("select crunch_enabled,crunch_resume_text from conversations where id=$1")
            .bind(child)
            .fetch_one(&f.pool)
            .await
            .unwrap();
    assert!(enabled);
    assert_eq!(text.as_deref(), Some("Текст к моменту старта"));
}

#[tokio::test]
async fn spawn_cancel_answers_three_ways_and_refuses_another_parent() {
    let pool = canterlot_hub::testkit::db().await;
    let f = Fx::new(pool).await;
    fill_rate(&f.pool, f.parent).await;
    let answer = f.spawn_direct().await.unwrap();
    let queue_id: Uuid = serde_json::from_value(answer["queue_id"].clone()).unwrap();

    let foreign = testkit::seed_conversation(&f.pool, f.owner, f.machine).await;
    let foreign_exec = canterlot_hub::executions::start(&f.pool, f.owner, foreign, Uuid::now_v7())
        .await
        .unwrap();
    let foreign_caller = Caller {
        owner_id: f.owner,
        conversation_id: foreign,
        execution_id: foreign_exec.execution_id,
        machine_id: f.machine,
        call_id: Uuid::now_v7(),
    };
    let refused = session_tools::call(
        &f.context,
        &foreign_caller,
        "spawn_queue.cancel",
        json!({"queue_id": queue_id}),
    )
    .await
    .unwrap_err();
    assert_eq!(refused.code, Code::NotParent);

    let cancelled = f
        .call("spawn_queue.cancel", json!({"queue_id": queue_id}))
        .await
        .unwrap();
    assert_eq!(cancelled["status"], "cancelled");
    let again = f
        .call("spawn_queue.cancel", json!({"queue_id": queue_id}))
        .await
        .unwrap();
    assert_eq!(again["status"], "already_cancelled");

    // Второй элемент встаёт в очередь, затем окно частоты освобождается.
    let second = f.spawn_direct().await.unwrap();
    assert_eq!(second["status"], "queued", "{second}");
    let started_id: Uuid = serde_json::from_value(second["queue_id"].clone()).unwrap();
    sqlx::query(
        "update conversations set created_at=now()-interval '61 minutes'
          where parent_conversation_id=$1",
    )
    .bind(f.parent)
    .execute(&f.pool)
    .await
    .unwrap();
    make_due(&f.pool, started_id).await;
    f.run_dequeue(started_id, Utc::now()).await;
    let answer = f
        .call("spawn_queue.cancel", json!({"queue_id": started_id}))
        .await
        .unwrap();
    assert_eq!(answer["status"], "already_started", "{answer}");
    assert!(answer["session_id"].is_string(), "{answer}");
}

#[tokio::test]
async fn spawn_cancel_withdraws_a_pending_approval_before_the_owner_decides() {
    let pool = canterlot_hub::testkit::db().await;
    let f = Fx::new(pool).await;
    let request = f.spawn_pending().await;
    let before = f.children().await;

    let answer = f
        .call("spawn_queue.cancel", json!({"queue_id": request}))
        .await
        .unwrap();
    assert_eq!(
        answer,
        json!({"status": "cancelled", "request_id": request})
    );

    let (state, winner): (String, Option<Uuid>) =
        sqlx::query_as("select state,winner_decision_id from requests where id=$1")
            .bind(request)
            .fetch_one(&f.pool)
            .await
            .unwrap();
    assert_eq!(state, "closed_without_decision");
    assert!(winner.is_none());
    let event: Value = sqlx::query_scalar(
        "select payload from events where conversation_id=$1 and kind='request_closed'
         order by id desc limit 1",
    )
    .bind(f.parent)
    .fetch_one(&f.pool)
    .await
    .unwrap();
    assert_eq!(event["request_id"], json!(request));
    assert_eq!(event["reason"], "cancelled");
    let pending: i64 = sqlx::query_scalar(
        "select count(*) from requests where conversation_id=$1
           and state in ('open','decision_saved','decision_transmitting')",
    )
    .bind(f.parent)
    .fetch_one(&f.pool)
    .await
    .unwrap();
    assert_eq!(pending, 0, "the owner has no pending card left");

    // Запоздавшее задание запуска не создаёт сессию по отозванному запросу.
    let outcome = f
        .run_job(json!({"action": "spawn", "request_id": request}))
        .await;
    assert!(
        matches!(outcome, JobOutcome::Done(ref value) if value["skipped"] == true),
        "{outcome:?}"
    );
    assert_eq!(f.children().await, before);

    let again = f
        .call("spawn_queue.cancel", json!({"queue_id": request}))
        .await
        .unwrap();
    assert_eq!(
        again,
        json!({"status": "already_cancelled", "request_id": request})
    );

    // ── Решение владельца уже принято: отмена не меняет его ──
    let request = f.spawn_pending().await;
    let decided = owner_decides(&f.pool, f.owner, f.parent, request, "owner-decided").await;
    assert!(
        matches!(decided, Ok(DecisionResult::Committed { .. })),
        "{decided:?}"
    );
    let before = f.children().await;
    let error = f
        .call("spawn_queue.cancel", json!({"queue_id": request}))
        .await
        .unwrap_err();
    assert_eq!(error.code, Code::AlreadyDecided);
    let state: String = sqlx::query_scalar("select state from requests where id=$1")
        .bind(request)
        .fetch_one(&f.pool)
        .await
        .unwrap();
    assert_eq!(state, "decision_saved", "the owner's decision stays");
    let outcome = f
        .run_job(json!({"action": "spawn", "request_id": request}))
        .await;
    assert!(matches!(outcome, JobOutcome::Done(_)), "{outcome:?}");
    assert_eq!(f.children().await, before + 1, "the session is created");

    // ── Чужой родитель и неизвестный номер отказаны, карточка остаётся ──
    let request = f.spawn_pending().await;
    let foreign = testkit::seed_conversation(&f.pool, f.owner, f.machine).await;
    let foreign_exec = canterlot_hub::executions::start(&f.pool, f.owner, foreign, Uuid::now_v7())
        .await
        .unwrap();
    let foreign_caller = Caller {
        owner_id: f.owner,
        conversation_id: foreign,
        execution_id: foreign_exec.execution_id,
        machine_id: f.machine,
        call_id: Uuid::now_v7(),
    };
    let refused = session_tools::call(
        &f.context,
        &foreign_caller,
        "spawn_queue.cancel",
        json!({"queue_id": request}),
    )
    .await
    .unwrap_err();
    assert_eq!(refused.code, Code::NotParent);
    let state: String = sqlx::query_scalar("select state from requests where id=$1")
        .bind(request)
        .fetch_one(&f.pool)
        .await
        .unwrap();
    assert_eq!(state, "open");
    let unknown = f
        .call("spawn_queue.cancel", json!({"queue_id": Uuid::now_v7()}))
        .await
        .unwrap_err();
    assert_eq!(unknown.code, Code::NotParent);

    // ── Отмена и решение владельца: ровно один победитель ──
    let request = f.spawn_pending().await;
    let (cancel_result, decision_result) = tokio::join!(
        f.call("spawn_queue.cancel", json!({"queue_id": request})),
        owner_decides(&f.pool, f.owner, f.parent, request, "race-owner"),
    );
    let decision_result = decision_result.unwrap();
    let decision_won = matches!(&decision_result, DecisionResult::Committed { .. });
    let state: String = sqlx::query_scalar("select state from requests where id=$1")
        .bind(request)
        .fetch_one(&f.pool)
        .await
        .unwrap();
    match cancel_result {
        Ok(answer) => {
            assert!(!decision_won, "{decision_result:?}");
            assert_eq!(answer["status"], "cancelled");
            assert_eq!(state, "closed_without_decision");
            assert!(
                matches!(
                    decision_result,
                    DecisionResult::AlreadyClosed { .. } | DecisionResult::Conflict { .. }
                ),
                "{decision_result:?}"
            );
        }
        Err(error) => {
            assert!(decision_won, "{decision_result:?}");
            assert_eq!(error.code, Code::AlreadyDecided);
            assert_eq!(state, "decision_saved");
        }
    }
}

/// Решение владельца тем же порядком блокировок, что у HTTP-обработчика.
async fn owner_decides(
    pool: &PgPool,
    owner: Uuid,
    parent: Uuid,
    request: Uuid,
    key: &str,
) -> Result<DecisionResult, requests::RequestDomainError> {
    let mut tx = pool.begin().await.unwrap();
    sqlx::query("select conversation_id from queue_state where conversation_id=$1 for update")
        .bind(parent)
        .execute(&mut *tx)
        .await
        .unwrap();
    sqlx::query("select id from conversations where id=$1 and owner_id=$2 for no key update")
        .bind(parent)
        .bind(owner)
        .fetch_optional(&mut *tx)
        .await
        .unwrap();
    let generation: i64 = sqlx::query_scalar("select generation from requests where id=$1")
        .bind(request)
        .fetch_one(&mut *tx)
        .await
        .unwrap();
    let decision = DecisionPayload::Permission {
        behavior: PermissionBehavior::Allow,
        message: None,
    };
    let outcome =
        requests::save_decision_in_tx(&mut tx, parent, request, generation, &decision, key).await;
    tx.commit().await.unwrap();
    outcome
}

#[tokio::test]
async fn queue_false_returns_the_old_errors() {
    let pool = canterlot_hub::testkit::db().await;
    let f = Fx::new(pool).await;
    fill_rate(&f.pool, f.parent).await;
    let error = f
        .call(
            "sessions.spawn",
            json!({"harness":"opencode","model":"opencode-go/beam-free","brief":"b","queue":false}),
        )
        .await
        .unwrap_err();
    assert_eq!(error.code, Code::RateLimited);

    low_disk(&f.pool, f.machine).await;
    sqlx::query(
        "update conversations set created_at=now()-interval '61 minutes'
          where parent_conversation_id=$1",
    )
    .bind(f.parent)
    .execute(&f.pool)
    .await
    .unwrap();
    let error = f
        .call(
            "sessions.spawn",
            json!({"harness":"opencode","model":"opencode-go/beam-free","brief":"b","queue":false}),
        )
        .await
        .unwrap_err();
    assert_eq!(error.code, Code::MachineBusy, "{}", error.message);

    sqlx::query("delete from machine_metrics where machine_id=$1")
        .bind(f.machine)
        .execute(&f.pool)
        .await
        .unwrap();
}

#[tokio::test]
async fn queue_full_at_twenty() {
    let pool = canterlot_hub::testkit::db().await;
    let f = Fx::new(pool).await;
    for _ in 0..20 {
        sqlx::query(
            "insert into spawn_queue(id,owner_id,parent_id,call_id,spec,reason,not_before)
             values($1,$2,$3,$4,'{}','rate',now())",
        )
        .bind(Uuid::now_v7())
        .bind(f.owner)
        .bind(f.parent)
        .bind(Uuid::now_v7())
        .execute(&f.pool)
        .await
        .unwrap();
    }
    fill_rate(&f.pool, f.parent).await;
    let error = f.spawn_direct().await.unwrap_err();
    assert_eq!(error.code, Code::SpawnQueueFull, "{}", error.message);
}

#[tokio::test]
async fn the_guard_queues_on_low_disk_and_only_names_visible_cleanup_candidates() {
    let pool = canterlot_hub::testkit::db().await;
    let f = Fx::new(pool).await;
    let cleanup = child_of(
        &f.pool,
        f.parent,
        "opencode",
        "opencode-go/deepseek-v4.1-flash",
        "idle",
    )
    .await;
    sqlx::query("update conversations set title='T3',worktree=$2 where id=$1")
        .bind(cleanup)
        .bind(json!({"path":"/data/worktrees/t3","branch":"canterlot/t3","state":"active"}))
        .execute(&f.pool)
        .await
        .unwrap();
    sqlx::query("update conversation_derived set activity_state='idle',activity_since=now()-interval '3 hours' where conversation_id=$1")
        .bind(cleanup)
        .execute(&f.pool)
        .await
        .unwrap();
    low_disk(&f.pool, f.machine).await;
    let answer = f.spawn_direct().await.unwrap();
    assert_eq!(answer["status"], "queued", "{answer}");
    assert_eq!(answer["reason"], "resources", "{answer}");
    let detail = answer["detail"].as_str().unwrap();
    assert!(detail.contains("disk 12 GB free < 30 GB"), "{detail}");
    assert!(
        detail.contains("T3 idle 3 h: session_accept frees their worktrees and target dirs"),
        "{detail}"
    );

    let preview = f
        .call("routing.preview", json!({"task_type":"bugfix"}))
        .await
        .unwrap();
    assert_eq!(preview["guard"]["blocked"], true, "{preview}");
    assert_eq!(preview["guard"]["stale"], false, "{preview}");

    // ── Подсказка стража называет только видимые вызывающему сессии ──
    stale_worktree(&f.pool, f.parent, "T3").await;
    let work = testkit::seed_conversation(&f.pool, f.owner, f.machine).await;
    let domains: Vec<Option<String>> =
        sqlx::query_scalar("select memory_domain from conversations where id=any($1) order by 1")
            .bind([f.parent, work])
            .fetch_all(&f.pool)
            .await
            .unwrap();
    assert_eq!(domains, [Some("personal".into()), Some("work".into())]);
    stale_worktree(&f.pool, work, "ACME: биллинг").await;
    low_disk(&f.pool, f.machine).await;
    let answer = f.spawn_direct().await.unwrap();
    let detail = answer["detail"].as_str().unwrap();
    assert!(detail.contains("T3 idle 3 h"), "{detail}");
    assert!(!detail.contains("ACME"), "{detail}");
    // Делегат того же домена: чужие потомки ему не видны, своих у него нет.
    let delegate = stale_worktree(&f.pool, f.parent, "T4").await;
    let mut conn = f.pool.acquire().await.unwrap();
    let verdict = canterlot_hub::session_tools::guard::check_in_tx(
        &mut conn,
        f.owner,
        f.machine,
        Some(delegate),
        &f.context.guards,
        Utc::now(),
    )
    .await
    .unwrap();
    assert_eq!(
        verdict.detail.as_deref(),
        Some("disk 12 GB free < 30 GB."),
        "{verdict:?}"
    );
    // Владелец видит всё: его экран маршрута получает полный список.
    let verdict = canterlot_hub::session_tools::guard::check_in_tx(
        &mut conn,
        f.owner,
        f.machine,
        None,
        &f.context.guards,
        Utc::now(),
    )
    .await
    .unwrap();
    let detail = verdict.detail.unwrap();
    assert!(detail.contains("T3") && detail.contains("ACME"), "{detail}");

    // ── Просроченное показание метрик: страж видит его старым, но не занятым ──
    let old = Utc::now() - chrono::TimeDelta::minutes(10);
    let metrics = canterlot_proto::worker::v1::MachineMetrics {
        machine_time_ms: old.timestamp_millis() as u64,
        cpu_cores: 4,
        cpu_permille: 50,
        mem_total_bytes: 16_000_000_000,
        mem_available_bytes: 12_000_000_000,
        disks: vec![canterlot_proto::worker::v1::DiskUsage {
            label: "data".into(),
            total_bytes: 100_000_000_000,
            free_bytes: 90_000_000_000,
        }],
        load1_centi: 40,
        ..Default::default()
    };
    canterlot_hub::machine_info::apply_metrics(
        &f.pool,
        f.owner,
        f.machine,
        &metrics,
        Uuid::now_v7(),
    )
    .await
    .unwrap();
    let verdict = canterlot_hub::session_tools::guard::check_in_tx(
        &mut conn,
        f.owner,
        f.machine,
        None,
        &Default::default(),
        Utc::now(),
    )
    .await
    .unwrap();
    assert!(
        verdict.stale,
        "a delayed sample must not look fresh: {verdict:?}"
    );
    assert!(!verdict.blocked());
}

/// Делегат с неубранной рабочей копией, простаивающий три часа.
async fn stale_worktree(pool: &PgPool, parent: Uuid, title: &str) -> Uuid {
    let id = child_of(
        pool,
        parent,
        "opencode",
        "opencode-go/deepseek-v4.1-flash",
        "idle",
    )
    .await;
    sqlx::query("update conversations set title=$2,worktree=$3 where id=$1")
        .bind(id)
        .bind(title)
        .bind(json!({"path":"/data/worktrees/x","branch":"canterlot/x","state":"active"}))
        .execute(pool)
        .await
        .unwrap();
    sqlx::query(
        "update conversation_derived set activity_since=now()-interval '3 hours'
          where conversation_id=$1",
    )
    .bind(id)
    .execute(pool)
    .await
    .unwrap();
    id
}

/// Подсказка стража называет только сессии, которые вызывающий видит и может принять: чужой
/// домен памяти для агента не существует, а делегат не видит чужих потомков.
#[tokio::test]
async fn start_now_bypasses_the_guard_but_not_the_whitelist() {
    let pool = canterlot_hub::testkit::db().await;
    let f = Fx::new(pool).await;
    low_disk(&f.pool, f.machine).await;
    let answer = f.spawn_direct().await.unwrap();
    let queue_id: Uuid = serde_json::from_value(answer["queue_id"].clone()).unwrap();
    let started = f.runtime_call(queue_id, true).await.unwrap();
    assert_eq!(started.status, "started", "{started:?}");
    assert!(started.session_id.is_some(), "{started:?}");

    // Второй элемент встаёт в очередь при низком диске, затем пара пропадает из
    // белого списка: «Запустить сейчас» не обходит список.
    let queued = f.spawn_direct().await.unwrap();
    assert_eq!(queued["status"], "queued", "{queued}");
    let queue_id: Uuid = serde_json::from_value(queued["queue_id"].clone()).unwrap();
    sqlx::query("update owners set spawn_whitelist=$2 where id=$1")
        .bind(f.owner)
        .bind(json!([{"harness":"claude_code","model":"opus[1m]"}]))
        .execute(&f.pool)
        .await
        .unwrap();
    let refused = f.runtime_call(queue_id, true).await.unwrap();
    assert_eq!(refused.status, "failed", "{refused:?}");
    let refusal = refused.refusal.expect("structured refusal");
    assert_eq!(refusal.code, spawn_queue::SpawnRefusalCode::NotInWhitelist);
    assert_eq!(refusal.state, "failed");
    assert!(!refusal.message.is_empty());
    let (state, _reason, _detail, _child, _not_before) = queue_row(&f.pool, queue_id).await;
    assert_eq!(state, "failed");
    assert!(
        notes_for(&f.pool, f.parent)
            .await
            .iter()
            .any(|note| note.contains("not_in_whitelist")),
        "failure note"
    );
}

#[tokio::test]
async fn abandon_fails_the_item_and_frees_the_next() {
    let pool = canterlot_hub::testkit::db().await;
    let f = Fx::new(pool).await;
    fill_rate(&f.pool, f.parent).await;
    let first = f.spawn_direct().await.unwrap();
    let first_id: Uuid = serde_json::from_value(first["queue_id"].clone()).unwrap();
    let second = f.spawn_direct().await.unwrap();
    let second_id: Uuid = serde_json::from_value(second["queue_id"].clone()).unwrap();
    let mut tx = f.pool.begin().await.unwrap();
    jobs::abandon_in_tx(
        &mut tx,
        f.owner,
        Some(f.parent),
        &json!({"action":"spawn_dequeue","queue_id":first_id}),
        Utc::now(),
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();
    let (state, _reason, _detail, _child, _not_before) = queue_row(&f.pool, first_id).await;
    assert_eq!(state, "failed");
    let (state, _reason, _detail, _child, _not_before) = queue_row(&f.pool, second_id).await;
    assert_eq!(state, "queued");

    // Следующий элемент запускается тем же путём, что и обычно.
    sqlx::query(
        "update conversations set created_at=now()-interval '61 minutes'
          where parent_conversation_id=$1",
    )
    .bind(f.parent)
    .execute(&f.pool)
    .await
    .unwrap();
    make_due(&f.pool, second_id).await;
    let outcome = f.run_dequeue(second_id, Utc::now()).await;
    assert!(matches!(outcome, JobOutcome::Done(_)), "{outcome:?}");
    let (state, _reason, _detail, _child, _not_before) = queue_row(&f.pool, second_id).await;
    assert_eq!(state, "started");
}

#[tokio::test]
async fn parent_stop_cancels_items_with_a_note() {
    let pool = canterlot_hub::testkit::db().await;
    let f = Fx::new(pool).await;
    // Очередь ведёт делегированная сессия: её и останавливает прямой родитель.
    let target = child_of(
        &f.pool,
        f.parent,
        "opencode",
        "opencode-go/beam-free",
        "working",
    )
    .await;
    canterlot_hub::executions::start(&f.pool, f.owner, target, Uuid::now_v7())
        .await
        .unwrap();
    let queue_id = Uuid::now_v7();
    sqlx::query(
        "insert into spawn_queue(id,owner_id,parent_id,call_id,spec,reason,not_before)
         values($1,$2,$3,$4,'{\"chain_depth\":1,\"args\":{\"brief\":\"b\"}}','rate',now())",
    )
    .bind(queue_id)
    .bind(f.owner)
    .bind(target)
    .bind(Uuid::now_v7())
    .execute(&f.pool)
    .await
    .unwrap();
    let stopped = f
        .call("sessions.stop", json!({"session_id": target}))
        .await
        .unwrap();
    assert_eq!(stopped["status"], "stopping", "{stopped}");
    let (state, _reason, _detail, _child, _not_before) = queue_row(&f.pool, queue_id).await;
    assert_eq!(state, "cancelled");
    let notes: Vec<String> = sqlx::query_scalar(
        "select payload->>'text' from scheduled_jobs
          where conversation_id=$1 and payload->>'action'='note'",
    )
    .bind(target)
    .fetch_all(&f.pool)
    .await
    .unwrap();
    assert!(
        notes.iter().any(|note| note.contains("queued spawn")),
        "{notes:?}"
    );
}

#[tokio::test]
async fn policy_change_while_waiting_is_recomputed() {
    let pool = canterlot_hub::testkit::db().await;
    let f = Fx::new(pool).await;
    sqlx::query("update owners set routing_policy=$2 where id=$1")
        .bind(f.owner)
        .bind(json!({
            "task_types": {"bugfix": {"title": "Починка", "candidates": [
                {"harness":"opencode","model":"opencode-go/deepseek-v4.1-flash","effort":"high"}
            ]}},
            "max_parallel": {"opencode/opencode-go/deepseek-v4.1-flash": 1}
        }))
        .execute(&f.pool)
        .await
        .unwrap();
    let busy = child_of(
        &f.pool,
        f.parent,
        "opencode",
        "opencode-go/deepseek-v4.1-flash",
        "working",
    )
    .await;
    let queued = f
        .call(
            "sessions.spawn",
            json!({"route":{"task_type":"bugfix"},"brief":"Почини"}),
        )
        .await
        .unwrap();
    assert_eq!(queued["status"], "queued", "{queued}");
    assert_eq!(queued["reason"], "concurrency", "{queued}");
    let queue_id: Uuid = serde_json::from_value(queued["queue_id"].clone()).unwrap();

    // Политика сменилась: первым идёт beam-free, а занятый исполнитель освободился.
    sqlx::query("update owners set routing_policy=$2 where id=$1")
        .bind(f.owner)
        .bind(json!({
            "task_types": {"bugfix": {"title": "Починка", "candidates": [
                {"harness":"opencode","model":"opencode-go/beam-free","effort":"medium"},
                {"harness":"opencode","model":"opencode-go/deepseek-v4.1-flash","effort":"high"}
            ]}}
        }))
        .execute(&f.pool)
        .await
        .unwrap();
    sqlx::query(
        "update conversation_derived set activity_state='stopped' where conversation_id=$1",
    )
    .bind(busy)
    .execute(&f.pool)
    .await
    .unwrap();
    make_due(&f.pool, queue_id).await;
    f.run_dequeue(queue_id, Utc::now()).await;
    let (state, _reason, _detail, child, _not_before) = queue_row(&f.pool, queue_id).await;
    assert_eq!(state, "started");
    let model: String = sqlx::query_scalar("select model from conversations where id=$1")
        .bind(child.unwrap())
        .fetch_one(&f.pool)
        .await
        .unwrap();
    assert_eq!(model, "opencode-go/beam-free");
}

#[tokio::test]
async fn two_spawns_racing_for_the_last_slot_start_one_and_queue_one() {
    let pool = canterlot_hub::testkit::db().await;
    let f = Fx::new(pool).await;
    sqlx::query("update owners set routing_policy=$2 where id=$1")
        .bind(f.owner)
        .bind(json!({
            "task_types": {"bugfix": {"title": "Починка", "candidates": [
                {"harness":"opencode","model":"opencode-go/beam-free","effort":"medium"}
            ]}},
            "max_parallel": {"opencode/opencode-go/beam-free": 1}
        }))
        .execute(&f.pool)
        .await
        .unwrap();
    let args = json!({"route":{"task_type":"bugfix"},"brief":"Почини"});
    let first_caller = f.caller();
    let second_caller = f.caller();
    let first = session_tools::call(&f.context, &first_caller, "sessions.spawn", args.clone());
    let second = session_tools::call(&f.context, &second_caller, "sessions.spawn", args);
    let (first, second) = tokio::join!(first, second);
    let statuses = [
        first.unwrap()["status"].clone(),
        second.unwrap()["status"].clone(),
    ];
    assert!(
        statuses.iter().any(|status| status == "started"),
        "{statuses:?}"
    );
    assert!(
        statuses.iter().any(|status| status == "queued"),
        "{statuses:?}"
    );
}

#[tokio::test]
async fn sessions_list_reports_waiting_spawns() {
    let pool = canterlot_hub::testkit::db().await;
    let f = Fx::new(pool).await;
    fill_rate(&f.pool, f.parent).await;
    let answer = f.spawn_direct().await.unwrap();
    assert_eq!(answer["status"], "queued");
    let list = f.call("sessions.list", json!({})).await.unwrap();
    assert_eq!(list["queued_spawns"]["count"], 1, "{list}");
    assert!(list["queued_spawns"]["nearest"].is_string(), "{list}");
}

#[tokio::test]
async fn no_tool_writes_policy_or_whitelist_or_modes() {
    let pool = canterlot_hub::testkit::db().await;
    let f = Fx::new(pool).await;
    let snapshot = |pool: PgPool| async move {
        sqlx::query_scalar::<_, String>("select string_agg(o::text,',' order by id) from owners o")
            .fetch_one(&pool)
            .await
            .unwrap()
    };
    let before = snapshot(f.pool.clone()).await;
    for tool in TOOLS {
        for args in [
            json!({}),
            json!({"queue_id": Uuid::now_v7()}),
            json!({"policy":null,"revision":99}),
        ] {
            let _ = session_tools::call(&f.context, &f.caller(), tool, args).await;
        }
    }
    assert_eq!(snapshot(f.pool.clone()).await, before);
}

async fn queue_seed(pool: &PgPool, _machine: Uuid, parent: Uuid, owner: Uuid, state: &str) -> Uuid {
    let id = Uuid::now_v7();
    sqlx::query(
        "insert into spawn_queue(id,owner_id,parent_id,call_id,spec,reason,not_before,state,result)
         values($1,$2,$3,$4,'{\"chain_depth\":0,\"args\":{\"brief\":\"b\"}}','rate',now(),$5,$6)",
    )
    .bind(id)
    .bind(owner)
    .bind(parent)
    .bind(Uuid::now_v7())
    .bind(state)
    .bind(if state == "started" {
        json!({"code": null})
    } else {
        Value::Null
    })
    .execute(pool)
    .await
    .unwrap();
    id
}

#[tokio::test]
async fn http_lists_and_cancels_and_the_snapshot_carries_the_queue() {
    let pool = canterlot_hub::testkit::db().await;
    let (deps, _dir) =
        testkit::test_app_deps(pool.clone(), testkit::test_http_config(), None).await;
    let owner = deps.installation.owner_id;
    let machine = Uuid::now_v7();
    sqlx::query("insert into machines(id,owner_id,name) values($1,$2,'synthetic')")
        .bind(machine)
        .bind(owner)
        .execute(&pool)
        .await
        .unwrap();
    let parent = testkit::seed_conversation(&pool, owner, machine).await;
    let queue_id = queue_seed(&pool, machine, parent, owner, "queued").await;
    let client = TestClient::in_process(http::router(http::AppState::new(deps))).as_owner();

    let list = client
        .send(
            Method::GET,
            &format!("/api/v1/conversations/{parent}/spawn-queue"),
            None,
            None,
        )
        .await;
    assert_eq!(list.status, 200, "{:?}", list.body);
    assert_eq!(list.json::<Value>()["items"][0]["id"], queue_id.to_string());

    let snapshot = client
        .send(
            Method::GET,
            &format!("/api/v1/conversations/{parent}/snapshot?history_limit=10"),
            None,
            None,
        )
        .await;
    assert_eq!(snapshot.status, 200, "{:?}", snapshot.body);
    assert_eq!(
        snapshot.json::<Value>()["data"]["spawn_queue"][0]["id"],
        queue_id.to_string()
    );

    let path = format!("/api/v1/conversations/{parent}/spawn-queue/{queue_id}");
    let cancelled = client
        .send(Method::DELETE, &path, Some("cancel-queue"), None)
        .await;
    assert_eq!(cancelled.status, 200, "{:?}", cancelled.body);
    assert_eq!(cancelled.json::<Value>()["status"], "cancelled");
    // Повтор с тем же ключом отвечает сохранённым ответом.
    let again = client
        .send(Method::DELETE, &path, Some("cancel-queue"), None)
        .await;
    assert_eq!(again.status, 200);
    assert_eq!(again.json::<Value>()["status"], "cancelled");

    let started = queue_seed(&pool, machine, parent, owner, "started").await;
    let missing = client
        .send(
            Method::DELETE,
            &format!("/api/v1/conversations/{parent}/spawn-queue/{started}"),
            Some("cancel-started"),
            None,
        )
        .await;
    assert_eq!(missing.status, 200);
    assert_eq!(missing.json::<Value>()["status"], "already_started");

    let unknown = client
        .send(
            Method::POST,
            &format!(
                "/api/v1/conversations/{parent}/spawn-queue/{}/start-now",
                Uuid::now_v7()
            ),
            Some("start-unknown"),
            None,
        )
        .await;
    assert_eq!(unknown.status, 404, "{:?}", unknown.body);
}

#[tokio::test]
async fn trash_cancels_waiting_spawns() {
    let pool = canterlot_hub::testkit::db().await;
    let (deps, _dir) =
        testkit::test_app_deps(pool.clone(), testkit::test_http_config(), None).await;
    let owner = deps.installation.owner_id;
    let machine = Uuid::now_v7();
    sqlx::query("insert into machines(id,owner_id,name) values($1,$2,'synthetic')")
        .bind(machine)
        .bind(owner)
        .execute(&pool)
        .await
        .unwrap();
    let parent = testkit::seed_conversation(&pool, owner, machine).await;
    let queue_id = queue_seed(&pool, machine, parent, owner, "queued").await;
    let client = TestClient::in_process(http::router(http::AppState::new(deps))).as_owner();
    let trashed = client
        .send(
            Method::DELETE,
            &format!("/api/v1/conversations/{parent}"),
            Some("trash-queue"),
            None,
        )
        .await;
    assert_eq!(trashed.status, 204, "{:?}", trashed.body);
    let (state, _reason, _detail, _child, _not_before) = queue_row(&pool, queue_id).await;
    assert_eq!(state, "cancelled");
}

#[tokio::test]
async fn a_blocked_head_does_not_hold_a_ready_later_item() {
    let pool = canterlot_hub::testkit::db().await;
    let f = Fx::new(pool).await;
    sqlx::query("update owners set routing_policy=$2 where id=$1")
        .bind(f.owner)
        .bind(json!({
            "task_types": {
                "slow": {"title": "Медленный", "candidates": [
                    {"harness":"opencode","model":"opencode-go/deepseek-v4.1-flash","effort":"high"}
                ]},
                "fast": {"title": "Быстрый", "candidates": [
                    {"harness":"opencode","model":"opencode-go/beam-free","effort":"medium"}
                ]}
            },
            "providers": {"opencode": {"max_weekly_percent": 95}},
            "unlimited_models": ["opencode-go/beam-free"]
        }))
        .execute(&f.pool)
        .await
        .unwrap();
    sqlx::query(
        "insert into provider_limits(provider,weekly_used_permille,weekly_observed_at,weekly_resets_at)
         values('opencode',990,now(),now()+interval '4 hours') on conflict(provider,account) do update
         set weekly_used_permille=990,weekly_observed_at=now(),weekly_resets_at=now()+interval '4 hours'",
    )
    .execute(&f.pool)
    .await
    .unwrap();
    let insert = |id: Uuid, route: &str, created: DateTime<Utc>| {
        let query = sqlx::query(
            "insert into spawn_queue(id,owner_id,parent_id,call_id,spec,reason,not_before,created_at)
             values($1,$2,$3,$4,$5,'limits',now(),$6)",
        );
        (id, query, route.to_owned(), created)
    };
    let slow = Uuid::now_v7();
    let fast = Uuid::now_v7();
    for (id, query, route, created) in [
        insert(slow, "slow", Utc::now() - chrono::TimeDelta::minutes(2)),
        insert(fast, "fast", Utc::now() - chrono::TimeDelta::minutes(1)),
    ] {
        query
            .bind(id)
            .bind(f.owner)
            .bind(f.parent)
            .bind(Uuid::now_v7())
            .bind(json!({"chain_depth":0,"args":{"route":{"task_type":route},"brief":"b"}}))
            .bind(created)
            .execute(&f.pool)
            .await
            .unwrap();
    }
    let outcome = f.run_dequeue(fast, Utc::now()).await;
    assert!(matches!(outcome, JobOutcome::Done(_)), "{outcome:?}");
    let (slow_state, _r, _d, _c, _n) = queue_row(&f.pool, slow).await;
    assert_eq!(slow_state, "queued", "blocked head stays queued");
    let (fast_state, _r, _d, child, _n) = queue_row(&f.pool, fast).await;
    assert_eq!(fast_state, "started");
    let model: String = sqlx::query_scalar("select model from conversations where id=$1")
        .bind(child.unwrap())
        .fetch_one(&f.pool)
        .await
        .unwrap();
    assert_eq!(model, "opencode-go/beam-free");
}

/// Политика с единственным кандидатом opencode и показание недели за прошедшим
/// сбросом: маршрут либо пропускает его (allow), либо считает лимит неизвестным (skip).
async fn past_reset_limits_fixture(f: &Fx, unknown: &str) -> Uuid {
    sqlx::query("update owners set routing_policy=$2 where id=$1")
        .bind(f.owner)
        .bind(json!({
            "task_types": {"bugfix": {"title": "Починка", "candidates": [
                {"harness":"opencode","model":"opencode-go/deepseek-v4.1-flash","effort":"high"}
            ]}},
            "providers": {"opencode": {"max_weekly_percent": 95}},
            "unknown_limits": unknown
        }))
        .execute(&f.pool)
        .await
        .unwrap();
    sqlx::query(
        "insert into provider_limits(provider,weekly_used_permille,weekly_observed_at,weekly_resets_at)
         values('opencode',960,now(),now()-interval '1 minute')
         on conflict(provider,account) do update set weekly_used_permille=960,weekly_observed_at=now(),
           weekly_resets_at=now()-interval '1 minute'",
    )
    .execute(&f.pool)
    .await
    .unwrap();
    let queue_id = Uuid::now_v7();
    sqlx::query(
        "insert into spawn_queue(id,owner_id,parent_id,call_id,spec,reason,not_before)
         values($1,$2,$3,$4,$5,'limits',now()-interval '1 second')",
    )
    .bind(queue_id)
    .bind(f.owner)
    .bind(f.parent)
    .bind(Uuid::now_v7())
    .bind(json!({"chain_depth":0,"args":{"route":{"task_type":"bugfix"},"brief":"b"}}))
    .execute(&f.pool)
    .await
    .unwrap();
    queue_id
}

#[tokio::test]
async fn a_past_reset_reading_starts_or_queues_the_spawn() {
    let pool = canterlot_hub::testkit::db().await;
    let f = Fx::new(pool).await;
    let queue_id = past_reset_limits_fixture(&f, "allow").await;
    let outcome = f.run_dequeue(queue_id, Utc::now()).await;
    assert!(matches!(outcome, JobOutcome::Done(_)), "{outcome:?}");
    let (state, _reason, _detail, child, _not_before) = queue_row(&f.pool, queue_id).await;
    assert_eq!(state, "started");
    assert!(child.is_some());

    // ── Неизвестный лимит: элемент остаётся в очереди, а не падает ──
    let queue_id = past_reset_limits_fixture(&f, "skip").await;
    let outcome = f.run_dequeue(queue_id, Utc::now()).await;
    assert!(matches!(outcome, JobOutcome::Done(_)), "{outcome:?}");
    let (state, reason, _detail, child, not_before) = queue_row(&f.pool, queue_id).await;
    assert_eq!(state, "queued", "a past reset is not a terminal failure");
    assert_eq!(reason, "limits");
    assert!(child.is_none());
    assert!(not_before > Utc::now());

    // ── И первый запуск при неизвестном лимите тоже встаёт в очередь ──
    past_reset_limits_fixture(&f, "skip").await;
    let answer = f
        .call(
            "sessions.spawn",
            json!({"route":{"task_type":"bugfix"},"brief":"b"}),
        )
        .await
        .unwrap();
    assert_eq!(answer["status"], "queued", "{answer}");
    assert_eq!(answer["reason"], "limits", "{answer}");
}

#[tokio::test]
async fn a_blocked_item_is_rescheduled_and_the_tick_returns() {
    let pool = canterlot_hub::testkit::db().await;
    let f = Fx::new(pool).await;
    low_disk(&f.pool, f.machine).await;
    let queue_id = Uuid::now_v7();
    sqlx::query(
        "insert into spawn_queue(id,owner_id,parent_id,call_id,spec,reason,not_before)
         values($1,$2,$3,$4,$5,'resources',now()-interval '1 second')",
    )
    .bind(queue_id)
    .bind(f.owner)
    .bind(f.parent)
    .bind(Uuid::now_v7())
    .bind(json!({"chain_depth":0,"args":{"harness":"opencode","model":"opencode-go/beam-free","brief":"b"}}))
    .execute(&f.pool)
    .await
    .unwrap();
    sqlx::query(
        "insert into scheduled_jobs(id,owner_id,conversation_id,kind,run_at,payload)
         values($1,$2,$3,'session_task',now()-interval '1 second',$4)",
    )
    .bind(Uuid::now_v7())
    .bind(f.owner)
    .bind(f.parent)
    .bind(json!({"action":"spawn_dequeue","queue_id":queue_id}))
    .execute(&f.pool)
    .await
    .unwrap();
    let scheduler = Scheduler::new(
        f.pool.clone(),
        Dispatcher::channel().0,
        SchedulerConfig::default(),
    )
    .with_limits(f.context.registry.clone(), LimitsConfig::default())
    .with_session_tools((*f.context.config).clone())
    .with_orchestrator(&Default::default());
    let tick = tokio::time::timeout(
        std::time::Duration::from_secs(3),
        scheduler.tick(Utc::now()),
    )
    .await;
    assert!(tick.is_ok(), "the scheduler tick must return, not spin");
    tick.unwrap().unwrap();
    let (state, not_before, attempts): (String, DateTime<Utc>, i32) =
        sqlx::query_as("select state,not_before,attempts from spawn_queue where id=$1")
            .bind(queue_id)
            .fetch_one(&f.pool)
            .await
            .unwrap();
    assert_eq!(state, "queued");
    assert!(attempts >= 1);
    assert!(not_before > Utc::now() - chrono::TimeDelta::seconds(5));
    let pending: i64 = sqlx::query_scalar(
        "select count(*) from scheduled_jobs
          where conversation_id=$1 and kind='session_task' and state='pending'
            and payload->>'action'='spawn_dequeue'",
    )
    .bind(f.parent)
    .fetch_one(&f.pool)
    .await
    .unwrap();
    assert!(pending <= 1, "bounded jobs, got {pending}");
}

#[tokio::test]
async fn a_queued_start_publishes_attributes_from_a_separate_job() {
    let pool = canterlot_hub::testkit::db().await;
    let f = Fx::new(pool).await;
    fill_rate(&f.pool, f.parent).await;
    let answer = f.spawn_direct().await.unwrap();
    let queue_id: Uuid = serde_json::from_value(answer["queue_id"].clone()).unwrap();
    sqlx::query(
        "update conversations set created_at=now()-interval '61 minutes'
          where parent_conversation_id=$1",
    )
    .bind(f.parent)
    .execute(&f.pool)
    .await
    .unwrap();
    make_due(&f.pool, queue_id).await;
    f.run_dequeue(queue_id, Utc::now()).await;
    let (_state, _reason, _detail, child, _not_before) = queue_row(&f.pool, queue_id).await;
    let child = child.expect("child");
    // Обновление атрибутов идёт отдельным заданием: порядок счётчиков событий
    // не переворачивается внутри транзакции создания сессии.
    let payload: Option<Value> = sqlx::query_scalar(
        "select payload from scheduled_jobs
          where conversation_id=$1 and state='pending' and payload->>'action'='spawn_attributes'",
    )
    .bind(f.parent)
    .fetch_optional(&f.pool)
    .await
    .unwrap();
    let payload = payload.expect("attribute job");
    assert_eq!(payload["conversation_id"], child.to_string());
    let job = ClaimedJob {
        id: Uuid::now_v7(),
        kind: JobKind::SessionTask,
        owner_id: f.owner,
        conversation_id: Some(f.parent),
        run_at: Utc::now(),
        payload: payload.clone(),
        attempts: 0,
    };
    let thresholds = Thresholds::from(&ActivityConfig::default());
    let mut tx = f.pool.begin().await.unwrap();
    jobs::run_in_tx(
        &mut tx,
        &job,
        Utc::now(),
        Uuid::now_v7(),
        Some(&f.context.registry),
        &f.context.settle,
        &thresholds,
        None,
        None,
        &canterlot_hub::config::LimitsConfig::default(),
        std::time::Duration::from_secs(60),
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();
    let updated: bool = sqlx::query_scalar(
        "select exists(select 1 from events
          where scope='conversation:'||$1::text and kind='conversation_updated')",
    )
    .bind(child)
    .fetch_one(&f.pool)
    .await
    .unwrap();
    assert!(updated, "attributes published after the separate job");
}

#[tokio::test]
async fn start_now_expires_a_past_item() {
    let pool = canterlot_hub::testkit::db().await;
    let f = Fx::new(pool).await;
    fill_rate(&f.pool, f.parent).await;
    let answer = f.spawn_direct().await.unwrap();
    let queue_id: Uuid = serde_json::from_value(answer["queue_id"].clone()).unwrap();
    sqlx::query("update spawn_queue set expires_at=now()-interval '1 second' where id=$1")
        .bind(queue_id)
        .execute(&f.pool)
        .await
        .unwrap();
    let outcome = f.runtime_call(queue_id, true).await.unwrap();
    assert_eq!(outcome.status, "expired", "{outcome:?}");
    let (state, _reason, _detail, _child, _not_before) = queue_row(&f.pool, queue_id).await;
    assert_eq!(state, "expired");
    assert!(
        notes_for(&f.pool, f.parent)
            .await
            .iter()
            .any(|note| note.contains("expired")),
        "expiry note"
    );

    // ── Срок вышел до прохода: задание из базы (как после перезапуска) истекает ──
    fill_rate(&f.pool, f.parent).await;
    let answer = f.spawn_direct().await.unwrap();
    let queue_id: Uuid = serde_json::from_value(answer["queue_id"].clone()).unwrap();
    sqlx::query("update spawn_queue set expires_at=now()-interval '1 second',not_before=now()-interval '1 second' where id=$1")
        .bind(queue_id)
        .execute(&f.pool)
        .await
        .unwrap();
    f.run_dequeue(queue_id, Utc::now()).await;
    let (state, _reason, _detail, _child, _not_before) = queue_row(&f.pool, queue_id).await;
    assert_eq!(state, "expired");
    let notes = notes_for(&f.pool, f.parent).await;
    assert!(
        notes.iter().any(|note| note.contains("expired")),
        "{notes:?}"
    );
}

#[tokio::test]
async fn http_start_now_commits_a_permanent_failure_and_its_note() {
    let pool = canterlot_hub::testkit::db().await;
    let (deps, _dir) =
        testkit::test_app_deps(pool.clone(), testkit::test_http_config(), None).await;
    let owner = deps.installation.owner_id;
    let machine = Uuid::now_v7();
    sqlx::query("insert into machines(id,owner_id,name) values($1,$2,'synthetic')")
        .bind(machine)
        .bind(owner)
        .execute(&pool)
        .await
        .unwrap();
    let parent = testkit::seed_conversation(&pool, owner, machine).await;
    let queue_id = Uuid::now_v7();
    sqlx::query(
        "insert into spawn_queue(id,owner_id,parent_id,call_id,spec,reason,not_before)
         values($1,$2,$3,$4,$5,'resources',now())",
    )
    .bind(queue_id)
    .bind(owner)
    .bind(parent)
    .bind(Uuid::now_v7())
    .bind(json!({"chain_depth":0,"args":{"harness":"nope","brief":"b"}}))
    .execute(&pool)
    .await
    .unwrap();
    // Воркер подключён: неизвестный харнесс — постоянный отказ, а не потеря связи.
    let registry = deps.registry.clone();
    let _session = testkit::fake_session(&registry, machine, &CAPABILITIES, true);
    let client = TestClient::in_process(http::router(http::AppState::new(deps))).as_owner();
    let path = format!("/api/v1/conversations/{parent}/spawn-queue/{queue_id}/start-now");
    let first = client
        .send(Method::POST, &path, Some("start-fail"), None)
        .await;
    assert_eq!(first.status, 409, "{:?}", first.body);
    let (state, _reason, _detail, _child, _not_before) = queue_row(&pool, queue_id).await;
    assert_eq!(state, "failed", "the terminal transition is committed");
    let note: bool = sqlx::query_scalar(
        "select exists(select 1 from scheduled_jobs
          where conversation_id=$1 and payload->>'action'='note'
            and payload->>'text' like '%harness_unknown%')",
    )
    .bind(parent)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert!(note, "the failure note is committed");
    let replay = client
        .send(Method::POST, &path, Some("start-fail"), None)
        .await;
    assert_eq!(replay.status, 409);
    let replay = replay.json::<Value>();
    assert_structured_refusal(&replay, "harness_unknown", "failed");
}

fn assert_structured_refusal(body: &Value, code: &str, state: &str) {
    let details = &body["error"]["details"];
    let reason = details["reason"].as_str().expect("details.reason");
    assert!(
        canterlot_hub::http::error::ErrorReason::parse(reason).is_some(),
        "details.reason stays an ErrorReason enum: {body}"
    );
    assert_eq!(reason, "spawn_refused", "{body}");
    let refusal = &details["spawn_refusal"];
    assert_eq!(refusal["code"], code, "{body}");
    assert_eq!(refusal["state"], state, "{body}");
    assert!(
        refusal["message"]
            .as_str()
            .is_some_and(|message| !message.is_empty()),
        "the refusal carries a message: {body}"
    );
}

#[tokio::test]
async fn http_start_now_refusal_is_structured_for_the_whitelist() {
    let pool = canterlot_hub::testkit::db().await;
    let (deps, _dir) =
        testkit::test_app_deps(pool.clone(), testkit::test_http_config(), None).await;
    let owner = deps.installation.owner_id;
    let machine = Uuid::now_v7();
    sqlx::query("insert into machines(id,owner_id,name) values($1,$2,'synthetic')")
        .bind(machine)
        .bind(owner)
        .execute(&pool)
        .await
        .unwrap();
    testkit::seed_catalog(&pool, machine).await;
    let parent = testkit::seed_conversation(&pool, owner, machine).await;
    sqlx::query(
        "update conversations set harness='synthetic',permission_mode='bypass',
           model='synthetic-small' where id=$1",
    )
    .bind(parent)
    .execute(&pool)
    .await
    .unwrap();
    // Пара синтетического харнесса не входит во встроенный белый список владельца.
    let queue_id = Uuid::now_v7();
    sqlx::query(
        "insert into spawn_queue(id,owner_id,parent_id,call_id,spec,reason,not_before)
         values($1,$2,$3,$4,$5,'resources',now())",
    )
    .bind(queue_id)
    .bind(owner)
    .bind(parent)
    .bind(Uuid::now_v7())
    .bind(json!({
        "chain_depth": 0,
        "args": {"harness": "synthetic", "model": "synthetic-small", "brief": "b"}
    }))
    .execute(&pool)
    .await
    .unwrap();
    let registry = deps.registry.clone();
    let _session = testkit::fake_session(&registry, machine, &CAPABILITIES, true);
    let client = TestClient::in_process(http::router(http::AppState::new(deps))).as_owner();
    let path = format!("/api/v1/conversations/{parent}/spawn-queue/{queue_id}/start-now");
    let refused = client
        .send(Method::POST, &path, Some("start-whitelist"), None)
        .await;
    assert_eq!(refused.status, 409, "{:?}", refused.body);
    let body = refused.json::<Value>();
    assert_structured_refusal(&body, "not_in_whitelist", "failed");
    let (state, _reason, _detail, _child, _not_before) = queue_row(&pool, queue_id).await;
    assert_eq!(state, "failed", "the refusal is committed");

    // Повтор читает исход из `result`: причина остаётся той же структурой.
    let replay = client
        .send(Method::POST, &path, Some("start-whitelist-replay"), None)
        .await;
    assert_eq!(replay.status, 409);
    assert_structured_refusal(&replay.json::<Value>(), "not_in_whitelist", "failed");
}

#[tokio::test]
async fn spawn_after_stop_is_refused_and_does_not_queue() {
    let pool = canterlot_hub::testkit::db().await;
    let f = Fx::new(pool).await;
    let target = child_of(
        &f.pool,
        f.parent,
        "opencode",
        "opencode-go/beam-free",
        "working",
    )
    .await;
    let execution = canterlot_hub::executions::start(&f.pool, f.owner, target, Uuid::now_v7())
        .await
        .unwrap();
    let stopped = f
        .call("sessions.stop", json!({"session_id": target}))
        .await
        .unwrap();
    assert_eq!(stopped["status"], "stopping", "{stopped}");
    let caller = Caller {
        owner_id: f.owner,
        conversation_id: target,
        execution_id: execution.execution_id,
        machine_id: f.machine,
        call_id: Uuid::now_v7(),
    };
    let error = session_tools::call(
        &f.context,
        &caller,
        "sessions.spawn",
        json!({"harness":"opencode","model":"opencode-go/beam-free","brief":"b"}),
    )
    .await
    .unwrap_err();
    assert_eq!(error.code, Code::ConversationClosed, "{}", error.message);
    let queued: i64 = sqlx::query_scalar("select count(*) from spawn_queue where parent_id=$1")
        .bind(target)
        .fetch_one(&f.pool)
        .await
        .unwrap();
    assert_eq!(queued, 0);
}

#[tokio::test]
async fn dequeue_cancels_items_of_a_stopped_parent() {
    let pool = canterlot_hub::testkit::db().await;
    let f = Fx::new(pool).await;
    let target = child_of(
        &f.pool,
        f.parent,
        "opencode",
        "opencode-go/beam-free",
        "working",
    )
    .await;
    canterlot_hub::executions::start(&f.pool, f.owner, target, Uuid::now_v7())
        .await
        .unwrap();
    f.call("sessions.stop", json!({"session_id": target}))
        .await
        .unwrap();
    let queue_id = Uuid::now_v7();
    sqlx::query(
        "insert into spawn_queue(id,owner_id,parent_id,call_id,spec,reason,not_before)
         values($1,$2,$3,$4,$5,'rate',now())",
    )
    .bind(queue_id)
    .bind(f.owner)
    .bind(target)
    .bind(Uuid::now_v7())
    .bind(json!({"chain_depth":1,"args":{"harness":"opencode","model":"opencode-go/beam-free","brief":"b"}}))
    .execute(&f.pool)
    .await
    .unwrap();
    f.run_dequeue_for(target, queue_id, Utc::now()).await;
    let (state, _reason, _detail, child, _not_before) = queue_row(&f.pool, queue_id).await;
    assert_eq!(state, "cancelled");
    assert!(child.is_none());
}

#[tokio::test]
async fn a_disconnected_machine_keeps_an_isolated_item_queued() {
    let pool = canterlot_hub::testkit::db().await;
    let mut f = Fx::new(pool).await;
    let queue_id = Uuid::now_v7();
    sqlx::query(
        "insert into spawn_queue(id,owner_id,parent_id,call_id,spec,reason,not_before)
         values($1,$2,$3,$4,$5,'resources',now()-interval '1 second')",
    )
    .bind(queue_id)
    .bind(f.owner)
    .bind(f.parent)
    .bind(Uuid::now_v7())
    .bind(json!({
        "chain_depth": 0,
        "args": {
            "harness": "opencode",
            "model": "opencode-go/beam-free",
            "brief": "b",
            "isolated": true
        }
    }))
    .execute(&f.pool)
    .await
    .unwrap();
    // Воркер отключился до первого тика после перезапуска хаба.
    f.session.take();
    f.run_dequeue(queue_id, Utc::now()).await;
    let (state, _reason, _detail, child, _not_before) = queue_row(&f.pool, queue_id).await;
    assert_eq!(
        state, "queued",
        "connectivity loss is not a permanent failure"
    );
    assert!(child.is_none());

    // Воркер вернулся: тот же элемент запускается.
    f.session = Some(testkit::fake_session(
        &f.context.registry,
        f.machine,
        &CAPABILITIES,
        true,
    ));
    make_due(&f.pool, queue_id).await;
    f.run_dequeue(queue_id, Utc::now()).await;
    let (state, _reason, _detail, child, _not_before) = queue_row(&f.pool, queue_id).await;
    assert_eq!(state, "started");
    assert!(child.is_some());
}

#[tokio::test]
async fn wake_jobs_name_the_head_and_a_sweep_job_recovers_on_abandon() {
    let pool = canterlot_hub::testkit::db().await;
    let f = Fx::new(pool).await;
    let queue_id = Uuid::now_v7();
    sqlx::query(
        "insert into spawn_queue(id,owner_id,parent_id,call_id,spec,reason,not_before)
         values($1,$2,$3,$4,$5,'rate',now()-interval '1 second')",
    )
    .bind(queue_id)
    .bind(f.owner)
    .bind(f.parent)
    .bind(Uuid::now_v7())
    .bind(json!({"chain_depth":0,"args":{"harness":"opencode","model":"opencode-go/beam-free","brief":"b"}}))
    .execute(&f.pool)
    .await
    .unwrap();
    let mut tx = f.pool.begin().await.unwrap();
    spawn_queue::wake_in_tx(&mut tx, f.owner, f.parent, Utc::now(), None)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    let payload: Value = sqlx::query_scalar(
        "select payload from scheduled_jobs
          where conversation_id=$1 and state='pending' and payload->>'action'='spawn_dequeue'",
    )
    .bind(f.parent)
    .fetch_one(&f.pool)
    .await
    .unwrap();
    assert_eq!(payload["queue_id"], queue_id.to_string());

    // Задание-обход без queue_id исчерпало попытки: элемент остаётся, но задание
    // на него снова появляется.
    sqlx::query("delete from scheduled_jobs where conversation_id=$1")
        .bind(f.parent)
        .execute(&f.pool)
        .await
        .unwrap();
    let mut tx = f.pool.begin().await.unwrap();
    jobs::abandon_in_tx(
        &mut tx,
        f.owner,
        Some(f.parent),
        &json!({"action":"spawn_dequeue"}),
        Utc::now(),
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();
    let (state, _r, _d, _c, _n) = queue_row(&f.pool, queue_id).await;
    assert_eq!(state, "queued");
    let recovered: bool = sqlx::query_scalar(
        "select exists(select 1 from scheduled_jobs
          where conversation_id=$1 and state='pending' and payload->>'action'='spawn_dequeue'
            and payload->>'queue_id'=$2)",
    )
    .bind(f.parent)
    .bind(queue_id.to_string())
    .fetch_one(&f.pool)
    .await
    .unwrap();
    assert!(recovered, "a sweep job is recreated");
}

#[tokio::test]
async fn approval_cards_still_count_toward_the_hourly_limit() {
    let pool = canterlot_hub::testkit::db().await;
    let f = Fx::new(pool).await;
    sqlx::query("update owners set spawn_whitelist=$2 where id=$1")
        .bind(f.owner)
        .bind(json!([{"harness":"opencode","model":"opencode-go/beam-free"}]))
        .execute(&f.pool)
        .await
        .unwrap();
    fill_rate(&f.pool, f.parent).await;
    let error = f
        .call(
            "sessions.spawn",
            json!({"harness":"claude_code","model":"opus[1m]","brief":"b"}),
        )
        .await
        .unwrap_err();
    assert_eq!(error.code, Code::RateLimited, "{}", error.message);
    let cards: i64 = sqlx::query_scalar(
        "select count(*) from requests where conversation_id=$1 and kind='spawn_approval'",
    )
    .bind(f.parent)
    .fetch_one(&f.pool)
    .await
    .unwrap();
    assert_eq!(cards, 0, "a rate-limited parent cannot grow cards");
}

#[tokio::test]
async fn a_stopped_delegate_with_a_queued_input_frees_its_slot() {
    let pool = canterlot_hub::testkit::db().await;
    let f = Fx::new(pool).await;
    sqlx::query("update owners set routing_policy=$2 where id=$1")
        .bind(f.owner)
        .bind(json!({
            "task_types": {"bugfix": {"title": "Починка", "candidates": [
                {"harness":"opencode","model":"opencode-go/beam-free","effort":"medium"}
            ]}},
            "max_parallel": {"opencode/opencode-go/beam-free": 1}
        }))
        .execute(&f.pool)
        .await
        .unwrap();
    let stopped = child_of(
        &f.pool,
        f.parent,
        "opencode",
        "opencode-go/beam-free",
        "stopped",
    )
    .await;
    let command = Uuid::now_v7();
    sqlx::query(
        "insert into commands(id,machine_id,conversation_id,kind,payload,delivery_state)
         values($1,$2,$3,'deliver_input','{}','completed')",
    )
    .bind(command)
    .bind(f.machine)
    .bind(stopped)
    .execute(&f.pool)
    .await
    .unwrap();
    sqlx::query(
        "insert into inputs(id,conversation_id,owner_id,input_seq,idempotency_key,content,state,command_id,received_at)
         values($1,$2,$3,1,'held-queued','[]','queued',$4,now())",
    )
    .bind(Uuid::now_v7())
    .bind(stopped)
    .bind(f.owner)
    .bind(command)
    .execute(&f.pool)
    .await
    .unwrap();
    let answer = f
        .call(
            "sessions.spawn",
            json!({"route":{"task_type":"bugfix"},"brief":"b"}),
        )
        .await
        .unwrap();
    assert_eq!(
        answer["status"], "started",
        "a stopped session must not hold the slot: {answer}"
    );
}

#[tokio::test]
async fn start_now_ignores_unknown_limits() {
    let pool = canterlot_hub::testkit::db().await;
    let f = Fx::new(pool).await;
    sqlx::query("update owners set routing_policy=$2 where id=$1")
        .bind(f.owner)
        .bind(json!({
            "task_types": {"bugfix": {"title": "Починка", "candidates": [
                {"harness":"opencode","model":"opencode-go/beam-free","effort":"medium"}
            ]}},
            "unknown_limits": "skip"
        }))
        .execute(&f.pool)
        .await
        .unwrap();
    sqlx::query("delete from provider_limits")
        .execute(&f.pool)
        .await
        .unwrap();
    fill_rate(&f.pool, f.parent).await;
    let answer = f
        .call(
            "sessions.spawn",
            json!({"route":{"task_type":"bugfix"},"brief":"b"}),
        )
        .await
        .unwrap();
    assert_eq!(answer["status"], "queued", "{answer}");
    let queue_id: Uuid = serde_json::from_value(answer["queue_id"].clone()).unwrap();
    let started = f.runtime_call(queue_id, true).await.unwrap();
    assert_eq!(started.status, "started", "{started:?}");
}

async fn stale_metrics(pool: &PgPool, owner: Uuid, machine: Uuid) {
    let old = Utc::now() - chrono::TimeDelta::minutes(10);
    let metrics = canterlot_proto::worker::v1::MachineMetrics {
        machine_time_ms: old.timestamp_millis() as u64,
        cpu_cores: 4,
        cpu_permille: 50,
        mem_total_bytes: 16_000_000_000,
        mem_available_bytes: 12_000_000_000,
        disks: vec![canterlot_proto::worker::v1::DiskUsage {
            label: "data".into(),
            total_bytes: 100_000_000_000,
            free_bytes: 12_000_000_000,
        }],
        load1_centi: 40,
        ..Default::default()
    };
    canterlot_hub::machine_info::apply_metrics(pool, owner, machine, &metrics, Uuid::now_v7())
        .await
        .unwrap();
}

#[tokio::test]
async fn the_start_answer_and_the_queue_note_mark_stale_metrics() {
    let pool = canterlot_hub::testkit::db().await;
    let f = Fx::new(pool).await;
    stale_metrics(&f.pool, f.owner, f.machine).await;
    let call_id = Uuid::now_v7();
    let first = session_tools::call(
        &f.context,
        &f.caller_with(call_id),
        "sessions.spawn",
        json!({"harness":"opencode","model":"opencode-go/beam-free","brief":"b"}),
    )
    .await
    .unwrap();
    assert_eq!(first["status"], "started", "{first}");
    assert_eq!(first["machine_metrics"], "stale", "{first}");
    let replay = session_tools::call(
        &f.context,
        &f.caller_with(call_id),
        "sessions.spawn",
        json!({"harness":"opencode","model":"opencode-go/beam-free","brief":"b"}),
    )
    .await
    .unwrap();
    assert_eq!(replay, first, "transport replay stays byte-identical");

    // ── Запуск из очереди тоже помечает просроченные метрики запиской ──
    fill_rate(&f.pool, f.parent).await;
    let answer = f.spawn_direct().await.unwrap();
    let queue_id: Uuid = serde_json::from_value(answer["queue_id"].clone()).unwrap();
    sqlx::query(
        "update conversations set created_at=now()-interval '61 minutes'
          where parent_conversation_id=$1",
    )
    .bind(f.parent)
    .execute(&f.pool)
    .await
    .unwrap();
    make_due(&f.pool, queue_id).await;
    f.run_dequeue(queue_id, Utc::now()).await;
    let notes = notes_for(&f.pool, f.parent).await;
    assert!(
        notes
            .iter()
            .any(|note| note.contains("Machine metrics are stale")),
        "{notes:?}"
    );
}

#[tokio::test]
async fn queue_views_name_the_future_session() {
    let pool = canterlot_hub::testkit::db().await;
    let f = Fx::new(pool).await;
    fill_rate(&f.pool, f.parent).await;
    let direct = f
        .call(
            "sessions.spawn",
            json!({
                "harness":"opencode","model":"opencode-go/beam-free","brief":"b",
                "title":"Прямой запуск"
            }),
        )
        .await
        .unwrap();
    let direct_id: Uuid = serde_json::from_value(direct["queue_id"].clone()).unwrap();
    let mut conn = f.pool.acquire().await.unwrap();
    let views = spawn_queue::snapshot_views(&mut conn, f.parent)
        .await
        .unwrap();
    let view = views.iter().find(|view| view.id == direct_id).unwrap();
    assert_eq!(view.title.as_deref(), Some("Прямой запуск"));
    assert_eq!(view.harness.as_deref(), Some("opencode"));
    assert_eq!(view.model.as_deref(), Some("opencode-go/beam-free"));
    assert_eq!(view.task_type, None);
    assert_eq!(view.child_id, None);

    // Окно частоты свободно, но слот занят: маршрут даёт тип задачи и уровень.
    sqlx::query(
        "update conversations set created_at=now()-interval '61 minutes'
          where parent_conversation_id=$1",
    )
    .bind(f.parent)
    .execute(&f.pool)
    .await
    .unwrap();
    sqlx::query("update owners set routing_policy=$2 where id=$1")
        .bind(f.owner)
        .bind(json!({
            "task_types": {"bugfix": {"title": "Починка", "candidates": [
                {"harness":"opencode","model":"opencode-go/beam-free","effort":"medium"}
            ]}},
            "max_parallel": {"opencode/opencode-go/beam-free": 1}
        }))
        .execute(&f.pool)
        .await
        .unwrap();
    child_of(
        &f.pool,
        f.parent,
        "opencode",
        "opencode-go/beam-free",
        "working",
    )
    .await;
    let routed = f
        .call(
            "sessions.spawn",
            json!({
                "route":{"task_type":"bugfix","level":"high"},"brief":"b",
                "title":"Маршрут"
            }),
        )
        .await
        .unwrap();
    assert_eq!(routed["status"], "queued", "{routed}");
    let routed_id: Uuid = serde_json::from_value(routed["queue_id"].clone()).unwrap();
    let views = spawn_queue::snapshot_views(&mut conn, f.parent)
        .await
        .unwrap();
    let view = views.iter().find(|view| view.id == routed_id).unwrap();
    assert_eq!(view.title.as_deref(), Some("Маршрут"));
    assert_eq!(view.task_type.as_deref(), Some("bugfix"));
    assert_eq!(view.level.as_deref(), Some("high"));
    assert_eq!(view.harness, None, "routed pair is unknown until start");
    assert_eq!(view.model, None);
    assert_eq!(view.child_id, None);

    // Остановим занятого, запустим маршрутный элемент: child_id появляется.
    sqlx::query("update conversation_derived set activity_state='stopped' where conversation_id in (select id from conversations where parent_conversation_id=$1 and title is not null)")
        .bind(f.parent)
        .execute(&f.pool)
        .await
        .unwrap();
    make_due(&f.pool, routed_id).await;
    f.run_dequeue(routed_id, Utc::now()).await;
    let views = spawn_queue::snapshot_views(&mut conn, f.parent)
        .await
        .unwrap();
    let view = views.iter().find(|view| view.id == routed_id).unwrap();
    assert!(view.child_id.is_some(), "{view:?}");
}

#[tokio::test]
async fn queued_spawn_accepts_flat_route() {
    let pool = canterlot_hub::testkit::db().await;
    let f = Fx::new(pool).await;
    sqlx::query("update owners set routing_policy=$2 where id=$1")
        .bind(f.owner)
        .bind(json!({
            "task_types": {"bugfix": {"title": "Починка", "candidates": [
                {"harness":"opencode","model":"opencode-go/beam-free","effort":"medium"}
            ]}},
            "max_parallel": {"opencode/opencode-go/beam-free": 1}
        }))
        .execute(&f.pool)
        .await
        .unwrap();
    child_of(
        &f.pool,
        f.parent,
        "opencode",
        "opencode-go/beam-free",
        "working",
    )
    .await;
    let nested = f
        .call(
            "sessions.spawn",
            json!({"route":{"task_type":"bugfix","level":"high"},"brief":"b"}),
        )
        .await
        .unwrap();
    let flat = f
        .call(
            "sessions.spawn",
            json!({"route":"bugfix","level":"high","brief":"b"}),
        )
        .await
        .unwrap();
    assert_eq!(flat["status"], "queued", "{flat}");
    let nested_id: Uuid = serde_json::from_value(nested["queue_id"].clone()).unwrap();
    let flat_id: Uuid = serde_json::from_value(flat["queue_id"].clone()).unwrap();
    // Очередь хранит маршрут в прежней вложенной форме для обеих записей.
    let expected = json!({"task_type": "bugfix", "level": "high"});
    assert_eq!(queue_args(&f.pool, nested_id).await["route"], expected);
    assert_eq!(queue_args(&f.pool, flat_id).await["route"], expected);

    let mut conn = f.pool.acquire().await.unwrap();
    let views = spawn_queue::snapshot_views(&mut conn, f.parent)
        .await
        .unwrap();
    let view = views.iter().find(|view| view.id == flat_id).unwrap();
    assert_eq!(view.task_type.as_deref(), Some("bugfix"));
    assert_eq!(view.level.as_deref(), Some("high"));

    // Освободим слот: короткая форма доезжает из очереди тем же путём.
    sqlx::query(
        "update conversation_derived set activity_state='stopped'
          where conversation_id in (select id from conversations where parent_conversation_id=$1)",
    )
    .bind(f.parent)
    .execute(&f.pool)
    .await
    .unwrap();
    make_due(&f.pool, flat_id).await;
    f.run_dequeue(flat_id, Utc::now()).await;
    let (state, _reason, _detail, child, _not_before) = queue_row(&f.pool, flat_id).await;
    assert_eq!(state, "started");
    assert!(child.is_some(), "flat route started a session");
}

async fn plan_task(pool: &PgPool, parent: Uuid, number: i32) -> (String, Option<Uuid>) {
    sqlx::query_as(
        "select state,executor_conversation_id from plan_tasks
         where orchestrator_conversation_id=$1 and number=$2",
    )
    .bind(parent)
    .bind(number)
    .fetch_one(pool)
    .await
    .unwrap()
}

#[tokio::test]
async fn a_queued_spawn_links_its_plan_task_only_at_start() {
    let pool = canterlot_hub::testkit::db().await;
    let f = Fx::new(pool).await;
    f.call(
        "plan.add",
        json!({"tasks": [{"title": "Парсер"}, {"title": "Тесты"}]}),
    )
    .await
    .unwrap();
    fill_rate(&f.pool, f.parent).await;
    let spawn = |number: i64| {
        f.call(
            "sessions.spawn",
            json!({"harness":"opencode","model":"opencode-go/beam-free","brief":"b","plan_task":number}),
        )
    };
    let first = spawn(1).await.unwrap();
    assert_eq!(first["status"], "queued", "{first}");
    assert!(
        first["hint"]
            .as_str()
            .unwrap()
            .contains("Plan task #1 is linked when the session starts"),
        "{first}"
    );
    let second = spawn(2).await.unwrap();
    assert_eq!(
        plan_task(&f.pool, f.parent, 1).await,
        ("waiting".into(), None)
    );
    // Задачу №2 закрыли, пока запуск ждал: он стартует без связи и не падает.
    f.call("plan.update", json!({"number": 2, "state": "done"}))
        .await
        .unwrap();
    sqlx::query(
        "update conversations set created_at=now()-interval '61 minutes'
          where parent_conversation_id=$1",
    )
    .bind(f.parent)
    .execute(&f.pool)
    .await
    .unwrap();
    for answer in [&first, &second] {
        let id: Uuid = serde_json::from_value(answer["queue_id"].clone()).unwrap();
        make_due(&f.pool, id).await;
        let outcome = f.run_dequeue(id, Utc::now()).await;
        assert!(matches!(outcome, JobOutcome::Done(_)), "{outcome:?}");
    }
    let first_id: Uuid = serde_json::from_value(first["queue_id"].clone()).unwrap();
    let second_id: Uuid = serde_json::from_value(second["queue_id"].clone()).unwrap();
    let child1 = queue_row(&f.pool, first_id).await.3.expect("started");
    let child2 = queue_row(&f.pool, second_id)
        .await
        .3
        .expect("started anyway");
    assert_eq!(
        plan_task(&f.pool, f.parent, 1).await,
        ("in_progress".into(), Some(child1))
    );
    assert_eq!(plan_task(&f.pool, f.parent, 2).await, ("done".into(), None));
    let notes = notes_for(&f.pool, f.parent).await;
    assert!(
        notes
            .iter()
            .any(|note| note.contains("Linked to plan task #1")),
        "{notes:?}"
    );
    assert!(
        notes
            .iter()
            .any(|note| note.contains(&child2.to_string())
                && note.contains("Plan task #2 was closed")),
        "{notes:?}"
    );
}

#[tokio::test]
async fn start_now_takes_the_queue_before_the_parent_row() {
    let pool = canterlot_hub::testkit::db().await;
    let f = Fx::new(pool).await;
    low_disk(&f.pool, f.machine).await;
    let queued = f.spawn_direct().await.unwrap();
    assert_eq!(queued["status"], "queued", "{queued}");
    let queue_id: Uuid = serde_json::from_value(queued["queue_id"].clone()).unwrap();
    // Продолжение родителя держит его очередь и затем правит строку разговора.
    let mut resume = f.pool.begin().await.unwrap();
    sqlx::query("select conversation_id from queue_state where conversation_id=$1 for update")
        .bind(f.parent)
        .execute(&mut *resume)
        .await
        .unwrap();
    let (started, ()) = tokio::join!(f.runtime_call(queue_id, true), async {
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                let waiting: bool = sqlx::query_scalar(
                    "select exists(select 1 from pg_stat_activity
                      where datname=current_database() and wait_event_type='Lock'
                        and query like '%queue_state%')",
                )
                .fetch_one(&f.pool)
                .await
                .unwrap();
                if waiting {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("start_now waits for the parent's queue");
        // Ожидая очередь, «Запустить сейчас» ещё не держит строку родителя.
        sqlx::query("select id from conversations where id=$1 for no key update nowait")
            .bind(f.parent)
            .execute(&mut *resume)
            .await
            .expect("the parent row must be free while start_now waits for the queue");
        resume.rollback().await.unwrap();
    });
    let started = started.unwrap();
    assert_eq!(started.status, "started", "{started:?}");
}

fn no_stagger() -> SessionToolsConfig {
    SessionToolsConfig {
        spawn_stagger: std::time::Duration::ZERO,
        ..Default::default()
    }
}

fn staggered() -> SessionToolsConfig {
    SessionToolsConfig {
        spawn_stagger: std::time::Duration::from_secs(20),
        ..Default::default()
    }
}

#[tokio::test]
async fn working_children_limit_queues_the_seventh_and_idle_frees_it() {
    let pool = canterlot_hub::testkit::db().await;
    let f = Fx::with_config(pool, no_stagger()).await;
    let mut working = Vec::new();
    for _ in 0..6 {
        working.push(
            child_of(
                &f.pool,
                f.parent,
                "opencode",
                "opencode-go/deepseek-v4.1-flash",
                "working",
            )
            .await,
        );
    }
    let answer = f.spawn_direct().await.unwrap();
    assert_eq!(answer["status"], "queued", "{answer}");
    assert_eq!(answer["reason"], "children", "{answer}");
    assert!(
        answer["detail"]
            .as_str()
            .unwrap()
            .contains("6 of 6 delegates are working"),
        "{answer}"
    );
    let queue_id: Uuid = serde_json::from_value(answer["queue_id"].clone()).unwrap();
    let (state, reason, _detail, _child, _not_before) = queue_row(&f.pool, queue_id).await;
    assert_eq!((state.as_str(), reason.as_str()), ("queued", "children"));

    sqlx::query("update conversation_derived set activity_state='idle' where conversation_id=$1")
        .bind(working[0])
        .execute(&f.pool)
        .await
        .unwrap();
    make_due(&f.pool, queue_id).await;
    let outcome = f.run_dequeue(queue_id, Utc::now()).await;
    assert!(
        matches!(outcome, canterlot_hub::crunch::JobOutcome::Done(_)),
        "{outcome:?}"
    );
    let (state, _reason, _detail, child, _not_before) = queue_row(&f.pool, queue_id).await;
    assert_eq!(state, "started");
    assert!(child.is_some());
}

#[tokio::test]
async fn idle_waiting_and_paused_children_do_not_count_as_working() {
    let pool = canterlot_hub::testkit::db().await;
    let f = Fx::with_config(pool, no_stagger()).await;
    for state in [
        "idle",
        "waiting_for_user",
        "quota_paused",
        "stopped",
        "failed",
        "idle",
    ] {
        child_of(
            &f.pool,
            f.parent,
            "opencode",
            "opencode-go/deepseek-v4.1-flash",
            state,
        )
        .await;
    }
    let answer = f.spawn_direct().await.unwrap();
    assert_eq!(answer["status"], "started", "{answer}");
}

#[tokio::test]
async fn routed_spawn_obeys_the_working_children_limit() {
    let pool = canterlot_hub::testkit::db().await;
    let f = Fx::with_config(pool, no_stagger()).await;
    sqlx::query("update owners set routing_policy=$2 where id=$1")
        .bind(f.owner)
        .bind(json!({
            "task_types": {"bugfix": {"title": "Починка", "candidates": [
                {"harness":"opencode","model":"opencode-go/deepseek-v4.1-flash","effort":"high"}
            ]}}
        }))
        .execute(&f.pool)
        .await
        .unwrap();
    for _ in 0..6 {
        child_of(
            &f.pool,
            f.parent,
            "opencode",
            "opencode-go/beam-free",
            "working",
        )
        .await;
    }
    let answer = f
        .call(
            "sessions.spawn",
            json!({"route":{"task_type":"bugfix"},"brief":"b"}),
        )
        .await
        .unwrap();
    assert_eq!(answer["status"], "queued", "{answer}");
    assert_eq!(answer["reason"], "children", "{answer}");
}

#[tokio::test]
async fn stagger_queues_the_next_spawn_until_the_previous_child_is_old_enough() {
    let pool = canterlot_hub::testkit::db().await;
    let f = Fx::with_config(pool, staggered()).await;
    let first = f.spawn_direct().await.unwrap();
    assert_eq!(first["status"], "started", "{first}");
    let first_id: Uuid = serde_json::from_value(first["session_id"].clone()).unwrap();
    let first_start: DateTime<Utc> =
        sqlx::query_scalar("select created_at from conversations where id=$1")
            .bind(first_id)
            .fetch_one(&f.pool)
            .await
            .unwrap();

    let second = f.spawn_direct().await.unwrap();
    assert_eq!(second["status"], "queued", "{second}");
    assert_eq!(second["reason"], "stagger", "{second}");
    let queue_id: Uuid = serde_json::from_value(second["queue_id"].clone()).unwrap();
    let (_state, _reason, _detail, _child, not_before) = queue_row(&f.pool, queue_id).await;
    assert_eq!(
        not_before,
        first_start + chrono::TimeDelta::seconds(20),
        "{not_before} vs {first_start}"
    );
    let at: DateTime<Utc> = sqlx::query_scalar(
        "select run_at from scheduled_jobs
          where conversation_id=$1 and payload->>'action'='spawn_dequeue'
            and payload->>'queue_id'=$2",
    )
    .bind(f.parent)
    .bind(queue_id.to_string())
    .fetch_one(&f.pool)
    .await
    .unwrap();
    assert_eq!(
        at, not_before,
        "the job must run at not_before, not the retry tick"
    );

    let outcome = f.run_dequeue(queue_id, not_before).await;
    assert!(
        matches!(outcome, canterlot_hub::crunch::JobOutcome::Done(_)),
        "{outcome:?}"
    );
    let (state, _reason, _detail, child, _not_before) = queue_row(&f.pool, queue_id).await;
    assert_eq!(state, "started");
    assert!(child.is_some());
}

#[tokio::test]
async fn a_burst_starts_in_fifo_order_one_stagger_apart() {
    let pool = canterlot_hub::testkit::db().await;
    let f = Fx::with_config(pool, staggered()).await;
    let first = f.spawn_direct().await.unwrap();
    assert_eq!(first["status"], "started", "{first}");
    let first_id: Uuid = serde_json::from_value(first["session_id"].clone()).unwrap();
    let first_start: DateTime<Utc> =
        sqlx::query_scalar("select created_at from conversations where id=$1")
            .bind(first_id)
            .fetch_one(&f.pool)
            .await
            .unwrap();
    let second = f.spawn_direct().await.unwrap();
    let third = f.spawn_direct().await.unwrap();
    assert_eq!(second["reason"], "stagger", "{second}");
    assert_eq!(third["reason"], "stagger", "{third}");
    let second_id: Uuid = serde_json::from_value(second["queue_id"].clone()).unwrap();
    let third_id: Uuid = serde_json::from_value(third["queue_id"].clone()).unwrap();
    assert!(second["position"].as_i64() < third["position"].as_i64());

    // The due tick starts the older item; the third waits for its own stagger.
    f.run_dequeue(third_id, first_start + chrono::TimeDelta::seconds(20))
        .await;
    let (second_state, _reason, _detail, second_child, _not_before) =
        queue_row(&f.pool, second_id).await;
    assert_eq!(second_state, "started");
    let second_start: DateTime<Utc> =
        sqlx::query_scalar("select created_at from conversations where id=$1")
            .bind(second_child.unwrap())
            .fetch_one(&f.pool)
            .await
            .unwrap();
    // The next due tick sees the second child just started and pushes the third out.
    f.run_dequeue(third_id, first_start + chrono::TimeDelta::seconds(20))
        .await;
    let (third_state, third_reason, _detail, _child, third_not_before) =
        queue_row(&f.pool, third_id).await;
    assert_eq!(third_state, "queued");
    assert_eq!(third_reason, "stagger");
    assert_eq!(
        third_not_before,
        second_start + chrono::TimeDelta::seconds(20)
    );
    f.run_dequeue(third_id, second_start + chrono::TimeDelta::seconds(20))
        .await;
    let (third_state, _reason, _detail, third_child, _not_before) =
        queue_row(&f.pool, third_id).await;
    assert_eq!(third_state, "started", "{third_state}");
    assert!(third_child.is_some());
}

#[tokio::test]
async fn start_now_overrides_the_working_children_limit() {
    let pool = canterlot_hub::testkit::db().await;
    let f = Fx::with_config(pool, no_stagger()).await;
    for _ in 0..6 {
        child_of(
            &f.pool,
            f.parent,
            "opencode",
            "opencode-go/deepseek-v4.1-flash",
            "working",
        )
        .await;
    }
    let answer = f.spawn_direct().await.unwrap();
    assert_eq!(answer["reason"], "children", "{answer}");
    let queue_id: Uuid = serde_json::from_value(answer["queue_id"].clone()).unwrap();
    let started = f.runtime_call(queue_id, true).await.unwrap();
    assert_eq!(started.status, "started", "{started:?}");
}

#[tokio::test]
async fn start_now_overrides_the_stagger() {
    let pool = canterlot_hub::testkit::db().await;
    let f = Fx::with_config(pool, staggered()).await;
    let first = f.spawn_direct().await.unwrap();
    assert_eq!(first["status"], "started", "{first}");
    let second = f.spawn_direct().await.unwrap();
    assert_eq!(second["reason"], "stagger", "{second}");
    let queue_id: Uuid = serde_json::from_value(second["queue_id"].clone()).unwrap();
    let started = f.runtime_call(queue_id, true).await.unwrap();
    assert_eq!(started.status, "started", "{started:?}");
}

#[tokio::test]
async fn zero_working_children_disables_the_cap() {
    let pool = canterlot_hub::testkit::db().await;
    let f = Fx::with_config(
        pool,
        SessionToolsConfig {
            max_working_children: 0,
            spawn_stagger: std::time::Duration::ZERO,
            ..Default::default()
        },
    )
    .await;
    for _ in 0..6 {
        child_of(
            &f.pool,
            f.parent,
            "opencode",
            "opencode-go/deepseek-v4.1-flash",
            "working",
        )
        .await;
    }
    let first = f.spawn_direct().await.unwrap();
    assert_eq!(first["status"], "started", "{first}");
    let second = f.spawn_direct().await.unwrap();
    assert_eq!(second["status"], "started", "{second}");
}

#[tokio::test]
async fn zero_stagger_disables_the_pause() {
    let pool = canterlot_hub::testkit::db().await;
    let f = Fx::with_config(pool, no_stagger()).await;
    let first = f.spawn_direct().await.unwrap();
    assert_eq!(first["status"], "started", "{first}");
    let second = f.spawn_direct().await.unwrap();
    assert_eq!(second["status"], "started", "{second}");
}

#[tokio::test]
async fn dequeue_rechecks_shared_pi_codex_conflict_and_spares_independent_api() {
    let pool = canterlot_hub::testkit::db().await;
    let f = Fx::new(pool).await;
    catalog_account(
        &f.pool,
        f.machine,
        "codex",
        "codex",
        "work",
        json!([model("gpt-6.1", &["high"])]),
    )
    .await;
    catalog_account(
        &f.pool,
        f.machine,
        "pi",
        "pi",
        "work",
        json!([
            model("openai-codex/gpt-6.1", &["high"]),
            model("openai/gpt-6.1", &["high"])
        ]),
    )
    .await;
    sqlx::query("update owners set routing_policy=$2, spawn_whitelist=$3 where id=$1")
        .bind(f.owner)
        .bind(json!({
            "task_types": {
                "shared": {"title": "Общая", "candidates": [
                    {"harness": "pi", "model": "openai-codex/gpt-6.1", "effort": "high"}
                ]},
                "api": {"title": "API", "candidates": [
                    {"harness": "pi", "model": "openai/gpt-6.1", "effort": "high"}
                ]}
            },
            "providers": {"codex": {"max_weekly_percent": 80}},
            "max_parallel": {
                "pi/openai-codex/gpt-6.1": 1,
                "pi/openai/gpt-6.1": 1
            },
            "unknown_limits": "allow"
        }))
        .bind(json!([
            {"harness": "pi", "model": "openai-codex/gpt-6.1"},
            {"harness": "pi", "model": "openai/gpt-6.1"}
        ]))
        .execute(&f.pool)
        .await
        .unwrap();
    let busy_shared = child_of(&f.pool, f.parent, "pi", "openai-codex/gpt-6.1", "working").await;
    let busy_api = child_of(&f.pool, f.parent, "pi", "openai/gpt-6.1", "working").await;
    let queued_shared = f
        .call(
            "sessions.spawn",
            json!({"route": {"task_type": "shared"}, "brief": "общая"}),
        )
        .await
        .unwrap();
    assert_eq!(queued_shared["status"], "queued", "{queued_shared}");
    assert_eq!(queued_shared["reason"], "concurrency", "{queued_shared}");
    let shared_id: Uuid = serde_json::from_value(queued_shared["queue_id"].clone()).unwrap();
    let queued_api = f
        .call(
            "sessions.spawn",
            json!({"route": {"task_type": "api"}, "brief": "api"}),
        )
        .await
        .unwrap();
    assert_eq!(queued_api["status"], "queued", "{queued_api}");
    assert_eq!(queued_api["reason"], "concurrency", "{queued_api}");
    let api_id: Uuid = serde_json::from_value(queued_api["queue_id"].clone()).unwrap();

    // Общая пара Pi/Codex сменила метку: локальный источник codex@work больше
    // не совпадает с Pi@owner, а неделя codex@work ещё и красная.
    sqlx::query(
        "update machine_harnesses set account='owner' where machine_id=$1 and harness='pi'",
    )
    .bind(f.machine)
    .execute(&f.pool)
    .await
    .unwrap();
    let now = Utc::now();
    sqlx::query(
        "insert into provider_limits(provider,account,weekly_used_permille,weekly_resets_at,
                weekly_observed_at)
         values('codex','work',990,$1,$2)
         on conflict(provider,account) do update set
           weekly_used_permille=990,weekly_resets_at=$1,weekly_observed_at=$2",
    )
    .bind(now + chrono::TimeDelta::days(7))
    .bind(now - chrono::TimeDelta::minutes(1))
    .execute(&f.pool)
    .await
    .unwrap();
    sqlx::query(
        "update conversation_derived set activity_state='stopped'
          where conversation_id = any($1)",
    )
    .bind(vec![busy_shared, busy_api])
    .execute(&f.pool)
    .await
    .unwrap();
    sqlx::query(
        "update spawn_queue set not_before=now()-interval '1 second'
          where id = any($1)",
    )
    .bind(vec![shared_id, api_id])
    .execute(&f.pool)
    .await
    .unwrap();
    // Настоящий обработчик задания очереди: конфликт общей цели закрывает элемент
    // без перезапуска, независимый API-ключ openai/* стартует.
    f.run_dequeue(shared_id, Utc::now()).await;
    f.run_dequeue(shared_id, Utc::now()).await;
    let (shared_state, shared_result, shared_child, shared_attempts): (
        String,
        Option<Value>,
        Option<Uuid>,
        i32,
    ) = sqlx::query_as("select state,result,child_id,attempts from spawn_queue where id=$1")
        .bind(shared_id)
        .fetch_one(&f.pool)
        .await
        .unwrap();
    assert_eq!(shared_state, "failed", "{shared_result:?}");
    assert_eq!(
        shared_result.unwrap()["code"],
        "no_executor_available",
        "config conflict is terminal"
    );
    assert!(shared_child.is_none(), "no stale shared selection started");
    assert_eq!(shared_attempts, 0, "terminal failure is not rescheduled");
    let (api_state, api_child): (String, Option<Uuid>) =
        sqlx::query_as("select state,child_id from spawn_queue where id=$1")
            .bind(api_id)
            .fetch_one(&f.pool)
            .await
            .unwrap();
    assert_eq!(api_state, "started");
    let child = api_child.expect("independent API spawn started");
    let (harness, model): (String, String) =
        sqlx::query_as("select harness,model from conversations where id=$1")
            .bind(child)
            .fetch_one(&f.pool)
            .await
            .unwrap();
    assert_eq!(harness, "pi");
    assert_eq!(model, "openai/gpt-6.1");
    let still_queued: i64 = sqlx::query_scalar(
        "select count(*) from spawn_queue where parent_id=$1 and state='queued'",
    )
    .bind(f.parent)
    .fetch_one(&f.pool)
    .await
    .unwrap();
    assert_eq!(still_queued, 0, "no retry loop remains");
}

/// Задание очереди ждёт пару до очереди родителя и после освобождения запускает
/// элемент ровно один раз.
#[tokio::test]
async fn queued_spawn_waits_for_pair_before_parent_queue() {
    let pool = canterlot_hub::testkit::db().await;
    let f = Fx::new(pool).await;
    sqlx::query(
        "insert into provider_limits(provider,account) values('opencode','owner') on conflict do nothing",
    )
    .execute(&f.pool)
    .await
    .unwrap();
    let queue_id = Uuid::now_v7();
    sqlx::query(
        "insert into spawn_queue(id,owner_id,parent_id,call_id,spec,reason,not_before)
         values($1,$2,$3,$4,$5,'resources',now()-interval '1 second')",
    )
    .bind(queue_id)
    .bind(f.owner)
    .bind(f.parent)
    .bind(Uuid::now_v7())
    .bind(json!({"chain_depth":0,"args":{"harness":"opencode","model":"opencode-go/beam-free","brief":"b"}}))
    .execute(&f.pool)
    .await
    .unwrap();
    let mut holder = f.pool.begin().await.unwrap();
    sqlx::query(
        "select provider from provider_limits where provider='opencode' and account='owner' for update",
    )
    .fetch_one(&mut *holder)
    .await
    .unwrap();
    let holder_pid = pid(&mut holder).await;
    let pool2 = f.pool.clone();
    let context = f.context.clone();
    let owner = f.owner;
    let parent = f.parent;
    let task = tokio::spawn(async move {
        let job = ClaimedJob {
            id: Uuid::now_v7(),
            kind: JobKind::SessionTask,
            owner_id: owner,
            conversation_id: Some(parent),
            run_at: Utc::now(),
            payload: json!({"action":"spawn_dequeue","queue_id":queue_id}),
            attempts: 0,
        };
        let runtime = spawn_queue::Runtime {
            registry: Some(&context.registry),
            session_tools: &context.config,
            spawn_queue: &context.spawn_queue,
            guards: &context.guards,
            routing_enabled: context.routing_enabled,
            routing_stale: context.routing_stale,
            routing_queue_horizon: context.routing_queue_horizon,
        };
        let thresholds = Thresholds::from(&ActivityConfig::default());
        let mut tx = pool2.begin().await.unwrap();
        let outcome = jobs::run_in_tx(
            &mut tx,
            &job,
            Utc::now(),
            Uuid::now_v7(),
            Some(&context.registry),
            &context.settle,
            &thresholds,
            Some(&runtime),
            None,
            &LimitsConfig::default(),
            std::time::Duration::from_secs(60),
        )
        .await
        .unwrap();
        tx.commit().await.unwrap();
        outcome
    });
    waiting_behind(&f.pool, holder_pid, 1).await;
    assert_free(
        &mut holder,
        "select conversation_id from queue_state where conversation_id=$1 for update nowait",
        f.parent,
    )
    .await;
    holder.commit().await.unwrap();
    let outcome = task.await.unwrap();
    assert!(matches!(outcome, JobOutcome::Done(_)), "{outcome:?}");
    let (state, _reason, _detail, child, _not_before) = queue_row(&f.pool, queue_id).await;
    assert_eq!(state, "started");
    assert!(child.is_some());
    let children: i64 =
        sqlx::query_scalar("select count(*) from conversations where parent_conversation_id=$1")
            .bind(f.parent)
            .fetch_one(&f.pool)
            .await
            .unwrap();
    assert_eq!(children, 1, "one child only");
}

/// Ручной запуск из очереди берёт пару до очереди родителя.
#[tokio::test]
async fn start_now_waits_for_pair_before_parent_queue() {
    let pool = canterlot_hub::testkit::db().await;
    let f = Fx::new(pool).await;
    sqlx::query(
        "insert into provider_limits(provider,account) values('opencode','owner') on conflict do nothing",
    )
    .execute(&f.pool)
    .await
    .unwrap();
    let queue_id = Uuid::now_v7();
    sqlx::query(
        "insert into spawn_queue(id,owner_id,parent_id,call_id,spec,reason,not_before)
         values($1,$2,$3,$4,$5,'resources',now()-interval '1 second')",
    )
    .bind(queue_id)
    .bind(f.owner)
    .bind(f.parent)
    .bind(Uuid::now_v7())
    .bind(json!({"chain_depth":0,"args":{"harness":"opencode","model":"opencode-go/beam-free","brief":"b"}}))
    .execute(&f.pool)
    .await
    .unwrap();
    let mut holder = f.pool.begin().await.unwrap();
    sqlx::query(
        "select provider from provider_limits where provider='opencode' and account='owner' for update",
    )
    .fetch_one(&mut *holder)
    .await
    .unwrap();
    let holder_pid = pid(&mut holder).await;
    let pool2 = f.pool.clone();
    let context = f.context.clone();
    let owner = f.owner;
    let parent = f.parent;
    let task = tokio::spawn(async move {
        let runtime = spawn_queue::Runtime {
            registry: Some(&context.registry),
            session_tools: &context.config,
            spawn_queue: &context.spawn_queue,
            guards: &context.guards,
            routing_enabled: context.routing_enabled,
            routing_stale: context.routing_stale,
            routing_queue_horizon: context.routing_queue_horizon,
        };
        let mut tx = pool2.begin().await.unwrap();
        let result = spawn_queue::start_now_in_tx(
            &mut tx,
            &runtime,
            owner,
            parent,
            queue_id,
            Uuid::now_v7(),
            Utc::now(),
        )
        .await;
        tx.commit().await.unwrap();
        result
    });
    waiting_behind(&f.pool, holder_pid, 1).await;
    assert_free(
        &mut holder,
        "select conversation_id from queue_state where conversation_id=$1 for update nowait",
        f.parent,
    )
    .await;
    holder.commit().await.unwrap();
    let outcome = task.await.unwrap().unwrap();
    assert_eq!(outcome.status, "started");
    assert!(outcome.session_id.is_some());
    let (state, _reason, _detail, child, _not_before) = queue_row(&f.pool, queue_id).await;
    assert_eq!(state, "started");
    assert!(child.is_some());
}
