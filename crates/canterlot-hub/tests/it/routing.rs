//! Маршрутизация C1: запуск по политике, HTTP политики и предпросмотр.

use std::sync::Arc;

use axum::http::Method;
use canterlot_hub::{
    config::SessionToolsConfig,
    dispatcher::Dispatcher,
    http,
    limits::{DataConfidence, Observation, ObservationSource, Window, record_observation_in_tx},
    quota_identity::{BindingKey, BindingTarget, ProviderGroup, QuotaPair},
    quota_store::set_override_in_tx,
    session::Registry,
    session_tools::{
        self, Caller, TOOLS, ToolContext, ToolErrorCode as Code, settle::SettleConfig,
    },
    testkit::{self, FakeSession, TestClient},
};
use chrono::{DateTime, TimeDelta, Utc};
use serde_json::{Value, json};
use sqlx::PgPool;
use uuid::Uuid;

const CAPABILITIES: [&str; 3] = ["pilot_v1", "instructions_v1", "session_tools_v1"];

struct Fx {
    pool: PgPool,
    context: ToolContext,
    owner: Uuid,
    machine: Uuid,
    parent: Uuid,
    execution: Uuid,
    _session: FakeSession,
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

impl Fx {
    async fn new(pool: PgPool) -> Self {
        let seed = testkit::seed(&pool).await;
        Self::with_seed(pool, seed.owner_id, seed.machine_id, seed.conversation_id).await
    }

    async fn for_owner(pool: PgPool, owner: Uuid) -> Self {
        let machine = Uuid::now_v7();
        sqlx::query("insert into machines(id,owner_id,name) values($1,$2,'synthetic')")
            .bind(machine)
            .bind(owner)
            .execute(&pool)
            .await
            .unwrap();
        let conversation = testkit::seed_conversation(&pool, owner, machine).await;
        Self::with_seed(pool, owner, machine, conversation).await
    }

    async fn with_seed(pool: PgPool, owner: Uuid, machine: Uuid, conversation: Uuid) -> Self {
        let registry = Registry::new(Default::default());
        let session = testkit::fake_session(&registry, machine, &CAPABILITIES, true);
        for (harness, provider, models) in [
            (
                "opencode",
                "opencode",
                json!([
                    model(
                        "opencode-go/deepseek-v4.1-flash",
                        &["low", "medium", "high"]
                    ),
                    model(
                        "opencode-go/muse-spark-1.3-contributor",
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
            (
                "codex",
                "codex",
                json!([model("gpt-6.1-sol", &["low", "medium", "high"])]),
            ),
        ] {
            catalog(&pool, machine, harness, provider, models).await;
        }
        sqlx::query(
            "update machines set availability='available',capabilities=array['pilot_v1'],limits_ok=true,
               allowed_roots='[\"/tmp\"]',worktree_root='/data/worktrees' where id=$1",
        )
        .bind(machine)
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "update conversations set title='Родитель',harness='opencode',model='opencode-go/muse-spark-1.3-contributor',
               effort='high',permission_mode='bypass',workdir='/tmp/w',memory_domain='personal' where id=$1",
        )
        .bind(conversation)
        .execute(&pool)
        .await
        .unwrap();
        let started = canterlot_hub::executions::start(&pool, owner, conversation, Uuid::now_v7())
            .await
            .unwrap();
        sqlx::query("update owners set spawn_whitelist=$2 where id=$1")
            .bind(owner)
            .bind(json!([
                {"harness":"opencode","model":"opencode-go/deepseek-v4.1-flash"},
                {"harness":"opencode","model":"opencode-go/muse-spark-1.3-contributor"},
                {"harness":"opencode","model":"opencode-go/beam-free"},
                {"harness":"claude_code","model":"opus[1m]"},
                {"harness":"codex","model":"gpt-6.1-sol"},
            ]))
            .execute(&pool)
            .await
            .unwrap();
        let (_dispatcher, _) = Dispatcher::channel();
        Self {
            context: ToolContext {
                memory: Default::default(),
                pool: pool.clone(),
                config: Arc::new(SessionToolsConfig {
                    spawn_stagger: std::time::Duration::ZERO,
                    ..Default::default()
                }),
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
                registry: registry.clone(),
                shutdown: tokio_util::sync::CancellationToken::new(),
            },
            pool,
            owner,
            machine,
            parent: conversation,
            execution: started.execution_id,
            _session: session,
        }
    }

    fn caller(&self) -> Caller {
        Caller {
            owner_id: self.owner,
            conversation_id: self.parent,
            execution_id: self.execution,
            machine_id: self.machine,
            call_id: Uuid::now_v7(),
        }
    }

    async fn call(&self, tool: &str, args: Value) -> Result<Value, session_tools::ToolError> {
        session_tools::call(&self.context, &self.caller(), tool, args).await
    }
}

async fn child_of(pool: &PgPool, parent: Uuid, harness: &str, model: &str, state: &str) -> Uuid {
    let id = Uuid::now_v7();
    sqlx::query(
        "insert into conversations(id,owner_id,machine_id,harness,workdir,model,effort,parent_conversation_id,spawn_depth)
         values($1,(select owner_id from conversations where id=$2),$3,$4,'/tmp/w',$5,'high',$2,1)",
    )
    .bind(id)
    .bind(parent)
    .bind(sqlx::query_scalar::<_, Uuid>("select machine_id from conversations where id=$1").bind(parent).fetch_one(pool).await.unwrap())
    .bind(harness)
    .bind(model)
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

/// Пометка воркера о потерянном входе провайдера.
async fn mark_auth_required(pool: &PgPool, machine: Uuid, provider: &str) {
    sqlx::query(
        "update machine_harnesses set auth_required=$2::jsonb
          where machine_id=$1 and harness='opencode'",
    )
    .bind(machine)
    .bind(provider)
    .execute(pool)
    .await
    .unwrap();
}

#[tokio::test]
async fn routing_skips_a_candidate_whose_sign_in_is_lost() {
    let pool = canterlot_hub::testkit::db().await;
    let f = Fx::new(pool).await;
    mark_auth_required(
        &f.pool,
        f.machine,
        r#"[{"provider":"opencode-go","reason":""}]"#,
    )
    .await;
    let answer = f
        .call(
            "sessions.spawn",
            json!({"route":{"task_type":"bugfix"},"brief":"Почини падение"}),
        )
        .await
        .unwrap();
    assert_eq!(answer["status"], "started", "{answer}");
    assert_eq!(answer["routing"]["model"], "opus[1m]", "{answer}");
    let hint = answer["hint"].as_str().unwrap_or_default();
    assert!(
        hint.contains("OpenCode на машине synthetic потерял вход"),
        "{answer}"
    );
}

#[tokio::test]
async fn an_explicit_spawn_on_a_lost_sign_in_answers_harness_auth_required() {
    let pool = canterlot_hub::testkit::db().await;
    let f = Fx::new(pool).await;
    mark_auth_required(
        &f.pool,
        f.machine,
        r#"[{"provider":"opencode-go","reason":""}]"#,
    )
    .await;
    let error = f
        .call(
            "sessions.spawn",
            json!({"harness":"opencode","model":"opencode-go/beam-free","brief":"b"}),
        )
        .await
        .unwrap_err();
    assert_eq!(error.code, Code::HarnessAuthRequired, "{error:?}");
    assert!(
        error
            .message
            .contains("OpenCode на машине synthetic потерял вход"),
        "{error:?}"
    );
}

#[tokio::test]
async fn spawn_with_route_starts_resolved_session() {
    let pool = canterlot_hub::testkit::db().await;
    let f = Fx::new(pool).await;
    let answer = f
        .call(
            "sessions.spawn",
            json!({"route":{"task_type":"bugfix"},"brief":"Почини падение"}),
        )
        .await
        .unwrap();
    assert_eq!(answer["status"], "started", "{answer}");
    let child: Uuid = serde_json::from_value(answer["session_id"].clone()).unwrap();
    let row: (String, String, String, Option<Value>) =
        sqlx::query_as("select harness,model,effort,routing from conversations where id=$1")
            .bind(child)
            .fetch_one(&f.pool)
            .await
            .unwrap();
    assert_eq!(row.0, "opencode");
    assert_eq!(row.1, "opencode-go/deepseek-v4.1-flash");
    assert_eq!(row.2, "high");
    let routing = row.3.expect("routing saved");
    assert_eq!(routing["task_type"], "bugfix");
    assert_eq!(routing["harness"], "opencode");
    // Подсказка называет выбор одной строкой.
    assert!(
        answer["hint"]
            .as_str()
            .unwrap()
            .starts_with("Routed bugfix to opencode/opencode-go/deepseek-v4.1-flash (high);"),
        "{answer}"
    );
    assert_eq!(answer["routing"]["task_type"], "bugfix");
    // Автопинок кандидата и сторож взведены.
    let nudge: Option<i32> =
        sqlx::query_scalar("select max_consecutive from nudge_rules where conversation_id=$1")
            .bind(child)
            .fetch_optional(&f.pool)
            .await
            .unwrap();
    assert_eq!(nudge, Some(2));
    let watchdog: Option<String> =
        sqlx::query_scalar("select key from alarms where conversation_id=$1 and state='armed'")
            .bind(f.parent)
            .fetch_optional(&f.pool)
            .await
            .unwrap();
    assert!(
        watchdog.is_some_and(|key| key.starts_with("watchdog-")),
        "watchdog armed"
    );
}

#[tokio::test]
async fn spawn_with_route_and_harness_or_model_is_invalid() {
    let pool = canterlot_hub::testkit::db().await;
    let f = Fx::new(pool).await;
    for args in [
        json!({"route":{"task_type":"bugfix"},"harness":"opencode","brief":"b"}),
        json!({"route":{"task_type":"bugfix"},"model":"m","brief":"b"}),
        json!({"route":{"task_type":"bugfix"},"effort":"high","brief":"b"}),
        json!({"brief":"b"}),
    ] {
        let error = f.call("sessions.spawn", args).await.unwrap_err();
        assert_eq!(error.code, Code::InvalidArguments);
    }
}

#[tokio::test]
async fn spawn_accepts_route_as_a_task_type_string() {
    let pool = canterlot_hub::testkit::db().await;
    let f = Fx::new(pool).await;
    // Один кандидат на оба типа: сравнение короткой и вложенной формы не зависит от занятости.
    sqlx::query("update owners set routing_policy=$2 where id=$1")
        .bind(f.owner)
        .bind(json!({
            "task_types": {
                "review": {"title": "Обзор", "candidates": [
                    {"harness":"opencode","model":"opencode-go/deepseek-v4.1-flash","effort":"high"}
                ]},
                "bugfix": {"title": "Починка", "candidates": [
                    {"harness":"opencode","model":"opencode-go/deepseek-v4.1-flash","effort":"high"}
                ]}
            }
        }))
        .execute(&f.pool)
        .await
        .unwrap();
    let nested = f
        .call(
            "sessions.spawn",
            json!({"route":{"task_type":"review","level":"high"},"brief":"b"}),
        )
        .await
        .unwrap();
    let flat = f
        .call(
            "sessions.spawn",
            json!({"route":"review","level":"high","brief":"b"}),
        )
        .await
        .unwrap();
    assert_eq!(flat["status"], "started", "{flat}");
    for key in ["task_type", "harness", "model", "effort"] {
        assert_eq!(
            flat["routing"][key], nested["routing"][key],
            "{key}: {flat}"
        );
    }
    let flat_id: Uuid = serde_json::from_value(flat["session_id"].clone()).unwrap();
    let saved: (Option<String>, Option<String>) = sqlx::query_as(
        "select routing->>'task_type', routing->>'level' from conversations where id=$1",
    )
    .bind(flat_id)
    .fetch_one(&f.pool)
    .await
    .unwrap();
    assert_eq!(saved.0.as_deref(), Some("review"));
    assert_eq!(saved.1.as_deref(), Some("high"));

    // Уровень рядом с вложенной формой заполняет её так же.
    let beside = f
        .call(
            "sessions.spawn",
            json!({"route":{"task_type":"bugfix"},"level":"high","brief":"b"}),
        )
        .await
        .unwrap();
    assert_eq!(beside["status"], "started", "{beside}");
    let beside_level: Option<String> =
        sqlx::query_scalar("select routing->>'level' from conversations where id=$1")
            .bind(serde_json::from_value::<Uuid>(beside["session_id"].clone()).unwrap())
            .fetch_one(&f.pool)
            .await
            .unwrap();
    assert_eq!(beside_level.as_deref(), Some("high"));

    // Строка без уровня — прежний запуск без уровня.
    let plain = f
        .call("sessions.spawn", json!({"route":"bugfix","brief":"b"}))
        .await
        .unwrap();
    assert_eq!(plain["status"], "started", "{plain}");
    assert_eq!(plain["routing"]["task_type"], "bugfix", "{plain}");
    let plain_level: Option<String> =
        sqlx::query_scalar("select routing->>'level' from conversations where id=$1")
            .bind(serde_json::from_value::<Uuid>(plain["session_id"].clone()).unwrap())
            .fetch_one(&f.pool)
            .await
            .unwrap();
    assert_eq!(plain_level, None);
}

#[tokio::test]
async fn spawn_rejects_level_that_disagrees_with_route_level() {
    let pool = canterlot_hub::testkit::db().await;
    let f = Fx::new(pool).await;
    let error = f
        .call(
            "sessions.spawn",
            json!({
                "route": {"task_type": "review", "level": "high"},
                "level": "low",
                "brief": "b",
            }),
        )
        .await
        .unwrap_err();
    assert_eq!(error.code, Code::InvalidArguments);
    assert!(error.message.contains("route.level"), "{}", error.message);
}

#[tokio::test]
async fn spawn_rejects_level_without_route() {
    let pool = canterlot_hub::testkit::db().await;
    let f = Fx::new(pool).await;
    let error = f
        .call("sessions.spawn", json!({"level":"high","brief":"b"}))
        .await
        .unwrap_err();
    assert_eq!(error.code, Code::InvalidArguments);
    assert!(
        error.message.contains("`level` needs `route`"),
        "{}",
        error.message
    );
}

#[tokio::test]
async fn spawn_with_unknown_task_type_lists_available() {
    let pool = canterlot_hub::testkit::db().await;
    let f = Fx::new(pool).await;
    let error = f
        .call(
            "sessions.spawn",
            json!({"route":{"task_type":"nope"},"brief":"b"}),
        )
        .await
        .unwrap_err();
    assert_eq!(error.code, Code::TaskTypeUnknown);
    assert!(error.message.contains("bugfix"), "{}", error.message);
}

#[tokio::test]
async fn spawn_with_route_reports_no_executor() {
    let pool = canterlot_hub::testkit::db().await;
    let f = Fx::new(pool).await;
    for provider in ["opencode", "claude", "codex"] {
        sqlx::query(
            "insert into provider_limits(provider,weekly_used_permille,weekly_observed_at)
             values($1,990,now()) on conflict(provider,account) do update
             set weekly_used_permille=990,weekly_observed_at=now()",
        )
        .bind(provider)
        .execute(&f.pool)
        .await
        .unwrap();
    }
    let error = f
        .call(
            "sessions.spawn",
            json!({"route":{"task_type":"bugfix"},"brief":"b"}),
        )
        .await
        .unwrap_err();
    assert_eq!(error.code, Code::NoExecutorAvailable, "{}", error.message);
    assert!(error.message.contains("weekly"), "{}", error.message);
}

#[tokio::test]
async fn spawn_with_route_counts_only_live_delegates() {
    let pool = canterlot_hub::testkit::db().await;
    let f = Fx::new(pool).await;
    // Четыре живых делегата на DeepSeek: выбор уходит к Muse.
    for _ in 0..4 {
        child_of(
            &f.pool,
            f.parent,
            "opencode",
            "opencode-go/deepseek-v4.1-flash",
            "working",
        )
        .await;
    }
    // Один остановленный на DeepSeek: в подсчёт не входит.
    child_of(
        &f.pool,
        f.parent,
        "opencode",
        "opencode-go/deepseek-v4.1-flash",
        "stopped",
    )
    .await;
    let answer = f
        .call(
            "sessions.spawn",
            json!({"route":{"task_type":"bugfix"},"brief":"b"}),
        )
        .await
        .unwrap();
    assert_eq!(answer["status"], "started", "{answer}");
    assert_eq!(
        answer["routing"]["model"], "opencode-go/muse-spark-1.3-contributor",
        "{answer}"
    );
}

#[tokio::test]
async fn spawn_with_route_applies_explicit_overrides() {
    let pool = canterlot_hub::testkit::db().await;
    let f = Fx::new(pool).await;
    let preset_id = Uuid::now_v7();
    sqlx::query("insert into instruction_presets(id,owner_id,title,revision,origin) values($1,$2,'Свой',1,'owner')")
        .bind(preset_id)
        .bind(f.owner)
        .execute(&f.pool)
        .await
        .unwrap();
    sqlx::query("insert into instruction_preset_revisions(preset_id,revision,text,edited_by) values($1,1,'Профиль', 'owner')")
        .bind(preset_id)
        .execute(&f.pool)
        .await
        .unwrap();
    let answer = f
        .call(
            "sessions.spawn",
            json!({
                "route": {"task_type": "review", "level": "high"},
                "brief": "Посмотри",
                "title": "Обзор",
                "isolated": true,
                "permission_mode": "read_only",
                "preset": preset_id.to_string(),
                "nudge": false,
                "watchdog_minutes": 60,
            }),
        )
        .await
        .unwrap();
    assert_eq!(answer["status"], "started", "{answer}");
    let child: Uuid = serde_json::from_value(answer["session_id"].clone()).unwrap();
    let row: (String, Option<serde_json::Value>, String) = sqlx::query_as(
        "select permission_mode,worktree,instruction_profile from conversations where id=$1",
    )
    .bind(child)
    .fetch_one(&f.pool)
    .await
    .unwrap();
    assert_eq!(row.0, "read_only");
    assert!(row.1.is_some(), "explicit isolated:true wins");
    assert_eq!(row.2, preset_id.to_string(), "explicit preset wins");
    let nudge: Option<Uuid> =
        sqlx::query_scalar("select conversation_id from nudge_rules where conversation_id=$1")
            .bind(child)
            .fetch_optional(&f.pool)
            .await
            .unwrap();
    assert_eq!(nudge, None, "explicit nudge:false wins");
    let deadline: Option<chrono::DateTime<chrono::Utc>> = sqlx::query_scalar(
        "select deadline_at from alarms
          where conversation_id=$1 and key like 'watchdog-%%' and state='armed'",
    )
    .bind(f.parent)
    .fetch_optional(&f.pool)
    .await
    .unwrap()
    .flatten();
    let deadline = deadline.expect("watchdog armed from explicit minutes");
    let lead = (deadline - chrono::Utc::now()).num_minutes();
    assert!((50..=70).contains(&lead), "watchdog ~60 min, got {lead}");
}

#[tokio::test]
async fn spawn_without_route_arms_explicit_watchdog() {
    let pool = canterlot_hub::testkit::db().await;
    let f = Fx::new(pool).await;
    let answer = f
        .call(
            "sessions.spawn",
            json!({"harness":"opencode","model":"opencode-go/beam-free","brief":"Механика","watchdog_minutes":30}),
        )
        .await
        .unwrap();
    assert_eq!(answer["status"], "started", "{answer}");
    let armed: bool = sqlx::query_scalar(
        "select exists(select 1 from alarms where conversation_id=$1 and state='armed' and only_on_timeout and key like 'watchdog-%%')",
    )
    .bind(f.parent)
    .fetch_one(&f.pool)
    .await
    .unwrap();
    assert!(armed, "explicit watchdog arms the parent");
}

#[tokio::test]
async fn no_agent_call_changes_routing_policy() {
    let pool = canterlot_hub::testkit::db().await;
    let f = Fx::new(pool).await;
    let snapshot = |pool: PgPool| async move {
        sqlx::query_scalar::<_, String>("select string_agg(o::text,',' order by id) from owners o")
            .fetch_one(&pool)
            .await
            .unwrap()
    };
    let before = snapshot(f.pool.clone()).await;
    let attempts = [
        json!({}),
        json!({"task_type":"bugfix"}),
        json!({"routing_policy":{"task_types":{}}}),
        json!({"policy":null,"revision":99}),
    ];
    for tool in TOOLS {
        for args in &attempts {
            let _ = session_tools::call(&f.context, &f.caller(), tool, args.clone()).await;
        }
    }
    assert_eq!(snapshot(f.pool.clone()).await, before);
}

#[tokio::test]
async fn routing_policy_http_roundtrip() {
    let pool = canterlot_hub::testkit::db().await;
    let (deps, _dir) =
        testkit::test_app_deps(pool.clone(), testkit::test_http_config(), None).await;
    let owner = deps.installation.owner_id;
    let client = TestClient::in_process(http::router(http::AppState::new(deps))).as_owner();
    let get = || client.send(Method::GET, "/api/v1/routing-policy", None, None);
    let first = get().await;
    assert_eq!(first.status, 200);
    let body = first.json::<Value>();
    assert_eq!(body["policy"], Value::Null);
    assert_eq!(body["revision"], 0);
    assert!(body["builtin"]["task_types"]["bugfix"].is_object());

    // Неверная политика отклоняется.
    let bad = client
        .send(
            Method::PUT,
            "/api/v1/routing-policy",
            Some("route_bad"),
            Some(json!({"policy":{"task_types":{"Bad Key":{"title":"","candidates":[]}}},"revision":0})),
        )
        .await;
    assert_eq!(bad.status, 422, "{}", bad.status);

    // Сохранение растёт ревизией и публикует событие.
    let policy = json!({"task_types":{
        "smoke": {"title": "Проверка", "candidates": [
            {"harness": "opencode", "model": "m", "watchdog_minutes": 30}
        ], "isolated": true}
    }});
    let saved = client
        .send(
            Method::PUT,
            "/api/v1/routing-policy",
            Some("route_save"),
            Some(json!({"policy": policy, "revision": 0})),
        )
        .await;
    assert_eq!(saved.status, 200, "{:?}", saved.body);
    let saved_body = saved.json::<Value>();
    assert_eq!(saved_body["revision"], 1);
    assert_eq!(
        saved_body["policy"]["task_types"]["smoke"]["title"],
        "Проверка"
    );

    // Устаревшая ревизия даёт конфликт.
    let stale = client
        .send(
            Method::PUT,
            "/api/v1/routing-policy",
            Some("route_stale"),
            Some(json!({"policy": policy, "revision": 0})),
        )
        .await;
    assert_eq!(stale.status, 409, "{:?}", stale.body);

    // Сброс ко встроенной через null.
    let reset = client
        .send(
            Method::PUT,
            "/api/v1/routing-policy",
            Some("route_reset"),
            Some(json!({"policy": null, "revision": 1})),
        )
        .await;
    assert_eq!(reset.status, 200);
    assert_eq!(reset.json::<Value>()["policy"], Value::Null);

    let seen: bool = sqlx::query_scalar(
        "select exists(select 1 from events where kind='routing_policy_changed')",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert!(seen, "routing_policy_changed emitted");
    let _ = owner;
}

#[tokio::test]
async fn saved_policy_loses_only_the_old_pi_thresholds() {
    let pool = canterlot_hub::testkit::db().await;
    let (deps, _dir) =
        testkit::test_app_deps(pool.clone(), testkit::test_http_config(), None).await;
    let owner = deps.installation.owner_id;
    let client = TestClient::in_process(http::router(http::AppState::new(deps))).as_owner();
    // Старая политика с порогами `providers.pi` читается как есть.
    let old = json!({
        "task_types": {"smoke": {"title": "Проверка", "candidates": [
            {"harness": "pi", "model": "kimi-coding/k3"}
        ]}},
        "providers": {
            "pi": {"max_weekly_percent": 80.0},
            "kimi": {"max_monthly_percent": 90.0}
        }
    });
    sqlx::query("update owners set routing_policy=$2,routing_policy_revision=3 where id=$1")
        .bind(owner)
        .bind(&old)
        .execute(&pool)
        .await
        .unwrap();
    let read = client
        .send(Method::GET, "/api/v1/routing-policy", None, None)
        .await;
    assert_eq!(read.status, 200);
    let body = read.json::<Value>();
    assert_eq!(body["revision"], 3);
    assert_eq!(
        body["policy"]["providers"]["pi"]["max_weekly_percent"],
        80.0
    );
    // Ближайшее сохранение теряет только этот ключ.
    let saved = client
        .send(
            Method::PUT,
            "/api/v1/routing-policy",
            Some("policy-with-pi"),
            Some(json!({"policy": old, "revision": 3})),
        )
        .await;
    assert_eq!(saved.status, 200, "{:?}", saved.body);
    let saved = saved.json::<Value>();
    assert!(saved["policy"]["providers"].get("pi").is_none());
    assert_eq!(
        saved["policy"]["providers"]["kimi"]["max_monthly_percent"],
        90.0
    );
    assert!(saved["policy"]["task_types"]["smoke"].is_object());
}

/// Старая ревизия политики с `providers.pi` по-прежнему отказывается: снятие ключа
/// не ослабляет проверку ревизии.
#[tokio::test]
async fn stale_revision_with_pi_thresholds_is_refused() {
    let pool = canterlot_hub::testkit::db().await;
    let (deps, _dir) =
        testkit::test_app_deps(pool.clone(), testkit::test_http_config(), None).await;
    let owner = deps.installation.owner_id;
    let client = TestClient::in_process(http::router(http::AppState::new(deps))).as_owner();
    let old = json!({
        "task_types": {"smoke": {"title": "Проверка", "candidates": [
            {"harness": "pi", "model": "kimi-coding/k3"}
        ]}},
        "providers": {"pi": {"max_weekly_percent": 80.0}}
    });
    sqlx::query("update owners set routing_policy=$2,routing_policy_revision=5 where id=$1")
        .bind(owner)
        .bind(&old)
        .execute(&pool)
        .await
        .unwrap();
    let refused = client
        .send(
            Method::PUT,
            "/api/v1/routing-policy",
            Some("stale-policy-with-pi"),
            Some(json!({"policy": old, "revision": 3})),
        )
        .await;
    assert_eq!(refused.status, 409, "{:?}", refused.body);
    let revision: i64 =
        sqlx::query_scalar("select routing_policy_revision from owners where id=$1")
            .bind(owner)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(revision, 5, "the stale save changed nothing");
}

#[tokio::test]
async fn routing_preview_http_matches_tool() {
    let pool = canterlot_hub::testkit::db().await;
    let (deps, _dir) =
        testkit::test_app_deps(pool.clone(), testkit::test_http_config(), None).await;
    let owner = deps.installation.owner_id;
    let f = Fx::for_owner(pool, owner).await;
    let http_client = TestClient::in_process(http::router(http::AppState::new(deps))).as_owner();
    let tool = f
        .call("routing.preview", json!({"task_type": "bugfix"}))
        .await
        .unwrap();
    let via_http = http_client
        .send(
            Method::POST,
            "/api/v1/routing-policy/preview",
            None,
            Some(json!({"task_type": "bugfix"})),
        )
        .await;
    assert_eq!(via_http.status, 200, "{:?}", via_http.body);
    let http_body = via_http.json::<Value>();
    assert_eq!(
        http_body["decision"], tool["decision"],
        "preview equals tool answer"
    );
    assert_eq!(http_body["decision"]["harness"], "opencode");
    // Метрик машины нет: страж помечен устаревшим и не мешает.
    assert_eq!(tool["guard"]["stale"], true, "{tool}");
    assert_eq!(tool["guard"]["blocked"], false, "{tool}");
    assert_eq!(
        http_body["guard"], tool["guard"],
        "guard equals tool answer"
    );

    // Список типов без task_type.
    let list = f.call("routing.preview", json!({})).await.unwrap();
    assert!(
        list["task_types"]
            .as_array()
            .unwrap()
            .iter()
            .any(|t| t["key"] == "bugfix")
    );

    // Неизвестный тип называет доступные.
    let error = f
        .call("routing.preview", json!({"task_type": "nope"}))
        .await
        .unwrap_err();
    assert_eq!(error.code, Code::TaskTypeUnknown);

    let http_unknown = http_client
        .send(
            Method::POST,
            "/api/v1/routing-policy/preview",
            None,
            Some(json!({"task_type": "nope"})),
        )
        .await;
    assert_eq!(http_unknown.status, 404, "{:?}", http_unknown.body);
}

#[tokio::test]
async fn routing_preview_no_executor_has_structured_details() {
    let pool = canterlot_hub::testkit::db().await;
    let (deps, _dir) =
        testkit::test_app_deps(pool.clone(), testkit::test_http_config(), None).await;
    let owner = deps.installation.owner_id;
    let f = Fx::for_owner(pool, owner).await;
    for provider in ["opencode", "claude", "codex"] {
        sqlx::query(
            "insert into provider_limits(provider,weekly_used_permille,weekly_observed_at,weekly_resets_at)
             values($1,990,now(),now()+interval '1 hour') on conflict(provider,account) do update
             set weekly_used_permille=990,weekly_observed_at=now(),weekly_resets_at=now()+interval '1 hour'",
        )
        .bind(provider)
        .execute(&f.pool)
        .await
        .unwrap();
    }
    let http_client = TestClient::in_process(http::router(http::AppState::new(deps))).as_owner();
    let response = http_client
        .send(
            Method::POST,
            "/api/v1/routing-policy/preview",
            None,
            Some(json!({"task_type":"bugfix"})),
        )
        .await;
    assert_eq!(response.status, 422, "{:?}", response.body);
    let body = response.json::<Value>();
    let details = &body["error"]["details"];
    let candidates = details["candidates"].as_array().expect("candidates");
    assert!(!candidates.is_empty(), "{body}");
    assert!(candidates[0]["harness"].is_string(), "{body}");
    assert!(candidates[0]["verdict"].is_string(), "{body}");
    assert!(details["nearest_reset"].is_string(), "{body}");
    assert!(
        details.get("reason").is_none(),
        "details.reason stays an ErrorReason enum or absent: {body}"
    );
}

async fn provider_status(pool: &PgPool, provider: &str, level: &str) {
    sqlx::query(
        "insert into provider_status(provider,level,description,components,incidents,url,
                                     fetched_at,expires_at,checked_at,announced_level,changed_at)
         values($1,$2,'Partial System Outage','[\"Responses\"]',
                '[{\"name\":\"Elevated errors\",\"url\":null}]','https://status.openai.com',
                now(),now()+interval '9 minutes',now(),$2,now())",
    )
    .bind(provider)
    .bind(level)
    .execute(pool)
    .await
    .unwrap();
}

#[tokio::test]
async fn route_skips_a_provider_in_outage_and_explains_it() {
    let pool = canterlot_hub::testkit::db().await;
    let f = Fx::new(pool).await;
    provider_status(&f.pool, "codex", "partial_outage").await;
    let preview = f
        .call("routing.preview", json!({"task_type": "review"}))
        .await
        .unwrap();
    let considered = preview["decision"]["considered"].as_array().unwrap();
    assert_eq!(considered[0]["harness"], "codex");
    assert_eq!(considered[0]["verdict"], "provider_outage", "{preview}");
    assert!(
        considered[0]["reason"]
            .as_str()
            .unwrap()
            .starts_with("provider partial outage (Responses) — Elevated errors, since "),
        "{preview}"
    );
    assert_eq!(preview["decision"]["harness"], "claude_code");

    let answer = f
        .call(
            "sessions.spawn",
            json!({"route":{"task_type":"review"},"brief":"Посмотри дифф"}),
        )
        .await
        .unwrap();
    assert_eq!(answer["status"], "started", "{answer}");
    assert_eq!(answer["routing"]["harness"], "claude_code");
    let hint = answer["hint"].as_str().unwrap();
    assert!(
        hint.contains("skipped codex: provider partial outage (Responses)"),
        "{hint}"
    );
    assert!(answer.get("provider_status").is_none(), "{answer}");
}

#[tokio::test]
async fn route_chooses_an_outage_provider_when_it_is_the_only_one() {
    let pool = canterlot_hub::testkit::db().await;
    let f = Fx::new(pool).await;
    provider_status(&f.pool, "codex", "major_outage").await;
    provider_status(&f.pool, "claude", "partial_outage").await;
    let answer = f
        .call(
            "sessions.spawn",
            json!({"route":{"task_type":"review"},"brief":"Посмотри дифф"}),
        )
        .await
        .unwrap();
    assert_eq!(answer["status"], "started", "{answer}");
    assert_eq!(answer["routing"]["harness"], "codex");
    let hint = answer["hint"].as_str().unwrap();
    assert!(
        hint.contains("chosen anyway: no other candidate available"),
        "{hint}"
    );
    assert_eq!(answer["provider_status"]["provider"], "codex");
    assert_eq!(answer["provider_status"]["level"], "major_outage");
}

#[tokio::test]
async fn explicit_spawn_is_never_refused_for_status_and_carries_a_warning() {
    let pool = canterlot_hub::testkit::db().await;
    let f = Fx::new(pool).await;
    provider_status(&f.pool, "codex", "major_outage").await;
    let answer = f
        .call(
            "sessions.spawn",
            json!({"harness":"codex","model":"gpt-6.1-sol","brief":"Сделай"}),
        )
        .await
        .unwrap();
    assert_eq!(answer["status"], "started", "{answer}");
    let warning = &answer["provider_status"];
    assert_eq!(warning["provider"], "codex");
    assert_eq!(warning["level"], "major_outage");
    assert_eq!(warning["url"], "https://status.openai.com");
    assert_eq!(warning["incidents"][0]["name"], "Elevated errors");
    assert!(
        warning["summary"]
            .as_str()
            .unwrap()
            .starts_with("major outage (Responses) — Elevated errors, since "),
        "{warning}"
    );

    // Обычный статус и неизвестный не добавляют предупреждения.
    sqlx::query("update provider_status set level='ok' where provider='codex'")
        .execute(&f.pool)
        .await
        .unwrap();
    let answer = f
        .call(
            "sessions.spawn",
            json!({"harness":"codex","model":"gpt-6.1-sol","brief":"Ещё"}),
        )
        .await
        .unwrap();
    assert_eq!(answer["status"], "started", "{answer}");
    assert!(answer.get("provider_status").is_none(), "{answer}");
}

#[tokio::test]
async fn degraded_provider_is_chosen_with_a_note() {
    let pool = canterlot_hub::testkit::db().await;
    let f = Fx::new(pool).await;
    provider_status(&f.pool, "codex", "degraded").await;
    let answer = f
        .call(
            "sessions.spawn",
            json!({"route":{"task_type":"review"},"brief":"Посмотри дифф"}),
        )
        .await
        .unwrap();
    assert_eq!(answer["routing"]["harness"], "codex", "{answer}");
    let hint = answer["hint"].as_str().unwrap();
    assert!(
        hint.contains("note codex: provider degraded performance (Responses)"),
        "{hint}"
    );
    assert_eq!(answer["provider_status"]["level"], "degraded");
}

#[tokio::test]
async fn console_outage_does_not_change_routing_but_generation_outage_does() {
    let pool = canterlot_hub::testkit::db().await;
    let f = Fx::new(pool).await;
    provider_status(&f.pool, "opencode", "ok").await;
    let baseline = f
        .call("routing.preview", json!({"task_type": "bugfix"}))
        .await
        .unwrap();
    assert_eq!(
        baseline["decision"]["harness"], "opencode",
        "baseline must choose OpenCode: {baseline}"
    );
    let console_outage = json!({
        "level": "major_outage",
        "description": "Elevated error rates",
        "incidents": [{"name": "Elevated error rates on Console API", "url": null}]
    });
    let updated =
        sqlx::query("update provider_status set console=$1::jsonb where provider='opencode'")
            .bind(&console_outage)
            .execute(&f.pool)
            .await
            .unwrap()
            .rows_affected();
    assert_eq!(updated, 1, "exactly the OpenCode console row is updated");
    let console_only = f
        .call("routing.preview", json!({"task_type": "bugfix"}))
        .await
        .unwrap();
    assert_eq!(
        console_only["decision"], baseline["decision"],
        "Console API alone must not change candidate selection: {console_only}"
    );

    let updated =
        sqlx::query("update provider_status set level='partial_outage' where provider='opencode'")
            .execute(&f.pool)
            .await
            .unwrap()
            .rows_affected();
    assert_eq!(updated, 1, "exactly the OpenCode generation row is updated");
    let generation_outage = f
        .call("routing.preview", json!({"task_type": "bugfix"}))
        .await
        .unwrap();
    assert_ne!(
        generation_outage["decision"], baseline["decision"],
        "generation outage must still affect routing: {generation_outage}"
    );
    let considered = generation_outage["decision"]["considered"]
        .as_array()
        .unwrap();
    assert!(
        considered
            .iter()
            .any(|item| { item["harness"] == "opencode" && item["verdict"] == "provider_outage" }),
        "{generation_outage}"
    );
}

/// Приложение владельца и машина с каталогом: корневая сессия создаётся по HTTP.
struct RootFx {
    f: Fx,
    client: TestClient,
    anonymous: TestClient,
    _session: FakeSession,
    _dir: tempfile::TempDir,
}

impl RootFx {
    async fn new(pool: PgPool, routing_enabled: bool) -> Self {
        let (mut deps, dir) =
            testkit::test_app_deps(pool.clone(), testkit::test_http_config(), None).await;
        deps.routing_enabled = routing_enabled;
        let f = Fx::for_owner(pool, deps.installation.owner_id).await;
        let session = testkit::fake_session(&deps.registry, f.machine, &CAPABILITIES, true);
        let router = http::router(http::AppState::new(deps));
        Self {
            f,
            client: TestClient::in_process(router.clone()).as_owner(),
            // Заголовки браузера без cookie сеанса.
            anonymous: TestClient::in_process(router)
                .with_header("Origin", testkit::TEST_ORIGIN)
                .with_header("X-Canterlot-Client", "1"),
            _session: session,
            _dir: dir,
        }
    }

    fn body(&self, route: Value) -> Value {
        json!({"machine_id": self.f.machine, "workdir": "/tmp/w", "permission_mode": "bypass",
               "route": route, "start": true})
    }

    async fn create(&self, key: &str, body: Value) -> testkit::TestResponse {
        self.client
            .send(Method::POST, "/api/v1/conversations", Some(key), Some(body))
            .await
    }

    async fn preview(&self, body: Value) -> testkit::TestResponse {
        self.client
            .send(
                Method::POST,
                "/api/v1/routing-policy/preview",
                None,
                Some(body),
            )
            .await
    }

    async fn conversations(&self) -> i64 {
        sqlx::query_scalar("select count(*) from conversations")
            .fetch_one(&self.f.pool)
            .await
            .unwrap()
    }
}

async fn exhaust_limits(pool: &PgPool) {
    for provider in ["opencode", "claude", "codex"] {
        sqlx::query(
            "insert into provider_limits(provider,weekly_used_permille,weekly_observed_at,weekly_resets_at)
             values($1,990,now(),now()+interval '1 hour') on conflict(provider,account) do update
             set weekly_used_permille=990,weekly_observed_at=now(),weekly_resets_at=now()+interval '1 hour'",
        )
        .bind(provider)
        .execute(pool)
        .await
        .unwrap();
    }
}

#[tokio::test]
async fn root_session_with_route_stores_the_resolved_executor() {
    let pool = canterlot_hub::testkit::db().await;
    let root = RootFx::new(pool, true).await;
    let body = root.body(json!({"task_type": "bugfix", "level": "high"}));
    let created = root.create("root_routed", body.clone()).await;
    assert_eq!(created.status, 201, "{:?}", created.body);
    let id: Uuid =
        serde_json::from_value(created.json::<Value>()["conversation_id"].clone()).unwrap();
    let row: (String, String, String, String, Option<Uuid>, Option<Value>) = sqlx::query_as(
        "select harness,model,effort,permission_mode,parent_conversation_id,routing
           from conversations where id=$1",
    )
    .bind(id)
    .fetch_one(&root.f.pool)
    .await
    .unwrap();
    assert_eq!(row.0, "opencode");
    assert_eq!(row.1, "opencode-go/deepseek-v4.1-flash");
    assert_eq!(row.2, "high");
    assert_eq!(row.3, "bypass");
    assert_eq!(row.4, None);
    let routing = row.5.expect("routing saved");
    assert_eq!(routing["task_type"], "bugfix");
    assert_eq!(routing["model"], "opencode-go/deepseek-v4.1-flash");
    // Автопинок, сторож и пресет политики — для делегатов: корневой сессии они не включаются,
    // и сохранённый разбор не должен утверждать обратное.
    assert_eq!(routing["nudge"], false);
    assert_eq!(routing["watchdog_minutes"], Value::Null);
    assert_eq!(routing["preset"], Value::Null);
    let nudges: i64 =
        sqlx::query_scalar("select count(*) from nudge_rules where conversation_id=$1")
            .bind(id)
            .fetch_one(&root.f.pool)
            .await
            .unwrap();
    assert_eq!(nudges, 0);

    // Повтор того же намерения отдаёт ту же сессию, даже если выбор с тех пор изменился.
    exhaust_limits(&root.f.pool).await;
    let replay = root.create("root_routed", body).await;
    assert_eq!(replay.status, 201, "{:?}", replay.body);
    assert_eq!(
        replay.json::<Value>()["conversation_id"],
        created.json::<Value>()["conversation_id"]
    );
}

#[tokio::test]
async fn root_route_refusals_carry_the_spawn_codes() {
    let pool = canterlot_hub::testkit::db().await;
    let root = RootFx::new(pool, true).await;
    let bugfix = || root.body(json!({"task_type": "bugfix"}));
    let before = root.conversations().await;

    let mut with_model = bugfix();
    with_model["model"] = json!("opus[1m]");
    let mut without_either = bugfix();
    without_either.as_object_mut().unwrap().remove("route");
    for (key, body, field) in [
        ("route_and_model", with_model, "route"),
        ("neither_route_nor_harness", without_either, "harness"),
        (
            "bad_level",
            root.body(json!({"task_type": "bugfix", "level": "huge"})),
            "route",
        ),
    ] {
        let response = root.create(key, body).await;
        assert_eq!(response.status, 400, "{key}: {:?}", response.body);
        let error = response.json::<Value>()["error"].clone();
        assert_eq!(error["code"], "invalid_request", "{key}");
        assert_eq!(error["details"]["field"], field, "{key}");
    }

    let unknown = root
        .create("unknown_task", root.body(json!({"task_type": "nope"})))
        .await;
    assert_eq!(unknown.status, 404, "{:?}", unknown.body);
    assert_eq!(
        unknown.json::<Value>()["error"]["code"],
        "task_type_unknown"
    );

    // Белый список владельца пуст: ни один кандидат не разрешён.
    let whitelist: Value = sqlx::query_scalar("select spawn_whitelist from owners where id=$1")
        .bind(root.f.owner)
        .fetch_one(&root.f.pool)
        .await
        .unwrap();
    let set_whitelist = |entries: Value| {
        sqlx::query("update owners set spawn_whitelist=$2 where id=$1")
            .bind(root.f.owner)
            .bind(entries)
            .execute(&root.f.pool)
    };
    set_whitelist(json!([])).await.unwrap();
    let refused = root.create("whitelist", bugfix()).await;
    assert_eq!(refused.status, 422, "{:?}", refused.body);
    let body = refused.json::<Value>();
    assert_eq!(body["error"]["code"], "no_executor_available");
    assert!(
        body["error"]["details"]["candidates"]
            .as_array()
            .unwrap()
            .iter()
            .any(|entry| entry["reason"] == "not in the owner's list"),
        "{body}"
    );
    set_whitelist(whitelist).await.unwrap();

    // Машине не хватает диска: корневая сессия в очередь не встаёт, а отклоняется.
    sqlx::query(
        "insert into machine_metrics(machine_id,machine_time_ms,cpu_cores,cpu_permille,
              mem_total_bytes,mem_available_bytes,load1_centi,load5_centi,load15_centi,disks,executions,observed_at)
         values($1,0,8,100,16000000000,12000000000,40,40,40,
           '[{\"mount\":\"/\",\"total_bytes\":100000000000,\"free_bytes\":12000000000}]'::jsonb,'[]',now())",
    )
    .bind(root.f.machine)
    .execute(&root.f.pool)
    .await
    .unwrap();
    let busy = root.create("busy", bugfix()).await;
    assert_eq!(busy.status, 409, "{:?}", busy.body);
    let body = busy.json::<Value>();
    assert_eq!(body["error"]["code"], "machine_busy");
    assert_eq!(
        body["error"]["details"]["violations"][0], "disk 12 GB free < 30 GB",
        "{body}"
    );
    sqlx::query("delete from machine_metrics where machine_id=$1")
        .bind(root.f.machine)
        .execute(&root.f.pool)
        .await
        .unwrap();

    // Пороги лимитов: отказ с разбором и ближайшим сбросом.
    exhaust_limits(&root.f.pool).await;
    let over = root.create("limits", bugfix()).await;
    assert_eq!(over.status, 422, "{:?}", over.body);
    let body = over.json::<Value>();
    assert_eq!(body["error"]["code"], "no_executor_available");
    assert!(
        body["error"]["details"]["nearest_reset"].is_string(),
        "{body}"
    );

    assert_eq!(root.conversations().await, before);
    let queued: i64 = sqlx::query_scalar("select count(*) from spawn_queue")
        .fetch_one(&root.f.pool)
        .await
        .unwrap();
    assert_eq!(queued, 0);
}

#[tokio::test]
async fn new_session_preview_matches_the_tool_and_is_owner_only() {
    let pool = canterlot_hub::testkit::db().await;
    let stranger = testkit::seed(&pool).await;
    let root = RootFx::new(pool, true).await;
    let tool = root
        .f
        .call(
            "routing.preview",
            json!({"task_type": "bugfix", "level": "high", "workdir": "/tmp/w"}),
        )
        .await
        .unwrap();
    let body = json!({"task_type": "bugfix", "level": "high", "workdir": "/tmp/w",
                      "machine_id": root.f.machine, "permission_mode": "bypass"});
    let via_http = root.preview(body.clone()).await;
    assert_eq!(via_http.status, 200, "{:?}", via_http.body);
    assert_eq!(via_http.json::<Value>()["decision"], tool["decision"]);
    assert_eq!(via_http.json::<Value>()["guard"], tool["guard"]);

    // Режим разрешений — выбор владельца: кандидат без него пропускается, как при создании.
    let mut plan = body.clone();
    plan["permission_mode"] = json!("plan");
    let refused = root.preview(plan).await;
    assert_eq!(refused.status, 422, "{:?}", refused.body);
    assert!(
        refused.json::<Value>()["error"]["details"]["candidates"][0]["reason"]
            .as_str()
            .unwrap()
            .starts_with("permission mode plan not available"),
        "{:?}",
        refused.body
    );

    // Чужая машина владельцу не видна ни в предпросмотре, ни при создании.
    let mut foreign = body.clone();
    foreign["machine_id"] = json!(stranger.machine_id);
    let response = root.preview(foreign).await;
    assert_eq!(response.status, 404, "{:?}", response.body);
    assert_eq!(
        response.json::<Value>()["error"]["code"],
        "machine_not_found"
    );
    let mut create = root.body(json!({"task_type": "bugfix"}));
    create["machine_id"] = json!(stranger.machine_id);
    let response = root.create("foreign", create).await;
    assert_eq!(response.status, 404, "{:?}", response.body);

    let anonymous = root
        .anonymous
        .send(
            Method::POST,
            "/api/v1/routing-policy/preview",
            None,
            Some(body),
        )
        .await;
    assert_eq!(anonymous.status, 401, "{:?}", anonymous.body);
}

#[tokio::test]
async fn disabled_routing_refuses_a_routed_root_session() {
    let pool = canterlot_hub::testkit::db().await;
    let root = RootFx::new(pool, false).await;
    let created = root
        .create("disabled", root.body(json!({"task_type": "bugfix"})))
        .await;
    let preview = root
        .preview(json!({"task_type": "bugfix", "machine_id": root.f.machine}))
        .await;
    for response in [created, preview] {
        assert_eq!(response.status, 400, "{:?}", response.body);
        let body = response.json::<Value>();
        assert_eq!(body["error"]["code"], "invalid_request");
        assert_eq!(body["error"]["details"]["field"], "route");
    }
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
           provider=excluded.provider,account=excluded.account,models=excluded.models",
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

async fn second_machine(pool: &PgPool, owner: Uuid, name: &str) -> Uuid {
    let id = Uuid::now_v7();
    sqlx::query("insert into machines(id,owner_id,name) values($1,$2,$3)")
        .bind(id)
        .bind(owner)
        .bind(name)
        .execute(pool)
        .await
        .unwrap();
    id
}

#[allow(clippy::too_many_arguments)]
async fn observe_account(
    pool: &PgPool,
    owner: Uuid,
    machine: Uuid,
    provider: &str,
    account: &str,
    window: Window,
    used: u16,
    resets_at: DateTime<Utc>,
    observed_at: DateTime<Utc>,
) {
    let mut tx = pool.begin().await.unwrap();
    record_observation_in_tx(
        &mut tx,
        owner,
        &Observation {
            provider: provider.into(),
            account: account.into(),
            window,
            used_permille: used,
            resets_at: Some(resets_at),
            observed_at,
            source: ObservationSource::Session,
            data_confidence: DataConfidence::Exact,
            machine_id: machine,
            execution_id: None,
        },
        Utc::now(),
        &Default::default(),
        Uuid::now_v7(),
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();
}

async fn set_routing(pool: &PgPool, owner: Uuid, policy: Value, whitelist: Value) {
    sqlx::query("update owners set routing_policy=$2, spawn_whitelist=$3 where id=$1")
        .bind(owner)
        .bind(policy)
        .bind(whitelist)
        .execute(pool)
        .await
        .unwrap();
}

#[tokio::test]
async fn pi_openai_codex_uses_codex_pair_by_account_and_manual_binding_wins() {
    let pool = canterlot_hub::testkit::db().await;
    let f = Fx::new(pool).await;
    sqlx::query(
        "update machine_harnesses set account='work' where machine_id=$1 and harness='codex'",
    )
    .bind(f.machine)
    .execute(&f.pool)
    .await
    .unwrap();
    catalog_account(
        &f.pool,
        f.machine,
        "pi",
        "pi",
        "work",
        json!([
            model("openai-codex/gpt-6.1", &["high"]),
            model("openai/gpt-6.1", &["high"]),
        ]),
    )
    .await;
    let other = second_machine(&f.pool, f.owner, "other").await;
    catalog_account(
        &f.pool,
        other,
        "codex",
        "codex",
        "owner",
        json!([model("gpt-6.1", &["high"])]),
    )
    .await;
    let now = Utc::now();
    let reset = now + TimeDelta::days(7);
    let seen = now - TimeDelta::minutes(1);
    observe_account(
        &f.pool,
        f.owner,
        f.machine,
        "codex",
        "work",
        Window::Weekly,
        700,
        reset,
        seen,
    )
    .await;
    observe_account(
        &f.pool,
        f.owner,
        other,
        "codex",
        "owner",
        Window::Weekly,
        100,
        reset,
        seen,
    )
    .await;
    set_routing(
        &f.pool,
        f.owner,
        json!({
            "task_types": {"cross": {"title": "Cross", "candidates": [
                {"harness": "pi", "model": "openai-codex/gpt-6.1", "effort": "high"},
                {"harness": "pi", "model": "openai/gpt-6.1", "effort": "high"}
            ]}},
            "providers": {"codex": {"max_weekly_percent": 70}},
            "unknown_limits": "skip"
        }),
        json!([
            {"harness": "pi", "model": "openai-codex/gpt-6.1"},
            {"harness": "pi", "model": "openai/gpt-6.1"}
        ]),
    )
    .await;
    // Ровно 70% ещё проходит: порог строгий.
    let preview = f
        .call("routing.preview", json!({"task_type": "cross"}))
        .await
        .unwrap();
    assert_eq!(preview["decision"]["harness"], "pi", "{preview}");
    assert_eq!(
        preview["decision"]["model"], "openai-codex/gpt-6.1",
        "{preview}"
    );
    // 70.1% блокирует Pi openai-codex и называет учётную запись общей подписки.
    observe_account(
        &f.pool,
        f.owner,
        f.machine,
        "codex",
        "work",
        Window::Weekly,
        701,
        reset,
        seen + TimeDelta::seconds(1),
    )
    .await;
    let preview = f
        .call("routing.preview", json!({"task_type": "cross"}))
        .await
        .unwrap();
    assert_eq!(preview["decision"]["model"], "openai/gpt-6.1", "{preview}");
    let skipped = &preview["decision"]["considered"][0];
    assert_eq!(skipped["verdict"], "limits_over", "{skipped}");
    assert!(
        skipped["reason"].as_str().unwrap().contains("codex@work"),
        "{skipped}"
    );
    // Явная привязка Pi openai-codex к low-аккаунту codex@owner разрешает запуск.
    let key = BindingKey::new(
        f.machine,
        "pi",
        ProviderGroup::Prefix("openai-codex".into()),
    )
    .unwrap();
    let target = BindingTarget::Pair(QuotaPair::new("codex", "owner").unwrap());
    let mut tx = f.pool.begin().await.unwrap();
    set_override_in_tx(&mut tx, f.owner, &key, &target, 0)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    let preview = f
        .call("routing.preview", json!({"task_type": "cross"}))
        .await
        .unwrap();
    assert_eq!(
        preview["decision"]["model"], "openai-codex/gpt-6.1",
        "{preview}"
    );
    let answer = f
        .call(
            "sessions.spawn",
            json!({"route": {"task_type": "cross"}, "brief": "b"}),
        )
        .await
        .unwrap();
    assert_eq!(answer["status"], "started", "{answer}");
    assert_eq!(
        answer["routing"]["model"], "openai-codex/gpt-6.1",
        "{answer}"
    );
}

#[tokio::test]
async fn pi_opencode_go_and_api_openai_do_not_cross_quotas_and_kimi_stays_native() {
    let pool = canterlot_hub::testkit::db().await;
    let f = Fx::new(pool).await;
    catalog_account(
        &f.pool,
        f.machine,
        "pi",
        "pi",
        "owner",
        json!([
            model("opencode-go/deepseek-v4.1-flash", &["high"]),
            model("openai/gpt-6.1", &["high"]),
            model("kimi-coding/k3", &["high"]),
        ]),
    )
    .await;
    let now = Utc::now();
    let reset = now + TimeDelta::days(7);
    let seen = now - TimeDelta::minutes(1);
    observe_account(
        &f.pool,
        f.owner,
        f.machine,
        "opencode",
        "owner",
        Window::Weekly,
        920,
        reset,
        seen,
    )
    .await;
    observe_account(
        &f.pool,
        f.owner,
        f.machine,
        "kimi",
        "owner",
        Window::Monthly,
        500,
        now + TimeDelta::days(30),
        seen,
    )
    .await;
    set_routing(
        &f.pool,
        f.owner,
        json!({
            "task_types": {
                "go": {"title": "Go", "candidates": [
                    {"harness": "pi", "model": "opencode-go/deepseek-v4.1-flash", "effort": "high"}
                ]},
                "api": {"title": "API", "candidates": [
                    {"harness": "pi", "model": "openai/gpt-6.1", "effort": "high"}
                ]},
                "kimi": {"title": "Kimi", "candidates": [
                    {"harness": "pi", "model": "kimi-coding/k3", "effort": "high"}
                ]}
            },
            "providers": {"opencode": {"max_weekly_percent": 90}, "kimi": {"max_monthly_percent": 95}},
            "unknown_limits": "skip"
        }),
        json!([
            {"harness": "pi", "model": "opencode-go/deepseek-v4.1-flash"},
            {"harness": "pi", "model": "openai/gpt-6.1"},
            {"harness": "pi", "model": "kimi-coding/k3"}
        ]),
    )
    .await;
    // Pi opencode-go тратит ту же подписку Go, что и OpenCode.
    let error = f
        .call("routing.preview", json!({"task_type": "go"}))
        .await
        .unwrap_err();
    assert_eq!(error.code, Code::NoExecutorAvailable, "{}", error.message);
    assert!(error.message.contains("opencode"), "{}", error.message);
    // API-ключ openai/* не тратит ChatGPT/OpenCode и проходит при красной неделе Go.
    let api = f
        .call("routing.preview", json!({"task_type": "api"}))
        .await
        .unwrap();
    assert_eq!(api["decision"]["model"], "openai/gpt-6.1", "{api}");
    // Kimi в Pi читает месячное окно Kimi, без выдуманной недели.
    let kimi = f
        .call("routing.preview", json!({"task_type": "kimi"}))
        .await
        .unwrap();
    assert_eq!(kimi["decision"]["model"], "kimi-coding/k3", "{kimi}");
    observe_account(
        &f.pool,
        f.owner,
        f.machine,
        "kimi",
        "owner",
        Window::Monthly,
        960,
        now + TimeDelta::days(30),
        seen + TimeDelta::seconds(1),
    )
    .await;
    let error = f
        .call("routing.preview", json!({"task_type": "kimi"}))
        .await
        .unwrap_err();
    assert_eq!(error.code, Code::NoExecutorAvailable, "{}", error.message);
    assert!(error.message.contains("monthly"), "{}", error.message);
}

#[tokio::test]
async fn remote_pi_only_uses_exact_remote_account_and_conflict_is_not_retried_as_outside() {
    let pool = canterlot_hub::testkit::db().await;
    let f = Fx::new(pool).await;
    sqlx::query(
        "update machine_harnesses set account='work' where machine_id=$1 and harness='codex'",
    )
    .bind(f.machine)
    .execute(&f.pool)
    .await
    .unwrap();
    let remote = second_machine(&f.pool, f.owner, "pi-only").await;
    sqlx::query("update machines set allowed_roots='[\"/tmp\"]' where id=$1")
        .bind(remote)
        .execute(&f.pool)
        .await
        .unwrap();
    catalog_account(
        &f.pool,
        remote,
        "pi",
        "pi",
        "work",
        json!([model("openai-codex/gpt-6.1", &["high"])]),
    )
    .await;
    let now = Utc::now();
    let reset = now + TimeDelta::days(7);
    let seen = now - TimeDelta::minutes(1);
    observe_account(
        &f.pool,
        f.owner,
        f.machine,
        "codex",
        "work",
        Window::Weekly,
        701,
        reset,
        seen,
    )
    .await;
    set_routing(
        &f.pool,
        f.owner,
        json!({
            "task_types": {"remote": {"title": "Remote", "candidates": [
                {"harness": "pi", "model": "openai-codex/gpt-6.1", "effort": "high"}
            ]}},
            "providers": {"codex": {"max_weekly_percent": 70}},
            "unknown_limits": "skip"
        }),
        json!([{"harness": "pi", "model": "openai-codex/gpt-6.1"}]),
    )
    .await;
    let error = f
        .call(
            "routing.preview",
            json!({"task_type": "remote", "machine": "pi-only", "workdir": "/tmp/remote"}),
        )
        .await
        .unwrap_err();
    assert_eq!(error.code, Code::NoExecutorAvailable, "{}", error.message);
    assert!(error.message.contains("codex@work"), "{}", error.message);

    // Две метки на одной целевой машине: без выбора привязка не угадывается.
    catalog_account(
        &f.pool,
        f.machine,
        "pi",
        "pi",
        "owner",
        json!([model("openai-codex/gpt-6.1", &["high"])]),
    )
    .await;
    let error = f
        .call("routing.preview", json!({"task_type": "remote"}))
        .await
        .unwrap_err();
    assert_eq!(error.code, Code::NoExecutorAvailable, "{}", error.message);
    assert!(
        error.message.contains("quota binding conflict"),
        "{}",
        error.message
    );
}

#[tokio::test]
async fn missing_stale_and_projected_windows_keep_their_separate_policies() {
    let pool = canterlot_hub::testkit::db().await;
    let f = Fx::new(pool).await;
    set_routing(
        &f.pool,
        f.owner,
        json!({
            "task_types": {"probe": {"title": "Probe", "candidates": [
                {"harness": "codex", "model": "gpt-6.1-sol", "effort": "high"}
            ]}},
            "providers": {"codex": {"max_weekly_percent": 80}},
            "unknown_limits": "skip"
        }),
        json!([{"harness": "codex", "model": "gpt-6.1-sol"}]),
    )
    .await;
    // Отсутствующее показание при skip — неизвестность, а не освобождение.
    let error = f
        .call("routing.preview", json!({"task_type": "probe"}))
        .await
        .unwrap_err();
    assert_eq!(error.code, Code::NoExecutorAvailable, "{}", error.message);
    assert!(
        error.message.contains("limits unknown"),
        "{}",
        error.message
    );
    let now = Utc::now();
    let reset = now + TimeDelta::days(7);
    let stale_seen = now - TimeDelta::minutes(120);
    observe_account(
        &f.pool,
        f.owner,
        f.machine,
        "codex",
        "owner",
        Window::Weekly,
        900,
        reset,
        stale_seen,
    )
    .await;
    // Давнее высокое показание с будущим сбросом всё ещё блокирует порог.
    let error = f
        .call("routing.preview", json!({"task_type": "probe"}))
        .await
        .unwrap_err();
    assert_eq!(error.code, Code::NoExecutorAvailable, "{}", error.message);
    assert!(
        error.message.contains("weekly 90% > 80%"),
        "{}",
        error.message
    );

    // Независимый прогноз блокирует ровно 50% при пороге 50%.
    set_routing(
        &f.pool,
        f.owner,
        json!({
            "task_types": {"probe": {"title": "Probe", "candidates": [
                {"harness": "codex", "model": "gpt-6.1-sol", "effort": "high"}
            ]}},
            "providers": {"codex": {"max_weekly_percent": 50}},
            "unknown_limits": "skip"
        }),
        json!([{"harness": "codex", "model": "gpt-6.1-sol"}]),
    )
    .await;
    let reset = now + TimeDelta::days(4);
    let seen = now - TimeDelta::minutes(1);
    sqlx::query(
        "insert into limit_snapshots(provider,window_kind,used_permille,resets_at,observed_at,
                source,machine_id,account)
         values('codex','weekly',400,$1,$2,'session',$3,'owner')",
    )
    .bind(reset)
    .bind(now - TimeDelta::minutes(120))
    .bind(f.machine)
    .execute(&f.pool)
    .await
    .unwrap();
    observe_account(
        &f.pool,
        f.owner,
        f.machine,
        "codex",
        "owner",
        Window::Weekly,
        500,
        reset,
        seen,
    )
    .await;
    let error = f
        .call("routing.preview", json!({"task_type": "probe"}))
        .await
        .unwrap_err();
    assert_eq!(error.code, Code::NoExecutorAvailable, "{}", error.message);
    assert!(error.message.contains("projected"), "{}", error.message);
}

#[tokio::test]
async fn routing_policy_roundtrips_candidate_go_intent() {
    let pool = canterlot_hub::testkit::db().await;
    let (deps, _dir) =
        testkit::test_app_deps(pool.clone(), testkit::test_http_config(), None).await;
    let client = TestClient::in_process(http::router(http::AppState::new(deps))).as_owner();
    let policy = json!({
        "task_types": {
            "go": {"title": "Go", "candidates": [
                {"harness": "opencode", "model": "opencode-go/deepseek-v4.1-flash",
                 "go_intent": {"kind": "explicit", "account": "go-primary"}},
                {"harness": "pi", "model": "opencode-go/deepseek-v4.1-flash",
                 "go_intent": {"kind": "auto"}}
            ]}
        }
    });
    let saved = client
        .send(
            Method::PUT,
            "/api/v1/routing-policy",
            Some("go-intent-policy"),
            Some(json!({"policy": policy, "revision": 0})),
        )
        .await;
    assert_eq!(saved.status, 200, "{:?}", saved.body);
    let read = client
        .send(Method::GET, "/api/v1/routing-policy", None, None)
        .await;
    assert_eq!(read.status, 200);
    let body = read.json::<Value>();
    assert_eq!(
        body["policy"]["task_types"]["go"]["candidates"][0]["go_intent"],
        json!({"kind": "explicit", "account": "go-primary"})
    );
    assert_eq!(
        body["policy"]["task_types"]["go"]["candidates"][1]["go_intent"],
        json!({"kind": "auto"})
    );

    for bad in [
        json!({"harness": "opencode", "model": "opencode-go/deepseek-v4.1-flash",
               "go_intent": {"kind": "auto", "account": "go-primary"}}),
        json!({"harness": "opencode", "model": "opencode-go/deepseek-v4.1-flash",
               "go_intent": {"kind": "explicit"}}),
        json!({"harness": "opencode", "model": "opencode-go/deepseek-v4.1-flash",
               "go_intent": {"kind": "explicit", "account": "Bad Name"}}),
        json!({"harness": "claude_code", "model": "opus[1m]",
               "go_intent": {"kind": "auto"}}),
        json!({"harness": "opencode", "model": "opencode-go/deepseek-v4.1-flash",
               "go_intent": {"kind": "auto", "extra": true}}),
    ] {
        let refused = client
            .send(
                Method::PUT,
                "/api/v1/routing-policy",
                Some("go-intent-bad"),
                Some(json!({
                    "policy": {"task_types": {"go": {"title": "Go", "candidates": [bad]}}},
                    "revision": 1
                })),
            )
            .await;
        assert!(
            refused.status == 422 || refused.status == 400,
            "bad candidate {bad}: {:?}",
            refused.body
        );
    }
}

#[tokio::test]
async fn route_preview_accepts_go_intent_and_reports_go_trace() {
    let pool = canterlot_hub::testkit::db().await;
    let f = Fx::new(pool).await;
    let answer = f
        .call(
            "routing.preview",
            json!({"task_type": "bugfix", "go_intent": {"kind": "explicit", "account": "go-primary"}}),
        )
        .await;
    let error = answer.expect_err("no named profile on this machine yet");
    assert_ne!(error.code, Code::InvalidArguments, "{error:?}");
}
