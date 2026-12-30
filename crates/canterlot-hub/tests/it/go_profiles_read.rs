//! Чтение `go_profiles` через `settings.read`: только безопасная проекция,
//! ограниченные страницы и никаких изменений. Данные синтетические.

use std::time::Duration;

use canterlot_hub::{
    config::{LimitsConfig, SessionToolsConfig},
    session_tools::{self, Caller, ToolContext, ToolErrorCode},
    testkit,
};
use serde_json::{Value, json};
use sqlx::PgPool;
use uuid::Uuid;

const MARKER: &str = "sk-abcdefghijklmnop1234";
const MARKER_2: &str = "sk-zyxwvutsrqponmlk9876";
const PAGE_BYTES: usize = 32 * 1024;

struct Fixture {
    pool: PgPool,
    owner: Uuid,
    machine: Uuid,
    root: Caller,
    delegate: Caller,
    read_only: Caller,
    bypass: Caller,
    other_root: Caller,
    context: ToolContext,
    _dir: tempfile::TempDir,
}

async fn reader(
    pool: &PgPool,
    owner_id: Uuid,
    machine_id: Uuid,
    mode: &str,
    parent: Option<Uuid>,
    workdir: &str,
) -> Caller {
    let conversation_id = testkit::seed_conversation(pool, owner_id, machine_id).await;
    sqlx::query(
        "update conversations set permission_mode=$2, parent_conversation_id=$3,
            spawn_depth=case when $3::uuid is null then 0 else 1 end,
            harness='claude_code', workdir=$4 where id=$1",
    )
    .bind(conversation_id)
    .bind(mode)
    .bind(parent)
    .bind(workdir)
    .execute(pool)
    .await
    .unwrap();
    let execution_id = Uuid::now_v7();
    sqlx::query(
        "insert into executions(id,conversation_id,generation,state) values($1,$2,1,'running')",
    )
    .bind(execution_id)
    .bind(conversation_id)
    .execute(pool)
    .await
    .unwrap();
    Caller {
        owner_id,
        machine_id,
        conversation_id,
        execution_id,
        call_id: Uuid::now_v7(),
    }
}

impl Fixture {
    async fn new(pool: PgPool) -> Self {
        let (deps, dir) =
            testkit::test_app_deps(pool.clone(), testkit::test_http_config(), None).await;
        let owner = deps.installation.owner_id;
        let machine = Uuid::now_v7();
        sqlx::query(
            "insert into machines(id,owner_id,name,allowed_roots,memory_work_roots,capabilities)
             values($1,$2,'paper-mill','[\"/tmp\"]','[\"/tmp\"]','{memory_scope_v1}')",
        )
        .bind(machine)
        .bind(owner)
        .execute(&pool)
        .await
        .unwrap();
        let root = reader(&pool, owner, machine, "ask", None, "/tmp/project").await;

        let other_owner = Uuid::now_v7();
        sqlx::query("insert into owners(id) values($1)")
            .bind(other_owner)
            .execute(&pool)
            .await
            .unwrap();
        let other_machine = Uuid::now_v7();
        sqlx::query(
            "insert into machines(id,owner_id,name,allowed_roots,memory_work_roots,capabilities)
             values($1,$2,'other-mill','[\"/tmp\"]','[\"/tmp\"]','{memory_scope_v1}')",
        )
        .bind(other_machine)
        .bind(other_owner)
        .execute(&pool)
        .await
        .unwrap();
        let other_root = reader(
            &pool,
            other_owner,
            other_machine,
            "ask",
            None,
            "/tmp/project",
        )
        .await;

        let context = ToolContext {
            memory: Default::default(),
            pool: pool.clone(),
            config: std::sync::Arc::new(SessionToolsConfig::default()),
            limits: std::sync::Arc::new(LimitsConfig::default()),
            settle: session_tools::settle::SettleConfig {
                idle_quiet: Duration::from_secs(5),
                idle_background_max: Duration::from_secs(900),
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
            registry: deps.registry.clone(),
            shutdown: tokio_util::sync::CancellationToken::new(),
        };
        Self {
            root,
            delegate: reader(
                &pool,
                owner,
                machine,
                "ask",
                Some(root.conversation_id),
                "/tmp/project",
            )
            .await,
            read_only: reader(&pool, owner, machine, "read_only", None, "/tmp/project").await,
            bypass: reader(&pool, owner, machine, "bypass", None, "/tmp/project").await,
            other_root,
            pool,
            owner,
            machine,
            context,
            _dir: dir,
        }
    }

    async fn call_as(
        &self,
        mut caller: Caller,
        tool: &str,
        args: Value,
    ) -> Result<Value, session_tools::ToolError> {
        caller.call_id = Uuid::now_v7();
        session_tools::call(&self.context, &caller, tool, args).await
    }

    async fn read(&self, caller: Caller, args: Value) -> Value {
        self.call_as(caller, "settings.read", args)
            .await
            .unwrap_or_else(|error| {
                panic!("settings.read: {} / {}", error.code.as_str(), error.message)
            })
    }

    async fn add_machine(&self, owner: Uuid, name: &str) -> Uuid {
        let id = Uuid::now_v7();
        sqlx::query(
            "insert into machines(id,owner_id,name,allowed_roots,memory_work_roots,capabilities)
             values($1,$2,$3,'[\"/tmp\"]','[\"/tmp\"]','{memory_scope_v1}')",
        )
        .bind(id)
        .bind(owner)
        .bind(name)
        .execute(&self.pool)
        .await
        .unwrap();
        id
    }
}

async fn restore_generation(pool: &PgPool) -> Uuid {
    sqlx::query_scalar("select restore_generation from installation")
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn add_source(pool: &PgPool, machine: Uuid, account: &str, state: &str) -> (Uuid, Uuid) {
    let profile_id = Uuid::now_v7();
    let binding_revision = Uuid::now_v7();
    let connection_id = Uuid::now_v7();
    let restore = restore_generation(pool).await;
    sqlx::query(
        "insert into go_account_revisions(machine_id,account,revision) values($1,$2,1)
         on conflict (machine_id,account) do update set revision=1",
    )
    .bind(machine)
    .bind(account)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        "insert into go_profile_sources
           (machine_id,account,profile_id,binding_revision,source_state,account_revision,
            connection_id,restore_generation)
         values($1,$2,$3,$4,$5,1,$6,$7)",
    )
    .bind(machine)
    .bind(account)
    .bind(profile_id)
    .bind(binding_revision)
    .bind(state)
    .bind(connection_id)
    .bind(restore)
    .execute(pool)
    .await
    .unwrap();
    (profile_id, binding_revision)
}

async fn add_lifecycle(
    pool: &PgPool,
    owner: Uuid,
    machine: Option<Uuid>,
    account: &str,
    mode: &str,
) {
    if mode == "named" {
        sqlx::query(
            "insert into quota_pair_lifecycle
               (owner_id,provider,account,mode,origin,converted_at,confirmation_id,
                polling_machine_id,updated_at)
             values($1,'opencode',$2,'named','fresh',now(),gen_random_uuid(),$3,now())",
        )
        .bind(owner)
        .bind(account)
        .bind(machine)
        .execute(pool)
        .await
        .unwrap();
        sqlx::query(
            "update quota_pair_lifecycle set activation_established_at=now()-interval '1 day'
             where owner_id=$1 and provider='opencode' and account=$2",
        )
        .bind(owner)
        .bind(account)
        .execute(pool)
        .await
        .unwrap();
    } else {
        sqlx::query(
            "insert into quota_pair_lifecycle
               (owner_id,provider,account,mode,origin,converted_at,confirmation_id,
                polling_machine_id,updated_at)
             values($1,'opencode',$2,'legacy','converted',null,null,null,now())",
        )
        .bind(owner)
        .bind(account)
        .execute(pool)
        .await
        .unwrap();
    }
}

async fn add_consumer(
    pool: &PgPool,
    machine: Uuid,
    account: &str,
    source: (Uuid, Uuid),
    harness: &str,
    catalog_state: &str,
    models: &[(&str, &[&str], &str)],
) {
    let (profile_id, binding_revision) = source;
    let connection_id = Uuid::now_v7();
    let restore = restore_generation(pool).await;
    sqlx::query(
        "insert into go_launch_declarations
           (machine_id,harness,account,profile_id,binding_revision,catalog_state,
            catalog_generation,connection_id,restore_generation)
         values($1,$2,$3,$4,$5,$6,3,$7,$8)",
    )
    .bind(machine)
    .bind(harness)
    .bind(account)
    .bind(profile_id)
    .bind(binding_revision)
    .bind(catalog_state)
    .bind(connection_id)
    .bind(restore)
    .execute(pool)
    .await
    .unwrap();
    for &(model, efforts, default_effort) in models {
        sqlx::query(
            "insert into go_launch_models(machine_id,harness,account,model,efforts,default_effort)
             values($1,$2,$3,$4,$5,$6)",
        )
        .bind(machine)
        .bind(harness)
        .bind(account)
        .bind(model)
        .bind(efforts.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>())
        .bind(default_effort)
        .execute(pool)
        .await
        .unwrap();
    }
}

async fn set_permissions(
    pool: &PgPool,
    owner: Uuid,
    account: &str,
    auto: bool,
    delegates: bool,
    revision: i64,
) {
    sqlx::query(
        "insert into go_account_permissions
           (owner_id,provider,account,auto_enabled,delegates_allowed,revision)
         values($1,'opencode',$2,$3,$4,$5)
         on conflict (owner_id,provider,account) do update
           set auto_enabled=excluded.auto_enabled,
               delegates_allowed=excluded.delegates_allowed,
               revision=excluded.revision",
    )
    .bind(owner)
    .bind(account)
    .bind(auto)
    .bind(delegates)
    .bind(revision)
    .execute(pool)
    .await
    .unwrap();
}

async fn add_snapshot(
    pool: &PgPool,
    owner: Uuid,
    machine: Uuid,
    account: &str,
    age_minutes: i64,
    failure: Option<(i64, &str, Option<i32>)>,
) {
    let (profile_id, binding_revision, activation_epoch, confirmation_id, mode): (
        Uuid,
        Uuid,
        Option<Uuid>,
        Option<Uuid>,
        String,
    ) = sqlx::query_as(
        "select s.profile_id,s.binding_revision,l.activation_epoch,l.confirmation_id,l.mode
           from go_profile_sources s
           join quota_pair_lifecycle l
             on l.owner_id=$1 and l.account=s.account
          where s.machine_id=$2 and s.account=$3",
    )
    .bind(owner)
    .bind(machine)
    .bind(account)
    .fetch_one(pool)
    .await
    .unwrap();
    let poll_kind = if mode == "named" { "named" } else { "trial" };
    let restore = restore_generation(pool).await;
    let connection = Uuid::now_v7();
    sqlx::query(
        "insert into go_usage_snapshots
           (id,owner_id,provider,account,source_machine_id,connection_id,restore_generation,
            profile_id,binding_revision,attempt,hub_started_at,worker_fetched_at,hub_received_at,
            completion_boundary,rolling_status,rolling_percent,rolling_resets_at,weekly_status,
            weekly_percent,weekly_resets_at,monthly_status,monthly_percent,monthly_resets_at,
            poll_kind,activation_epoch,confirmation_id,source_revision)
         values(gen_random_uuid(),$1,'opencode',$2,$3,$4,$5,$6,$7,1,
            now() - ($8::bigint * interval '1 minute'),
            now() - ($8::bigint * interval '1 minute') + interval '20 seconds',
            now() - ($8::bigint * interval '1 minute') + interval '40 seconds',
            0,'ok',20,now()+interval '2 hours','ok',40,now()+interval '5 days',
            'ok',30,now()+interval '20 days',$9,$10,$11,1)",
    )
    .bind(owner)
    .bind(account)
    .bind(machine)
    .bind(connection)
    .bind(restore)
    .bind(profile_id)
    .bind(binding_revision)
    .bind(age_minutes)
    .bind(poll_kind)
    .bind(activation_epoch)
    .bind(confirmation_id)
    .execute(pool)
    .await
    .unwrap();
    let latest: i64 = if failure.is_some() { 2 } else { 1 };
    let failure_at = failure.as_ref().map(|(minutes, _, _)| *minutes);
    let failure_code = failure.as_ref().map(|(_, code, _)| *code);
    let retry = failure.as_ref().and_then(|(_, _, retry)| *retry);
    sqlx::query(
        "insert into go_usage_poll_state
           (owner_id,provider,account,source_machine_id,source_profile_id,
            source_binding_revision,latest_attempt,last_success_attempt,
            last_success_fetched_at,last_success_received_at,
            last_failure_at,last_failure_attempt,last_failure_code,
            last_failure_retry_after_seconds,attempt_provenance_attempt,attempt_poll_kind,
            attempt_activation_epoch,attempt_confirmation_id,attempt_source_revision,updated_at)
         select $1,'opencode',$2,$3,$4,$5,$6,1,s.worker_fetched_at,s.hub_received_at,
                case when $7::bigint is null then null else now() - ($7::bigint * interval '1 minute') end,
                case when $7::bigint is null then null else $6 end,
                $8,$9,$6,$10,$11,$12,1,now()
           from go_usage_snapshots s
          where s.owner_id=$1 and s.account=$2 and s.attempt=1",
    )
    .bind(owner)
    .bind(account)
    .bind(machine)
    .bind(profile_id)
    .bind(binding_revision)
    .bind(latest)
    .bind(failure_at)
    .bind(failure_code)
    .bind(retry)
    .bind(poll_kind)
    .bind(activation_epoch)
    .bind(confirmation_id)
    .execute(pool)
    .await
    .unwrap();
}

fn page_is_bounded(answer: &Value) {
    let bytes = serde_json::to_vec(answer).expect("json").len();
    assert!(bytes <= PAGE_BYTES, "response is {bytes} bytes");
}

fn assert_no_secret_marker(value: &Value, marker: &str) {
    assert!(
        !value.to_string().contains(marker),
        "response leaks marker {marker}: {value}"
    );
}

fn assert_no_forbidden_keys(value: &Value) {
    match value {
        Value::Object(map) => {
            for (key, item) in map {
                let forbidden = matches!(
                    key.as_str(),
                    "profile_id"
                        | "binding_revision"
                        | "native_profile_id"
                        | "native_revision"
                        | "source_profile_id"
                        | "source_binding_revision"
                        | "request_id"
                        | "control_id"
                        | "control_incarnation"
                        | "live_revision"
                        | "attempt_floor"
                        | "activation_epoch"
                        | "confirmation_id"
                        | "message"
                );
                assert!(!forbidden, "response has forbidden key {key}: {value}");
                assert_no_forbidden_keys(item);
            }
        }
        Value::Array(items) => {
            for item in items {
                assert_no_forbidden_keys(item);
            }
        }
        _ => {}
    }
}

fn detail<'a>(answer: &'a Value, account: &str) -> &'a Value {
    let value = &answer["value"];
    if let Some(row) = value.get("account") {
        assert_eq!(row["account"], account);
        return row;
    }
    panic!("missing detail account for {account}: {answer}");
}

async fn read_account_detail(f: &Fixture, account: &str) -> Value {
    let answer = f
        .read(
            f.root,
            json!({"setting": "go_profiles", "go_account": account}),
        )
        .await;
    detail(&answer, account).clone()
}

async fn seed_mixed_accounts(f: &Fixture) -> (Uuid, Uuid) {
    let second_machine = f.add_machine(f.owner, "second-mill").await;

    // go-primary: именованная свежая опубликованная пара с независимыми управляемыми правами.
    let (primary_profile, primary_binding) =
        add_source(&f.pool, f.machine, "go-primary", "ready").await;
    add_lifecycle(&f.pool, f.owner, Some(f.machine), "go-primary", "named").await;
    add_consumer(
        &f.pool,
        f.machine,
        "go-primary",
        (primary_profile, primary_binding),
        "opencode",
        "ready",
        &[(
            "opencode-go/deepseek-v4.1-flash",
            &["low", "high"] as &[&str],
            "high",
        )],
    )
    .await;
    add_consumer(
        &f.pool,
        f.machine,
        "go-primary",
        (primary_profile, primary_binding),
        "pi",
        "ready",
        &[(
            "opencode-go/deepseek-v4.1-flash",
            &["high"] as &[&str],
            "high",
        )],
    )
    .await;
    set_permissions(&f.pool, f.owner, "go-primary", true, false, 3).await;
    add_snapshot(&f.pool, f.owner, f.machine, "go-primary", 1, None).await;

    // go-trial: пробное чтение прежнего входа со свежим снимком всё равно не выглядит готовым.
    let (trial_profile, trial_binding) = add_source(&f.pool, f.machine, "go-trial", "ready").await;
    add_lifecycle(&f.pool, f.owner, None, "go-trial", "legacy").await;
    add_consumer(
        &f.pool,
        f.machine,
        "go-trial",
        (trial_profile, trial_binding),
        "pi",
        "ready",
        &[(
            "opencode-go/deepseek-v4.1-flash",
            &["high"] as &[&str],
            "high",
        )],
    )
    .await;
    add_snapshot(&f.pool, f.owner, f.machine, "go-trial", 1, None).await;

    // go-stale: опубликованное свидетельство со старыми сохранёнными окнами и последующим сбоем.
    let (stale_profile, stale_binding) = add_source(&f.pool, f.machine, "go-stale", "ready").await;
    add_lifecycle(&f.pool, f.owner, Some(f.machine), "go-stale", "named").await;
    add_consumer(
        &f.pool,
        f.machine,
        "go-stale",
        (stale_profile, stale_binding),
        "pi",
        "stale",
        &[],
    )
    .await;
    set_permissions(&f.pool, f.owner, "go-stale", false, true, 4).await;
    add_snapshot(
        &f.pool,
        f.owner,
        f.machine,
        "go-stale",
        2880,
        Some((10, "wire_unauthorized", None)),
    )
    .await;

    // go-conflict: один аккаунт объявлен на двух машинах.
    let (conflict_profile, conflict_binding) =
        add_source(&f.pool, f.machine, "go-conflict", "ready").await;
    add_source(&f.pool, second_machine, "go-conflict", "ready").await;
    add_lifecycle(&f.pool, f.owner, Some(f.machine), "go-conflict", "named").await;
    add_consumer(
        &f.pool,
        f.machine,
        "go-conflict",
        (conflict_profile, conflict_binding),
        "opencode",
        "ready",
        &[(
            "opencode-go/deepseek-v4.1-flash",
            &["low"] as &[&str],
            "low",
        )],
    )
    .await;

    // go-missing: именованный жизненный цикл без объявления источника и каталога.
    add_lifecycle(&f.pool, f.owner, Some(f.machine), "go-missing", "named").await;

    // go-redact: похожий на секрет маркер в имени машины и коде сбоя.
    let redacted_machine = f.add_machine(f.owner, MARKER).await;
    let (redacted_profile, redacted_binding) =
        add_source(&f.pool, redacted_machine, "go-redact", "ready").await;
    add_lifecycle(
        &f.pool,
        f.owner,
        Some(redacted_machine),
        "go-redact",
        "named",
    )
    .await;
    add_consumer(
        &f.pool,
        redacted_machine,
        "go-redact",
        (redacted_profile, redacted_binding),
        "opencode",
        "ready",
        &[(
            "opencode-go/deepseek-v4.1-flash",
            &["high"] as &[&str],
            "high",
        )],
    )
    .await;
    add_snapshot(
        &f.pool,
        f.owner,
        redacted_machine,
        "go-redact",
        2,
        Some((1, MARKER_2, None)),
    )
    .await;

    (second_machine, redacted_machine)
}

#[tokio::test]
async fn go_profiles_catalog_is_read_only_and_access_is_role_and_owner_scoped() {
    let pool = testkit::db().await;
    let f = Fixture::new(pool).await;
    seed_mixed_accounts(&f).await;

    let root_catalog = f.read(f.root, json!({})).await;
    assert!(serde_json::to_vec(&root_catalog).unwrap().len() <= 8 * 1024);
    let exclusions = root_catalog["exclusions"].as_array().expect("exclusions");
    assert!(
        exclusions.iter().all(|item| item["id"] != "go_profiles"),
        "obsolete go_profiles exclusion remains: {exclusions:?}"
    );
    assert!(exclusions.len() >= 5);
    let references = root_catalog["references"].as_array().expect("references");
    let go_profile = references
        .iter()
        .find(|item| item["id"] == "go_profiles")
        .expect("go_profiles reference in catalog");
    assert_eq!(go_profile["title"], "Профили и выбор Go");
    assert_eq!(go_profile["read_tool"], "canterlot_settings");
    assert_eq!(go_profile["read_rpc"], "settings.read");
    assert_eq!(go_profile["actions"], json!(["read"]));
    assert!(go_profile.get("propose_rpc").is_none());
    assert!(go_profile.get("propose_tool").is_none());
    let hibernate_ref = references
        .iter()
        .find(|item| item["id"] == "routing_policy")
        .expect("routing_policy reference");
    assert_eq!(hibernate_ref["actions"], json!(["read", "propose"]));
    assert!(hibernate_ref.get("propose_rpc").is_some());

    let bypass_catalog = f.read(f.bypass, json!({})).await;
    assert!(
        bypass_catalog["references"]
            .as_array()
            .unwrap()
            .iter()
            .any(|item| item["id"] == "go_profiles" && item["actions"] == json!(["read"]))
    );

    for (label, caller, code) in [
        ("delegate", f.delegate, ToolErrorCode::ReadOnlySession),
        ("read_only", f.read_only, ToolErrorCode::ReadOnlySession),
    ] {
        let catalog = f.read(caller, json!({})).await;
        assert!(
            catalog["references"]
                .as_array()
                .unwrap()
                .iter()
                .all(|item| item["id"] != "go_profiles"),
            "{label} catalog advertises go_profiles"
        );
        let error = f
            .call_as(caller, "settings.read", json!({"setting": "go_profiles"}))
            .await
            .unwrap_err();
        assert_eq!(error.code, code, "{label}");
        assert!(
            !error.message.contains("go-primary"),
            "{label}: {}",
            error.message
        );
        let error = f
            .call_as(
                caller,
                "settings.read",
                json!({"setting": "go_profiles", "go_account": "go-primary"}),
            )
            .await
            .unwrap_err();
        assert_eq!(error.code, code, "{label} with account");
        assert!(
            !error.message.contains("go-primary"),
            "{label}: {}",
            error.message
        );
    }

    // Потеря права предлагать убирает и ссылку в каталоге, и чтение.
    sqlx::query("update conversations set permission_mode='read_only' where id=$1")
        .bind(f.root.conversation_id)
        .execute(&f.pool)
        .await
        .unwrap();
    let narrowed = f.read(f.root, json!({})).await;
    assert!(
        narrowed["references"]
            .as_array()
            .unwrap()
            .iter()
            .all(|item| item["id"] != "go_profiles")
    );
    let error = f
        .call_as(f.root, "settings.read", json!({"setting": "go_profiles"}))
        .await
        .unwrap_err();
    assert_eq!(error.code, ToolErrorCode::ReadOnlySession);
    sqlx::query("update conversations set permission_mode='ask' where id=$1")
        .bind(f.root.conversation_id)
        .execute(&f.pool)
        .await
        .unwrap();

    // Другой владелец видит только свою пустую проекцию и не получает оракула существования.
    let other = f
        .read(f.other_root, json!({"setting": "go_profiles"}))
        .await;
    assert_eq!(other["value"]["accounts"], json!([]));
    assert_eq!(
        other["value"]["native_live"],
        json!({"known": false, "reason": "release_gate_unavailable"})
    );
    assert_no_secret_marker(&other, "go-primary");
    let unknown_other = f
        .call_as(
            f.other_root,
            "settings.read",
            json!({"setting": "go_profiles", "go_account": "go-primary"}),
        )
        .await
        .unwrap_err();
    let unknown_root = f
        .call_as(
            f.root,
            "settings.read",
            json!({"setting": "go_profiles", "go_account": "go-not-there"}),
        )
        .await
        .unwrap_err();
    assert_eq!(unknown_other.code, ToolErrorCode::InvalidArguments);
    assert_eq!(unknown_other.message, unknown_root.message);
    assert_eq!(unknown_root.message, "not_found");
    let malformed = f
        .call_as(
            f.root,
            "settings.read",
            json!({"setting": "go_profiles", "go_account": "../bad"}),
        )
        .await
        .unwrap_err();
    assert_eq!(malformed.message, unknown_root.message);

    // settings.propose не должен принимать выбор только для чтения или открывать карточку.
    let before_requests: i64 = sqlx::query_scalar("select count(*) from requests")
        .fetch_one(&f.pool)
        .await
        .unwrap();
    let before_operations: i64 =
        sqlx::query_scalar("select count(*) from settings_proposal_operations")
            .fetch_one(&f.pool)
            .await
            .unwrap();
    let error = f
        .call_as(
            f.root,
            "settings.propose",
            json!({
                "setting": "go_profiles",
                "after": {"account": "go-primary"},
                "reason": "synthetic",
                "base_revision": 0
            }),
        )
        .await
        .unwrap_err();
    assert_eq!(error.code, ToolErrorCode::InvalidArguments);
    assert!(error.message.contains("unknown setting"));
    for table in [
        "requests",
        "settings_proposal_operations",
        "settings_proposal_bases",
    ] {
        let count: i64 =
            sqlx::query_scalar(sqlx::AssertSqlSafe(format!("select count(*) from {table}")))
                .fetch_one(&f.pool)
                .await
                .unwrap();
        let expected = match table {
            "requests" => before_requests,
            "settings_proposal_operations" => before_operations,
            _ => 0,
        };
        assert_eq!(count, expected, "{table} changed by refused propose");
    }
}

#[tokio::test]
async fn go_profiles_projects_mixed_evidence_permissions_and_redacts_nested_fields() {
    let pool = testkit::db().await;
    let f = Fixture::new(pool).await;
    let (_second_machine, _redacted_machine) = seed_mixed_accounts(&f).await;

    let before = {
        let mut counts = Vec::new();
        for table in [
            "go_profile_sources",
            "go_launch_declarations",
            "go_account_permissions",
            "quota_pair_lifecycle",
            "go_usage_snapshots",
            "go_usage_poll_state",
            "go_native_pair_generations",
            "go_native_owner_approvals",
            "settings_read_states",
            "settings_read_proofs",
            "settings_proposal_operations",
            "requests",
        ] {
            let count: i64 =
                sqlx::query_scalar(sqlx::AssertSqlSafe(format!("select count(*) from {table}")))
                    .fetch_one(&f.pool)
                    .await
                    .unwrap();
            counts.push((table, count));
        }
        counts
    };

    let list = f.read(f.root, json!({"setting": "go_profiles"})).await;
    page_is_bounded(&list);
    assert_eq!(list["setting"], "go_profiles");
    assert_eq!(list["actions"], json!(["read"]));
    assert_eq!(list["read_proof"], Value::Null);
    assert_eq!(
        list["value"]["native_live"],
        json!({"known": false, "reason": "release_gate_unavailable"})
    );
    let accounts = list["value"]["accounts"].as_array().expect("accounts");
    let names: Vec<&str> = accounts
        .iter()
        .map(|row| row["account"].as_str().expect("account"))
        .collect();
    assert_eq!(
        names,
        vec![
            "go-conflict",
            "go-missing",
            "go-primary",
            "go-redact",
            "go-stale",
            "go-trial",
        ]
    );
    assert_eq!(list["page"]["total"], 6);
    assert_eq!(list["page"]["count"], 6);
    assert_eq!(list["page"]["has_more"], false);
    assert!(list["next_cursor"].is_null());
    assert_no_secret_marker(&list, MARKER);
    assert_no_secret_marker(&list, MARKER_2);
    assert_no_forbidden_keys(&list);

    let summary = |name: &str| -> &Value {
        accounts
            .iter()
            .find(|row| row["account"] == name)
            .unwrap_or_else(|| panic!("missing {name}"))
    };
    assert_eq!(summary("go-primary")["status"], "ready");
    assert_eq!(summary("go-primary")["evidence"], "published");
    assert_eq!(summary("go-primary")["measurement"]["fresh"], true);
    assert_eq!(
        summary("go-primary")["paid_readiness"],
        json!({"known": false, "reason": "release_gate_unavailable"})
    );
    assert_eq!(
        summary("go-primary")["managed_permissions"],
        json!({"auto_enabled": true, "delegates_allowed": false, "revision": 3})
    );
    assert_eq!(summary("go-trial")["evidence"], "trial");
    assert_eq!(summary("go-trial")["status"], "missing");
    assert!(
        summary("go-trial")["blocker_codes"]
            .as_array()
            .unwrap()
            .iter()
            .any(|code| code == "pair_not_named")
    );
    assert_ne!(summary("go-trial")["status"], "ready");
    assert_eq!(summary("go-stale")["status"], "stale");
    assert_eq!(summary("go-stale")["evidence"], "published");
    assert_eq!(summary("go-stale")["measurement"]["fresh"], false);
    assert_eq!(
        summary("go-stale")["managed_permissions"],
        json!({"auto_enabled": false, "delegates_allowed": true, "revision": 4})
    );
    assert_eq!(summary("go-conflict")["status"], "conflicted");
    assert!(
        summary("go-conflict")["blocker_codes"]
            .as_array()
            .unwrap()
            .iter()
            .any(|code| code == "source_conflict")
    );
    assert_eq!(summary("go-missing")["status"], "missing");
    assert_eq!(summary("go-missing")["evidence"], "none");
    assert!(
        summary("go-missing")["blocker_codes"]
            .as_array()
            .unwrap()
            .iter()
            .any(|code| code == "source_missing")
    );
    assert_eq!(summary("go-redact")["status"], "stale");

    let primary = detail(
        &f.read(
            f.root,
            json!({"setting": "go_profiles", "go_account": "go-primary"}),
        )
        .await,
        "go-primary",
    )
    .clone();
    page_is_bounded(&primary);
    assert_no_forbidden_keys(&primary);
    assert_eq!(primary["status"], "ready");
    assert_eq!(primary["evidence"], "published");
    assert_eq!(primary["measurement"]["fresh"], true);
    assert_eq!(
        primary["paid_readiness"],
        json!({"known": false, "reason": "release_gate_unavailable"})
    );
    assert_eq!(primary["lifecycle"]["mode"], "named");
    assert_eq!(primary["sources"].as_array().unwrap().len(), 1);
    assert_eq!(primary["consumers"].as_array().unwrap().len(), 2);
    assert_eq!(primary["consumers"][0]["harness"], "opencode");
    assert_eq!(primary["consumers"][0]["models_count"], 1);
    assert_eq!(primary["consumers"][1]["harness"], "pi");
    assert_eq!(primary["windows"]["five_hour"]["used_permille"], 200);
    assert_eq!(primary["windows"]["five_hour"]["historical"], false);
    assert_eq!(primary["windows"]["weekly"]["used_permille"], 400);
    assert_eq!(primary["windows"]["monthly"]["used_permille"], 300);
    assert_eq!(primary["poll"]["last_good_retained"], false);
    assert_eq!(primary["blockers"], json!([]));
    assert_eq!(primary["next_steps"], json!([]));
    assert_eq!(primary["incomplete"], json!([]));

    let trial = detail(
        &f.read(
            f.root,
            json!({"setting": "go_profiles", "go_account": "go-trial"}),
        )
        .await,
        "go-trial",
    )
    .clone();
    assert_eq!(trial["evidence"], "trial");
    assert_eq!(trial["status"], "missing");
    assert_eq!(trial["measurement"]["fresh"], true);
    assert_eq!(trial["windows"]["five_hour"]["historical"], false);
    assert!(
        trial["blockers"]
            .as_array()
            .unwrap()
            .iter()
            .all(|blocker| blocker.get("message").is_none())
    );
    assert!(
        trial["next_steps"]
            .as_array()
            .unwrap()
            .iter()
            .any(|step| step == "register_named_pair")
    );

    let stale = detail(
        &f.read(
            f.root,
            json!({"setting": "go_profiles", "go_account": "go-stale"}),
        )
        .await,
        "go-stale",
    )
    .clone();
    assert_eq!(stale["status"], "stale");
    assert_eq!(stale["evidence"], "published");
    assert_eq!(stale["measurement"]["fresh"], false);
    assert_eq!(stale["windows"]["five_hour"]["historical"], true);
    assert_eq!(stale["poll"]["last_good_retained"], true);
    assert_eq!(stale["poll"]["last_failure"], "unauthorized");
    assert!(
        stale["blockers"]
            .as_array()
            .unwrap()
            .iter()
            .any(|blocker| blocker["code"] == "snapshot_stale")
    );
    assert!(
        stale["next_steps"]
            .as_array()
            .unwrap()
            .iter()
            .any(|step| step == "wait_for_fresh_measurement")
    );

    let missing = detail(
        &f.read(
            f.root,
            json!({"setting": "go_profiles", "go_account": "go-missing"}),
        )
        .await,
        "go-missing",
    )
    .clone();
    assert_eq!(missing["evidence"], "none");
    assert!(missing["windows"].is_null());
    assert_eq!(missing["sources"], json!([]));
    assert_eq!(missing["blockers"].as_array().unwrap().is_empty(), false);

    let redacted = detail(
        &f.read(
            f.root,
            json!({"setting": "go_profiles", "go_account": "go-redact"}),
        )
        .await,
        "go-redact",
    )
    .clone();
    assert_eq!(redacted["poll"]["last_failure"], "unavailable");
    assert_no_secret_marker(&redacted, MARKER);
    assert_no_secret_marker(&redacted, MARKER_2);
    assert!(redacted["lifecycle"]["polling_machine_name"].is_null());
    assert!(redacted["sources"][0]["machine_name"].is_null());
    assert_no_forbidden_keys(&redacted);

    // Недопустимые сочетания аргументов и пределы не откатываются молча.
    let error = f
        .call_as(
            f.root,
            "settings.read",
            json!({"setting": "snippet", "go_account": "go-primary"}),
        )
        .await
        .unwrap_err();
    assert_eq!(error.code, ToolErrorCode::InvalidArguments);
    for limit in [0, 51] {
        let error = f
            .call_as(
                f.root,
                "settings.read",
                json!({"setting": "go_profiles", "limit": limit}),
            )
            .await
            .unwrap_err();
        assert_eq!(error.code, ToolErrorCode::InvalidArguments);
    }
    let error = f
        .call_as(
            f.root,
            "settings.read",
            json!({"setting": "go_profiles", "go_account": "go-primary", "limit": 1}),
        )
        .await
        .unwrap_err();
    assert_eq!(error.code, ToolErrorCode::InvalidArguments);

    for (table, expected) in before {
        let count: i64 =
            sqlx::query_scalar(sqlx::AssertSqlSafe(format!("select count(*) from {table}")))
                .fetch_one(&f.pool)
                .await
                .unwrap();
        assert_eq!(count, expected, "{table} changed by read-only projection");
    }
}

#[tokio::test]
async fn go_profiles_paging_is_stable_bounded_and_bound_to_caller_role_and_state() {
    let pool = testkit::db().await;
    let f = Fixture::new(pool).await;
    let accounts: Vec<String> = (0..25).map(|index| format!("go-{index:02}")).collect();
    let restore = restore_generation(&f.pool).await;
    for (index, account) in accounts.iter().enumerate() {
        sqlx::query(
            "insert into go_account_revisions(machine_id,account,revision) values($1,$2,1)",
        )
        .bind(f.machine)
        .bind(account.as_str())
        .execute(&f.pool)
        .await
        .unwrap();
        sqlx::query(
            "insert into go_profile_sources
               (machine_id,account,profile_id,binding_revision,source_state,account_revision,
                connection_id,restore_generation)
             values($1,$2,gen_random_uuid(),gen_random_uuid(),'ready',1,gen_random_uuid(),$3)",
        )
        .bind(f.machine)
        .bind(account.as_str())
        .bind(restore)
        .execute(&f.pool)
        .await
        .unwrap();
        sqlx::query(
            "insert into quota_pair_lifecycle
               (owner_id,provider,account,mode,origin,converted_at,confirmation_id,
                polling_machine_id,updated_at)
             values($1,'opencode',$2,'named','fresh',now(),gen_random_uuid(),$3,now())",
        )
        .bind(f.owner)
        .bind(account.as_str())
        .bind(f.machine)
        .execute(&f.pool)
        .await
        .unwrap();
        sqlx::query(
            "insert into go_account_permissions(owner_id,provider,account,auto_enabled,delegates_allowed,revision)
             values($1,'opencode',$2,false,false,$3)",
        )
        .bind(f.owner)
        .bind(account.as_str())
        .bind(i64::try_from(index + 1).unwrap())
        .execute(&f.pool)
        .await
        .unwrap();
    }

    let first = f
        .read(f.root, json!({"setting": "go_profiles", "limit": 2}))
        .await;
    page_is_bounded(&first);
    assert_eq!(first["page"]["limit"], 2);
    assert_eq!(first["page"]["count"], 2);
    assert_eq!(first["page"]["total"], 25);
    assert_eq!(first["page"]["has_more"], true);
    assert_eq!(first["value_complete"], false);
    let cursor = first["page"]["next_cursor"].as_str().unwrap().to_owned();
    assert_eq!(first["next_cursor"].as_str(), Some(cursor.as_str()));
    let first_names: Vec<&str> = first["value"]["accounts"]
        .as_array()
        .unwrap()
        .iter()
        .map(|row| row["account"].as_str().unwrap())
        .collect();
    assert_eq!(first_names, vec!["go-00", "go-01"]);

    // То же видимое состояние и повторный вызов не портят курсор из-за пересчёта
    // возраста или служебной отметки времени.
    sqlx::query(
        "update go_account_permissions set updated_at=now()
          where owner_id=$1 and account='go-00'",
    )
    .bind(f.owner)
    .execute(&f.pool)
    .await
    .unwrap();
    let _ = f
        .read(f.root, json!({"setting": "go_profiles", "limit": 2}))
        .await;
    let mut seen = first_names
        .iter()
        .map(|name| (*name).to_owned())
        .collect::<Vec<_>>();
    let mut cursor = cursor;
    let mut last_page = first;
    loop {
        let next = f
            .read(
                f.root,
                json!({"setting": "go_profiles", "limit": 2, "cursor": cursor}),
            )
            .await;
        page_is_bounded(&next);
        for row in next["value"]["accounts"].as_array().unwrap() {
            seen.push(row["account"].as_str().unwrap().to_owned());
        }
        cursor = match next["next_cursor"].as_str() {
            Some(token) => token.to_owned(),
            None => {
                last_page = next;
                break;
            }
        };
        if seen.len() > accounts.len() {
            panic!("paging looped or duplicated accounts: {seen:?}");
        }
    }
    assert_eq!(seen, accounts);
    assert_eq!(last_page["page"]["has_more"], false);
    assert!(last_page["next_cursor"].is_null());
    assert_eq!(last_page["value_complete"], true);

    // Неверное использование курсора отклоняется без раскрытия данных.
    let first = f
        .read(f.root, json!({"setting": "go_profiles", "limit": 3}))
        .await;
    let cursor = first["next_cursor"].as_str().unwrap().to_owned();
    let mixed_limit = f
        .call_as(
            f.root,
            "settings.read",
            json!({"setting": "go_profiles", "limit": 2, "cursor": cursor}),
        )
        .await
        .unwrap_err();
    assert_eq!(mixed_limit.code, ToolErrorCode::InvalidArguments);
    let mixed_setting = f
        .call_as(
            f.root,
            "settings.read",
            json!({"setting": "snippet", "cursor": cursor}),
        )
        .await
        .unwrap_err();
    assert_eq!(mixed_setting.code, ToolErrorCode::InvalidArguments);
    assert!(mixed_setting.message.contains("refresh_selection"));
    let unknown_cursor = f
        .call_as(
            f.root,
            "settings.read",
            json!({"setting": "go_profiles", "cursor": "not-a-cursor"}),
        )
        .await
        .unwrap_err();
    assert_eq!(unknown_cursor.code, ToolErrorCode::InvalidArguments);
    assert!(unknown_cursor.message.contains("refresh_selection"));
    let detail_cursor = f
        .call_as(
            f.root,
            "settings.read",
            json!({"setting": "go_profiles", "go_account": "go-00", "cursor": cursor}),
        )
        .await
        .unwrap_err();
    assert_eq!(detail_cursor.code, ToolErrorCode::InvalidArguments);

    let delegate_cursor = f
        .call_as(
            f.delegate,
            "settings.read",
            json!({"setting": "go_profiles", "cursor": cursor.clone(), "limit": 3}),
        )
        .await
        .unwrap_err();
    assert_eq!(delegate_cursor.code, ToolErrorCode::ReadOnlySession);
    assert!(!delegate_cursor.message.contains("go-03"));

    let other_cursor = f
        .call_as(
            f.other_root,
            "settings.read",
            json!({"setting": "go_profiles", "cursor": cursor.clone(), "limit": 3}),
        )
        .await
        .unwrap_err();
    assert_eq!(other_cursor.code, ToolErrorCode::InvalidArguments);
    assert!(other_cursor.message.contains("refresh_selection"));

    let mut other_reader = f.root;
    other_reader.conversation_id = f.bypass.conversation_id;
    other_reader.execution_id = f.bypass.execution_id;
    other_reader.machine_id = f.bypass.machine_id;
    let cross_caller = f
        .call_as(
            other_reader,
            "settings.read",
            json!({"setting": "go_profiles", "cursor": cursor.clone(), "limit": 3}),
        )
        .await
        .unwrap_err();
    assert_eq!(cross_caller.code, ToolErrorCode::InvalidArguments);
    assert!(cross_caller.message.contains("refresh_selection"));

    // Изменение значимого видимого состояния делает старый курсор недействительным.
    sqlx::query(
        "update go_account_permissions set revision=revision+1, auto_enabled=true,
                updated_at=now()
          where owner_id=$1 and account='go-12'",
    )
    .bind(f.owner)
    .execute(&f.pool)
    .await
    .unwrap();
    let stale_state = f
        .call_as(
            f.root,
            "settings.read",
            json!({"setting": "go_profiles", "cursor": cursor, "limit": 3}),
        )
        .await
        .unwrap_err();
    assert_eq!(stale_state.code, ToolErrorCode::InvalidArguments);
    assert!(stale_state.message.contains("refresh_selection"));

    // Предел страницы и граница 32 КиБ соблюдаются для полной страницы.
    let mut many = Vec::new();
    for index in 25..60 {
        many.push(format!("go-{index:02}"));
    }
    for account in &many {
        sqlx::query(
            "insert into go_account_revisions(machine_id,account,revision) values($1,$2,1)",
        )
        .bind(f.machine)
        .bind(account.as_str())
        .execute(&f.pool)
        .await
        .unwrap();
        sqlx::query(
            "insert into go_profile_sources
               (machine_id,account,profile_id,binding_revision,source_state,account_revision,
                connection_id,restore_generation)
             values($1,$2,gen_random_uuid(),gen_random_uuid(),'ready',1,gen_random_uuid(),$3)",
        )
        .bind(f.machine)
        .bind(account.as_str())
        .bind(restore)
        .execute(&f.pool)
        .await
        .unwrap();
        sqlx::query(
            "insert into quota_pair_lifecycle
               (owner_id,provider,account,mode,origin,converted_at,confirmation_id,
                polling_machine_id,updated_at)
             values($1,'opencode',$2,'named','fresh',now(),gen_random_uuid(),$3,now())",
        )
        .bind(f.owner)
        .bind(account.as_str())
        .bind(f.machine)
        .execute(&f.pool)
        .await
        .unwrap();
    }
    let mut many_cursor: Option<String> = None;
    let mut seen_many = Vec::new();
    loop {
        let args = match many_cursor.as_deref() {
            Some(cursor) => json!({"setting":"go_profiles","limit":50,"cursor":cursor}),
            None => json!({"setting":"go_profiles","limit":50}),
        };
        let page = f.read(f.root, args).await;
        page_is_bounded(&page);
        assert_eq!(page["page"]["limit"], 50);
        assert_eq!(page["page"]["total"], 60);
        let count = page["page"]["count"].as_u64().unwrap();
        assert!(count > 0 && count <= 50);
        assert_eq!(
            page["value"]["accounts"].as_array().unwrap().len() as u64,
            count
        );
        for row in page["value"]["accounts"].as_array().unwrap() {
            seen_many.push(row["account"].as_str().unwrap().to_owned());
        }
        let has_more = page["page"]["has_more"].as_bool().unwrap();
        match page["next_cursor"].as_str() {
            Some(token) => {
                assert!(has_more);
                assert_eq!(page["page"]["next_cursor"], token);
                many_cursor = Some(token.to_owned());
            }
            None => {
                assert!(!has_more);
                break;
            }
        }
        assert!(seen_many.len() <= 60, "paging looped: {seen_many:?}");
    }
    assert_eq!(seen_many.len(), 60);
    let unique: std::collections::BTreeSet<&str> = seen_many.iter().map(String::as_str).collect();
    assert_eq!(unique.len(), 60);
}

#[tokio::test]
async fn go_profiles_shows_saved_native_grants_separately_without_identity_proofs_or_live_authority()
 {
    let pool = testkit::db().await;
    let f = Fixture::new(pool).await;
    let second_machine = f.add_machine(f.owner, "native-mill").await;

    let (profile_id, binding_revision) = add_source(&f.pool, f.machine, "go-native", "ready").await;
    add_lifecycle(&f.pool, f.owner, Some(f.machine), "go-native", "named").await;
    add_consumer(
        &f.pool,
        f.machine,
        "go-native",
        (profile_id, binding_revision),
        "opencode",
        "ready",
        &[(
            "opencode-go/deepseek-v4.1-flash",
            &["low", "high"] as &[&str],
            "high",
        )],
    )
    .await;
    set_permissions(&f.pool, f.owner, "go-native", false, true, 5).await;
    add_snapshot(&f.pool, f.owner, f.machine, "go-native", 1, None).await;

    let native_profile_id = Uuid::now_v7();
    let native_revision = Uuid::now_v7();
    let restore = restore_generation(&f.pool).await;
    sqlx::query(
        "insert into go_native_pair_generations
           (owner_id,machine_id,harness,profile_name,generation,state,restore_generation,
            native_profile_id,native_revision,usage_source,source_profile_id,
            source_binding_revision,account_revision)
         values($1,$2,'opencode','main',1,'ready',$3,$4,$5,'go-native',$6,$7,1)",
    )
    .bind(f.owner)
    .bind(f.machine)
    .bind(restore)
    .bind(native_profile_id)
    .bind(native_revision)
    .bind(profile_id)
    .bind(binding_revision)
    .execute(&f.pool)
    .await
    .unwrap();
    let request_id = Uuid::now_v7();
    let owner_grant = Uuid::now_v7();
    let delegation_grant = Uuid::now_v7();
    sqlx::query(
        "insert into go_native_owner_approvals
           (request_id,owner_id,machine_id,control_id,control_incarnation,restore_generation,
            harness,profile_name,native_profile_id,native_revision,usage_source,
            source_profile_id,source_binding_revision,account_revision,pair_generation,
            attempt_floor,state,applied_at,delegation_revision,delegation_grant_id,
            auto_revision,owner_auto_grant_id,delegate_auto_grant_id)
         values($1,$2,$3,$4,$5,$6,'opencode','main',$7,$8,'go-native',$9,$10,1,1,0,
                'active',now(),2,$11,3,$12,null)",
    )
    .bind(request_id)
    .bind(f.owner)
    .bind(f.machine)
    .bind(Uuid::now_v7())
    .bind(Uuid::now_v7())
    .bind(restore)
    .bind(native_profile_id)
    .bind(native_revision)
    .bind(profile_id)
    .bind(binding_revision)
    .bind(delegation_grant)
    .bind(owner_grant)
    .execute(&f.pool)
    .await
    .unwrap();

    // Ещё один профиль того же аккаунта сохранён неопределённым и не имеет активного разрешения.
    sqlx::query(
        "insert into go_native_pair_generations
           (owner_id,machine_id,harness,profile_name,generation,state,restore_generation,
            native_profile_id,native_revision,usage_source,source_profile_id,
            source_binding_revision,account_revision)
         values($1,$2,'pi','second',2,'uncertain',$3,gen_random_uuid(),gen_random_uuid(),
                'go-native',gen_random_uuid(),gen_random_uuid(),1)",
    )
    .bind(f.owner)
    .bind(f.machine)
    .bind(restore)
    .execute(&f.pool)
    .await
    .unwrap();

    // У третьего профиля нет активного разрешения.
    let stale_profile_id = Uuid::now_v7();
    let stale_binding = Uuid::now_v7();
    sqlx::query(
        "insert into go_native_pair_generations
           (owner_id,machine_id,harness,profile_name,generation,state,restore_generation,
            native_profile_id,native_revision,usage_source,source_profile_id,
            source_binding_revision,account_revision)
         values($1,$2,'opencode','stale-grant',4,'ready',$3,gen_random_uuid(),
                gen_random_uuid(),'go-native',$4,$5,1)",
    )
    .bind(f.owner)
    .bind(f.machine)
    .bind(restore)
    .bind(stale_profile_id)
    .bind(stale_binding)
    .execute(&f.pool)
    .await
    .unwrap();
    // Независимый аккаунт не наследует чужие разрешения.
    add_source(&f.pool, second_machine, "go-other", "ready").await;
    add_lifecycle(&f.pool, f.owner, Some(second_machine), "go-other", "named").await;
    set_permissions(&f.pool, f.owner, "go-other", true, false, 1).await;
    add_snapshot(&f.pool, f.owner, second_machine, "go-other", 1, None).await;

    let answer = f
        .read(
            f.root,
            json!({"setting": "go_profiles", "go_account": "go-native"}),
        )
        .await;
    page_is_bounded(&answer);
    assert_no_forbidden_keys(&answer);
    let account = detail(&answer, "go-native");
    assert_eq!(
        account["managed_permissions"],
        json!({"auto_enabled": false, "delegates_allowed": true, "revision": 5})
    );
    assert_eq!(account["sources"][0]["profile"], "main");
    assert_eq!(account["consumers"][0]["profile"], "main");
    let profiles = account["profiles"].as_array().expect("profiles");
    let main = profiles
        .iter()
        .find(|profile| profile["profile"] == "main")
        .expect("main profile");
    assert_eq!(main["machine_id"], f.machine.to_string());
    assert_eq!(main["harness"], "opencode");
    assert_eq!(main["usage_source"], "go-native");
    assert_eq!(main["state"], "ready");
    assert_eq!(main["generation"], 1);
    assert_eq!(main["account_revision"], 1);
    assert_eq!(
        main["native_grants"],
        json!({
            "approved": true,
            "delegates_allowed": true,
            "owner_auto_allowed": true,
            "delegate_auto_allowed": false,
            "delegation_revision": 2,
            "auto_revision": 3,
            "live": {"known": false, "reason": "release_gate_unavailable"}
        })
    );
    let second = profiles
        .iter()
        .find(|profile| profile["profile"] == "second")
        .expect("second profile");
    assert_eq!(second["state"], "uncertain");
    assert_eq!(second["native_grants"]["approved"], false);
    assert_eq!(second["native_grants"]["owner_auto_allowed"], false);
    assert_eq!(second["native_grants"]["delegates_allowed"], false);
    assert_eq!(second["native_grants"]["delegation_revision"], 0);
    assert_eq!(second["native_grants"]["auto_revision"], 0);
    let stale = profiles
        .iter()
        .find(|profile| profile["profile"] == "stale-grant")
        .expect("stale-grant profile");
    assert_eq!(stale["native_grants"]["approved"], false);
    assert_eq!(stale["native_grants"]["owner_auto_allowed"], false);
    for id in [
        profile_id,
        binding_revision,
        native_profile_id,
        native_revision,
        request_id,
        owner_grant,
        delegation_grant,
    ] {
        assert!(
            !answer.to_string().contains(&id.to_string()),
            "response leaked internal identity {id}: {answer}"
        );
    }

    let other = f
        .read(
            f.root,
            json!({"setting": "go_profiles", "go_account": "go-other"}),
        )
        .await;
    let other = detail(&other, "go-other");
    assert_eq!(other["profiles"], json!([]));
    assert_eq!(
        other["managed_permissions"],
        json!({"auto_enabled": true, "delegates_allowed": false, "revision": 1})
    );
    assert_eq!(
        answer["value"]["native_live"],
        json!({"known": false, "reason": "release_gate_unavailable"})
    );
}

#[tokio::test]
async fn go_profiles_detail_is_bounded_with_explicit_incomplete_flags() {
    let pool = testkit::db().await;
    let f = Fixture::new(pool).await;
    let (profile_id, binding_revision) = add_source(&f.pool, f.machine, "go-many", "ready").await;
    add_lifecycle(&f.pool, f.owner, Some(f.machine), "go-many", "named").await;
    add_consumer(
        &f.pool,
        f.machine,
        "go-many",
        (profile_id, binding_revision),
        "opencode",
        "ready",
        &[(
            "opencode-go/deepseek-v4.1-flash",
            &["low"] as &[&str],
            "low",
        )],
    )
    .await;
    add_snapshot(&f.pool, f.owner, f.machine, "go-many", 1, None).await;
    let restore = restore_generation(&f.pool).await;
    for index in 0..60 {
        let profile_name = format!("profile-{index:02}");
        sqlx::query(
            "insert into go_native_pair_generations
               (owner_id,machine_id,harness,profile_name,generation,state,restore_generation,
                native_profile_id,native_revision,usage_source,source_profile_id,
                source_binding_revision,account_revision)
             values($1,$2,'opencode',$3,1,'ready',$4,gen_random_uuid(),gen_random_uuid(),
                    'go-many',gen_random_uuid(),gen_random_uuid(),1)",
        )
        .bind(f.owner)
        .bind(f.machine)
        .bind(profile_name.as_str())
        .bind(restore)
        .execute(&f.pool)
        .await
        .unwrap();
    }
    let answer = f
        .read(
            f.root,
            json!({"setting": "go_profiles", "go_account": "go-many"}),
        )
        .await;
    page_is_bounded(&answer);
    let account = detail(&answer, "go-many");
    assert_eq!(account["totals"]["profiles"], 60);
    assert_eq!(account["profiles"].as_array().unwrap().len(), 16);
    assert!(
        account["incomplete"]
            .as_array()
            .unwrap()
            .iter()
            .any(|flag| flag == "profiles_truncated")
    );
    assert_eq!(account["profiles"][0]["profile"], "profile-00");
    assert_eq!(account["profiles"][15]["profile"], "profile-15");
    assert_eq!(account["profiles"][0]["native_grants"]["approved"], false);
    assert_eq!(answer["value_complete"], false);
}

#[tokio::test]
async fn go_profiles_detail_response_stays_within_page_budget_when_envelope_crosses_limit() {
    let pool = testkit::db().await;
    let f = Fixture::new(pool).await;
    let restore = restore_generation(&f.pool).await;
    let mut machines = vec![f.machine];
    for index in 1..16 {
        machines.push(f.add_machine(f.owner, &format!("mill-{index}")).await);
    }
    for machine in &machines {
        let source = add_source(&f.pool, *machine, "go-big", "ready").await;
        for harness in ["opencode", "pi"] {
            sqlx::query(
                "insert into machine_harnesses(machine_id,harness,provider,title,account)
                 values($1,$2,'opencode','Синтетика','go-big')",
            )
            .bind(*machine)
            .bind(harness)
            .execute(&f.pool)
            .await
            .unwrap();
            add_consumer(&f.pool, *machine, "go-big", source, harness, "ready", &[]).await;
        }
    }
    add_lifecycle(&f.pool, f.owner, Some(f.machine), "go-big", "named").await;
    for index in 0..16 {
        sqlx::query(
            "insert into go_native_pair_generations
               (owner_id,machine_id,harness,profile_name,generation,state,restore_generation,
                native_profile_id,native_revision,usage_source,source_profile_id,
                source_binding_revision,account_revision)
             values($1,$2,'opencode',$3,1,'ready',$4,gen_random_uuid(),gen_random_uuid(),
                    'go-big',gen_random_uuid(),gen_random_uuid(),1)",
        )
        .bind(f.owner)
        .bind(f.machine)
        .bind(format!("p{index:02}"))
        .bind(restore)
        .execute(&f.pool)
        .await
        .unwrap();
    }
    let mut saw_shrunk = false;
    for pad in 1..=80 {
        let name = "😀".repeat(pad);
        sqlx::query("update machines set name=$2 where id = any($1::uuid[])")
            .bind(machines.clone())
            .bind(name.as_str())
            .execute(&f.pool)
            .await
            .unwrap();
        let answer = f
            .read(
                f.root,
                json!({"setting": "go_profiles", "go_account": "go-big"}),
            )
            .await;
        let bytes = serde_json::to_vec(&answer).expect("json").len();
        assert!(
            bytes <= PAGE_BYTES,
            "pad {pad}: response is {bytes} bytes, limit {PAGE_BYTES}"
        );
        let account = detail(&answer, "go-big");
        assert_eq!(account["totals"]["sources"], 16);
        assert_eq!(account["totals"]["consumers"], 32);
        assert_eq!(account["totals"]["profiles"], 16);
        assert_eq!(account["totals"]["legacy_scopes"], 32);
        let incomplete = account["incomplete"].as_array().unwrap();
        if account["profiles"].as_array().unwrap().len() < 16 {
            assert!(!incomplete.is_empty(), "pad {pad}: truncated without flag");
        }
        if !incomplete.is_empty() {
            saw_shrunk = true;
        }
    }
    assert!(saw_shrunk, "boundary never shrank the detail");
}

#[tokio::test]
async fn go_profiles_profile_relation_binds_binding_and_account_revision() {
    let pool = testkit::db().await;
    let f = Fixture::new(pool).await;
    let restore = restore_generation(&f.pool).await;

    let (shift_profile, shift_binding) = add_source(&f.pool, f.machine, "go-shift", "ready").await;
    add_lifecycle(&f.pool, f.owner, Some(f.machine), "go-shift", "named").await;
    add_consumer(
        &f.pool,
        f.machine,
        "go-shift",
        (shift_profile, shift_binding),
        "opencode",
        "ready",
        &[(
            "opencode-go/deepseek-v4.1-flash",
            &["low"] as &[&str],
            "low",
        )],
    )
    .await;

    let bad_binding = Uuid::now_v7();
    let bad_native_profile = Uuid::now_v7();
    let bad_native_revision = Uuid::now_v7();
    sqlx::query(
        "insert into go_native_pair_generations
           (owner_id,machine_id,harness,profile_name,generation,state,restore_generation,
            native_profile_id,native_revision,usage_source,source_profile_id,
            source_binding_revision,account_revision)
         values($1,$2,'opencode','bad-bind',1,'ready',$3,$4,$5,'go-shift',$6,$7,1)",
    )
    .bind(f.owner)
    .bind(f.machine)
    .bind(restore)
    .bind(bad_native_profile)
    .bind(bad_native_revision)
    .bind(shift_profile)
    .bind(bad_binding)
    .execute(&f.pool)
    .await
    .unwrap();
    let request_id = Uuid::now_v7();
    let owner_grant = Uuid::now_v7();
    let delegation_grant = Uuid::now_v7();
    sqlx::query(
        "insert into go_native_owner_approvals
           (request_id,owner_id,machine_id,control_id,control_incarnation,restore_generation,
            harness,profile_name,native_profile_id,native_revision,usage_source,
            source_profile_id,source_binding_revision,account_revision,pair_generation,
            attempt_floor,state,applied_at,delegation_revision,delegation_grant_id,
            auto_revision,owner_auto_grant_id,delegate_auto_grant_id)
         values($1,$2,$3,$4,$5,$6,'opencode','bad-bind',$7,$8,'go-shift',$9,$10,1,1,0,
                'active',now(),1,$11,1,$12,null)",
    )
    .bind(request_id)
    .bind(f.owner)
    .bind(f.machine)
    .bind(Uuid::now_v7())
    .bind(Uuid::now_v7())
    .bind(restore)
    .bind(bad_native_profile)
    .bind(bad_native_revision)
    .bind(shift_profile)
    .bind(bad_binding)
    .bind(delegation_grant)
    .bind(owner_grant)
    .execute(&f.pool)
    .await
    .unwrap();

    let (good_profile, good_binding) =
        add_source(&f.pool, f.machine, "go-shift-good", "ready").await;
    add_lifecycle(&f.pool, f.owner, Some(f.machine), "go-shift-good", "named").await;
    add_consumer(
        &f.pool,
        f.machine,
        "go-shift-good",
        (good_profile, good_binding),
        "opencode",
        "ready",
        &[(
            "opencode-go/deepseek-v4.1-flash",
            &["low"] as &[&str],
            "low",
        )],
    )
    .await;
    sqlx::query(
        "insert into go_native_pair_generations
           (owner_id,machine_id,harness,profile_name,generation,state,restore_generation,
            native_profile_id,native_revision,usage_source,source_profile_id,
            source_binding_revision,account_revision)
         values($1,$2,'opencode','good',1,'ready',$3,gen_random_uuid(),gen_random_uuid(),
                'go-shift-good',$4,$5,1)",
    )
    .bind(f.owner)
    .bind(f.machine)
    .bind(restore)
    .bind(good_profile)
    .bind(good_binding)
    .execute(&f.pool)
    .await
    .unwrap();

    let single = f
        .read(
            f.root,
            json!({"setting": "go_profiles", "go_account": "go-shift"}),
        )
        .await;
    page_is_bounded(&single);
    assert_no_forbidden_keys(&single);
    let single = detail(&single, "go-shift");
    assert!(single["sources"][0]["profile"].is_null());
    assert!(single["consumers"][0]["profile"].is_null());
    let single_profiles = single["profiles"].as_array().expect("profiles");
    assert_eq!(single_profiles.len(), 1);
    assert_eq!(single_profiles[0]["profile"], "bad-bind");
    assert_eq!(single_profiles[0]["native_grants"]["approved"], true);
    assert_eq!(
        single_profiles[0]["native_grants"]["owner_auto_allowed"],
        true
    );
    assert_eq!(
        single_profiles[0]["native_grants"]["delegates_allowed"],
        true
    );

    sqlx::query(
        "insert into go_native_pair_generations
           (owner_id,machine_id,harness,profile_name,generation,state,restore_generation,
            native_profile_id,native_revision,usage_source,source_profile_id,
            source_binding_revision,account_revision)
         values($1,$2,'opencode','bad-rev',1,'ready',$3,gen_random_uuid(),gen_random_uuid(),
                'go-shift',$4,$5,2)",
    )
    .bind(f.owner)
    .bind(f.machine)
    .bind(restore)
    .bind(shift_profile)
    .bind(shift_binding)
    .execute(&f.pool)
    .await
    .unwrap();

    let shifted = f
        .read(
            f.root,
            json!({"setting": "go_profiles", "go_account": "go-shift"}),
        )
        .await;
    page_is_bounded(&shifted);
    assert_no_forbidden_keys(&shifted);
    let shifted = detail(&shifted, "go-shift");
    assert!(shifted["sources"][0]["profile"].is_null());
    assert!(shifted["consumers"][0]["profile"].is_null());
    let profiles = shifted["profiles"].as_array().expect("profiles");
    assert_eq!(profiles.len(), 2);
    let bad_bind = profiles
        .iter()
        .find(|profile| profile["profile"] == "bad-bind")
        .expect("bad-bind profile");
    assert_eq!(bad_bind["native_grants"]["approved"], true);
    assert_eq!(bad_bind["native_grants"]["owner_auto_allowed"], true);
    assert_eq!(bad_bind["native_grants"]["delegates_allowed"], true);
    let bad_rev = profiles
        .iter()
        .find(|profile| profile["profile"] == "bad-rev")
        .expect("bad-rev profile");
    assert_eq!(bad_rev["native_grants"]["approved"], false);
    for id in [
        shift_profile,
        shift_binding,
        bad_binding,
        bad_native_profile,
        bad_native_revision,
        request_id,
        owner_grant,
        delegation_grant,
    ] {
        assert!(
            !shifted.to_string().contains(&id.to_string()),
            "shifted detail leaked internal id {id}"
        );
    }

    let (rev_profile, rev_binding) = add_source(&f.pool, f.machine, "go-rev-shift", "ready").await;
    add_lifecycle(&f.pool, f.owner, Some(f.machine), "go-rev-shift", "named").await;
    add_consumer(
        &f.pool,
        f.machine,
        "go-rev-shift",
        (rev_profile, rev_binding),
        "opencode",
        "ready",
        &[(
            "opencode-go/deepseek-v4.1-flash",
            &["low"] as &[&str],
            "low",
        )],
    )
    .await;
    let rev_native_profile = Uuid::now_v7();
    let rev_native_revision = Uuid::now_v7();
    sqlx::query(
        "insert into go_native_pair_generations
           (owner_id,machine_id,harness,profile_name,generation,state,restore_generation,
            native_profile_id,native_revision,usage_source,source_profile_id,
            source_binding_revision,account_revision)
         values($1,$2,'opencode','rev-bad',1,'ready',$3,$4,$5,'go-rev-shift',$6,$7,2)",
    )
    .bind(f.owner)
    .bind(f.machine)
    .bind(restore)
    .bind(rev_native_profile)
    .bind(rev_native_revision)
    .bind(rev_profile)
    .bind(rev_binding)
    .execute(&f.pool)
    .await
    .unwrap();
    let rev_shift = f
        .read(
            f.root,
            json!({"setting": "go_profiles", "go_account": "go-rev-shift"}),
        )
        .await;
    page_is_bounded(&rev_shift);
    assert_no_forbidden_keys(&rev_shift);
    let rev_shift = detail(&rev_shift, "go-rev-shift");
    assert!(rev_shift["sources"][0]["profile"].is_null());
    assert!(rev_shift["consumers"][0]["profile"].is_null());
    let rev_profiles = rev_shift["profiles"].as_array().expect("profiles");
    assert_eq!(rev_profiles.len(), 1);
    assert_eq!(rev_profiles[0]["profile"], "rev-bad");
    assert_eq!(rev_profiles[0]["native_grants"]["approved"], false);
    for id in [
        rev_profile,
        rev_binding,
        rev_native_profile,
        rev_native_revision,
    ] {
        assert!(
            !rev_shift.to_string().contains(&id.to_string()),
            "rev-shift detail leaked internal id {id}"
        );
    }

    let good = f
        .read(
            f.root,
            json!({"setting": "go_profiles", "go_account": "go-shift-good"}),
        )
        .await;
    let good = detail(&good, "go-shift-good");
    assert_eq!(good["sources"][0]["profile"], "good");
    assert_eq!(good["consumers"][0]["profile"], "good");
    assert_eq!(good["profiles"][0]["profile"], "good");
}

#[tokio::test]
async fn go_profiles_models_count_is_unknown_until_catalog_ready() {
    let pool = testkit::db().await;
    let f = Fixture::new(pool).await;
    for (account, state) in [
        ("go-ready-empty", "ready"),
        ("go-ready-models", "ready"),
        ("go-stale-catalog", "stale"),
        ("go-missing-catalog", "missing"),
        ("go-uncertain-catalog", "uncertain"),
    ] {
        let source = add_source(&f.pool, f.machine, account, "ready").await;
        add_lifecycle(&f.pool, f.owner, Some(f.machine), account, "named").await;
        if account == "go-ready-models" {
            add_consumer(
                &f.pool,
                f.machine,
                account,
                source,
                "opencode",
                state,
                &[(
                    "opencode-go/deepseek-v4.1-flash",
                    &["low"] as &[&str],
                    "low",
                )],
            )
            .await;
        } else {
            add_consumer(&f.pool, f.machine, account, source, "opencode", state, &[]).await;
        }
        let answer = f
            .read(
                f.root,
                json!({"setting": "go_profiles", "go_account": account}),
            )
            .await;
        let account_view = detail(&answer, account);
        match account {
            "go-ready-empty" => assert_eq!(account_view["consumers"][0]["models_count"], 0),
            "go-ready-models" => assert_eq!(account_view["consumers"][0]["models_count"], 1),
            _ => assert!(
                account_view["consumers"][0]["models_count"].is_null(),
                "{account}: models_count must stay unknown, got {}",
                account_view["consumers"][0]["models_count"]
            ),
        }
    }
}

#[tokio::test]
async fn go_profiles_measurement_distinguishes_retention_age_and_rate_limit() {
    let pool = testkit::db().await;
    let f = Fixture::new(pool).await;
    for (account, legacy) in [
        ("go-retained-failure", false),
        ("go-rate-current", false),
        ("go-old", false),
        ("go-future", false),
        ("go-trial-rate", true),
    ] {
        let source = add_source(&f.pool, f.machine, account, "ready").await;
        if legacy {
            add_lifecycle(&f.pool, f.owner, None, account, "legacy").await;
        } else {
            add_lifecycle(&f.pool, f.owner, Some(f.machine), account, "named").await;
        }
        add_consumer(
            &f.pool,
            f.machine,
            account,
            source,
            "opencode",
            "ready",
            &[(
                "opencode-go/deepseek-v4.1-flash",
                &["low"] as &[&str],
                "low",
            )],
        )
        .await;
    }
    add_snapshot(
        &f.pool,
        f.owner,
        f.machine,
        "go-retained-failure",
        1,
        Some((0, "wire_unauthorized", None)),
    )
    .await;
    add_snapshot(&f.pool, f.owner, f.machine, "go-rate-current", 1, None).await;
    sqlx::query(
        "update go_usage_snapshots set weekly_status='rate_limited'
          where owner_id=$1 and account='go-rate-current'",
    )
    .bind(f.owner)
    .execute(&f.pool)
    .await
    .unwrap();
    add_snapshot(&f.pool, f.owner, f.machine, "go-old", 2880, None).await;
    add_snapshot(&f.pool, f.owner, f.machine, "go-future", 1, None).await;
    sqlx::query(
        "update go_usage_snapshots
            set hub_started_at=now()+interval '5 minutes',
                worker_fetched_at=now()+interval '5 minutes 10 seconds',
                hub_received_at=now()+interval '5 minutes 20 seconds'
          where owner_id=$1 and account='go-future'",
    )
    .bind(f.owner)
    .execute(&f.pool)
    .await
    .unwrap();
    add_snapshot(&f.pool, f.owner, f.machine, "go-trial-rate", 1, None).await;
    sqlx::query(
        "update go_usage_snapshots set weekly_status='rate_limited'
          where owner_id=$1 and account='go-trial-rate'",
    )
    .bind(f.owner)
    .execute(&f.pool)
    .await
    .unwrap();

    let retained = read_account_detail(&f, "go-retained-failure").await;
    assert_eq!(retained["status"], "stale");
    assert_eq!(retained["evidence"], "published");
    assert_eq!(retained["poll"]["last_good_retained"], true);
    assert_eq!(retained["measurement"]["fresh"], false);
    for window in ["five_hour", "weekly", "monthly"] {
        assert_eq!(
            retained["windows"][window]["historical"], true,
            "retained {window} must be historical"
        );
    }

    let current = read_account_detail(&f, "go-rate-current").await;
    assert_eq!(current["status"], "stale");
    assert_eq!(current["poll"]["last_good_retained"], false);
    assert_eq!(current["measurement"]["fresh"], true);
    assert_eq!(current["windows"]["weekly"]["status"], "rate_limited");
    assert_eq!(current["windows"]["weekly"]["historical"], false);
    assert_eq!(current["windows"]["five_hour"]["historical"], false);
    assert_eq!(
        current["paid_readiness"],
        json!({"known": false, "reason": "release_gate_unavailable"})
    );

    let old = read_account_detail(&f, "go-old").await;
    assert_eq!(old["measurement"]["fresh"], false);
    assert_eq!(old["windows"]["five_hour"]["historical"], true);
    assert_eq!(old["poll"]["last_good_retained"], false);
    assert!(old["measurement"]["age_seconds"].as_i64().unwrap() > 0);

    let future = read_account_detail(&f, "go-future").await;
    assert_eq!(future["status"], "stale");
    assert_eq!(future["measurement"]["fresh"], false);
    assert!(future["measurement"]["age_seconds"].is_null());
    assert!(future["poll"]["age_seconds"].is_null());
    assert_eq!(future["windows"]["five_hour"]["historical"], true);

    let trial = read_account_detail(&f, "go-trial-rate").await;
    assert_eq!(trial["evidence"], "trial");
    assert_eq!(trial["status"], "missing");
    assert_eq!(trial["measurement"]["fresh"], true);
    assert_eq!(trial["windows"]["weekly"]["status"], "rate_limited");
    assert_eq!(trial["windows"]["weekly"]["historical"], false);
    assert_eq!(
        trial["paid_readiness"],
        json!({"known": false, "reason": "release_gate_unavailable"})
    );
}
#[tokio::test]
async fn go_profiles_next_steps_resolve_conflicts_before_registration() {
    let pool = testkit::db().await;
    let f = Fixture::new(pool).await;
    let second_machine = f.add_machine(f.owner, "other-mill").await;

    add_source(&f.pool, f.machine, "go-trial-legacy", "ready").await;
    add_lifecycle(&f.pool, f.owner, None, "go-trial-legacy", "legacy").await;
    sqlx::query(
        "insert into machine_harnesses(machine_id,harness,provider,title,account)
         values($1,'opencode','opencode','Синтетика','go-trial-legacy')",
    )
    .bind(f.machine)
    .execute(&f.pool)
    .await
    .unwrap();
    add_snapshot(&f.pool, f.owner, f.machine, "go-trial-legacy", 1, None).await;
    let legacy = f
        .read(
            f.root,
            json!({"setting": "go_profiles", "go_account": "go-trial-legacy"}),
        )
        .await;
    let legacy = detail(&legacy, "go-trial-legacy");
    assert_eq!(legacy["evidence"], "trial");
    assert!(
        legacy["blockers"]
            .as_array()
            .unwrap()
            .iter()
            .any(|blocker| blocker["code"] == "legacy_source_conflict")
    );
    let legacy_steps = legacy["next_steps"].as_array().unwrap();
    assert!(
        legacy_steps
            .iter()
            .all(|step| step != "register_named_pair"),
        "legacy conflict suggests direct registration: {legacy_steps:?}"
    );
    assert!(
        legacy_steps
            .iter()
            .any(|step| step == "check_pair_lifecycle")
    );

    add_source(&f.pool, f.machine, "go-trial-sources", "ready").await;
    add_lifecycle(&f.pool, f.owner, None, "go-trial-sources", "legacy").await;
    add_snapshot(&f.pool, f.owner, f.machine, "go-trial-sources", 1, None).await;
    add_source(&f.pool, second_machine, "go-trial-sources", "ready").await;
    let conflict = f
        .read(
            f.root,
            json!({"setting": "go_profiles", "go_account": "go-trial-sources"}),
        )
        .await;
    let conflict = detail(&conflict, "go-trial-sources");
    assert_eq!(conflict["evidence"], "trial");
    assert!(
        conflict["blockers"]
            .as_array()
            .unwrap()
            .iter()
            .any(|blocker| blocker["code"] == "source_conflict")
    );
    let conflict_steps = conflict["next_steps"].as_array().unwrap();
    assert!(
        conflict_steps
            .iter()
            .all(|step| step != "register_named_pair"),
        "source conflict suggests direct registration: {conflict_steps:?}"
    );
    assert!(
        conflict_steps
            .iter()
            .any(|step| step == "fix_source_declaration")
    );
}

#[tokio::test]
async fn go_profiles_omits_path_like_machine_labels_in_nested_fields() {
    let pool = testkit::db().await;
    let f = Fixture::new(pool).await;
    let restore = restore_generation(&f.pool).await;
    let path_machine = f.add_machine(f.owner, "/srv/private/mill").await;
    let (profile, binding) = add_source(&f.pool, path_machine, "go-path", "ready").await;
    add_lifecycle(&f.pool, f.owner, Some(path_machine), "go-path", "named").await;
    add_consumer(
        &f.pool,
        path_machine,
        "go-path",
        (profile, binding),
        "opencode",
        "ready",
        &[(
            "opencode-go/deepseek-v4.1-flash",
            &["low"] as &[&str],
            "low",
        )],
    )
    .await;
    sqlx::query(
        "insert into machine_harnesses(machine_id,harness,provider,title,account)
         values($1,'opencode','opencode','Синтетика','go-path')",
    )
    .bind(path_machine)
    .execute(&f.pool)
    .await
    .unwrap();
    sqlx::query(
        "insert into go_native_pair_generations
           (owner_id,machine_id,harness,profile_name,generation,state,restore_generation,
            native_profile_id,native_revision,usage_source,source_profile_id,
            source_binding_revision,account_revision)
         values($1,$2,'opencode','main',1,'ready',$3,gen_random_uuid(),gen_random_uuid(),
                'go-path',$4,$5,1)",
    )
    .bind(f.owner)
    .bind(path_machine)
    .bind(restore)
    .bind(profile)
    .bind(binding)
    .execute(&f.pool)
    .await
    .unwrap();

    let answer = f
        .read(
            f.root,
            json!({"setting": "go_profiles", "go_account": "go-path"}),
        )
        .await;
    page_is_bounded(&answer);
    assert!(
        !answer.to_string().contains("/srv/private"),
        "path leaked: {answer}"
    );
    let account = detail(&answer, "go-path");
    assert!(account["lifecycle"]["polling_machine_name"].is_null());
    assert!(account["sources"][0]["machine_name"].is_null());
    assert!(account["consumers"][0]["machine_name"].is_null());
    assert!(account["profiles"][0]["machine_name"].is_null());
    assert!(
        account["legacy_scopes"]
            .as_array()
            .unwrap()
            .iter()
            .all(|scope| scope["machine_name"].is_null())
    );
}

#[tokio::test]
async fn go_profiles_cursor_rejects_stable_conflict_change_without_native_profiles() {
    let pool = testkit::db().await;
    let f = Fixture::new(pool).await;
    for account in ["go-a", "go-b"] {
        let source = add_source(&f.pool, f.machine, account, "ready").await;
        add_lifecycle(&f.pool, f.owner, Some(f.machine), account, "named").await;
        add_consumer(
            &f.pool,
            f.machine,
            account,
            source,
            "opencode",
            "ready",
            &[(
                "opencode-go/deepseek-v4.1-flash",
                &["low"] as &[&str],
                "low",
            )],
        )
        .await;
        add_snapshot(&f.pool, f.owner, f.machine, account, 1, None).await;
    }
    let before = f
        .read(
            f.root,
            json!({"setting": "go_profiles", "go_account": "go-a"}),
        )
        .await;
    let before = detail(&before, "go-a").clone();
    assert_eq!(before["status"], "ready");
    assert_eq!(before["legacy_scopes"], json!([]));

    let first = f
        .read(f.root, json!({"setting": "go_profiles", "limit": 1}))
        .await;
    let cursor = first["next_cursor"].as_str().unwrap().to_owned();

    sqlx::query(
        "insert into quota_pair_legacy_scopes
           (owner_id,provider,account,machine_id,harness)
         values($1,'opencode','go-a',$2,'opencode')",
    )
    .bind(f.owner)
    .bind(f.machine)
    .execute(&f.pool)
    .await
    .unwrap();

    let after = f
        .read(
            f.root,
            json!({"setting": "go_profiles", "go_account": "go-a"}),
        )
        .await;
    let after = detail(&after, "go-a");
    assert_eq!(after["status"], "conflicted");
    assert!(
        after["blockers"]
            .as_array()
            .unwrap()
            .iter()
            .any(|blocker| blocker["code"] == "legacy_scope_conflict")
    );
    assert_eq!(before["sources"], after["sources"]);
    assert_eq!(before["consumers"], after["consumers"]);
    assert_eq!(before["profiles"], after["profiles"]);
    assert_eq!(before["legacy_scopes"], after["legacy_scopes"]);

    let error = f
        .call_as(
            f.root,
            "settings.read",
            json!({"setting": "go_profiles", "cursor": cursor, "limit": 1}),
        )
        .await
        .unwrap_err();
    assert_eq!(error.code, ToolErrorCode::InvalidArguments);
    assert!(error.message.contains("refresh_selection"));
}

#[tokio::test]
async fn go_profiles_launch_binding_mismatch_removes_consumer_and_stales_cursor() {
    let pool = testkit::db().await;
    let f = Fixture::new(pool).await;
    for account in ["go-launch", "go-z-other"] {
        let source = add_source(&f.pool, f.machine, account, "ready").await;
        add_lifecycle(&f.pool, f.owner, Some(f.machine), account, "named").await;
        add_consumer(
            &f.pool,
            f.machine,
            account,
            source,
            "opencode",
            "ready",
            &[(
                "opencode-go/deepseek-v4.1-flash",
                &["low"] as &[&str],
                "low",
            )],
        )
        .await;
        add_snapshot(&f.pool, f.owner, f.machine, account, 1, None).await;
    }
    let before = read_account_detail(&f, "go-launch").await;
    assert_eq!(before["status"], "ready");
    assert_eq!(before["consumers"].as_array().unwrap().len(), 1);

    let first = f
        .read(f.root, json!({"setting": "go_profiles", "limit": 1}))
        .await;
    let cursor = first["next_cursor"].as_str().unwrap().to_owned();

    sqlx::query(
        "update go_launch_declarations set binding_revision=gen_random_uuid()
          where machine_id=$1 and account='go-launch' and harness='opencode'",
    )
    .bind(f.machine)
    .execute(&f.pool)
    .await
    .unwrap();

    let after = f
        .read(
            f.root,
            json!({"setting": "go_profiles", "go_account": "go-launch"}),
        )
        .await;
    let after = detail(&after, "go-launch");
    assert_eq!(after["status"], "missing");
    assert_eq!(after["consumers"], json!([]));
    assert!(
        after["blockers"]
            .as_array()
            .unwrap()
            .iter()
            .any(|blocker| blocker["code"] == "catalog_missing")
    );
    assert_eq!(before["sources"], after["sources"]);
    assert_eq!(before["profiles"], after["profiles"]);
    assert_eq!(before["legacy_scopes"], after["legacy_scopes"]);

    let error = f
        .call_as(
            f.root,
            "settings.read",
            json!({"setting": "go_profiles", "cursor": cursor, "limit": 1}),
        )
        .await
        .unwrap_err();
    assert_eq!(error.code, ToolErrorCode::InvalidArguments);
    assert!(error.message.contains("refresh_selection"));
}
