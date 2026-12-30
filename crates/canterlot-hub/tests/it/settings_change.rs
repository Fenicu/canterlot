use std::sync::Arc;

use axum::http::Method;
use canterlot_hub::{
    activity::Thresholds,
    cloud::{
        self, CloudProvider, CreateInstance, CreateOutcome, DeleteOutcome, Disk, InstanceLookup,
        InstanceSummary, ListError, OperationState, Price, service::CloudService,
    },
    config::{CloudConfig, LimitsConfig, SessionToolsConfig},
    http::{self, AppState},
    scheduler::{ClaimedJob, JobKind},
    session_tools::{self, Caller, ToolContext, settle::SettleConfig},
    testkit::{self, TestClient},
};
use chrono::Utc;
use serde_json::{Value, json};
use sqlx::PgPool;
use uuid::Uuid;

use crate::support::{
    cases::{Snapshot, restore, run_cases},
    locks::{assert_free, pid, waiting_behind},
    opencode,
};

/// Провайдер, который не вызывается: тестам бюджета и блока нужен только факт настройки облака.
struct IdleCloud;

#[async_trait::async_trait]
impl CloudProvider for IdleCloud {
    async fn price(
        &self,
        _profile: &canterlot_hub::config::CloudProfile,
        _preemptible: bool,
    ) -> Result<Price, cloud::yandex::PriceError> {
        Err(cloud::yandex::PriceError::Invalid)
    }

    async fn create(&self, _folder_id: &str, _request: &CreateInstance) -> CreateOutcome {
        unreachable!("budget tests never create cloud machines")
    }

    async fn operation(&self, _operation_id: &str) -> Result<OperationState, cloud::ProviderError> {
        Err(cloud::ProviderError::new(
            cloud::ErrorKind::Unavailable,
            "idle cloud",
        ))
    }

    async fn get(&self, _instance_id: &str) -> Result<InstanceLookup, cloud::ProviderError> {
        Err(cloud::ProviderError::new(
            cloud::ErrorKind::NotFound,
            "idle cloud",
        ))
    }

    async fn delete(&self, _instance_id: &str) -> DeleteOutcome {
        unreachable!("budget tests never delete cloud machines")
    }

    async fn list_instances(&self, _folder_id: &str) -> Result<Vec<InstanceSummary>, ListError> {
        Err(ListError::Page {
            page: 0,
            error: cloud::ProviderError::new(cloud::ErrorKind::Unavailable, "idle cloud"),
        })
    }

    async fn list_disks(&self, _folder_id: &str) -> Result<Vec<Disk>, ListError> {
        Err(ListError::Page {
            page: 0,
            error: cloud::ProviderError::new(cloud::ErrorKind::Unavailable, "idle cloud"),
        })
    }

    async fn delete_disk(&self, _disk_id: &str) -> DeleteOutcome {
        unreachable!("budget tests never delete cloud disks")
    }

    async fn latest_image(&self, _family: &str) -> Result<String, cloud::ProviderError> {
        Err(cloud::ProviderError::new(
            cloud::ErrorKind::Unavailable,
            "idle cloud",
        ))
    }
}

fn test_cloud_service(
    pool: &PgPool,
    registry: &canterlot_hub::session::Registry,
    machine: Uuid,
) -> Arc<CloudService> {
    let config: CloudConfig = toml::from_str(&format!(
        r#"
provider = "yandex"
key_file = "key.json"
folder_id = "b1g00000000000000000"
zone = "ru-central1-a"
subnet_id = "e9b00000000000000000"
runner_public_key = "ssh-ed25519 AAAA test"
carrier_machine_id = "{machine}"

[[profile]]
cores = 2
memory_gb = 4
disk_gb = 20
"#
    ))
    .expect("cloud config");
    CloudService::new(pool.clone(), registry.clone(), Arc::new(IdleCloud), config)
}

struct Fx {
    pool: PgPool,
    cloud: Option<Arc<CloudService>>,
    context: ToolContext,
    client: TestClient,
    agent_client: TestClient,
    owner: Uuid,
    machine: Uuid,
    conversation: Uuid,
    execution: Uuid,
    _lease: canterlot_hub::session::TestLease,
    _dir: tempfile::TempDir,
}

impl Fx {
    async fn new(pool: PgPool) -> Self {
        Self::build(pool, false, false).await
    }

    /// Та же база, но облако настроено в общем HTTP/MCP/job пути.
    async fn new_cloud(pool: PgPool) -> Self {
        Self::build(pool, true, true).await
    }

    /// Намеренно рассогласованная конфигурация: HTTP не видит облако, а MCP/job видит.
    async fn new_cloud_http_missing(pool: PgPool) -> Self {
        Self::build(pool, true, false).await
    }

    async fn build(pool: PgPool, with_cloud: bool, share_http_cloud: bool) -> Self {
        let (mut deps, dir) =
            testkit::test_app_deps(pool.clone(), testkit::test_http_config(), None).await;
        let owner = deps.installation.owner_id;
        let machine = Uuid::now_v7();
        sqlx::query("insert into machines(id,owner_id,name) values($1,$2,'test')")
            .bind(machine)
            .bind(owner)
            .execute(&pool)
            .await
            .unwrap();
        // Расписание агента идёт в домен `work` своего каталога: машина сообщает корни.
        sqlx::query(
            "update machines set allowed_roots='[\"/tmp\"]', memory_work_roots='[\"/tmp\"]',
                    capabilities='{memory_scope_v1}' where id=$1",
        )
        .bind(machine)
        .execute(&pool)
        .await
        .unwrap();
        let conversation = testkit::seed_conversation(&pool, owner, machine).await;
        let execution = Uuid::now_v7();
        sqlx::query(
            "insert into executions(id,conversation_id,generation,state) values($1,$2,1,'running')",
        )
        .bind(execution)
        .bind(conversation)
        .execute(&pool)
        .await
        .unwrap();
        let mut context = ToolContext {
            memory: Default::default(),
            pool: pool.clone(),
            config: Arc::new(SessionToolsConfig::default()),
            limits: Arc::new(LimitsConfig::default()),
            settle: SettleConfig {
                idle_quiet: std::time::Duration::from_secs(5),
                idle_background_max: std::time::Duration::from_secs(900),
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
            registry: canterlot_hub::session::Registry::new(Default::default()),
            shutdown: tokio_util::sync::CancellationToken::new(),
        };
        let lease = context.registry.connect_for_tests(
            machine,
            &[
                "side_chat_v1".to_owned(),
                "run_outcome_v1".to_owned(),
                "session_tools_v1".to_owned(),
            ],
        );
        let mut cloud = None;
        if with_cloud {
            let service = test_cloud_service(&pool, &context.registry, machine);
            context.cloud = Some(service.clone());
            if share_http_cloud {
                deps.cloud = Some(service.clone());
            }
            cloud = Some(service);
        }
        let router = http::router(AppState::new(deps));
        Self {
            pool,
            cloud,
            context,
            client: TestClient::in_process(router.clone()).as_owner(),
            agent_client: TestClient::in_process(router)
                .with_header("Origin", testkit::TEST_ORIGIN)
                .with_header("X-Canterlot-Client", "1"),
            owner,
            machine,
            conversation,
            execution,
            _lease: lease,
            _dir: dir,
        }
    }

    async fn call_as(
        &self,
        conversation: Uuid,
        execution: Uuid,
        tool: &str,
        args: Value,
    ) -> Result<Value, session_tools::ToolError> {
        let caller = Caller {
            owner_id: self.owner,
            conversation_id: conversation,
            execution_id: execution,
            machine_id: self.machine,
            call_id: Uuid::now_v7(),
        };
        session_tools::call(&self.context, &caller, tool, args).await
    }

    async fn try_read_schedule(&self, id: Uuid) -> Result<Value, session_tools::ToolError> {
        self.call(
            "settings.read",
            json!({"setting": "schedule", "schedule_id": id}),
        )
        .await
    }

    /// Синтетическая готовая именованная пара и права владельца через штатные швы.
    async fn activate_go_pair(&self, account: &str, auto: bool, delegates: bool) {
        use canterlot_proto::worker::v1::{
            GoCatalogState, GoDeclarations, GoLaunchDeclaration, GoLaunchModel,
            GoSourceDeclaration, GoSourceState,
        };
        let connection = self
            .context
            .registry
            .connection_id(self.machine)
            .expect("test machine connection");
        let restore: Uuid = sqlx::query_scalar("select restore_generation from installation")
            .fetch_one(&self.pool)
            .await
            .unwrap();
        let profile_id = Uuid::now_v7();
        let binding_revision = Uuid::now_v7();
        let mut tx = self.pool.begin().await.unwrap();
        let outcome = canterlot_hub::go_declarations::apply_report_declarations_in_tx(
            &mut tx,
            self.owner,
            self.machine,
            connection,
            restore,
            true,
            Some(&GoDeclarations {
                schema_version: canterlot_proto::go_declarations::SCHEMA_VERSION,
                sources: vec![GoSourceDeclaration {
                    account: account.to_owned(),
                    profile_id: profile_id.to_string(),
                    binding_revision: binding_revision.to_string(),
                    source_state: GoSourceState::Ready as i32,
                }],
                launches: vec![GoLaunchDeclaration {
                    harness: "opencode".to_owned(),
                    account: account.to_owned(),
                    profile_id: profile_id.to_string(),
                    binding_revision: binding_revision.to_string(),
                    catalog_state: GoCatalogState::Ready as i32,
                    models: vec!["opencode-go/test-model".to_owned()],
                    model_details: vec![GoLaunchModel {
                        model: "opencode-go/test-model".to_owned(),
                        efforts: vec!["medium".to_owned()],
                        default_effort: "medium".to_owned(),
                    }],
                }],
            }),
            Utc::now(),
        )
        .await
        .unwrap();
        assert!(
            matches!(
                outcome,
                canterlot_hub::go_declarations::DeclarationOutcome::Applied { .. }
            ),
            "{outcome:?}"
        );
        let current =
            canterlot_hub::go_policy::load_account_permissions_in_tx(&mut tx, self.owner, account)
                .await
                .unwrap();
        canterlot_hub::go_policy::save_account_permissions_in_tx(
            &mut tx,
            self.owner,
            account,
            auto,
            delegates,
            current.revision,
            Utc::now(),
        )
        .await
        .unwrap();
        sqlx::query(
            "insert into quota_pair_lifecycle
               (owner_id, provider, account, mode, origin, converted_at, confirmation_id,
                polling_machine_id, updated_at)
             values($1,'opencode',$2,'named','fresh',clock_timestamp(),$3,$4,clock_timestamp())
             on conflict (owner_id, provider, account) do update set
               mode='named', origin='fresh', converted_at=excluded.converted_at,
               confirmation_id=excluded.confirmation_id,
               polling_machine_id=excluded.polling_machine_id,
               updated_at=excluded.updated_at",
        )
        .bind(self.owner)
        .bind(account)
        .bind(Uuid::now_v7())
        .bind(self.machine)
        .execute(&mut *tx)
        .await
        .unwrap();
        tx.commit().await.unwrap();
    }

    async fn seed_schedule(
        &self,
        name: &str,
        domain: Option<&str>,
        precheck: Option<&str>,
    ) -> Uuid {
        let id = Uuid::now_v7();
        let target = json!({
            "kind": "new_session", "machine_id": self.machine, "workdir": "/tmp/w",
            "route": {"task_type": "bugfix"}, "permission_mode": "ask",
        });
        sqlx::query(
            "insert into schedules(id,owner_id,name,cron,timezone,target,prompt,precheck,
                                   next_fire_at,memory_domain)
             values($1,$2,$3,'0 3 * * *','Europe/Moscow',$4,'текст',$5,
                    now() + interval '1 day',$6)",
        )
        .bind(id)
        .bind(self.owner)
        .bind(name)
        .bind(target)
        .bind(precheck)
        .bind(domain)
        .execute(&self.pool)
        .await
        .unwrap();
        id
    }

    async fn codex_task_type_policy(&self) {
        let policy = json!({"task_types":{"codex_review":{"title":"Ревью","candidates":[
            {"harness":"codex","model":"gpt-6.1-sol","effort":"high"}],"expected_minutes":30}}});
        sqlx::query("update owners set routing_policy=$2,routing_policy_revision=1 where id=$1")
            .bind(self.owner)
            .bind(policy)
            .execute(&self.pool)
            .await
            .unwrap();
    }

    async fn call(&self, tool: &str, args: Value) -> Result<Value, session_tools::ToolError> {
        let caller = Caller {
            owner_id: self.owner,
            conversation_id: self.conversation,
            execution_id: self.execution,
            machine_id: self.machine,
            call_id: Uuid::now_v7(),
        };
        session_tools::call(&self.context, &caller, tool, args).await
    }

    async fn proposal(&self, tool: &str, args: Value) -> (Uuid, Value) {
        let answer = self.call(tool, args).await.unwrap_or_else(|error| {
            panic!(
                "{tool} refused: {} / {}",
                error.code.as_str(),
                error.message
            )
        });
        assert_eq!(answer["status"], "pending_approval", "{answer}");
        let request: Uuid = serde_json::from_value(answer["request_id"].clone()).unwrap();
        let payload: Value = sqlx::query_scalar("select request_payload from requests where id=$1")
            .bind(request)
            .fetch_one(&self.pool)
            .await
            .unwrap();
        (request, payload)
    }

    async fn decide(&self, request: Uuid, behavior: &str) -> u16 {
        let response = self
            .client
            .send(
                Method::POST,
                &format!(
                    "/api/v1/conversations/{}/requests/{request}/decision",
                    self.conversation
                ),
                Some(&format!("decision-{request}")),
                Some(json!({"kind":"permission","behavior":behavior,"message":null})),
            )
            .await;
        response.status.into()
    }

    /// Правка владельца тем же HTTP-маршрутом, что у экрана «Оплата подписок».
    async fn set_billing(&self, provider: &str, pay_day: Option<i32>) -> u16 {
        let response = self
            .client
            .send(
                Method::PUT,
                "/api/v1/provider-billing",
                Some(&format!("billing-{}", Uuid::now_v7())),
                Some(json!({"provider": provider, "pay_day": pay_day})),
            )
            .await;
        response.status.into()
    }

    async fn billing_day(&self, provider: &str) -> Option<i32> {
        sqlx::query_scalar(
            "select pay_day::int from provider_billing where owner_id=$1 and provider=$2",
        )
        .bind(self.owner)
        .bind(provider)
        .fetch_optional(&self.pool)
        .await
        .unwrap()
    }

    async fn read_setting(&self, setting: &str) -> Value {
        self.call("settings.read", json!({"setting": setting}))
            .await
            .unwrap_or_else(|error| panic!("settings.read {setting}: {error:?}"))
    }

    async fn billing_view(&self) -> Value {
        let response = self
            .client
            .send(Method::GET, "/api/v1/provider-billing", None, None)
            .await;
        assert_eq!(u16::from(response.status), 200);
        serde_json::from_slice(&response.body).unwrap()
    }

    async fn get(&self, path: &str) -> Value {
        let response = self.client.send(Method::GET, path, None, None).await;
        assert_eq!(
            u16::from(response.status),
            200,
            "{path}: {}",
            String::from_utf8_lossy(&response.body)
        );
        serde_json::from_slice(&response.body).unwrap()
    }

    async fn put(&self, path: &str, body: Value) -> Value {
        let response = self
            .client
            .send(
                Method::PUT,
                path,
                Some(&format!("put-{}", Uuid::now_v7())),
                Some(body),
            )
            .await;
        assert_eq!(
            u16::from(response.status),
            200,
            "{path}: {}",
            String::from_utf8_lossy(&response.body)
        );
        serde_json::from_slice(&response.body).unwrap()
    }

    /// Разрешить карточку и довести задание применения до конца. Задание считается
    /// выполненным только планировщиком, а его в тесте нет: убираем строку сами.
    async fn allow(&self, request: Uuid) {
        assert_eq!(self.decide(request, "allow").await, 200);
        self.run_job_by_action("settings_change", Utc::now()).await;
        self.run_job_by_action("note", Utc::now()).await;
        sqlx::query(
            "delete from scheduled_jobs
              where payload->>'action' in ('settings_change','note')",
        )
        .execute(&self.pool)
        .await
        .unwrap();
    }

    async fn read_schedule(&self, id: Option<Uuid>) -> Value {
        let args = match id {
            Some(id) => json!({"setting": "schedule", "schedule_id": id}),
            None => json!({"setting": "schedule"}),
        };
        self.call("settings.read", args)
            .await
            .unwrap_or_else(|error| panic!("settings.read schedule: {error:?}"))
    }

    async fn add_machine(&self, accepts_remote_work: bool) -> Uuid {
        let machine = Uuid::now_v7();
        sqlx::query(
            "insert into machines(id,owner_id,name,allowed_roots,memory_work_roots,
                                  capabilities,accepts_remote_work)
             values($1,$2,'test-b','[\"/tmp\"]','[\"/tmp\"]','{memory_scope_v1}',$3)",
        )
        .bind(machine)
        .bind(self.owner)
        .bind(accepts_remote_work)
        .execute(&self.pool)
        .await
        .unwrap();
        machine
    }

    async fn set_accepts(&self, machine: Uuid, accepts: bool) {
        sqlx::query("update machines set accepts_remote_work=$2 where id=$1")
            .bind(machine)
            .bind(accepts)
            .execute(&self.pool)
            .await
            .unwrap();
    }

    async fn patch_schedule(&self, id: Uuid, body: Value) -> u16 {
        let response = self
            .client
            .send(
                Method::PATCH,
                &format!("/api/v1/schedules/{id}"),
                Some(&format!("patch-{}", Uuid::now_v7())),
                Some(body),
            )
            .await;
        response.status.into()
    }

    /// Открыть карточку с ревизией, прочитанной сейчас.
    async fn propose_now(&self, setting: &str, after: Value) -> (Uuid, Value, Value) {
        let current = self.read_setting(setting).await;
        let revision = current["revision"].as_i64().unwrap();
        let (request, payload) = self
            .proposal(
                "settings.propose",
                json!({"setting": setting, "after": after, "reason": "нужно", "base_revision": revision}),
            )
            .await;
        (request, payload, current)
    }

    async fn read_snippet(&self, snippet: Option<Uuid>) -> Value {
        let args = match snippet {
            Some(id) => json!({"setting": "snippet", "snippet_id": id}),
            None => json!({"setting": "snippet"}),
        };
        self.call("settings.read", args)
            .await
            .unwrap_or_else(|error| panic!("settings.read snippet: {error:?}"))
    }

    async fn request_state(&self, request: Uuid) -> String {
        sqlx::query_scalar("select state from requests where id=$1")
            .bind(request)
            .fetch_one(&self.pool)
            .await
            .unwrap()
    }

    /// Перед запуском задания нужен «занятый» its own job; scheduler в тесте не крутится.
    async fn run_job_by_action(&self, action: &str, now: chrono::DateTime<Utc>) {
        let row: Option<(Uuid, Value)> = sqlx::query_as(
            "select id,payload from scheduled_jobs where kind='session_task' and state='pending'
               and payload->>'action'=$1 order by id limit 1",
        )
        .bind(action)
        .fetch_optional(&self.pool)
        .await
        .unwrap();
        let Some((id, payload)) = row else {
            panic!("no pending {action} job");
        };
        let job = ClaimedJob {
            id,
            kind: JobKind::SessionTask,
            owner_id: self.owner,
            conversation_id: Some(self.conversation),
            run_at: now,
            payload,
            attempts: 0,
        };
        let mut tx = self.pool.begin().await.unwrap();
        let outcome = session_tools::jobs::run_in_tx_with_cloud(
            &mut tx,
            &job,
            now,
            Uuid::now_v7(),
            Some(&self.context.registry),
            &self.context.settle,
            &Thresholds::from(&canterlot_hub::config::ActivityConfig::default()),
            None,
            self.cloud.as_ref(),
            None,
            &LimitsConfig::default(),
            std::time::Duration::from_secs(60),
        )
        .await
        .unwrap();
        let _ = outcome;
        tx.commit().await.unwrap();
    }

    async fn notes(&self) -> Vec<String> {
        sqlx::query_scalar(
            "select content::text from inputs where owner_id=$1 and content::text like '%[canterlot]%'",
        )
        .bind(self.owner)
        .fetch_all(&self.pool)
        .await
        .unwrap()
    }

    async fn new_preset(&self) -> Uuid {
        let id = Uuid::now_v7();
        let mut tx = self.pool.begin().await.unwrap();
        sqlx::query(
            "insert into instruction_presets(id,owner_id,title,description,revision,origin,purpose)
             values($1,$2,'Проект','',$3,'agent','instructions')",
        )
        .bind(id)
        .bind(self.owner)
        .bind(1i64)
        .execute(&mut *tx)
        .await
        .unwrap();
        sqlx::query(
            "insert into instruction_preset_revisions(preset_id,revision,text,edited_by)
             values($1,1,'старый текст','agent')",
        )
        .bind(id)
        .execute(&mut *tx)
        .await
        .unwrap();
        tx.commit().await.unwrap();
        id
    }
}

fn routing() -> Value {
    json!({"task_types":{"review":{"title":"Проверка","candidates":[
        {"harness":"claude_code","model":"sonnet[1m]"}],"expected_minutes":30}}})
}

async fn routing_proposal_allow_applies_with_events_and_note(pool: PgPool) {
    let f = Fx::new(pool).await;
    let before_revision: i64 =
        sqlx::query_scalar("select routing_policy_revision from owners where id=$1")
            .bind(f.owner)
            .fetch_one(&f.pool)
            .await
            .unwrap();
    let (request, payload) = f
        .proposal(
            "settings.propose_routing",
            json!({"policy": routing(), "reason": "нужна проверка", "base_revision": before_revision}),
        )
        .await;
    assert_eq!(payload["setting"], "routing");
    assert_eq!(payload["reason"], "нужна проверка");
    assert_eq!(payload["base_revision"], before_revision);
    let proposed: canterlot_hub::session_tools::routing::Policy =
        serde_json::from_value(routing()).unwrap();
    assert_eq!(payload["after"], serde_json::to_value(proposed).unwrap());
    assert!(
        payload.get("before").is_some(),
        "card needs the old value: {payload}"
    );
    let kind: String = sqlx::query_scalar("select kind from requests where id=$1")
        .bind(request)
        .fetch_one(&f.pool)
        .await
        .unwrap();
    assert_eq!(kind, "settings_change");
    // Карточка видна владельцу в снимке и в ленте.
    let opened: i64 = sqlx::query_scalar(
        "select count(*) from events where conversation_id=$1 and kind='request_opened'
           and payload->>'request_id'=$2",
    )
    .bind(f.conversation)
    .bind(request.to_string())
    .fetch_one(&f.pool)
    .await
    .unwrap();
    assert_eq!(opened, 1);

    assert_eq!(f.decide(request, "allow").await, 200);
    f.run_job_by_action("settings_change", Utc::now()).await;
    f.run_job_by_action("note", Utc::now()).await;

    assert_eq!(f.request_state(request).await, "decision_applied");
    let stored: Option<Value> = sqlx::query_scalar("select routing_policy from owners where id=$1")
        .bind(f.owner)
        .fetch_one(&f.pool)
        .await
        .unwrap();
    let expected: canterlot_hub::session_tools::routing::Policy =
        serde_json::from_value(routing()).unwrap();
    assert_eq!(stored, Some(serde_json::to_value(expected).unwrap()));
    let revision: i64 =
        sqlx::query_scalar("select routing_policy_revision from owners where id=$1")
            .bind(f.owner)
            .fetch_one(&f.pool)
            .await
            .unwrap();
    assert_eq!(revision, before_revision + 1);
    for (event, owner_scope) in [
        ("request_decided", false),
        ("routing_policy_changed", true),
        ("request_closed", false),
    ] {
        let count: i64 = if owner_scope {
            sqlx::query_scalar("select count(*) from events where kind=$1")
                .bind(event)
                .fetch_one(&f.pool)
                .await
                .unwrap()
        } else {
            sqlx::query_scalar("select count(*) from events where conversation_id=$1 and kind=$2")
                .bind(f.conversation)
                .bind(event)
                .fetch_one(&f.pool)
                .await
                .unwrap()
        };
        assert_eq!(count, 1, "event {event}");
    }
    let notes = f.notes().await;
    assert_eq!(notes.len(), 1, "{notes:?}");
    assert!(notes[0].contains("allowed"), "{}", notes[0]);
}

async fn agent_cannot_decide_a_settings_proposal(pool: PgPool) {
    let f = Fx::new(pool).await;
    let (request, _) = f
        .proposal(
            "settings.propose_routing",
            json!({"policy": routing(), "reason": "x", "base_revision": 0}),
        )
        .await;
    let response = f
        .agent_client
        .send(
            Method::POST,
            &format!(
                "/api/v1/conversations/{}/requests/{request}/decision",
                f.conversation
            ),
            Some("agent-decision"),
            Some(json!({"kind":"permission","behavior":"allow","message":null})),
        )
        .await;
    assert_ne!(
        response.status,
        200,
        "{}",
        String::from_utf8_lossy(&response.body)
    );
    assert_eq!(f.request_state(request).await, "open");
    let stored: Option<Value> = sqlx::query_scalar("select routing_policy from owners where id=$1")
        .bind(f.owner)
        .fetch_one(&f.pool)
        .await
        .unwrap();
    assert_eq!(stored, None);
}

async fn settings_requests(pool: &PgPool) -> i64 {
    sqlx::query_scalar("select count(*) from requests where kind='settings_change'")
        .fetch_one(pool)
        .await
        .unwrap()
}

fn whitelist_args(model: &str) -> Value {
    json!({"entries": [{"harness":"claude_code","model":model}], "reason": "x", "base_revision": 0})
}

/// Зациклившийся агент предлагает одну и ту же настройку раз за разом, слегка меняя значение.
/// Пока владелец не решил первую карточку, вторая по той же настройке не заводится: ни
/// запроса, ни пуша.
async fn a_setting_has_one_open_proposal_per_conversation(pool: PgPool) {
    let f = Fx::new(pool).await;
    let (first, _) = f
        .proposal("settings.propose_whitelist", whitelist_args("haiku"))
        .await;
    let error = f
        .call("settings.propose_whitelist", whitelist_args("sonnet"))
        .await
        .unwrap_err();
    assert_eq!(error.code.as_str(), "rate_limited", "{error:?}");
    assert!(
        error.message.contains(&first.to_string()),
        "{}",
        error.message
    );
    assert_eq!(settings_requests(&f.pool).await, 1);

    // Другая настройка не занята.
    f.proposal(
        "settings.propose_routing",
        json!({"policy": routing(), "reason": "x", "base_revision": 0}),
    )
    .await;
    // Владелец решил: место свободно.
    assert_eq!(f.decide(first, "deny").await, 200);
    f.run_job_by_action("settings_change", Utc::now()).await;
    f.proposal("settings.propose_whitelist", whitelist_args("sonnet"))
        .await;
    assert_eq!(settings_requests(&f.pool).await, 3);
}

/// Текст пресета от агента проходит детектор секретов уже при предложении: карточка с
/// паролем владельцу не уходит.
async fn a_preset_proposal_with_a_secret_is_refused(pool: PgPool) {
    let f = Fx::new(pool).await;
    let preset = f.new_preset().await;
    let error = f
        .call(
            "settings.propose_preset",
            json!({"id": preset.to_string(), "reason": "x", "base_revision": 1,
                   "text": "curl -u admin:S3cr3tPass! https://grafana.internal/api/health"}),
        )
        .await
        .unwrap_err();
    assert_eq!(error.code.as_str(), "invalid_arguments", "{error:?}");
    assert!(
        error.message.contains("looks_like_secret"),
        "{}",
        error.message
    );
    assert_eq!(settings_requests(&f.pool).await, 0);
}

/// Часовой предел карточек настроек на разговор: решённые карточки тоже в счёте.
async fn settings_proposals_are_capped_per_hour(pool: PgPool) {
    let f = Fx::new(pool).await;
    for n in 0..5 {
        let (request, _) = f
            .proposal(
                "settings.propose_whitelist",
                whitelist_args(&format!("model-{n}")),
            )
            .await;
        assert_eq!(f.decide(request, "deny").await, 200);
        f.run_job_by_action("settings_change", Utc::now()).await;
        assert_eq!(f.request_state(request).await, "declined");
        // Помощник задание не закрывает: убираем его, чтобы следующий круг взял своё.
        sqlx::query("delete from scheduled_jobs where payload->>'action'='settings_change'")
            .execute(&f.pool)
            .await
            .unwrap();
    }
    let error = f
        .call("settings.propose_whitelist", whitelist_args("one-more"))
        .await
        .unwrap_err();
    assert_eq!(error.code.as_str(), "rate_limited", "{error:?}");
    assert!(error.message.contains("hour"), "{}", error.message);
    assert_eq!(settings_requests(&f.pool).await, 5);

    // Час прошёл: счётчик пуст.
    sqlx::query("update requests set created_at=created_at - interval '61 minutes'")
        .execute(&f.pool)
        .await
        .unwrap();
    f.proposal("settings.propose_whitelist", whitelist_args("one-more"))
        .await;
}

fn billing_after(day: Option<u8>) -> Value {
    json!({"claude": day, "codex": null, "opencode": null, "kimi": null})
}

fn billing_proposal(revision: i64, day: Option<u8>) -> Value {
    json!({
        "setting": "provider_billing",
        "after": billing_after(day),
        "reason": "напомнить об оплате",
        "base_revision": revision,
    })
}

/// Первая открытая настройка: чтение значения и ревизии, карточка, разрешение и запись
/// тем же маршрутом, который читает экран «Оплата подписок».
async fn provider_billing_proposal_allow_applies(pool: PgPool) {
    let f = Fx::new(pool).await;
    let current = f.read_setting("provider_billing").await;
    assert_eq!(current["setting"], "provider_billing");
    assert_eq!(current["value"]["claude"], Value::Null);
    assert_eq!(current["value"]["kimi"], Value::Null);
    let revision = current["revision"].as_i64().unwrap();

    let (request, payload) = f
        .proposal("settings.propose", billing_proposal(revision, Some(5)))
        .await;
    assert_eq!(payload["setting"], "provider_billing");
    assert_eq!(payload["before"]["claude"], Value::Null);
    assert_eq!(payload["after"]["claude"], 5);
    assert_eq!(payload["base_revision"], revision);
    assert_eq!(payload["reason"], "напомнить об оплате");
    assert!(payload.get("snippet_id").is_none(), "{payload}");

    assert_eq!(f.decide(request, "allow").await, 200);
    f.run_job_by_action("settings_change", Utc::now()).await;
    f.run_job_by_action("note", Utc::now()).await;

    assert_eq!(f.request_state(request).await, "decision_applied");
    assert_eq!(f.billing_day("claude").await, Some(5));
    let view = f.billing_view().await;
    let claude = view["providers"]
        .as_array()
        .unwrap()
        .iter()
        .find(|provider| provider["provider"] == "claude")
        .unwrap();
    assert_eq!(claude["pay_day"], 5, "{view}");
    let note = f.notes().await;
    assert_eq!(note.len(), 1, "{note:?}");
    assert!(note[0].contains("allowed"), "{}", note[0]);
}

/// Владелец успел поменять значение: устаревшая ревизия отклоняется ещё при открытии.
async fn a_stale_settings_revision_is_refused(pool: PgPool) {
    let f = Fx::new(pool).await;
    let revision = f.read_setting("provider_billing").await["revision"]
        .as_i64()
        .unwrap();
    let error = f
        .call("settings.propose", billing_proposal(revision + 1, Some(5)))
        .await
        .unwrap_err();
    assert_eq!(error.code.as_str(), "invalid_arguments", "{error:?}");
    assert!(error.message.contains("changed"), "{}", error.message);
    assert_eq!(settings_requests(&f.pool).await, 0);
}

/// Значение равно текущему: карточка не открывается.
async fn an_identical_setting_is_refused(pool: PgPool) {
    let f = Fx::new(pool).await;
    let revision = f.read_setting("provider_billing").await["revision"]
        .as_i64()
        .unwrap();
    let error = f
        .call("settings.propose", billing_proposal(revision, None))
        .await
        .unwrap_err();
    assert_eq!(error.code.as_str(), "invalid_arguments", "{error:?}");
    assert!(error.message.contains("identical"), "{}", error.message);
    assert_eq!(settings_requests(&f.pool).await, 0);
}

/// Правка владельца между открытием и разрешением закрывает карточку как `setting_changed`
/// и оставляет значение владельца.
async fn owner_change_closes_the_card_as_setting_changed(pool: PgPool) {
    let f = Fx::new(pool).await;
    let revision = f.read_setting("provider_billing").await["revision"]
        .as_i64()
        .unwrap();
    let (request, _) = f
        .proposal("settings.propose", billing_proposal(revision, Some(5)))
        .await;
    assert_eq!(f.set_billing("claude", Some(7)).await, 200);
    assert_eq!(f.decide(request, "allow").await, 200);
    f.run_job_by_action("settings_change", Utc::now()).await;
    f.run_job_by_action("note", Utc::now()).await;
    assert_eq!(f.request_state(request).await, "setting_changed");
    assert_eq!(f.billing_day("claude").await, Some(7));
    let note = f.notes().await;
    assert!(note[0].contains("not applied"), "{}", note[0]);
    assert!(note[0].contains("changed"), "{}", note[0]);
}

/// Часовой предел общий для старых и новых инструментов настроек.
async fn the_hour_limit_is_shared_with_the_older_tools(pool: PgPool) {
    let f = Fx::new(pool).await;
    let revision = f.read_setting("provider_billing").await["revision"]
        .as_i64()
        .unwrap();
    for n in 0..4 {
        let (request, _) = f
            .proposal(
                "settings.propose_whitelist",
                whitelist_args(&format!("model-{n}")),
            )
            .await;
        assert_eq!(f.decide(request, "deny").await, 200);
        f.run_job_by_action("settings_change", Utc::now()).await;
        sqlx::query("delete from scheduled_jobs where payload->>'action'='settings_change'")
            .execute(&f.pool)
            .await
            .unwrap();
    }
    let (last, _) = f
        .proposal("settings.propose", billing_proposal(revision, Some(5)))
        .await;
    assert_eq!(f.decide(last, "deny").await, 200);
    f.run_job_by_action("settings_change", Utc::now()).await;
    let error = f
        .call("settings.propose_whitelist", whitelist_args("one-more"))
        .await
        .unwrap_err();
    assert_eq!(error.code.as_str(), "rate_limited", "{error:?}");
    assert_eq!(settings_requests(&f.pool).await, 5);
}

/// Без `setting` инструмент перечисляет виды, на неизвестный — называет список.
async fn settings_read_lists_the_ids(pool: PgPool) {
    let f = Fx::new(pool).await;
    let answer = f.call("settings.read", json!({})).await.unwrap();
    let list = answer["settings"].as_array().unwrap();
    assert_eq!(list.len(), 13, "{answer}");
    assert!(
        list.iter()
            .any(|item| item["id"] == "provider_billing" && item["title"] == "Оплата подписок"),
        "{answer}"
    );
    let error = f
        .call("settings.read", json!({"setting": "unknown_setting"}))
        .await
        .unwrap_err();
    assert_eq!(error.code.as_str(), "invalid_arguments", "{error:?}");
    assert!(
        error.message.contains("unknown setting"),
        "{}",
        error.message
    );
}

/// Главный экран: предлагается полное значение, применяется тем же PUT, что у PWA.
async fn limit_display_proposal_allow_applies(pool: PgPool) {
    let f = Fx::new(pool).await;
    let mut after = f.read_setting("limit_display").await["value"].clone();
    assert_eq!(after["view"], "icons");
    after["view"] = json!("line");
    after["hidden"] = json!(["kimi"]);
    let (request, _, _) = f.propose_now("limit_display", after.clone()).await;
    f.allow(request).await;
    assert_eq!(f.request_state(request).await, "decision_applied");
    let view = f.get("/api/v1/limit-display").await;
    assert_eq!(view["view"], "line");
    assert_eq!(view["hidden"], json!(["kimi"]));
}

/// Смена порогов окраски не трогает недельный резерв владельца.
async fn limit_thresholds_leave_the_reserve_alone(pool: PgPool) {
    let f = Fx::new(pool).await;
    let saved = f
        .put(
            "/api/v1/limit-settings",
            json!({"settings":{"warn_remaining_pct":20,"danger_remaining_pct":5,"reserve_remaining_pct":30}}),
        )
        .await;
    assert_eq!(saved["settings"]["reserve_remaining_pct"], 30);

    let current = f.read_setting("limit_thresholds").await;
    assert_eq!(
        current["value"],
        json!({"warn_remaining_pct":20,"danger_remaining_pct":5})
    );
    let (request, payload, _) = f
        .propose_now(
            "limit_thresholds",
            json!({"warn_remaining_pct":25,"danger_remaining_pct":5}),
        )
        .await;
    assert!(payload.get("reserve_remaining_pct").is_none(), "{payload}");
    f.allow(request).await;
    let view = f.get("/api/v1/limit-settings").await;
    assert_eq!(view["settings"]["warn_remaining_pct"], 25);
    assert_eq!(view["settings"]["reserve_remaining_pct"], 30);
}

/// Подсказки следующего сообщения: выключение стирает показанную подсказку и пишет
/// то же событие, что PUT владельца.
async fn prompt_suggestions_proposal_applies_with_the_pwa_event(pool: PgPool) {
    let f = Fx::new(pool).await;
    sqlx::query(
        "insert into prompt_suggestions(conversation_id, execution_id, generation, text)
         values($1,$2,1,'показанная подсказка')",
    )
    .bind(f.conversation)
    .bind(f.execution)
    .execute(&f.pool)
    .await
    .unwrap();
    let (request, _, current) = f
        .propose_now("prompt_suggestions", json!({"enabled": false}))
        .await;
    assert_eq!(current["value"], json!({"enabled": true}));
    f.allow(request).await;
    assert_eq!(f.request_state(request).await, "decision_applied");
    assert_eq!(
        f.get("/api/v1/prompt-suggestion-settings").await["enabled"],
        false
    );
    let events: i64 = sqlx::query_scalar(
        "select count(*) from events where conversation_id=$1
           and kind='prompt_suggestion_changed'",
    )
    .bind(f.conversation)
    .fetch_one(&f.pool)
    .await
    .unwrap();
    assert_eq!(events, 1);
    let left: i64 = sqlx::query_scalar("select count(*) from prompt_suggestions")
        .fetch_one(&f.pool)
        .await
        .unwrap();
    assert_eq!(left, 0);
}

/// Напоминания агентам: обе галочки в одном значении.
async fn agent_reminders_proposal_allow_applies(pool: PgPool) {
    let f = Fx::new(pool).await;
    let (request, _, _) = f
        .propose_now(
            "agent_reminders",
            json!({"plan_enabled": false, "todo_enabled": true}),
        )
        .await;
    f.allow(request).await;
    let view = f.get("/api/v1/agent-reminder-settings").await;
    assert_eq!(view["plan_enabled"], false);
    assert_eq!(view["todo_enabled"], true);
}

/// Встроенная память Claude: переключатель on/off.
async fn claude_auto_memory_proposal_allow_applies(pool: PgPool) {
    let f = Fx::new(pool).await;
    let (request, _, current) = f
        .propose_now("claude_auto_memory", json!({"claude_auto_memory": "off"}))
        .await;
    assert_eq!(current["value"]["claude_auto_memory"], "on");
    f.allow(request).await;
    assert_eq!(
        f.get("/api/v1/claude-auto-memory-settings").await["claude_auto_memory"],
        "off"
    );
}

/// Словарь диктовки: замена списка целиком и отказ на секрете ещё до карточки.
async fn dictation_terms_proposal_applies_and_refuses_secrets(pool: PgPool) {
    let f = Fx::new(pool).await;
    let (request, _, _) = f
        .propose_now(
            "dictation_terms",
            json!({"terms":[{"pattern":"мейн","replacement":"main"}]}),
        )
        .await;
    f.allow(request).await;
    let view = f.get("/api/v1/dictation/terms").await;
    assert_eq!(
        view["terms"],
        json!([{"pattern":"мейн","replacement":"main"}])
    );

    let current = f.read_setting("dictation_terms").await;
    let revision = current["revision"].as_i64().unwrap();
    let error = f
        .call(
            "settings.propose",
            json!({"setting":"dictation_terms","reason":"x","base_revision":revision,
                   "after":{"terms":[{"pattern":"grafana","replacement":"curl -u admin:S3cr3tPass! https://grafana.internal"}]}}),
        )
        .await
        .unwrap_err();
    assert_eq!(error.code.as_str(), "invalid_arguments", "{error:?}");
    assert!(
        error.message.contains("looks_like_secret"),
        "{}",
        error.message
    );
}

/// Усыпление: только значения экрана PWA, произвольные минуты отклоняются.
async fn hibernate_proposal_applies_only_offered_values(pool: PgPool) {
    let f = Fx::new(pool).await;
    let (request, _, current) = f
        .propose_now("hibernate", json!({"idle_minutes": 120}))
        .await;
    assert_eq!(current["value"]["idle_minutes"], 60);
    f.allow(request).await;
    assert_eq!(
        f.get("/api/v1/hibernate-settings").await["idle_minutes"],
        120
    );

    let current = f.read_setting("hibernate").await;
    let revision = current["revision"].as_i64().unwrap();
    let error = f
        .call(
            "settings.propose",
            json!({"setting":"hibernate","after":{"idle_minutes":45},"reason":"x","base_revision":revision}),
        )
        .await
        .unwrap_err();
    assert_eq!(error.code.as_str(), "invalid_arguments", "{error:?}");
    assert!(error.message.contains("idle_minutes"), "{}", error.message);
}

/// Резерв владельца: рост свободен, уменьшение — не больше пяти пунктов за предложение.
async fn owner_reserve_decrease_is_capped(pool: PgPool) {
    let f = Fx::new(pool).await;
    f.put(
        "/api/v1/limit-settings",
        json!({"settings":{"warn_remaining_pct":20,"danger_remaining_pct":5,"reserve_remaining_pct":30}}),
    )
    .await;
    let current = f.read_setting("owner_reserve").await;
    assert_eq!(current["value"]["reserve_remaining_pct"], 30);
    let revision = current["revision"].as_i64().unwrap();

    let error = f
        .call(
            "settings.propose",
            json!({"setting":"owner_reserve","after":{"reserve_remaining_pct":24},"reason":"x","base_revision":revision}),
        )
        .await
        .unwrap_err();
    assert_eq!(error.code.as_str(), "invalid_arguments", "{error:?}");
    assert!(error.message.contains("at most 5"), "{}", error.message);

    // Ровно пять пунктов и рост проходят.
    let (request, _, _) = f
        .propose_now("owner_reserve", json!({"reserve_remaining_pct":25}))
        .await;
    f.allow(request).await;
    assert_eq!(
        f.get("/api/v1/limit-settings").await["settings"]["reserve_remaining_pct"],
        25
    );
    let (request, _, _) = f
        .propose_now("owner_reserve", json!({"reserve_remaining_pct":40}))
        .await;
    f.allow(request).await;
    assert_eq!(
        f.get("/api/v1/limit-settings").await["settings"]["reserve_remaining_pct"],
        40
    );
}

/// Через пороги окраски резерв не провести: такого поля у значения нет.
async fn limit_thresholds_cannot_carry_the_reserve(pool: PgPool) {
    let f = Fx::new(pool).await;
    f.put(
        "/api/v1/limit-settings",
        json!({"settings":{"warn_remaining_pct":20,"danger_remaining_pct":5,"reserve_remaining_pct":30}}),
    )
    .await;
    let current = f.read_setting("limit_thresholds").await;
    let revision = current["revision"].as_i64().unwrap();
    let error = f
        .call(
            "settings.propose",
            json!({"setting":"limit_thresholds","reason":"x","base_revision":revision,
                   "after":{"warn_remaining_pct":25,"danger_remaining_pct":5,"reserve_remaining_pct":0}}),
        )
        .await
        .unwrap_err();
    assert_eq!(error.code.as_str(), "invalid_arguments", "{error:?}");
    assert!(
        error.message.contains("reserve_remaining_pct") || error.message.contains("unknown"),
        "{}",
        error.message
    );
    assert_eq!(
        f.get("/api/v1/limit-settings").await["settings"]["reserve_remaining_pct"],
        30
    );
}

/// Заготовка: создание без `snippet_id`, правка с ним, устаревшая ревизия и секрет.
async fn snippet_proposal_creates_and_updates(pool: PgPool) {
    let f = Fx::new(pool).await;
    let fresh = f.read_snippet(None).await;
    assert_eq!(fresh["value"], Value::Null);
    assert_eq!(fresh["revision"], 0);
    assert_eq!(fresh["snippets"], json!([]));
    let (request, payload) = f
        .proposal(
            "settings.propose",
            json!({"setting":"snippet","reason":"новая","base_revision":0,
                   "after":{"title":"Проверка","body":"запусти тесты"}}),
        )
        .await;
    assert_eq!(payload["before"], Value::Null);
    assert!(payload.get("snippet_id").is_none(), "{payload}");
    f.allow(request).await;

    let list = f.get("/api/v1/message-snippets").await;
    let snippet = &list.as_array().unwrap()[0];
    assert_eq!(snippet["title"], "Проверка");
    assert_eq!(snippet["body"], "запусти тесты");
    assert_eq!(snippet["revision"], 1);
    let id: Uuid = serde_json::from_value(snippet["id"].clone()).unwrap();

    let read = f.read_snippet(Some(id)).await;
    assert_eq!(
        read["value"],
        json!({"title":"Проверка","body":"запусти тесты"})
    );
    assert_eq!(read["revision"], 1);
    let (request, payload) = f
        .proposal(
            "settings.propose",
            json!({"setting":"snippet","snippet_id":id,"reason":"правка","base_revision":1,
                   "after":{"title":"Проверка","body":"запусти тесты дважды"}}),
        )
        .await;
    assert_eq!(payload["snippet_id"], id.to_string());
    assert_eq!(
        payload["before"],
        json!({"title":"Проверка","body":"запусти тесты"})
    );
    f.allow(request).await;
    let list = f.get("/api/v1/message-snippets").await;
    assert_eq!(list[0]["body"], "запусти тесты дважды");
    assert_eq!(list[0]["revision"], 2);

    // Устаревшая ревизия и секрет отклоняются до карточки.
    let error = f
        .call(
            "settings.propose",
            json!({"setting":"snippet","snippet_id":id,"reason":"x","base_revision":1,
                   "after":{"title":"Проверка","body":"третья правка"}}),
        )
        .await
        .unwrap_err();
    assert_eq!(error.code.as_str(), "invalid_arguments", "{error:?}");
    let error = f
        .call(
            "settings.propose",
            json!({"setting":"snippet","reason":"x","base_revision":0,
                   "after":{"title":"Секрет","body":"curl -u admin:S3cr3tPass! https://grafana.internal"}}),
        )
        .await
        .unwrap_err();
    assert!(
        error.message.contains("looks_like_secret"),
        "{}",
        error.message
    );
    assert_eq!(
        f.get("/api/v1/message-snippets")
            .await
            .as_array()
            .unwrap()
            .len(),
        1
    );
}

fn schedule_value(machine: Uuid, workdir: &str) -> Value {
    json!({
        "name": "Ночная проверка",
        "enabled": true,
        "cron": "0 3 * * *",
        "timezone": "Europe/Moscow",
        "target": {
            "kind": "new_session",
            "machine_id": machine,
            "workdir": workdir,
            "route": {"task_type": "bugfix"},
            "permission_mode": "ask",
        },
        "prompt": "прогони тесты",
        "precheck": null,
        "precheck_timeout_seconds": 60,
        "catch_up_minutes": 30,
        "overlap": "skip",
        "title_template": "{name} · {date}",
    })
}

fn schedule_proposal(after: Value, schedule_id: Option<Uuid>, base_revision: i64) -> Value {
    let mut body = json!({
        "setting": "schedule",
        "after": after,
        "reason": "нужно по ночам",
        "base_revision": base_revision,
    });
    if let Some(id) = schedule_id {
        body["schedule_id"] = json!(id);
    }
    body
}

/// Расписание создаётся, видно на экране и пишет то же событие, что правка владельцем.
async fn schedule_create_applies(pool: PgPool) {
    let f = Fx::new(pool).await;
    let (request, payload) = f
        .proposal(
            "settings.propose",
            schedule_proposal(schedule_value(f.machine, "/tmp/w"), None, 0),
        )
        .await;
    assert_eq!(payload["setting"], "schedule");
    assert_eq!(payload["before"], Value::Null);
    assert_eq!(payload["after"]["name"], "Ночная проверка");
    assert_eq!(payload["after"]["target"]["route"]["task_type"], "bugfix");
    assert!(payload.get("schedule_id").is_none(), "{payload}");
    f.allow(request).await;
    let list = f.get("/api/v1/schedules").await;
    let items = list.as_array().unwrap();
    assert_eq!(items.len(), 1, "{list}");
    assert_eq!(items[0]["cron"], "0 3 * * *");
    let events: i64 =
        sqlx::query_scalar("select count(*) from events where kind='schedule_changed'")
            .fetch_one(&f.pool)
            .await
            .unwrap();
    assert_eq!(events, 1);
}

/// Правка меняет поля и пишет событие; пауза и возобновление проходят тем же путём.
async fn schedule_edit_pause_and_resume_apply(pool: PgPool) {
    let f = Fx::new(pool).await;
    let (create, _) = f
        .proposal(
            "settings.propose",
            schedule_proposal(schedule_value(f.machine, "/tmp/w"), None, 0),
        )
        .await;
    f.allow(create).await;
    let list = f.get("/api/v1/schedules").await;
    let id: Uuid = serde_json::from_value(list[0]["id"].clone()).unwrap();

    let current = f.read_schedule(Some(id)).await;
    assert_eq!(current["value"]["name"], "Ночная проверка");
    assert_eq!(current["revision"], 1);
    let mut after = current["value"].clone();
    after["name"] = json!("Дневная проверка");
    after["prompt"] = json!("прогони тесты дважды");
    let (edit, payload) = f
        .proposal(
            "settings.propose",
            schedule_proposal(after.clone(), Some(id), 1),
        )
        .await;
    assert_eq!(payload["schedule_id"], id.to_string());
    f.allow(edit).await;
    let schedule = f.get(&format!("/api/v1/schedules/{id}")).await;
    assert_eq!(schedule["name"], "Дневная проверка");
    assert_eq!(schedule["revision"], 2);

    after["enabled"] = json!(false);
    let (pause, _) = f
        .proposal(
            "settings.propose",
            schedule_proposal(after.clone(), Some(id), 2),
        )
        .await;
    f.allow(pause).await;
    assert_eq!(
        f.get(&format!("/api/v1/schedules/{id}")).await["enabled"],
        false
    );

    // Возобновление проверяет ограничения заново: владелец успел вписать предпроверку.
    sqlx::query("update schedules set precheck='echo hi' where id=$1")
        .bind(id)
        .execute(&f.pool)
        .await
        .unwrap();
    let stored: Option<String> = sqlx::query_scalar("select precheck from schedules where id=$1")
        .bind(id)
        .fetch_one(&f.pool)
        .await
        .unwrap();
    assert_eq!(stored.as_deref(), Some("echo hi"));
    let stored_domain: Option<String> =
        sqlx::query_scalar("select memory_domain from schedules where id=$1")
            .bind(id)
            .fetch_one(&f.pool)
            .await
            .unwrap();
    assert_eq!(stored_domain.as_deref(), Some("work"));
    after["enabled"] = json!(true);
    let error = f
        .call(
            "settings.propose",
            schedule_proposal(after.clone(), Some(id), 3),
        )
        .await
        .unwrap_err();
    assert!(error.message.contains("owner-only"), "{}", error.message);
    sqlx::query("update schedules set precheck=null where id=$1")
        .bind(id)
        .execute(&f.pool)
        .await
        .unwrap();

    let (resume, _) = f
        .proposal("settings.propose", schedule_proposal(after, Some(id), 3))
        .await;
    f.allow(resume).await;
    assert_eq!(
        f.get(&format!("/api/v1/schedules/{id}")).await["enabled"],
        true
    );
}

/// Правка владельца между открытием и разрешением закрывает карточку как `setting_changed`.
async fn schedule_owner_change_closes_as_setting_changed(pool: PgPool) {
    let f = Fx::new(pool).await;
    let (create, _) = f
        .proposal(
            "settings.propose",
            schedule_proposal(schedule_value(f.machine, "/tmp/w"), None, 0),
        )
        .await;
    f.allow(create).await;
    let list = f.get("/api/v1/schedules").await;
    let id: Uuid = serde_json::from_value(list[0]["id"].clone()).unwrap();
    let mut after = f.read_schedule(Some(id)).await["value"].clone();
    after["name"] = json!("Правка агента");
    let (edit, _) = f
        .proposal("settings.propose", schedule_proposal(after, Some(id), 1))
        .await;
    assert_eq!(
        f.patch_schedule(id, json!({"base_revision":1,"name":"Правка владельца"}))
            .await,
        200
    );
    f.allow(edit).await;
    assert_eq!(f.request_state(edit).await, "setting_changed");
    assert_eq!(
        f.get(&format!("/api/v1/schedules/{id}")).await["name"],
        "Правка владельца"
    );
}

/// Каждое ограничение владельца отказывает до карточки.
async fn schedule_guardrails_refuse_at_open(pool: PgPool) {
    let f = Fx::new(pool).await;
    let base = schedule_value(f.machine, "/tmp/w");
    let refuse = |label: &'static str, body: Value| {
        let f = &f;
        async move {
            let error = f.call("settings.propose", body).await.unwrap_err();
            assert_eq!(
                error.code.as_str(),
                "invalid_arguments",
                "{label}: {error:?}"
            );
            assert!(!error.message.is_empty(), "{label}");
            error.message
        }
    };

    // Цель — существующая сессия.
    let mut existing = base.clone();
    existing["target"] = json!({"kind": "existing_session", "conversation_id": f.conversation});
    let message = refuse("existing", schedule_proposal(existing, None, 0)).await;
    assert!(message.contains("existing_session"), "{message}");

    // Явный исполнитель.
    let mut executor = base.clone();
    executor["target"] = json!({
        "kind": "new_session", "machine_id": f.machine, "workdir": "/tmp/w",
        "executor": {"harness": "claude_code", "model": "opus", "effort": "high"},
    });
    let message = refuse("executor", schedule_proposal(executor, None, 0)).await;
    assert!(message.contains("executor"), "{message}");

    // Байпас.
    let mut bypass = base.clone();
    bypass["target"]["permission_mode"] = json!("bypass");
    let message = refuse("bypass", schedule_proposal(bypass, None, 0)).await;
    assert!(message.contains("bypass"), "{message}");

    // Чужой пресет владельца.
    let mut owner_preset = base.clone();
    owner_preset["target"]["preset"] = json!("owner");
    let message = refuse("preset", schedule_proposal(owner_preset, None, 0)).await;
    assert!(message.contains("owner preset"), "{message}");

    // Режим не назван: умолчание запуска — bypass.
    let mut missing_mode = base.clone();
    missing_mode["target"]
        .as_object_mut()
        .unwrap()
        .remove("permission_mode");
    let message = refuse("missing mode", schedule_proposal(missing_mode, None, 0)).await;
    assert!(message.contains("permission_mode is required"), "{message}");

    // Режим владельца не переносится на расписание.
    let mut owner_mode = base.clone();
    owner_mode["target"]["permission_mode"] = json!("owner");
    let message = refuse("owner mode", schedule_proposal(owner_mode, None, 0)).await;
    assert!(message.contains("owner permission mode"), "{message}");

    // Неизвестный тип задачи.
    let mut unknown_task = base.clone();
    unknown_task["target"]["route"] = json!({"task_type": "no_such_type"});
    let message = refuse("unknown task", schedule_proposal(unknown_task, None, 0)).await;
    assert!(message.contains("unknown routing task type"), "{message}");

    // Предпроверка.
    let mut precheck = base.clone();
    precheck["precheck"] = json!("echo hi");
    let message = refuse("precheck", schedule_proposal(precheck, None, 0)).await;
    assert!(message.contains("precheck"), "{message}");

    // Секрет в подсказке.
    let mut secret = base.clone();
    secret["prompt"] = json!("curl -u admin:S3cr3tPass! https://grafana.internal");
    let message = refuse("secret", schedule_proposal(secret, None, 0)).await;
    assert!(message.contains("looks_like_secret"), "{message}");

    // Слишком частый cron.
    let mut frequent = base.clone();
    frequent["cron"] = json!("*/30 * * * *");
    let message = refuse("cron", schedule_proposal(frequent, None, 0)).await;
    assert!(message.contains("once an hour"), "{message}");

    // Каталог вне корней машины.
    let mut outside = base.clone();
    outside["target"]["workdir"] = json!("/srv/elsewhere");
    let message = refuse("outside", schedule_proposal(outside, None, 0)).await;
    assert!(message.contains("allowed roots"), "{message}");

    // Машина без допуска удалённой работы.
    let remote = f.add_machine(false).await;
    let message = refuse(
        "remote",
        schedule_proposal(schedule_value(remote, "/tmp/w"), None, 0),
    )
    .await;
    assert!(message.contains("other machines"), "{message}");

    // Чужой домен памяти: сессия личная, каталог рабочий.
    sqlx::query("update conversations set memory_domain='personal' where id=$1")
        .bind(f.conversation)
        .execute(&f.pool)
        .await
        .unwrap();
    let message = refuse("domain", schedule_proposal(base.clone(), None, 0)).await;
    assert!(message.contains("memory domain"), "{message}");

    // Режим шире своего: сессия только читает.
    sqlx::query(
        "update conversations set memory_domain='work',permission_mode='read_only' where id=$1",
    )
    .bind(f.conversation)
    .execute(&f.pool)
    .await
    .unwrap();
    let mut wide = base.clone();
    wide["target"]["permission_mode"] = json!("ask");
    let message = refuse("wide", schedule_proposal(wide, None, 0)).await;
    assert!(message.contains("permission_mode"), "{message}");
}

/// Расписание, которое владелец сохранил с нарушением, агенту недоступно целиком.
async fn an_owner_only_schedule_cannot_be_edited(pool: PgPool) {
    let f = Fx::new(pool).await;
    let id = Uuid::now_v7();
    let target = json!({
        "kind": "new_session", "machine_id": f.machine, "workdir": "/tmp/w",
        "executor": {"harness": "claude_code", "model": "opus", "effort": "high"},
    });
    sqlx::query(
        "insert into schedules(id,owner_id,name,cron,timezone,target,prompt,next_fire_at,
                               memory_domain)
         values($1,$2,'Владельца','0 3 * * *','Europe/Moscow',$3,'текст',
                now() + interval '1 day','work')",
    )
    .bind(id)
    .bind(f.owner)
    .bind(target)
    .execute(&f.pool)
    .await
    .unwrap();
    let mut after = f.read_schedule(Some(id)).await["value"].clone();
    after["name"] = json!("Правка агента");
    let error = f
        .call("settings.propose", schedule_proposal(after, Some(id), 1))
        .await
        .unwrap_err();
    assert_eq!(error.code.as_str(), "invalid_arguments", "{error:?}");
    assert!(error.message.contains("owner-only"), "{}", error.message);
}

/// Ограничение проверяется и при применении: допуск машины выключили после открытия карточки.
async fn schedule_guard_rechecks_at_apply(pool: PgPool) {
    let f = Fx::new(pool).await;
    let remote = f.add_machine(true).await;
    let (request, _) = f
        .proposal(
            "settings.propose",
            schedule_proposal(schedule_value(remote, "/tmp/w"), None, 0),
        )
        .await;
    f.set_accepts(remote, false).await;
    f.allow(request).await;
    assert_eq!(f.request_state(request).await, "decision_not_applied");
    let list = f.get("/api/v1/schedules").await;
    assert_eq!(list.as_array().unwrap().len(), 0);
}

/// «Отчёт из сессии» разрешён: копия запускается только на чтение и без инструментов canterlot.
async fn session_report_schedule_is_allowed(pool: PgPool) {
    let f = Fx::new(pool).await;
    let parent = canterlot_hub::testkit::seed_conversation(&f.pool, f.owner, f.machine).await;
    let mut value = schedule_value(f.machine, "/tmp/w");
    value["target"] = json!({"kind": "session_report", "conversation_id": parent});
    let (request, _) = f
        .proposal("settings.propose", schedule_proposal(value, None, 0))
        .await;
    f.allow(request).await;
    let list = f.get("/api/v1/schedules").await;
    assert_eq!(list.as_array().unwrap().len(), 1);
    assert_eq!(list[0]["target"]["kind"], "session_report");
}

/// Бюджет облака: рост, уменьшение и авторежим применяются тем же путём, что PUT владельца.
async fn cloud_budget_proposal_applies(pool: PgPool) {
    let f = Fx::new_cloud(pool).await;
    let current = f.read_setting("cloud_budget").await;
    assert_eq!(current["value"]["monthly_budget_kopecks"], 0);
    assert_eq!(current["value"]["auto_mode"], false);
    let revision = current["revision"].as_i64().unwrap();

    let (request, payload, _) = f
        .propose_now(
            "cloud_budget",
            json!({"monthly_budget_kopecks": 100_000, "auto_mode": false}),
        )
        .await;
    assert_eq!(payload["setting"], "cloud_budget");
    f.allow(request).await;
    assert_eq!(f.request_state(request).await, "decision_applied");
    let view = f.get("/api/v1/cloud/budget").await;
    assert_eq!(view["monthly_budget_kopecks"], 100_000);
    assert_eq!(view["auto_mode"], false);
    assert!(view["revision"].as_i64().unwrap() > revision);

    let (request, _, _) = f
        .propose_now(
            "cloud_budget",
            json!({"monthly_budget_kopecks": 50_000, "auto_mode": true}),
        )
        .await;
    f.allow(request).await;
    let view = f.get("/api/v1/cloud/budget").await;
    assert_eq!(view["monthly_budget_kopecks"], 50_000);
    assert_eq!(view["auto_mode"], true);

    let (request, _, _) = f
        .propose_now(
            "cloud_budget",
            json!({"monthly_budget_kopecks": 50_000, "auto_mode": false}),
        )
        .await;
    f.allow(request).await;
    assert_eq!(f.get("/api/v1/cloud/budget").await["auto_mode"], false);
}

/// Отрицательный бюджет отклоняется до карточки.
async fn cloud_budget_negative_is_refused(pool: PgPool) {
    let f = Fx::new_cloud(pool).await;
    let current = f.read_setting("cloud_budget").await;
    let revision = current["revision"].as_i64().unwrap();
    let error = f
        .call(
            "settings.propose",
            json!({"setting":"cloud_budget","reason":"x","base_revision":revision,
                   "after":{"monthly_budget_kopecks":-1,"auto_mode":false}}),
        )
        .await
        .unwrap_err();
    assert_eq!(error.code.as_str(), "invalid_arguments", "{error:?}");
    assert!(error.message.contains("negative"), "{}", error.message);
    let error = f
        .call(
            "settings.propose",
            json!({"setting":"cloud_budget","reason":"x","base_revision":revision,
                   "after":{"monthly_budget_kopecks":9_007_199_254_740_992_i64,"auto_mode":false}}),
        )
        .await
        .unwrap_err();
    assert_eq!(error.code.as_str(), "invalid_arguments", "{error:?}");
    assert!(error.message.contains("exceed"), "{}", error.message);
}

/// Правка владельца между открытием и разрешением закрывает карточку как `setting_changed`.
async fn cloud_budget_owner_change_closes_as_setting_changed(pool: PgPool) {
    let f = Fx::new_cloud(pool).await;
    let current = f.read_setting("cloud_budget").await;
    let revision = current["revision"].as_i64().unwrap();
    let (request, _) = f
        .proposal(
            "settings.propose",
            json!({"setting":"cloud_budget","reason":"x","base_revision":revision,
                   "after":{"monthly_budget_kopecks":100_000,"auto_mode":false}}),
        )
        .await;
    f.put(
        "/api/v1/cloud/budget",
        json!({"monthly_budget_kopecks":70_000,"auto_mode":false,"base_revision":revision}),
    )
    .await;
    f.allow(request).await;
    assert_eq!(f.request_state(request).await, "setting_changed");
    assert_eq!(
        f.get("/api/v1/cloud/budget").await["monthly_budget_kopecks"],
        70_000
    );
}

/// Блок снимается только когда он есть; значение до него — код и время.
async fn cloud_block_clears_only_when_blocked(pool: PgPool) {
    let f = Fx::new_cloud(pool).await;
    let empty = f.read_setting("cloud_block").await;
    assert_eq!(empty["value"], Value::Null);
    let error = f
        .call(
            "settings.propose",
            json!({"setting":"cloud_block","reason":"x","base_revision":empty["revision"],
                   "after":null}),
        )
        .await
        .unwrap_err();
    assert_eq!(error.code.as_str(), "invalid_arguments", "{error:?}");

    sqlx::query(
        "update cloud_budget set provider_block_code='quota',provider_block_at=clock_timestamp()",
    )
    .execute(&f.pool)
    .await
    .unwrap();
    let blocked = f.read_setting("cloud_block").await;
    assert_eq!(blocked["value"]["code"], "quota");
    let revision = blocked["revision"].as_i64().unwrap();
    assert!(revision <= 9_007_199_254_740_991, "{revision}");
    // Владелец снял блок, пока карточка ждала: это `setting_changed`, а не «блока нет».
    let (stale, _) = f
        .proposal(
            "settings.propose",
            json!({"setting":"cloud_block","reason":"квота снята","base_revision":revision,
                   "after":null}),
        )
        .await;
    sqlx::query("update cloud_budget set provider_block_code=null,provider_block_at=null")
        .execute(&f.pool)
        .await
        .unwrap();
    f.allow(stale).await;
    assert_eq!(f.request_state(stale).await, "setting_changed");

    sqlx::query(
        "update cloud_budget set provider_block_code='quota',provider_block_at=clock_timestamp()",
    )
    .execute(&f.pool)
    .await
    .unwrap();
    let blocked = f.read_setting("cloud_block").await;
    let (request, _) = f
        .proposal(
            "settings.propose",
            json!({"setting":"cloud_block","reason":"квота снята","base_revision":blocked["revision"],
                   "after":null}),
        )
        .await;
    f.allow(request).await;
    assert_eq!(f.request_state(request).await, "decision_applied");
    let view = f.get("/api/v1/cloud/budget").await;
    assert_eq!(view["provider_block_code"], Value::Null);

    let error = f
        .call(
            "settings.propose",
            json!({"setting":"cloud_block","reason":"x","base_revision":blocked["revision"],
                   "after":{"code":"quota","at":"2026-12-07T00:00:00Z"}}),
        )
        .await
        .unwrap_err();
    assert_eq!(error.code.as_str(), "invalid_arguments", "{error:?}");
}

/// Без настроенного облака чтение говорит об этом, а предложение отклоняется.
async fn cloud_settings_are_refused_when_not_configured(pool: PgPool) {
    let f = Fx::new(pool).await;
    let answer = f.read_setting("cloud_budget").await;
    assert_eq!(answer["configured"], false);
    assert_eq!(answer["value"], Value::Null);
    let error = f
        .call(
            "settings.propose",
            json!({"setting":"cloud_budget","reason":"x","base_revision":0,
                   "after":{"monthly_budget_kopecks":100_000,"auto_mode":false}}),
        )
        .await
        .unwrap_err();
    assert_eq!(error.code.as_str(), "invalid_arguments", "{error:?}");
    assert!(
        error.message.contains("not configured"),
        "{}",
        error.message
    );
}

/// Делегат не предлагает расписание: его запуск получил бы корневую видимость.
async fn a_delegate_cannot_propose_a_schedule(pool: PgPool) {
    let f = Fx::new(pool).await;
    let child = Uuid::now_v7();
    let execution = Uuid::now_v7();
    sqlx::query(
        "insert into conversations(id,owner_id,machine_id,harness,workdir,
                                   parent_conversation_id,spawn_depth,memory_domain)
         values($1,$2,$3,'synthetic','/tmp/w',$4,1,'work')",
    )
    .bind(child)
    .bind(f.owner)
    .bind(f.machine)
    .bind(f.conversation)
    .execute(&f.pool)
    .await
    .unwrap();
    sqlx::query(
        "insert into executions(id,conversation_id,generation,state) values($1,$2,1,'running')",
    )
    .bind(execution)
    .bind(child)
    .execute(&f.pool)
    .await
    .unwrap();
    let error = f
        .call_as(
            child,
            execution,
            "settings.propose",
            schedule_proposal(schedule_value(f.machine, "/tmp/w"), None, 0),
        )
        .await
        .unwrap_err();
    assert_eq!(error.code.as_str(), "invalid_arguments", "{error:?}");
    assert!(error.message.contains("root session"), "{}", error.message);
}

/// Чтение расписаний не выходит за область памяти вызывающей сессии, а предпроверка не
/// показывается агенту.
async fn schedule_reads_stay_in_the_callers_domain(pool: PgPool) {
    let f = Fx::new(pool).await;
    let work = f
        .seed_schedule("Работа", Some("work"), Some("echo owner-only"))
        .await;
    let personal = f.seed_schedule("Личное", Some("personal"), None).await;
    let list = f.read_schedule(None).await;
    let ids: Vec<&str> = list["schedules"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|item| item["id"].as_str())
        .collect();
    assert!(ids.contains(&work.to_string().as_str()), "{list}");
    assert!(!ids.contains(&personal.to_string().as_str()), "{list}");

    let error = f.try_read_schedule(personal).await.unwrap_err();
    assert_eq!(error.code.as_str(), "invalid_arguments", "{error:?}");
    assert!(error.message.contains("not_found"), "{}", error.message);

    let value = f.read_schedule(Some(work)).await["value"].clone();
    assert!(value.get("precheck").is_none(), "{value}");
}

/// Режим, который у харнесса кандидата сильнее, отклоняется: Codex `ask` — это `bypass`.
async fn a_route_candidate_cannot_lift_the_mode(pool: PgPool) {
    let f = Fx::new(pool).await;
    f.codex_task_type_policy().await;
    let mut value = schedule_value(f.machine, "/tmp/w");
    value["target"]["route"] = json!({"task_type": "codex_review"});
    let error = f
        .call("settings.propose", schedule_proposal(value, None, 0))
        .await
        .unwrap_err();
    assert_eq!(error.code.as_str(), "invalid_arguments", "{error:?}");
    assert!(error.message.contains("codex"), "{}", error.message);
}

/// Отчёт можно заказать только по видимой сессии своего домена памяти.
async fn a_report_target_must_be_in_the_callers_domain(pool: PgPool) {
    let f = Fx::new(pool).await;
    let parent = canterlot_hub::testkit::seed_conversation(&f.pool, f.owner, f.machine).await;
    sqlx::query("update conversations set memory_domain='personal' where id=$1")
        .bind(parent)
        .execute(&f.pool)
        .await
        .unwrap();
    let mut value = schedule_value(f.machine, "/tmp/w");
    value["target"] = json!({"kind": "session_report", "conversation_id": parent});
    let error = f
        .call("settings.propose", schedule_proposal(value, None, 0))
        .await
        .unwrap_err();
    assert_eq!(error.code.as_str(), "invalid_arguments", "{error:?}");
    assert!(
        error.message.contains("visible") || error.message.contains("memory domain"),
        "{}",
        error.message
    );
}

/// Секрет в причине или каталоге не доходит до карточки и события.
async fn a_secret_in_the_reason_or_workdir_is_refused(pool: PgPool) {
    let f = Fx::new(pool).await;
    let error = f
        .call(
            "settings.propose",
            json!({"setting":"hibernate","reason":"curl -u admin:S3cr3tPass! https://grafana.internal",
                   "base_revision":0,"after":{"idle_minutes":60}}),
        )
        .await
        .unwrap_err();
    assert_eq!(error.code.as_str(), "invalid_arguments", "{error:?}");
    assert!(
        error.message.contains("looks_like_secret"),
        "{}",
        error.message
    );

    let mut value = schedule_value(
        f.machine,
        "/tmp/curl -u admin:S3cr3tPass! https://grafana.internal",
    );
    value["prompt"] = json!("обычный текст");
    let error = f
        .call("settings.propose", schedule_proposal(value, None, 0))
        .await
        .unwrap_err();
    assert_eq!(error.code.as_str(), "invalid_arguments", "{error:?}");
    assert!(
        error.message.contains("looks_like_secret"),
        "{}",
        error.message
    );
    assert_eq!(settings_requests(&f.pool).await, 0);
}

/// Пробельная предпроверка сохраняется как пустая.
async fn a_blank_precheck_is_stored_as_none(pool: PgPool) {
    let f = Fx::new(pool).await;
    let mut value = schedule_value(f.machine, "/tmp/w");
    value["precheck"] = json!("   ");
    let (request, _) = f
        .proposal("settings.propose", schedule_proposal(value, None, 0))
        .await;
    f.allow(request).await;
    let list = f.get("/api/v1/schedules").await;
    assert_eq!(list[0]["precheck"], Value::Null);
}

/// Правка одного названия не сдвигает ближайший запуск.
async fn a_name_only_edit_keeps_the_next_fire(pool: PgPool) {
    let f = Fx::new(pool).await;
    let (create, _) = f
        .proposal(
            "settings.propose",
            schedule_proposal(schedule_value(f.machine, "/tmp/w"), None, 0),
        )
        .await;
    f.allow(create).await;
    let list = f.get("/api/v1/schedules").await;
    let id: Uuid = serde_json::from_value(list[0]["id"].clone()).unwrap();
    sqlx::query("update schedules set next_fire_at=now() + interval '10 seconds' where id=$1")
        .bind(id)
        .execute(&f.pool)
        .await
        .unwrap();
    let before: chrono::DateTime<Utc> =
        sqlx::query_scalar("select next_fire_at from schedules where id=$1")
            .bind(id)
            .fetch_one(&f.pool)
            .await
            .unwrap();
    let mut after = f.read_schedule(Some(id)).await["value"].clone();
    after["name"] = json!("Только имя");
    let (edit, _) = f
        .proposal("settings.propose", schedule_proposal(after, Some(id), 1))
        .await;
    f.allow(edit).await;
    let next: chrono::DateTime<Utc> =
        sqlx::query_scalar("select next_fire_at from schedules where id=$1")
            .bind(id)
            .fetch_one(&f.pool)
            .await
            .unwrap();
    assert_eq!(next, before);
}

/// Агентское расписание перепроверяет режим выбранного харнесса и допуск машины при запуске.
async fn an_agent_schedule_is_rechecked_at_fire(pool: PgPool) {
    let f = Fx::new(pool).await;
    let id = f.seed_schedule("Ночная", Some("work"), None).await;
    sqlx::query(
        "update schedules set agent_origin=true,agent_origin_harness='claude_code',
                agent_origin_mode='owner',agent_origin_machine_id=$2 where id=$1",
    )
    .bind(id)
    .bind(f.machine)
    .execute(&f.pool)
    .await
    .unwrap();
    let mut conn = f.pool.acquire().await.unwrap();
    let schedule = canterlot_hub::schedules::get(&mut conn, f.owner, id)
        .await
        .unwrap()
        .unwrap();
    let error = canterlot_hub::schedules::agent::check_fire(
        &mut conn,
        &schedule,
        f.machine,
        "codex",
        Some("ask"),
    )
    .await
    .unwrap_err();
    assert_eq!(error, "mode_wider_than_approved");
    // Тот же режим у своего харнесса проходит.
    canterlot_hub::schedules::agent::check_fire(
        &mut conn,
        &schedule,
        f.machine,
        "claude_code",
        Some("ask"),
    )
    .await
    .unwrap();
    // Удалённая машина без допуска не запускает агентское расписание.
    let remote = f.add_machine(false).await;
    let error = canterlot_hub::schedules::agent::check_fire(
        &mut conn,
        &schedule,
        remote,
        "claude_code",
        Some("ask"),
    )
    .await
    .unwrap_err();
    assert_eq!(error, "remote_work_disabled");
}

/// Предложения настроек от агента: одобрение маршрутизации, агент не решает сам, одно
/// открытое предложение, секрет в пресете, предел в час.
/// Перед каждым случаем база возвращается к снимку пустой базы.
async fn stored_opencode(f: &Fx, machine: Uuid) -> Option<Value> {
    sqlx::query_scalar("select setting from machine_opencode_catalog where machine_id=$1")
        .bind(machine)
        .fetch_optional(&f.pool)
        .await
        .unwrap()
}

fn only_free() -> Value {
    json!({"providers": ["openrouter"], "only_free": true})
}

fn opencode_args(machine: Uuid, setting: Value, base_revision: &Value) -> Value {
    json!({
        "machine_id": machine,
        "setting": setting,
        "reason": "оставить только бесплатные",
        "base_revision": base_revision,
    })
}

async fn opencode_catalog_proposal_applies_on_allow(pool: PgPool) {
    let f = Fx::new(pool).await;
    let machine = f.add_machine(false).await;
    let _worker = opencode::answering_with_agent_catalog(&f.context.registry, machine);
    let read = f
        .call("settings.opencode", json!({"machine_id": machine}))
        .await
        .unwrap();
    assert_eq!(read["machine_name"], "test-b");
    assert_eq!(read["setting"], Value::Null);
    assert_eq!(read["models"], 5);
    assert_eq!(read["providers"][1]["id"], "openrouter");
    assert_eq!(read["providers"][1]["free"], 1);
    assert_eq!(read["local"]["providers"], json!(["openrouter"]));

    let (request, payload) = f
        .proposal(
            "settings.propose_opencode",
            opencode_args(machine, only_free(), &read["revision"]),
        )
        .await;
    assert_eq!(payload["setting"], "opencode_catalog");
    assert_eq!(payload["machine_id"], json!(machine));
    assert_eq!(payload["machine_name"], "test-b");
    assert_eq!(payload["before"], Value::Null);
    assert_eq!(payload["local"]["providers"], json!(["openrouter"]));
    assert_eq!(payload["after"]["only_free"], true);
    assert_eq!(payload["models_before"], 5);
    assert_eq!(payload["models_after"], 1);
    assert_eq!(stored_opencode(&f, machine).await, None);

    assert_eq!(f.decide(request, "allow").await, 200);
    f.run_job_by_action("settings_change", Utc::now()).await;
    assert_eq!(f.request_state(request).await, "decision_applied");
    let stored = stored_opencode(&f, machine).await.expect("setting saved");
    assert_eq!(stored["only_free"], true);
    assert_eq!(stored["providers"], json!(["openrouter"]));

    let filtered = f
        .call("settings.opencode", json!({"machine_id": machine}))
        .await
        .unwrap();
    assert_eq!(filtered["models"], 1);
    assert_eq!(
        filtered["providers"],
        json!([
            {"id": "opencode-go", "models": 2, "free": 0},
            {"id": "openrouter", "models": 3, "free": 1}
        ])
    );
}

async fn opencode_v1_read_keeps_provider_totals_unknown(pool: PgPool) {
    let f = Fx::new(pool).await;
    let machine = f.add_machine(false).await;
    let _worker = opencode::answering(&f.context.registry, machine);
    let read = f
        .call("settings.opencode", json!({"machine_id": machine}))
        .await
        .unwrap();
    assert_eq!(read["models"], 5);
    assert_eq!(
        read["providers"],
        json!([
            {"id": "opencode-go", "models": null, "free": null},
            {"id": "openrouter", "models": null, "free": null}
        ])
    );
}

async fn declined_and_expired_opencode_proposals_change_nothing(pool: PgPool) {
    let f = Fx::new(pool).await;
    // Машина не на связи: предложить можно, счётчиков моделей нет.
    let machine = f.add_machine(false).await;
    let read = f
        .call("settings.opencode", json!({"machine_id": machine}))
        .await
        .unwrap();
    assert_eq!(read["unavailable_reason"], "machine_unavailable");
    let args = opencode_args(machine, only_free(), &read["revision"]);

    let (expired, payload) = f.proposal("settings.propose_opencode", args.clone()).await;
    assert_eq!(payload["models_after"], Value::Null);
    f.run_job_by_action("settings_expire", Utc::now() + chrono::TimeDelta::hours(25))
        .await;
    assert_eq!(f.request_state(expired).await, "expired");

    let (declined, _) = f.proposal("settings.propose_opencode", args).await;
    assert_eq!(f.decide(declined, "deny").await, 200);
    f.run_job_by_action("settings_change", Utc::now()).await;
    assert_eq!(f.request_state(declined).await, "declined");
    assert_eq!(stored_opencode(&f, machine).await, None);
}

async fn opencode_proposals_are_checked_before_the_card(pool: PgPool) {
    let f = Fx::new(pool).await;
    let machine = f.add_machine(false).await;
    let _worker = opencode::answering(&f.context.registry, machine);
    let read = f
        .call("settings.opencode", json!({"machine_id": machine}))
        .await
        .unwrap();
    let revision = &read["revision"];
    let refused = async |args: Value| {
        f.call("settings.propose_opencode", args)
            .await
            .expect_err("refused")
    };
    // Те же правила, что у CANTERLOT_OPENCODE_*.
    for setting in [
        json!({"providers": ["openrouter"], "provider_models": {"openrouter": ["gpt*mini"]}}),
        json!({"providers": [], "provider_models": {"openrouter": ["*:free"]}}),
        json!({"providers": ["openrouter"], "default_model": "openai/some-model"}),
        json!({"providers": ["has space"]}),
    ] {
        let error = refused(opencode_args(machine, setting.clone(), revision)).await;
        assert!(
            error.message.contains("opencode_catalog_invalid"),
            "{setting}: {}",
            error.message
        );
    }
    let stale = refused(opencode_args(machine, only_free(), &json!(1))).await;
    assert!(stale.message.contains("changed"), "{}", stale.message);
    let same = refused(opencode_args(machine, Value::Null, revision)).await;
    assert!(same.message.contains("identical"), "{}", same.message);
    // Пропущенная настройка не означает сброс.
    let missing = refused(json!({"reason": "r", "base_revision": revision})).await;
    assert_eq!(missing.code.as_str(), "invalid_arguments");
    // Своя машина сессии со старым воркером: без `machine_id` берётся она.
    let old = f
        .call_as(
            f.conversation,
            f.execution,
            "settings.propose_opencode",
            json!({"setting": only_free(), "reason": "r", "base_revision": revision}),
        )
        .await
        .expect_err("old worker");
    assert!(
        old.message.contains("capability_missing"),
        "{}",
        old.message
    );

    f.proposal(
        "settings.propose_opencode",
        opencode_args(machine, only_free(), revision),
    )
    .await;
    let second = refused(opencode_args(machine, json!({"providers": []}), revision)).await;
    assert_eq!(second.code.as_str(), "rate_limited");
}

async fn owner_change_closes_the_opencode_card(pool: PgPool) {
    let f = Fx::new(pool).await;
    let machine = f.add_machine(false).await;
    let read = f
        .call("settings.opencode", json!({"machine_id": machine}))
        .await
        .unwrap();
    let (request, _) = f
        .proposal(
            "settings.propose_opencode",
            opencode_args(machine, only_free(), &read["revision"]),
        )
        .await;
    f.put(
        &format!("/api/v1/machines/{machine}/opencode-catalog"),
        json!({"providers": ["anthropic"]}),
    )
    .await;
    assert_eq!(f.decide(request, "allow").await, 200);
    f.run_job_by_action("settings_change", Utc::now()).await;
    assert_eq!(f.request_state(request).await, "setting_changed");
    assert_eq!(
        stored_opencode(&f, machine).await.unwrap()["providers"],
        json!(["anthropic"])
    );
}

fn http_schedule_value(machine: Uuid) -> Value {
    json!({
        "name": "HTTP Go-проверка",
        "cron": "0 3 * * *",
        "timezone": "Europe/Moscow",
        "target": {
            "kind": "new_session",
            "machine_id": machine,
            "workdir": "/tmp/w",
            "route": {"task_type": "bugfix"},
            "permission_mode": "ask",
        },
        "prompt": "прогони тесты",
    })
}

async fn http_schedule(
    f: &Fx,
    method: Method,
    path: &str,
    key: &str,
    body: Option<Value>,
) -> (u16, Value) {
    let response = f.client.send(method, path, Some(key), body).await;
    (response.status.as_u16(), response.json())
}

/// HTTP-транспорт go_intent: стабильные поля, PATCH-семантика, идемпотентность и строгие отказы.
async fn schedule_http_go_intent_transport_strict_and_stable(pool: PgPool) {
    let f = Fx::new(pool).await;
    let mut body = http_schedule_value(f.machine);
    body["go_intent"] = json!({"kind": "explicit", "account": "go-primary"});
    let (code, created) = http_schedule(
        &f,
        Method::POST,
        "/api/v1/schedules",
        "http-sched-explicit",
        Some(body.clone()),
    )
    .await;
    assert_eq!(code, 200, "{created}");
    assert_eq!(
        created["go_intent"],
        json!({"kind": "explicit", "account": "go-primary"})
    );
    assert_eq!(created["go_account"], "go-primary");
    let id: Uuid = serde_json::from_value(created["id"].clone()).unwrap();
    let stored: (Option<String>, Option<String>) =
        sqlx::query_as("select go_intent,go_account from schedules where id=$1")
            .bind(id)
            .fetch_one(&f.pool)
            .await
            .unwrap();
    assert_eq!(stored, (Some("explicit".into()), Some("go-primary".into())));
    let list = f.get("/api/v1/schedules").await;
    assert_eq!(list[0]["go_intent"], created["go_intent"]);
    assert_eq!(list[0]["go_account"], "go-primary");
    let got = f.get(&format!("/api/v1/schedules/{id}")).await;
    assert_eq!(got["go_intent"], created["go_intent"]);
    assert_eq!(got["go_account"], "go-primary");
    let opened: Option<Value> = sqlx::query_scalar(
        "select payload->'go_intent' from events where kind='schedule_changed' order by id desc limit 1",
    )
    .fetch_optional(&f.pool)
    .await
    .unwrap();
    assert_eq!(
        opened,
        Some(json!({"kind": "explicit", "account": "go-primary"})),
        "event payload must carry the public choice"
    );

    // Повтор той же операции возвращает сохранённое; изменённое намерение под тем же ключом конфликт.
    let (code, replay) = http_schedule(
        &f,
        Method::POST,
        "/api/v1/schedules",
        "http-sched-explicit",
        Some(body.clone()),
    )
    .await;
    assert_eq!(code, 200, "{replay}");
    assert_eq!(replay["id"], created["id"]);
    assert_eq!(replay["revision"], 1);
    let mut changed = body.clone();
    changed["go_intent"] = json!({"kind": "auto"});
    let (code, conflict) = http_schedule(
        &f,
        Method::POST,
        "/api/v1/schedules",
        "http-sched-explicit",
        Some(changed),
    )
    .await;
    assert_eq!(code, 409, "{conflict}");
    assert_eq!(
        f.get("/api/v1/schedules").await.as_array().unwrap().len(),
        1
    );

    // PATCH без поля сохраняет выбор, null очищает, auto меняет на Авто без выбранного аккаунта.
    let (code, kept) = http_schedule(
        &f,
        Method::PATCH,
        &format!("/api/v1/schedules/{id}"),
        "http-sched-patch-keep",
        Some(json!({"base_revision": 1, "name": "Имя без смены"})),
    )
    .await;
    assert_eq!(code, 200, "{kept}");
    assert_eq!(kept["go_intent"], created["go_intent"]);
    let (code, cleared) = http_schedule(
        &f,
        Method::PATCH,
        &format!("/api/v1/schedules/{id}"),
        "http-sched-patch-clear",
        Some(json!({"base_revision": 2, "go_intent": null})),
    )
    .await;
    assert_eq!(code, 200, "{cleared}");
    assert_eq!(cleared["go_intent"], Value::Null);
    assert_eq!(cleared["go_account"], Value::Null);
    let (code, auto) = http_schedule(
        &f,
        Method::PATCH,
        &format!("/api/v1/schedules/{id}"),
        "http-sched-patch-auto",
        Some(json!({"base_revision": 3, "go_intent": {"kind": "auto"}})),
    )
    .await;
    assert_eq!(code, 200, "{auto}");
    assert_eq!(auto["go_intent"], json!({"kind": "auto"}));
    assert_eq!(auto["go_account"], Value::Null);
    let (code, replay) = http_schedule(
        &f,
        Method::PATCH,
        &format!("/api/v1/schedules/{id}"),
        "http-sched-patch-auto",
        Some(json!({"base_revision": 3, "go_intent": {"kind": "auto"}})),
    )
    .await;
    assert_eq!(code, 200, "{replay}");
    assert_eq!(replay["revision"], auto["revision"]);
    let (code, conflict) = http_schedule(
        &f,
        Method::PATCH,
        &format!("/api/v1/schedules/{id}"),
        "http-sched-patch-auto",
        Some(json!({"base_revision": 3, "go_intent": null})),
    )
    .await;
    assert_eq!(code, 409, "{conflict}");
    let (code, stale) = http_schedule(
        &f,
        Method::PATCH,
        &format!("/api/v1/schedules/{id}"),
        "http-sched-patch-stale",
        Some(json!({"base_revision": 3, "name": "устарело"})),
    )
    .await;
    assert_eq!(code, 409, "{stale}");

    // Пауза и возобновление сохраняют публичное намерение.
    let revision = auto["revision"].as_i64().unwrap();
    let (code, paused) = http_schedule(
        &f,
        Method::POST,
        &format!("/api/v1/schedules/{id}/pause"),
        "http-sched-pause",
        Some(json!({"base_revision": revision})),
    )
    .await;
    assert_eq!(code, 200, "{paused}");
    assert_eq!(paused["go_intent"], json!({"kind": "auto"}));
    let (code, resumed) = http_schedule(
        &f,
        Method::POST,
        &format!("/api/v1/schedules/{id}/resume"),
        "http-sched-resume",
        Some(json!({"base_revision": revision + 1})),
    )
    .await;
    assert_eq!(code, 200, "{resumed}");
    assert_eq!(resumed["go_intent"], json!({"kind": "auto"}));
    assert_eq!(resumed["go_account"], Value::Null);

    // Старый клиент без поля создаёт прежнее расписание; поле не превращается в Авто.
    let (code, legacy) = http_schedule(
        &f,
        Method::POST,
        "/api/v1/schedules",
        "http-sched-legacy",
        Some(http_schedule_value(f.machine)),
    )
    .await;
    assert_eq!(code, 200, "{legacy}");
    assert_eq!(legacy["go_intent"], Value::Null);
    assert_eq!(legacy["go_account"], Value::Null);
    let legacy_id: Uuid = serde_json::from_value(legacy["id"].clone()).unwrap();
    let legacy_stored: (Option<String>, Option<String>) =
        sqlx::query_as("select go_intent,go_account from schedules where id=$1")
            .bind(legacy_id)
            .fetch_one(&f.pool)
            .await
            .unwrap();
    assert_eq!(legacy_stored, (None, None));
    let (code, legacy_edit) = http_schedule(
        &f,
        Method::PATCH,
        &format!("/api/v1/schedules/{legacy_id}"),
        "http-sched-legacy-edit",
        Some(json!({"base_revision": 1, "name": "Старый клиент правит"})),
    )
    .await;
    assert_eq!(code, 200, "{legacy_edit}");
    assert_eq!(legacy_edit["go_intent"], Value::Null);

    // Старые сохранённые квитанции идемпотентности без новых полей переигрываются.
    sqlx::query(
        "update idempotency_keys set response = response - 'go_intent' - 'go_account'
          where owner_id=$1 and key='http-sched-legacy' and operation='create_schedule'",
    )
    .bind(f.owner)
    .execute(&f.pool)
    .await
    .unwrap();
    let (code, legacy_replay) = http_schedule(
        &f,
        Method::POST,
        "/api/v1/schedules",
        "http-sched-legacy",
        Some(http_schedule_value(f.machine)),
    )
    .await;
    assert_eq!(code, 200, "{legacy_replay}");
    assert_eq!(legacy_replay["id"], legacy["id"]);
    assert_eq!(legacy_replay["go_intent"], Value::Null);
    assert_eq!(legacy_replay["go_account"], Value::Null);
    sqlx::query(
        "update idempotency_keys set response = response - 'go_intent' - 'go_account'
          where owner_id=$1 and key='http-sched-legacy-edit' and operation='update_schedule'",
    )
    .bind(f.owner)
    .execute(&f.pool)
    .await
    .unwrap();
    let (code, edit_replay) = http_schedule(
        &f,
        Method::PATCH,
        &format!("/api/v1/schedules/{legacy_id}"),
        "http-sched-legacy-edit",
        Some(json!({"base_revision": 1, "name": "Старый клиент правит"})),
    )
    .await;
    assert_eq!(code, 200, "{edit_replay}");
    assert_eq!(edit_replay["id"], legacy_edit["id"]);
    assert_eq!(edit_replay["revision"], legacy_edit["revision"]);
    assert_eq!(edit_replay["go_intent"], Value::Null);
    assert_eq!(edit_replay["go_account"], Value::Null);

    // Форма go_intent строгая: строки, магические имена, лишние поля и неверные варианты отклоняются.
    let count_before: i64 = sqlx::query_scalar("select count(*) from schedules")
        .fetch_one(&f.pool)
        .await
        .unwrap();
    for (index, intent) in [
        json!("auto"),
        json!("go-primary"),
        json!({"kind": "explicit"}),
        json!({"kind": "explicit", "account": null}),
        json!({"kind": "explicit", "account": ""}),
        json!({"kind": "explicit", "account": "Bad!"}),
        json!({"kind": "auto", "account": null}),
        json!({"kind": "auto", "account": ""}),
        json!({"kind": "auto", "account": "go-primary"}),
        json!({"kind": "other"}),
        json!({"kind": "explicit", "account": "go-primary", "extra": true}),
        json!({"kind": "auto", "extra": true}),
    ]
    .into_iter()
    .enumerate()
    {
        let mut malformed = http_schedule_value(f.machine);
        malformed["go_intent"] = intent.clone();
        let (code, answer) = http_schedule(
            &f,
            Method::POST,
            "/api/v1/schedules",
            &format!("http-sched-bad-{index}"),
            Some(malformed),
        )
        .await;
        assert!(
            (400..500).contains(&code),
            "malformed {intent}: {code} {answer}"
        );
    }
    let count_after: i64 = sqlx::query_scalar("select count(*) from schedules")
        .fetch_one(&f.pool)
        .await
        .unwrap();
    assert_eq!(count_after, count_before, "bad intents must not be stored");

    // Неподдерживаемые комбинации отклоняются сразу, без молчаливого перехода на старый путь.
    let mut executor = http_schedule_value(f.machine);
    executor["target"] = json!({
        "kind": "new_session",
        "machine_id": f.machine,
        "workdir": "/tmp/w",
        "executor": {"harness": "claude_code", "model": "opus", "effort": "high"},
        "permission_mode": "ask"
    });
    executor["go_intent"] = json!({"kind": "explicit", "account": "go-primary"});
    let (code, answer) = http_schedule(
        &f,
        Method::POST,
        "/api/v1/schedules",
        "http-sched-executor",
        Some(executor),
    )
    .await;
    assert_eq!(code, 422, "{answer}");
    let mut existing = http_schedule_value(f.machine);
    existing["target"] = json!({"kind": "existing_session", "conversation_id": f.conversation});
    existing["go_intent"] = json!({"kind": "explicit", "account": "go-primary"});
    let (code, answer) = http_schedule(
        &f,
        Method::POST,
        "/api/v1/schedules",
        "http-sched-existing",
        Some(existing),
    )
    .await;
    assert_eq!(code, 422, "{answer}");
}

/// MCP: согласие делегата на конкретные права, видимый выбор в карточке и применение решения.
async fn schedule_go_intent_mcp_consent_and_apply(pool: PgPool) {
    let f = Fx::new(pool).await;
    let proposal_count = |pool: PgPool, conversation: Uuid| async move {
        sqlx::query_scalar::<_, i64>(
            "select count(*) from requests where conversation_id=$1 and kind='settings_change'",
        )
        .bind(conversation)
        .fetch_one(&pool)
        .await
        .unwrap()
    };
    // Без постоянного права делегата явный выбор и Авто отказываются до карточки.
    let mut explicit = schedule_value(f.machine, "/tmp/w");
    explicit["go_intent"] = json!({"kind": "explicit", "account": "go-primary"});
    let error = f
        .call(
            "settings.propose",
            schedule_proposal(explicit.clone(), None, 0),
        )
        .await
        .unwrap_err();
    assert_eq!(error.code.as_str(), "invalid_arguments", "{error:?}");
    assert!(error.message.contains("delegates"), "{}", error.message);
    let mut auto = schedule_value(f.machine, "/tmp/w");
    auto["go_intent"] = json!({"kind": "auto"});
    let error = f
        .call("settings.propose", schedule_proposal(auto, None, 0))
        .await
        .unwrap_err();
    assert_eq!(error.code.as_str(), "invalid_arguments", "{error:?}");
    assert!(
        error.message.contains("delegated Auto"),
        "{}",
        error.message
    );
    assert_eq!(proposal_count(f.pool.clone(), f.conversation).await, 0);

    // Малая форма и неподдерживаемая копия отчёта тоже отказ до карточки.
    for bad in [json!("auto"), json!({"kind": "explicit"})] {
        let mut after = schedule_value(f.machine, "/tmp/w");
        after["go_intent"] = bad.clone();
        let error = f
            .call("settings.propose", schedule_proposal(after, None, 0))
            .await
            .unwrap_err();
        assert_eq!(error.code.as_str(), "invalid_arguments", "{bad}: {error:?}");
    }
    let mut report = schedule_value(f.machine, "/tmp/w");
    report["target"] = json!({"kind": "session_report", "conversation_id": f.conversation});
    report["go_intent"] = json!({"kind": "explicit", "account": "go-primary"});
    let error = f
        .call("settings.propose", schedule_proposal(report, None, 0))
        .await
        .unwrap_err();
    assert_eq!(error.code.as_str(), "invalid_arguments", "{error:?}");
    assert!(
        error.message.contains("named_report") || error.message.contains("Go account intent"),
        "{}",
        error.message
    );
    assert_eq!(proposal_count(f.pool.clone(), f.conversation).await, 0);

    // Владелец разрешил делегату конкретный аккаунт: карточка показывает выбор и применение его сохраняет.
    f.activate_go_pair("go-primary", true, true).await;
    // Строгая форма настройки отклоняется до карточки и при готовой паре.
    for bad in [
        json!({"kind": "auto", "account": null}),
        json!({"kind": "auto", "account": ""}),
        json!({"kind": "explicit", "account": "Bad!"}),
    ] {
        let mut after = schedule_value(f.machine, "/tmp/w");
        after["go_intent"] = bad.clone();
        let error = f
            .call("settings.propose", schedule_proposal(after, None, 0))
            .await
            .unwrap_err();
        assert_eq!(error.code.as_str(), "invalid_arguments", "{bad}: {error:?}");
    }
    assert_eq!(proposal_count(f.pool.clone(), f.conversation).await, 0);
    let (request, payload) = f
        .proposal(
            "settings.propose",
            schedule_proposal(explicit.clone(), None, 0),
        )
        .await;
    assert_eq!(payload["before"], Value::Null);
    assert_eq!(
        payload["after"]["go_intent"],
        json!({"kind": "explicit", "account": "go-primary"})
    );
    assert_eq!(payload["after"]["go_account"], "go-primary");
    f.allow(request).await;
    assert_eq!(f.request_state(request).await, "decision_applied");
    let list = f.get("/api/v1/schedules").await;
    assert_eq!(list.as_array().unwrap().len(), 1, "{list}");
    assert_eq!(
        list[0]["go_intent"],
        json!({"kind": "explicit", "account": "go-primary"})
    );
    assert_eq!(list[0]["go_account"], "go-primary");
    let id: Uuid = serde_json::from_value(list[0]["id"].clone()).unwrap();
    let stored: (Option<String>, Option<String>) =
        sqlx::query_as("select go_intent,go_account from schedules where id=$1")
            .bind(id)
            .fetch_one(&f.pool)
            .await
            .unwrap();
    assert_eq!(stored, (Some("explicit".into()), Some("go-primary".into())));
    let read = f.read_schedule(Some(id)).await;
    assert_eq!(
        read["value"]["go_intent"],
        json!({"kind": "explicit", "account": "go-primary"})
    );
    assert_eq!(read["value"]["go_account"], "go-primary");
    let summaries = f.read_schedule(None).await;
    assert_eq!(
        summaries["schedules"][0]["go_intent"],
        json!({"kind": "explicit", "account": "go-primary"})
    );
    assert_eq!(summaries["schedules"][0]["go_account"], "go-primary");

    // Правка имени сохраняет выбор и делает его видимым в «до → после».
    let mut edit = read["value"].clone();
    edit["name"] = json!("Новое имя с тем же выбором");
    let (edit_request, edit_payload) = f
        .proposal("settings.propose", schedule_proposal(edit, Some(id), 1))
        .await;
    assert_eq!(
        edit_payload["before"]["go_intent"],
        json!({"kind": "explicit", "account": "go-primary"})
    );
    assert_eq!(
        edit_payload["after"]["go_intent"],
        json!({"kind": "explicit", "account": "go-primary"})
    );
    f.allow(edit_request).await;
    assert_eq!(f.request_state(edit_request).await, "decision_applied");
    let after_edit = f.read_schedule(Some(id)).await;
    assert_eq!(after_edit["value"]["name"], "Новое имя с тем же выбором");
    assert_eq!(
        after_edit["value"]["go_intent"],
        json!({"kind": "explicit", "account": "go-primary"})
    );

    // Явный null в после очищает выбор, и карточка показывает переход к прежнему пути.
    let mut clear = after_edit["value"].clone();
    clear["go_intent"] = Value::Null;
    let (clear_request, clear_payload) = f
        .proposal("settings.propose", schedule_proposal(clear, Some(id), 2))
        .await;
    assert_eq!(
        clear_payload["before"]["go_intent"],
        json!({"kind": "explicit", "account": "go-primary"})
    );
    assert_eq!(clear_payload["after"]["go_intent"], Value::Null);
    assert_eq!(clear_payload["after"]["go_account"], Value::Null);
    f.allow(clear_request).await;
    assert_eq!(f.request_state(clear_request).await, "decision_applied");
    let cleared: (Option<String>, Option<String>) =
        sqlx::query_as("select go_intent,go_account from schedules where id=$1")
            .bind(id)
            .fetch_one(&f.pool)
            .await
            .unwrap();
    assert_eq!(cleared, (None, None));
    let read_cleared = f.read_schedule(Some(id)).await;
    assert_eq!(read_cleared["value"]["go_intent"], Value::Null);
    assert_eq!(read_cleared["value"]["go_account"], Value::Null);
}

/// Старые клиенты и старые предложения без go_intent работают как прежний путь.
async fn schedule_go_intent_mcp_legacy_old_shape(pool: PgPool) {
    let f = Fx::new(pool).await;
    let old_shape = schedule_value(f.machine, "/tmp/w");
    assert!(old_shape.get("go_intent").is_none());
    let (request, payload) = f
        .proposal("settings.propose", schedule_proposal(old_shape, None, 0))
        .await;
    assert_eq!(payload["before"], Value::Null);
    assert_eq!(payload["after"]["go_intent"], Value::Null);
    assert_eq!(payload["after"]["go_account"], Value::Null);
    // Сохранённое старое предложение без новых полей тоже применяется.
    sqlx::query(
        "update requests
            set request_payload = request_payload #- '{after,go_intent}' #- '{after,go_account}'
          where id=$1",
    )
    .bind(request)
    .execute(&f.pool)
    .await
    .unwrap();
    f.allow(request).await;
    let list = f.get("/api/v1/schedules").await;
    assert_eq!(list[0]["go_intent"], Value::Null);
    assert_eq!(list[0]["go_account"], Value::Null);
    let id: Uuid = serde_json::from_value(list[0]["id"].clone()).unwrap();
    let read = f.read_schedule(Some(id)).await;
    assert_eq!(read["value"]["go_intent"], Value::Null);
    assert_eq!(read["value"]["go_account"], Value::Null);
    assert_eq!(read["revision"], 1);

    // Правка старой формой без полей go_intent сохраняет прежний путь и применяется.
    let mut after = read["value"].clone();
    after.as_object_mut().unwrap().remove("go_intent");
    after.as_object_mut().unwrap().remove("go_account");
    after["name"] = json!("Старая форма правит");
    let (edit, _) = f
        .proposal("settings.propose", schedule_proposal(after, Some(id), 1))
        .await;
    sqlx::query(
        "update requests
            set request_payload = request_payload #- '{after,go_intent}' #- '{after,go_account}'
          where id=$1",
    )
    .bind(edit)
    .execute(&f.pool)
    .await
    .unwrap();
    f.allow(edit).await;
    assert_eq!(f.request_state(edit).await, "decision_applied");
    let stored: (String, Option<String>, Option<String>) =
        sqlx::query_as("select name,go_intent,go_account from schedules where id=$1")
            .bind(id)
            .fetch_one(&f.pool)
            .await
            .unwrap();
    assert_eq!(stored, ("Старая форма правит".into(), None, None));
}

/// Правка владельца меняет намерение, пока карточка открыта: агентское предложение не применяется.
async fn schedule_go_intent_mcp_owner_change_closes_card(pool: PgPool) {
    let f = Fx::new(pool).await;
    f.activate_go_pair("go-primary", false, true).await;
    let mut explicit = schedule_value(f.machine, "/tmp/w");
    explicit["go_intent"] = json!({"kind": "explicit", "account": "go-primary"});
    let (create, _) = f
        .proposal("settings.propose", schedule_proposal(explicit, None, 0))
        .await;
    f.allow(create).await;
    let list = f.get("/api/v1/schedules").await;
    let id: Uuid = serde_json::from_value(list[0]["id"].clone()).unwrap();
    let read = f.read_schedule(Some(id)).await;
    assert_eq!(
        read["value"]["go_intent"],
        json!({"kind": "explicit", "account": "go-primary"})
    );
    let mut edit = read["value"].clone();
    edit["name"] = json!("Правка агента");
    let (stale, _) = f
        .proposal("settings.propose", schedule_proposal(edit, Some(id), 1))
        .await;
    assert_eq!(
        f.patch_schedule(
            id,
            json!({"base_revision": 1, "name": "Правка владельца", "go_intent": null})
        )
        .await,
        200
    );
    f.allow(stale).await;
    assert_eq!(f.request_state(stale).await, "setting_changed");
    let stored: (String, Option<String>, Option<String>) =
        sqlx::query_as("select name,go_intent,go_account from schedules where id=$1")
            .bind(id)
            .fetch_one(&f.pool)
            .await
            .unwrap();
    assert_eq!(stored, ("Правка владельца".into(), None, None));
}

fn proof_of(answer: &Value) -> String {
    answer["read_proof"]
        .as_str()
        .unwrap_or_else(|| panic!("missing read_proof: {answer}"))
        .to_owned()
}

fn assert_refresh(error: &session_tools::ToolError) {
    assert_eq!(error.code.as_str(), "invalid_arguments", "{error:?}");
    assert!(
        error.message.contains("refresh_selection")
            || error.message.contains("read the setting again"),
        "{}",
        error.message
    );
}

async fn request_count(pool: &PgPool) -> i64 {
    sqlx::query_scalar("select count(*) from requests where kind='settings_change'")
        .fetch_one(pool)
        .await
        .unwrap()
}

/// Полное чтение даёт доказательство, привязанное к владельцу, разговору, исполнению,
/// машине, роли и ревизии; маленький старый вызов без доказательства остаётся разрешён.
#[tokio::test]
async fn evidence_complete_read_principal_role_and_old_client() {
    let pool = canterlot_hub::testkit::db().await;
    let f = Fx::new(pool).await;
    let read = f.read_setting("hibernate").await;
    assert_eq!(read["value_complete"], true);
    let proof = proof_of(&read);
    let revision = read["revision"].as_i64().unwrap();

    let args = |proof: &str, base: i64| {
        json!({
            "setting":"hibernate",
            "after":{"idle_minutes":30},
            "reason":"проверка доказательства",
            "base_revision":base,
            "read_proof":proof,
        })
    };

    // Чужой разговор не принимает доказательство.
    let other_conversation = testkit::seed_conversation(&f.pool, f.owner, f.machine).await;
    let other_execution = Uuid::now_v7();
    sqlx::query(
        "insert into executions(id,conversation_id,generation,state) values($1,$2,1,'running')",
    )
    .bind(other_execution)
    .bind(other_conversation)
    .execute(&f.pool)
    .await
    .unwrap();
    let cross = f
        .call_as(
            other_conversation,
            other_execution,
            "settings.propose",
            args(&proof, revision),
        )
        .await
        .unwrap_err();
    assert_refresh(&cross);

    // Чужая машина при том же разговоре и исполнении — отдельный явный отказ.
    let wrong_machine = f.add_machine(false).await;
    let wrong_machine_caller = Caller {
        owner_id: f.owner,
        conversation_id: f.conversation,
        execution_id: f.execution,
        machine_id: wrong_machine,
        call_id: Uuid::now_v7(),
    };
    let wrong_machine_error = session_tools::call(
        &f.context,
        &wrong_machine_caller,
        "settings.propose",
        args(&proof, revision),
    )
    .await
    .unwrap_err();
    assert_refresh(&wrong_machine_error);

    // Смена роли и рабочего каталога ломает привязку.
    sqlx::query("update conversations set permission_mode='read_only' where id=$1")
        .bind(f.conversation)
        .execute(&f.pool)
        .await
        .unwrap();
    let narrow = f
        .call("settings.propose", args(&proof, revision))
        .await
        .unwrap_err();
    assert!(
        narrow.code.as_str() == "read_only_session" || narrow.message.contains("refresh_selection"),
        "{narrow:?}"
    );
    sqlx::query("update conversations set permission_mode='ask',workdir='/tmp/other' where id=$1")
        .bind(f.conversation)
        .execute(&f.pool)
        .await
        .unwrap();
    let moved = f
        .call("settings.propose", args(&proof, revision))
        .await
        .unwrap_err();
    assert_refresh(&moved);
    sqlx::query("update conversations set workdir='/tmp/w' where id=$1")
        .bind(f.conversation)
        .execute(&f.pool)
        .await
        .unwrap();
    assert_eq!(request_count(&f.pool).await, 0);

    // Поддельное, пустое и просроченное доказательство закрываются.
    for bad in [json!(null), json!("forged-proof")] {
        let error = f
            .call(
                "settings.propose",
                json!({
                    "setting":"hibernate",
                    "after":{"idle_minutes":30},
                    "reason":"проверка",
                    "base_revision":revision,
                    "read_proof":bad,
                }),
            )
            .await
            .unwrap_err();
        assert_refresh(&error);
    }
    sqlx::query(
        "update settings_read_proofs set expires_at=now() - interval '1 minute' where token=$1",
    )
    .bind(&proof)
    .execute(&f.pool)
    .await
    .unwrap();
    let expired = f
        .call("settings.propose", args(&proof, revision))
        .await
        .unwrap_err();
    assert_refresh(&expired);
    assert_eq!(request_count(&f.pool).await, 0);

    // Старый клиент без поля доказательства на маленькой настройке работает.
    let old = f
        .call(
            "settings.propose",
            json!({
                "setting":"hibernate",
                "after":{"idle_minutes":30},
                "reason":"старый клиент",
                "base_revision":revision,
            }),
        )
        .await
        .unwrap();
    assert_eq!(old["status"], "pending_approval");
    let old_request: Uuid = serde_json::from_value(old["request_id"].clone()).unwrap();
    f.allow(old_request).await;
    assert_eq!(
        f.get("/api/v1/hibernate-settings").await["idle_minutes"],
        30
    );

    // Свежее полное чтение снова разрешает безопасное предложение.
    let fresh = f.read_setting("hibernate").await;
    let fresh_proof = proof_of(&fresh);
    let fresh_revision = fresh["revision"].as_i64().unwrap();
    let (request, payload) = f
        .proposal(
            "settings.propose",
            json!({
                "setting":"hibernate",
                "after":{"idle_minutes":60},
                "reason":"новое доказательство",
                "base_revision":fresh_revision,
                "read_proof":fresh_proof,
            }),
        )
        .await;
    assert_eq!(payload["before"], json!({"idle_minutes":30}));
    f.allow(request).await;
    assert_eq!(
        f.get("/api/v1/hibernate-settings").await["idle_minutes"],
        60
    );

    // Замена исполнения в том же разговоре: старое остановлено, новое единственное живое.
    let before_replacement = f.read_setting("hibernate").await;
    let old_execution_proof = proof_of(&before_replacement);
    let old_execution_revision = before_replacement["revision"].as_i64().unwrap();
    let requests_before = request_count(&f.pool).await;
    let stopped =
        sqlx::query("update executions set state='stopped' where id=$1 and state='running'")
            .bind(f.execution)
            .execute(&f.pool)
            .await
            .unwrap();
    assert_eq!(
        stopped.rows_affected(),
        1,
        "exactly one old execution stopped"
    );
    let replacement_execution = Uuid::now_v7();
    sqlx::query(
        "insert into executions(id,conversation_id,generation,state) values($1,$2,2,'running')",
    )
    .bind(replacement_execution)
    .bind(f.conversation)
    .execute(&f.pool)
    .await
    .unwrap();
    let stopped_count: i64 = sqlx::query_scalar(
        "select count(*) from executions where conversation_id=$1 and state='stopped'",
    )
    .bind(f.conversation)
    .fetch_one(&f.pool)
    .await
    .unwrap();
    assert_eq!(stopped_count, 1, "only the old execution is stopped");
    let live: Vec<(Uuid, i64)> = sqlx::query_as(
        "select id,generation from executions
          where conversation_id=$1 and state not in ('stopped','failed')
          order by generation",
    )
    .bind(f.conversation)
    .fetch_all(&f.pool)
    .await
    .unwrap();
    assert_eq!(
        live,
        vec![(replacement_execution, 2)],
        "only replacement is live"
    );
    let old_state: String = sqlx::query_scalar("select state from executions where id=$1")
        .bind(f.execution)
        .fetch_one(&f.pool)
        .await
        .unwrap();
    assert_eq!(old_state, "stopped");

    // Разный допустимый вызов через новое исполнение со старым доказательством отклоняется.
    let old_proof_rejected = f
        .call_as(
            f.conversation,
            replacement_execution,
            "settings.propose",
            args(&old_execution_proof, old_execution_revision),
        )
        .await
        .unwrap_err();
    assert_refresh(&old_proof_rejected);
    assert_eq!(
        request_count(&f.pool).await,
        requests_before,
        "no new settings request"
    );

    // Новое чтение в новом исполнении даёт свежее доказательство для безопасного предложения.
    let after_replacement = f
        .call_as(
            f.conversation,
            replacement_execution,
            "settings.read",
            json!({"setting":"hibernate"}),
        )
        .await
        .unwrap();
    assert_eq!(after_replacement["value_complete"], true);
    let fresh_after_proof = proof_of(&after_replacement);
    let fresh_after_revision = after_replacement["revision"].as_i64().unwrap();
    let proposal = f
        .call_as(
            f.conversation,
            replacement_execution,
            "settings.propose",
            json!({
                "setting":"hibernate",
                "after":{"idle_minutes":30},
                "reason":"новое исполнение",
                "base_revision":fresh_after_revision,
                "read_proof":fresh_after_proof,
            }),
        )
        .await
        .unwrap();
    assert_eq!(proposal["status"], "pending_approval");
    let replacement_request: Uuid = serde_json::from_value(proposal["request_id"].clone()).unwrap();
    f.allow(replacement_request).await;
    assert_eq!(
        f.get("/api/v1/hibernate-settings").await["idle_minutes"],
        30
    );
}

/// Частичное чтение длинного текста не даёт доказательства; потерянный курсор и
/// частичная метка переживают потерю памяти процесса, а полное чтение заново разрешает правку.
#[tokio::test]
async fn evidence_partial_text_restart_and_fresh_refresh() {
    let pool = canterlot_hub::testkit::db().await;
    let f = Fx::new(pool).await;
    let id = Uuid::now_v7();
    let body = format!("{}конец", "я".repeat(2_500));
    sqlx::query(
        "insert into message_snippets(id,owner_id,scope,project_key,title,body,revision)
         values($1,$2,'global','','Длинная',$3,1)",
    )
    .bind(id)
    .bind(f.owner)
    .bind(&body)
    .execute(&f.pool)
    .await
    .unwrap();

    let first = f
        .call(
            "settings.read",
            json!({"setting":"snippet","snippet_id":id}),
        )
        .await
        .unwrap();
    assert_eq!(first["value_complete"], false);
    assert_eq!(first["text_read"]["complete"], false);
    assert_eq!(first["read_proof"], Value::Null);
    let first_content = first["text_read"]["content"].as_str().unwrap();
    assert!(!first_content.is_empty());
    assert!(body.starts_with(first_content));
    assert!(!first.to_string().contains("конец"));
    let revision = first["revision"].as_i64().unwrap();
    let cursor = first["next_cursor"].as_str().unwrap().to_owned();

    let after = json!({"title":"Длинная","body":"короткая замена"});
    for args in [
        json!({"setting":"snippet","snippet_id":id,"after":after,"reason":"x","base_revision":revision}),
        json!({"setting":"snippet","snippet_id":id,"after":after,"reason":"x","base_revision":revision,"read_proof":null}),
        json!({"setting":"snippet","snippet_id":id,"after":after,"reason":"x","base_revision":revision,"read_proof":"forged"}),
    ] {
        let error = f.call("settings.propose", args).await.unwrap_err();
        assert_refresh(&error);
    }
    assert_eq!(request_count(&f.pool).await, 0);

    // Потеря процесса/вытеснение курсора закрывает продолжение, а не открывает обход.
    canterlot_hub::session_tools::owner_settings::testkit_forget_settings_continuation(&cursor);
    canterlot_hub::session_tools::owner_settings::testkit_clear_settings_continuations();
    let lost = f
        .call(
            "settings.read",
            json!({"setting":"snippet","snippet_id":id,"cursor":cursor}),
        )
        .await
        .unwrap_err();
    assert_refresh(&lost);
    let no_bypass = f
        .call(
            "settings.propose",
            json!({"setting":"snippet","snippet_id":id,"after":after,"reason":"x","base_revision":revision}),
        )
        .await
        .unwrap_err();
    assert_refresh(&no_bypass);
    assert_eq!(request_count(&f.pool).await, 0);

    // Новое чтение с начала до последней страницы собирает все части и даёт доказательство.
    let mut pieces = Vec::new();
    let mut next = f
        .call(
            "settings.read",
            json!({"setting":"snippet","snippet_id":id}),
        )
        .await
        .unwrap();
    let proof = loop {
        let read = &next["text_read"];
        pieces.push(read["content"].as_str().unwrap().to_owned());
        if read["complete"] == true {
            assert_eq!(next["value_complete"], true);
            break proof_of(&next);
        }
        assert_eq!(next["read_proof"], Value::Null);
        let cursor = next["next_cursor"].as_str().unwrap().to_owned();
        next = f
            .call(
                "settings.read",
                json!({"setting":"snippet","snippet_id":id,"cursor":cursor}),
            )
            .await
            .unwrap();
    };
    let collected = pieces.concat();
    assert_eq!(collected, body);
    canterlot_hub::session_tools::owner_settings::testkit_clear_settings_continuations();
    let new_body = format!("{collected}!");
    let (request, _) = f
        .proposal(
            "settings.propose",
            json!({
                "setting":"snippet","snippet_id":id,
                "after":{"title":"Длинная","body":new_body},
                "reason":"полное чтение","base_revision":revision,"read_proof":proof,
            }),
        )
        .await;
    f.allow(request).await;
    let stored: String = sqlx::query_scalar("select body from message_snippets where id=$1")
        .bind(id)
        .fetch_one(&f.pool)
        .await
        .unwrap();
    assert_eq!(stored, new_body);
}

/// Огромная политика маршрутизации не читается целиком агентом и не проходит без
/// доказательства; прямой путь владельца по-прежнему сохраняет её, а малое чтение даёт доказательство.
#[tokio::test]
async fn evidence_huge_routing_and_complete_refresh() {
    let pool = canterlot_hub::testkit::db().await;
    let f = Fx::new(pool).await;
    let mut task_types = serde_json::Map::new();
    for n in 0..32 {
        task_types.insert(
            format!("task_{n:02}"),
            json!({
                "title": "Т".repeat(3_000),
                "candidates": [{"harness":"claude_code","model":"sonnet"}],
                "expected_minutes": 30,
            }),
        );
    }
    let huge = json!({"task_types": task_types});
    assert!(serde_json::to_vec(&huge).unwrap().len() > 32 * 1024);
    let saved = f
        .put(
            "/api/v1/routing-policy",
            json!({"policy": huge, "revision": 0}),
        )
        .await;
    assert_eq!(saved["revision"], 1);

    let read = f.call("settings.routing", json!({})).await.unwrap();
    assert!(serde_json::to_vec(&read).unwrap().len() <= 32 * 1024);
    assert_eq!(read["value_complete"], false);
    assert!(read["policy"].is_null());
    assert_eq!(read["read_proof"], Value::Null);
    let base = read["revision"].clone();

    let denied = f
        .call(
            "settings.propose_routing",
            json!({"policy": huge, "reason":"огромная","base_revision":base}),
        )
        .await
        .unwrap_err();
    assert_refresh(&denied);
    let denied_null = f
        .call(
            "settings.propose_routing",
            json!({"policy": huge, "reason":"огромная","base_revision":base,"read_proof":null}),
        )
        .await
        .unwrap_err();
    assert_refresh(&denied_null);
    assert_eq!(request_count(&f.pool).await, 0);

    let small = json!({"task_types":{"review":{"title":"Проверка","candidates":[
        {"harness":"claude_code","model":"sonnet"}],"expected_minutes":30}}});
    let reset = f
        .put(
            "/api/v1/routing-policy",
            json!({"policy": small, "revision": 1}),
        )
        .await;
    assert_eq!(reset["revision"], 2);
    let complete = f.call("settings.routing", json!({})).await.unwrap();
    assert_eq!(complete["value_complete"], true);
    let proof = proof_of(&complete);
    let after = json!({"task_types":{"review":{"title":"Новая проверка","candidates":[
        {"harness":"claude_code","model":"sonnet"}],"expected_minutes":30}}});
    let (request, _) = f
        .proposal(
            "settings.propose_routing",
            json!({
                "policy": after,
                "reason":"полное чтение",
                "base_revision": complete["revision"],
                "read_proof": proof,
            }),
        )
        .await;
    f.allow(request).await;
    assert_eq!(f.request_state(request).await, "decision_applied");
}

/// Скрытая правка расписания (предпроверка) не двигает видимую ревизию, но гасит старое
/// доказательство; свежее чтение снова разрешает правку и не показывает маркер.
#[tokio::test]
async fn evidence_schedule_hidden_and_visible_edits() {
    let pool = canterlot_hub::testkit::db().await;
    let f = Fx::new(pool).await;
    let (create, _) = f
        .proposal(
            "settings.propose",
            schedule_proposal(schedule_value(f.machine, "/tmp/w"), None, 0),
        )
        .await;
    f.allow(create).await;
    let list = f.get("/api/v1/schedules").await;
    let id: Uuid = serde_json::from_value(list[0]["id"].clone()).unwrap();
    let marker = "echo OWNER-ONLY-PRECHECK-MARKER";

    let detail = f
        .call(
            "settings.read",
            json!({"setting":"schedule","schedule_id":id}),
        )
        .await
        .unwrap();
    assert_eq!(detail["value_complete"], true);
    let proof = proof_of(&detail);
    let visible_revision = detail["revision"].as_i64().unwrap();
    let mut after = detail["value"].clone();
    after["name"] = json!("Имя после скрытой правки");
    sqlx::query("update schedules set precheck=$2,revision=revision+1 where id=$1")
        .bind(id)
        .bind(marker)
        .execute(&f.pool)
        .await
        .unwrap();
    sqlx::query("update schedules set precheck=null,revision=revision+1 where id=$1")
        .bind(id)
        .execute(&f.pool)
        .await
        .unwrap();
    let stale = f
        .call(
            "settings.propose",
            json!({
                "setting":"schedule","schedule_id":id,"after":after,"reason":"x",
                "base_revision":visible_revision,"read_proof":proof,
            }),
        )
        .await
        .unwrap_err();
    assert_refresh(&stale);
    assert!(!stale.message.contains("OWNER-ONLY-PRECHECK-MARKER"));
    assert_eq!(request_count(&f.pool).await, 1);

    let fresh = f
        .call(
            "settings.read",
            json!({"setting":"schedule","schedule_id":id}),
        )
        .await
        .unwrap();
    assert_eq!(fresh["revision"].as_i64(), Some(visible_revision));
    assert!(!fresh.to_string().contains("OWNER-ONLY-PRECHECK-MARKER"));
    let fresh_proof = proof_of(&fresh);
    let (edit, payload) = f
        .proposal(
            "settings.propose",
            json!({
                "setting":"schedule","schedule_id":id,"after":after,"reason":"скрытая правка",
                "base_revision":visible_revision,"read_proof":fresh_proof,
            }),
        )
        .await;
    assert!(!payload.to_string().contains("OWNER-ONLY-PRECHECK-MARKER"));
    f.allow(edit).await;
    let stored_name: String = sqlx::query_scalar("select name from schedules where id=$1")
        .bind(id)
        .fetch_one(&f.pool)
        .await
        .unwrap();
    assert_eq!(stored_name, "Имя после скрытой правки");

    // Видимая правка владельца тоже гасит старое доказательство.
    let visible = f
        .call(
            "settings.read",
            json!({"setting":"schedule","schedule_id":id}),
        )
        .await
        .unwrap();
    let old_proof = proof_of(&visible);
    let old_revision = visible["revision"].as_i64().unwrap();
    sqlx::query("update schedules set name='Правка владельца',revision=revision+1 where id=$1")
        .bind(id)
        .execute(&f.pool)
        .await
        .unwrap();
    let mut edit_after = visible["value"].clone();
    edit_after["name"] = json!("Правка агента");
    let stale_visible = f
        .call(
            "settings.propose",
            json!({
                "setting":"schedule","schedule_id":id,"after":edit_after,"reason":"x",
                "base_revision":old_revision,"read_proof":old_proof,
            }),
        )
        .await
        .unwrap_err();
    assert!(
        stale_visible.message.contains("refresh_selection")
            || stale_visible.message.contains("changed"),
        "{stale_visible:?}"
    );
    let refreshed = f
        .call(
            "settings.read",
            json!({"setting":"schedule","schedule_id":id}),
        )
        .await
        .unwrap();
    let new_proof = proof_of(&refreshed);
    let new_revision = refreshed["revision"].as_i64().unwrap();
    let mut refreshed_after = refreshed["value"].clone();
    refreshed_after["name"] = json!("Правка агента");
    let (request, _) = f
        .proposal(
            "settings.propose",
            json!({
                "setting":"schedule","schedule_id":id,"after":refreshed_after,"reason":"видимая",
                "base_revision":new_revision,"read_proof":new_proof,
            }),
        )
        .await;
    f.allow(request).await;
    let stored_name: String = sqlx::query_scalar("select name from schedules where id=$1")
        .bind(id)
        .fetch_one(&f.pool)
        .await
        .unwrap();
    assert_eq!(stored_name, "Правка агента");
}

/// Скрытые записи словаря и OpenCode не показываются и не затираются; изменение скрытой
/// части после открытия карточки отказывает в применении без потери данных и без маркера.
#[tokio::test]
async fn evidence_hidden_markers_and_apply_preserves_state() {
    let pool = canterlot_hub::testkit::db().await;
    use canterlot_hub::opencode_catalog::{self, OpenCodeSetting};

    let f = Fx::new(pool).await;
    let marker = "sk-abcdefghijklmnop1234";
    let marker2 = "sk-zyxwvutsrqponmlk9876";
    sqlx::query(
        "insert into dictation_terms(owner_id,position,pattern,replacement) values
         ($1,0,'мейн','main'),($1,1,$2,$2)",
    )
    .bind(f.owner)
    .bind(marker)
    .execute(&f.pool)
    .await
    .unwrap();
    let dictation = f.read_setting("dictation_terms").await;
    assert!(!dictation.to_string().contains(marker));
    assert_eq!(dictation["value_complete"], true);
    let dictation_proof = proof_of(&dictation);
    let dictation_revision = dictation["revision"].as_i64().unwrap();
    let hidden_edit = f
        .call(
            "settings.propose",
            json!({
                "setting":"dictation_terms",
                "after":{"terms":[{"pattern":"мейн","replacement":"main2"}]},
                "reason":"словарь","base_revision":dictation_revision,
                "read_proof":dictation_proof,
            }),
        )
        .await
        .unwrap_err();
    assert!(!hidden_edit.message.contains(marker));
    assert!(!hidden_edit.message.contains("скрыт"));
    assert_eq!(request_count(&f.pool).await, 0);
    let hidden_terms: i64 =
        sqlx::query_scalar("select count(*) from dictation_terms where owner_id=$1 and pattern=$2")
            .bind(f.owner)
            .bind(marker)
            .fetch_one(&f.pool)
            .await
            .unwrap();
    assert_eq!(hidden_terms, 1);

    // Скрытая правка словаря гасит доказательство; свежее чтение снова безопасно отказывает.
    let before_hidden = f.read_setting("dictation_terms").await;
    let old_dictation_proof = proof_of(&before_hidden);
    sqlx::query(
        "update dictation_terms set pattern=$2,replacement=$2 where owner_id=$1 and pattern=$3",
    )
    .bind(f.owner)
    .bind(marker2)
    .bind(marker)
    .execute(&f.pool)
    .await
    .unwrap();
    let stale = f
        .call(
            "settings.propose",
            json!({
                "setting":"dictation_terms",
                "after":{"terms":[{"pattern":"мейн","replacement":"main2"}]},
                "reason":"словарь",
                "base_revision":before_hidden["revision"],
                "read_proof":old_dictation_proof,
            }),
        )
        .await
        .unwrap_err();
    assert_refresh(&stale);
    assert!(!stale.message.contains(marker2));
    let fresh_dictation = f.read_setting("dictation_terms").await;
    assert!(!fresh_dictation.to_string().contains(marker2));
    let fresh_refusal = f
        .call(
            "settings.propose",
            json!({
                "setting":"dictation_terms",
                "after":{"terms":[{"pattern":"мейн","replacement":"main2"}]},
                "reason":"словарь",
                "base_revision":fresh_dictation["revision"],
                "read_proof":proof_of(&fresh_dictation),
            }),
        )
        .await
        .unwrap_err();
    assert!(!fresh_refusal.message.contains(marker2));

    // OpenCode: скрытый провайдер/шаблон не видны и не удаляются предложением.
    let machine = f.add_machine(false).await;
    let _worker = opencode::answering_with_agent_catalog(&f.context.registry, machine);
    let raw = OpenCodeSetting {
        providers: vec!["openrouter".into(), marker.into()],
        provider_models: [("openrouter".into(), vec!["*".into()])].into(),
        only_free: false,
        default_model: None,
    };
    let mut conn = f.pool.acquire().await.unwrap();
    opencode_catalog::save(&mut conn, machine, Some(&raw))
        .await
        .unwrap();
    drop(conn);
    let opencode_read = f
        .call("settings.opencode", json!({"machine_id":machine}))
        .await
        .unwrap();
    assert!(!opencode_read.to_string().contains(marker));
    assert!(opencode_read["read_proof"].is_string());
    let opencode_refusal = f
        .call(
            "settings.propose_opencode",
            json!({
                "machine_id":machine,
                "setting":{"providers":["openrouter"],"only_free":true},
                "reason":"модели","base_revision":opencode_read["revision"],
                "read_proof":proof_of(&opencode_read),
            }),
        )
        .await
        .unwrap_err();
    assert!(!opencode_refusal.message.contains(marker));
    assert_eq!(request_count(&f.pool).await, 0);
    let stored_raw: Option<Value> =
        sqlx::query_scalar("select setting from machine_opencode_catalog where machine_id=$1")
            .bind(machine)
            .fetch_optional(&f.pool)
            .await
            .unwrap();
    assert!(stored_raw.unwrap().to_string().contains(marker));

    // Правка словаря владельцем после открытия карточки сохраняет скрытую запись.
    sqlx::query("delete from dictation_terms where owner_id=$1 and pattern=$2")
        .bind(f.owner)
        .bind(marker2)
        .execute(&f.pool)
        .await
        .unwrap();
    let dictation2 = f.read_setting("dictation_terms").await;
    let (dictation_card, _) = f
        .proposal(
            "settings.propose",
            json!({
                "setting":"dictation_terms",
                "after":{"terms":[{"pattern":"мейн","replacement":"main3"}]},
                "reason":"карточка",
                "base_revision":dictation2["revision"],
                "read_proof":proof_of(&dictation2),
            }),
        )
        .await;
    let marker3 = "sk-qwertyuiopasdfgh5678";
    sqlx::query(
        "insert into dictation_terms(owner_id,position,pattern,replacement)
         values($1,2,$2,$2)",
    )
    .bind(f.owner)
    .bind(marker3)
    .execute(&f.pool)
    .await
    .unwrap();
    f.allow(dictation_card).await;
    assert_eq!(f.request_state(dictation_card).await, "setting_changed");
    let marker_count: i64 =
        sqlx::query_scalar("select count(*) from dictation_terms where owner_id=$1 and pattern=$2")
            .bind(f.owner)
            .bind(marker3)
            .fetch_one(&f.pool)
            .await
            .unwrap();
    assert_eq!(marker_count, 1);
    let notes = f.notes().await;
    assert!(notes.iter().all(|note| !note.contains(marker3)));

    // OpenCode: скрытая запись, добавленная после карточки, не теряется.
    let machine2 = f.add_machine(false).await;
    let _worker2 = opencode::answering_with_agent_catalog(&f.context.registry, machine2);
    let visible = OpenCodeSetting {
        providers: vec!["openrouter".into()],
        only_free: false,
        ..Default::default()
    };
    let mut conn = f.pool.acquire().await.unwrap();
    opencode_catalog::save(&mut conn, machine2, Some(&visible))
        .await
        .unwrap();
    drop(conn);
    let read2 = f
        .call("settings.opencode", json!({"machine_id":machine2}))
        .await
        .unwrap();
    let (opencode_card, _) = f
        .proposal(
            "settings.propose_opencode",
            json!({
                "machine_id":machine2,
                "setting":{"providers":["openrouter"],"only_free":true},
                "reason":"карточка","base_revision":read2["revision"],
                "read_proof":proof_of(&read2),
            }),
        )
        .await;
    let changed = OpenCodeSetting {
        providers: vec!["openrouter".into(), marker2.into()],
        only_free: false,
        ..Default::default()
    };
    let mut conn = f.pool.acquire().await.unwrap();
    opencode_catalog::save(&mut conn, machine2, Some(&changed))
        .await
        .unwrap();
    drop(conn);
    f.allow(opencode_card).await;
    assert_eq!(f.request_state(opencode_card).await, "setting_changed");
    let stored_after: Value =
        sqlx::query_scalar("select setting from machine_opencode_catalog where machine_id=$1")
            .bind(machine2)
            .fetch_one(&f.pool)
            .await
            .unwrap();
    assert!(stored_after.to_string().contains(marker2));

    // Расписание: предпроверка, появившаяся после открытия карточки, не затирается.
    let (schedule_card, _) = f
        .proposal(
            "settings.propose",
            schedule_proposal(schedule_value(f.machine, "/tmp/w"), None, 0),
        )
        .await;
    f.allow(schedule_card).await;
    let list = f.get("/api/v1/schedules").await;
    let schedule_id: Uuid = serde_json::from_value(list[0]["id"].clone()).unwrap();
    let schedule_read = f
        .call(
            "settings.read",
            json!({"setting":"schedule","schedule_id":schedule_id}),
        )
        .await
        .unwrap();
    let mut after = schedule_read["value"].clone();
    after["name"] = json!("Не должно примениться");
    let (schedule_edit, _) = f
        .proposal(
            "settings.propose",
            json!({
                "setting":"schedule","schedule_id":schedule_id,"after":after,"reason":"x",
                "base_revision":schedule_read["revision"],
                "read_proof":proof_of(&schedule_read),
            }),
        )
        .await;
    sqlx::query("update schedules set precheck='echo SCHEDULE-HIDDEN-APPLY-MARKER' where id=$1")
        .bind(schedule_id)
        .execute(&f.pool)
        .await
        .unwrap();
    f.allow(schedule_edit).await;
    assert_eq!(f.request_state(schedule_edit).await, "setting_changed");
    let (name, precheck): (String, Option<String>) =
        sqlx::query_as("select name,precheck from schedules where id=$1")
            .bind(schedule_id)
            .fetch_one(&f.pool)
            .await
            .unwrap();
    assert_eq!(name, "Ночная проверка");
    assert_eq!(
        precheck.as_deref(),
        Some("echo SCHEDULE-HIDDEN-APPLY-MARKER")
    );
    let notes = f.notes().await;
    assert!(notes.iter().all(|note| !note.contains("APPLY-MARKER")));
}

/// Недоступная цель, чужой каталог и смена роли закрывают карточку и старое доказательство.
#[tokio::test]
async fn evidence_inaccessible_target_and_role_change() {
    let pool = canterlot_hub::testkit::db().await;
    let f = Fx::new(pool).await;
    let snippet = Uuid::now_v7();
    sqlx::query(
        "insert into message_snippets(id,owner_id,scope,project_key,title,body,revision)
         values($1,$2,'project','/tmp/w','Проект','текст',1)",
    )
    .bind(snippet)
    .bind(f.owner)
    .execute(&f.pool)
    .await
    .unwrap();
    let read = f
        .call(
            "settings.read",
            json!({"setting":"snippet","snippet_id":snippet}),
        )
        .await
        .unwrap();
    let proof = proof_of(&read);
    let revision = read["revision"].as_i64().unwrap();
    sqlx::query("update conversations set workdir='/tmp/other' where id=$1")
        .bind(f.conversation)
        .execute(&f.pool)
        .await
        .unwrap();
    let moved = f
        .call(
            "settings.propose",
            json!({
                "setting":"snippet","snippet_id":snippet,
                "after":{"title":"Проект","body":"новый"},
                "reason":"x","base_revision":revision,"read_proof":proof,
            }),
        )
        .await
        .unwrap_err();
    assert!(
        moved.message.contains("not_found") || moved.message.contains("refresh_selection"),
        "{moved:?}"
    );
    let hidden = f
        .call(
            "settings.read",
            json!({"setting":"snippet","snippet_id":snippet}),
        )
        .await
        .unwrap_err();
    assert!(hidden.message.contains("not_found"), "{}", hidden.message);
    sqlx::query("update conversations set workdir='/tmp/w' where id=$1")
        .bind(f.conversation)
        .execute(&f.pool)
        .await
        .unwrap();

    // Временная цель расписания теряет доступ по смене домена.
    let target = testkit::seed_conversation(&f.pool, f.owner, f.machine).await;
    let schedule_id = Uuid::now_v7();
    sqlx::query(
        "insert into schedules(id,owner_id,name,cron,timezone,target,prompt,next_fire_at,memory_domain)
         values($1,$2,'Отчёт','0 3 * * *','Europe/Moscow',$3,'текст',now()+interval '1 day','work')",
    )
    .bind(schedule_id)
    .bind(f.owner)
    .bind(json!({"kind":"session_report","conversation_id":target}))
    .execute(&f.pool)
    .await
    .unwrap();
    let schedule_read = f
        .call(
            "settings.read",
            json!({"setting":"schedule","schedule_id":schedule_id}),
        )
        .await
        .unwrap();
    let schedule_proof = proof_of(&schedule_read);
    let schedule_revision = schedule_read["revision"].as_i64().unwrap();
    sqlx::query("update conversations set memory_domain='personal' where id=$1")
        .bind(target)
        .execute(&f.pool)
        .await
        .unwrap();
    let mut after = schedule_read["value"].clone();
    after["name"] = json!("Недоступная цель");
    let denied = f
        .call(
            "settings.propose",
            json!({
                "setting":"schedule","schedule_id":schedule_id,"after":after,"reason":"x",
                "base_revision":schedule_revision,"read_proof":schedule_proof,
            }),
        )
        .await
        .unwrap_err();
    assert!(
        denied.message.contains("not_found") || denied.message.contains("refresh_selection"),
        "{denied:?}"
    );
    let hidden_schedule = f
        .call(
            "settings.read",
            json!({"setting":"schedule","schedule_id":schedule_id}),
        )
        .await
        .unwrap_err();
    assert!(
        hidden_schedule.message.contains("not_found"),
        "{}",
        hidden_schedule.message
    );
    assert_eq!(request_count(&f.pool).await, 0);
}

/// Старый воркер с неизвестными счётчиками не превращает их в ноль; первая из страниц
/// OpenCode не даёт доказательства, а полный проход страниц даёт.
#[tokio::test]
async fn evidence_opencode_pages_and_old_worker_unknown_counts() {
    let pool = canterlot_hub::testkit::db().await;
    let f = Fx::new(pool).await;
    let machine = f.add_machine(false).await;
    let _worker = opencode::answering_with_agent_catalog(&f.context.registry, machine);
    let first = f
        .call("settings.opencode", json!({"machine_id":machine,"limit":1}))
        .await
        .unwrap();
    assert_eq!(first["value_complete"], false);
    assert_eq!(first["read_proof"], Value::Null);
    let revision = first["revision"].clone();
    let after = json!({"providers":["openrouter"],"only_free":true});
    let denied = f
        .call(
            "settings.propose_opencode",
            json!({"machine_id":machine,"setting":after,"reason":"x","base_revision":revision}),
        )
        .await
        .unwrap_err();
    assert_refresh(&denied);
    let denied_null = f
        .call(
            "settings.propose_opencode",
            json!({"machine_id":machine,"setting":after,"reason":"x","base_revision":revision,"read_proof":null}),
        )
        .await
        .unwrap_err();
    assert_refresh(&denied_null);
    assert_eq!(request_count(&f.pool).await, 0);

    let mut next = first;
    let proof = loop {
        if next["value_complete"] == true {
            break proof_of(&next);
        }
        assert_eq!(next["read_proof"], Value::Null);
        let cursor = next["next_cursor"].as_str().unwrap().to_owned();
        next = f
            .call(
                "settings.opencode",
                json!({"machine_id":machine,"limit":1,"cursor":cursor}),
            )
            .await
            .unwrap();
    };
    let (request, _) = f
        .proposal(
            "settings.propose_opencode",
            json!({
                "machine_id":machine,"setting":after,"reason":"страницы",
                "base_revision":next["revision"],"read_proof":proof,
            }),
        )
        .await;
    f.allow(request).await;
    assert_eq!(f.request_state(request).await, "decision_applied");
    let stored = stored_opencode(&f, machine).await.expect("setting");
    assert_eq!(stored["only_free"], true);

    // Старый воркер без полного каталога: счётчики неизвестны, а не нули.
    let old_machine = f.add_machine(false).await;
    let _old_worker = opencode::answering(&f.context.registry, old_machine);
    let old_read = f
        .call("settings.opencode", json!({"machine_id":old_machine}))
        .await
        .unwrap();
    assert!(old_read["read_proof"].is_string());
    for provider in old_read["providers"].as_array().unwrap() {
        assert!(provider["models"].is_null());
        assert!(provider["free"].is_null());
    }
    let (old_request, old_payload) = f
        .proposal(
            "settings.propose_opencode",
            json!({
                "machine_id":old_machine,
                "setting":json!({"providers":["openrouter"],"only_free":true}),
                "reason":"старый воркер",
                "base_revision":old_read["revision"],
                "read_proof":proof_of(&old_read),
            }),
        )
        .await;
    assert!(old_payload["models_before"].is_null());
    assert!(old_payload["models_after"].is_null());
    f.allow(old_request).await;
    assert_eq!(f.request_state(old_request).await, "decision_applied");
}

/// Ключ операции возвращает ту же карточку при потерянном ответе и новом call_id,
/// не пропуская текущую проверку доступа, и отвергает изменённое намерение.
#[tokio::test]
async fn operation_key_replays_existing_card_and_rejects_changed_intent() {
    let pool = canterlot_hub::testkit::db().await;
    let f = Fx::new(pool).await;
    let read = f.read_setting("hibernate").await;
    let proof = proof_of(&read);
    let revision = read["revision"].as_i64().unwrap();
    let args = |after: i64, reason: &str, proof: &str| {
        json!({
            "setting":"hibernate",
            "after":{"idle_minutes":after},
            "reason":reason,
            "base_revision":revision,
            "read_proof":proof,
            "operation_key":"op-hibernate",
        })
    };
    let first = f
        .call_as(
            f.conversation,
            f.execution,
            "settings.propose",
            args(30, "повтор", &proof),
        )
        .await
        .unwrap();
    assert_eq!(first["status"], "pending_approval");
    let request_id = first["request_id"].as_str().unwrap().to_owned();
    let request: Uuid = request_id.parse().unwrap();
    assert_eq!(request_count(&f.pool).await, 1);

    let replay = f
        .call_as(
            f.conversation,
            f.execution,
            "settings.propose",
            args(30, "повтор", "forged-stale-proof"),
        )
        .await
        .unwrap();
    assert_eq!(replay["request_id"], request_id);
    assert_eq!(request_count(&f.pool).await, 1);

    let changed = f
        .call_as(
            f.conversation,
            f.execution,
            "settings.propose",
            args(120, "повтор", "forged-stale-proof"),
        )
        .await
        .unwrap_err();
    assert_eq!(changed.code.as_str(), "invalid_arguments", "{changed:?}");
    assert!(
        changed.message.contains("operation_key") || changed.message.contains("different"),
        "{}",
        changed.message
    );
    assert_eq!(request_count(&f.pool).await, 1);

    f.allow(request).await;
    assert_eq!(f.request_state(request).await, "decision_applied");
    assert_eq!(
        f.get("/api/v1/hibernate-settings").await["idle_minutes"],
        30
    );
    // Повтор после успешного применения и даже после срока возвращает сохранённый исход.
    sqlx::query("update requests set expires_at=now()-interval '1 minute' where id=$1")
        .bind(request)
        .execute(&f.pool)
        .await
        .unwrap();
    let saved = f
        .call_as(
            f.conversation,
            f.execution,
            "settings.propose",
            args(30, "повтор", "forged-stale-proof"),
        )
        .await
        .unwrap();
    assert_eq!(saved["request_id"], request_id);
    assert_eq!(saved["status"], "decision_applied");
    assert_eq!(request_count(&f.pool).await, 1);
}

/// Параллельные повторы с одним ключом создают ровно одну карточку.
#[tokio::test]
async fn concurrent_proposal_retries_create_one_card() {
    let pool = canterlot_hub::testkit::db().await;
    let f = Fx::new(pool).await;
    let read = f.read_setting("hibernate").await;
    let proof = proof_of(&read);
    let revision = read["revision"].as_i64().unwrap();
    let args = json!({
        "setting":"hibernate",
        "after":{"idle_minutes":30},
        "reason":"параллельно",
        "base_revision":revision,
        "read_proof":proof,
        "operation_key":"concurrent-op",
    });
    let (a, b) = tokio::join!(
        f.call_as(
            f.conversation,
            f.execution,
            "settings.propose",
            args.clone()
        ),
        f.call_as(f.conversation, f.execution, "settings.propose", args)
    );
    let a = a.unwrap_or_else(|error| panic!("first concurrent: {error:?}"));
    let b = b.unwrap_or_else(|error| panic!("second concurrent: {error:?}"));
    assert_eq!(a["request_id"], b["request_id"]);
    assert_eq!(request_count(&f.pool).await, 1);
}

/// Два таба владельца дают одного победителя; задержанное задание после срока
/// терминально отказывает без изменения настройки.
#[tokio::test]
async fn delayed_settings_approval_after_expiry_and_two_tab_decision() {
    let pool = canterlot_hub::testkit::db().await;
    let f = Fx::new(pool).await;
    let read = f.read_setting("hibernate").await;
    let revision = read["revision"].as_i64().unwrap();
    let before = f.get("/api/v1/hibernate-settings").await["idle_minutes"].clone();
    let (request, _) = f
        .proposal(
            "settings.propose",
            json!({
                "setting":"hibernate",
                "after":{"idle_minutes":30},
                "reason":"две вкладки",
                "base_revision":revision,
            }),
        )
        .await;
    let path = format!(
        "/api/v1/conversations/{}/requests/{request}/decision",
        f.conversation
    );
    let body = json!({"kind":"permission","behavior":"allow","message":null});
    let (a, b) = tokio::join!(
        f.client
            .send(Method::POST, &path, Some("tab-a"), Some(body.clone())),
        f.client
            .send(Method::POST, &path, Some("tab-b"), Some(body))
    );
    let mut statuses = vec![u16::from(a.status), u16::from(b.status)];
    statuses.sort();
    assert_eq!(statuses, vec![200, 409]);
    assert_eq!(f.request_state(request).await, "decision_saved");
    let jobs: i64 = sqlx::query_scalar(
        "select count(*) from scheduled_jobs
          where kind='session_task' and payload->>'action'='settings_change'
            and payload->>'request_id'=$1",
    )
    .bind(request.to_string())
    .fetch_one(&f.pool)
    .await
    .unwrap();
    assert_eq!(jobs, 1);
    let events: i64 = sqlx::query_scalar(
        "select count(*) from events
          where kind='request_decided' and conversation_id=$1
            and payload->>'request_id'=$2",
    )
    .bind(f.conversation)
    .bind(request.to_string())
    .fetch_one(&f.pool)
    .await
    .unwrap();
    assert_eq!(events, 1);

    sqlx::query("update requests set expires_at=now()-interval '1 minute' where id=$1")
        .bind(request)
        .execute(&f.pool)
        .await
        .unwrap();
    f.run_job_by_action("settings_change", Utc::now()).await;
    assert_eq!(f.request_state(request).await, "expired");
    assert_eq!(
        f.get("/api/v1/hibernate-settings").await["idle_minutes"],
        before
    );
}

/// Возврат значения или роли к прежним байтам не оживляет старое доказательство и карточку.
#[tokio::test]
async fn value_and_role_restore_invalidate_old_proof_and_card() {
    let pool = canterlot_hub::testkit::db().await;
    let f = Fx::new(pool).await;
    let read = f.read_setting("hibernate").await;
    let old_proof = proof_of(&read);
    let revision = read["revision"].as_i64().unwrap();

    f.put("/api/v1/hibernate-settings", json!({"idle_minutes":30}))
        .await;
    f.put("/api/v1/hibernate-settings", json!({"idle_minutes":60}))
        .await;
    let stale = f
        .call(
            "settings.propose",
            json!({
                "setting":"hibernate",
                "after":{"idle_minutes":120},
                "reason":"старое чтение",
                "base_revision":revision,
                "read_proof":old_proof,
            }),
        )
        .await
        .unwrap_err();
    assert_refresh(&stale);
    assert_eq!(request_count(&f.pool).await, 0);

    let fresh = f.read_setting("hibernate").await;
    let fresh_proof = proof_of(&fresh);
    let fresh_revision = fresh["revision"].as_i64().unwrap();
    let (request, _) = f
        .proposal(
            "settings.propose",
            json!({
                "setting":"hibernate",
                "after":{"idle_minutes":120},
                "reason":"свежее чтение",
                "base_revision":fresh_revision,
                "read_proof":fresh_proof,
            }),
        )
        .await;
    f.put("/api/v1/hibernate-settings", json!({"idle_minutes":30}))
        .await;
    f.put("/api/v1/hibernate-settings", json!({"idle_minutes":60}))
        .await;
    f.allow(request).await;
    assert_eq!(f.request_state(request).await, "setting_changed");
    assert_eq!(
        f.get("/api/v1/hibernate-settings").await["idle_minutes"],
        60
    );

    // Смена и возврат ожидающего режима тоже гасят старое чтение и старую карточку.
    let role_read = f.read_setting("hibernate").await;
    let role_proof = proof_of(&role_read);
    let role_revision = role_read["revision"].as_i64().unwrap();
    let original_pending: Value =
        sqlx::query_scalar("select pending_settings from conversations where id=$1")
            .bind(f.conversation)
            .fetch_one(&f.pool)
            .await
            .unwrap();
    sqlx::query(
        "update conversations set pending_settings=jsonb_set(coalesce(pending_settings,'{}'),'{permission_mode}','\"read_only\"') where id=$1",
    )
    .bind(f.conversation)
    .execute(&f.pool)
    .await
    .unwrap();
    sqlx::query("update conversations set pending_settings=$2 where id=$1")
        .bind(f.conversation)
        .bind(&original_pending)
        .execute(&f.pool)
        .await
        .unwrap();
    let role_stale = f
        .call(
            "settings.propose",
            json!({
                "setting":"hibernate",
                "after":{"idle_minutes":120},
                "reason":"старая роль",
                "base_revision":role_revision,
                "read_proof":role_proof,
            }),
        )
        .await
        .unwrap_err();
    assert_refresh(&role_stale);

    let card_read = f.read_setting("hibernate").await;
    let (role_card, _) = f
        .proposal(
            "settings.propose",
            json!({
                "setting":"hibernate",
                "after":{"idle_minutes":120},
                "reason":"карточка роли",
                "base_revision":card_read["revision"],
                "read_proof":proof_of(&card_read),
            }),
        )
        .await;
    sqlx::query(
        "update conversations set pending_settings=jsonb_set(coalesce(pending_settings,'{}'),'{permission_mode}','\"read_only\"') where id=$1",
    )
    .bind(f.conversation)
    .execute(&f.pool)
    .await
    .unwrap();
    sqlx::query("update conversations set pending_settings=$2 where id=$1")
        .bind(f.conversation)
        .bind(original_pending)
        .execute(&f.pool)
        .await
        .unwrap();
    f.allow(role_card).await;
    assert_eq!(f.request_state(role_card).await, "setting_changed");
    assert_eq!(
        f.get("/api/v1/hibernate-settings").await["idle_minutes"],
        60
    );
}

/// Смена и возврат доступа к цели расписания, скрытого go_native_choice и рабочего
/// каталога проекта гасят старые доказательства и карточки.
#[tokio::test]
async fn schedule_scope_hidden_and_project_access_restore_invalidate_old_proof() {
    let pool = canterlot_hub::testkit::db().await;
    let f = Fx::new(pool).await;
    let target = testkit::seed_conversation(&f.pool, f.owner, f.machine).await;
    let schedule_id = Uuid::now_v7();
    sqlx::query(
        "insert into schedules(id,owner_id,name,cron,timezone,target,prompt,next_fire_at,memory_domain)
         values($1,$2,'Отчёт','0 3 * * *','Europe/Moscow',$3,'текст',now()+interval '1 day','work')",
    )
    .bind(schedule_id)
    .bind(f.owner)
    .bind(json!({"kind":"session_report","conversation_id":target}))
    .execute(&f.pool)
    .await
    .unwrap();
    let schedule_read = f
        .call(
            "settings.read",
            json!({"setting":"schedule","schedule_id":schedule_id}),
        )
        .await
        .unwrap();
    let schedule_proof = proof_of(&schedule_read);
    let schedule_revision = schedule_read["revision"].as_i64().unwrap();
    let mut after = schedule_read["value"].clone();
    after["name"] = json!("Новое имя отчёта");
    let args = json!({
        "setting":"schedule",
        "schedule_id":schedule_id,
        "after":after,
        "reason":"цель",
        "base_revision":schedule_revision,
        "read_proof":schedule_proof,
    });
    sqlx::query("update conversations set memory_domain='personal' where id=$1")
        .bind(target)
        .execute(&f.pool)
        .await
        .unwrap();
    sqlx::query("update conversations set memory_domain='work' where id=$1")
        .bind(target)
        .execute(&f.pool)
        .await
        .unwrap();
    let stale = f.call("settings.propose", args.clone()).await.unwrap_err();
    assert_refresh(&stale);
    assert_eq!(request_count(&f.pool).await, 0);

    let fresh = f
        .call(
            "settings.read",
            json!({"setting":"schedule","schedule_id":schedule_id}),
        )
        .await
        .unwrap();
    let mut fresh_after = fresh["value"].clone();
    fresh_after["name"] = json!("Новое имя отчёта");
    let (card, _) = f
        .proposal(
            "settings.propose",
            json!({
                "setting":"schedule",
                "schedule_id":schedule_id,
                "after":fresh_after,
                "reason":"цель",
                "base_revision":fresh["revision"],
                "read_proof":proof_of(&fresh),
            }),
        )
        .await;
    sqlx::query("update conversations set memory_domain='personal' where id=$1")
        .bind(target)
        .execute(&f.pool)
        .await
        .unwrap();
    sqlx::query("update conversations set memory_domain='work' where id=$1")
        .bind(target)
        .execute(&f.pool)
        .await
        .unwrap();
    f.allow(card).await;
    assert_eq!(f.request_state(card).await, "setting_changed");
    let stored_name: String = sqlx::query_scalar("select name from schedules where id=$1")
        .bind(schedule_id)
        .fetch_one(&f.pool)
        .await
        .unwrap();
    assert_eq!(stored_name, "Отчёт");

    // Скрытое значение go_native_choice меняется и возвращается — старое чтение мертво.
    f.activate_go_pair("go-primary", true, true).await;
    let mut explicit = schedule_value(f.machine, "/tmp/w");
    explicit["go_intent"] = json!({"kind":"explicit","account":"go-primary"});
    let (go_create, _) = f
        .proposal("settings.propose", schedule_proposal(explicit, None, 0))
        .await;
    f.allow(go_create).await;
    let list = f.get("/api/v1/schedules").await;
    let go_id: Uuid = list
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["name"] == "Ночная проверка")
        .map(|row| serde_json::from_value(row["id"].clone()).unwrap())
        .unwrap();
    let go_read = f
        .call(
            "settings.read",
            json!({"setting":"schedule","schedule_id":go_id}),
        )
        .await
        .unwrap();
    let go_proof = proof_of(&go_read);
    let go_revision = go_read["revision"].as_i64().unwrap();
    let mut go_after = go_read["value"].clone();
    go_after["name"] = json!("Имя после скрытого выбора");
    let hidden_arg = json!({
        "setting":"schedule",
        "schedule_id":go_id,
        "after":go_after,
        "reason":"скрытый выбор",
        "base_revision":go_revision,
        "read_proof":go_proof,
    });
    sqlx::query("update schedules set go_native_choice='{}'::jsonb where id=$1")
        .bind(go_id)
        .execute(&f.pool)
        .await
        .unwrap();
    let hidden_stale = f
        .call("settings.propose", hidden_arg.clone())
        .await
        .unwrap_err();
    assert_refresh(&hidden_stale);
    sqlx::query("update schedules set go_native_choice=null where id=$1")
        .bind(go_id)
        .execute(&f.pool)
        .await
        .unwrap();
    let hidden_restored = f.call("settings.propose", hidden_arg).await.unwrap_err();
    assert_refresh(&hidden_restored);

    // Проектный объект: смена и возврат рабочего каталога отзывают доказательство.
    let snippet = Uuid::now_v7();
    sqlx::query(
        "insert into message_snippets(id,owner_id,scope,project_key,title,body,revision)
         values($1,$2,'project','/tmp/w','Проект','текст',1)",
    )
    .bind(snippet)
    .bind(f.owner)
    .execute(&f.pool)
    .await
    .unwrap();
    let snippet_read = f
        .call(
            "settings.read",
            json!({"setting":"snippet","snippet_id":snippet}),
        )
        .await
        .unwrap();
    let snippet_proof = proof_of(&snippet_read);
    let snippet_revision = snippet_read["revision"].as_i64().unwrap();
    let original_workdir: String =
        sqlx::query_scalar("select workdir from conversations where id=$1")
            .bind(f.conversation)
            .fetch_one(&f.pool)
            .await
            .unwrap();
    sqlx::query("update conversations set workdir='/tmp/other' where id=$1")
        .bind(f.conversation)
        .execute(&f.pool)
        .await
        .unwrap();
    sqlx::query("update conversations set workdir=$2 where id=$1")
        .bind(f.conversation)
        .bind(original_workdir)
        .execute(&f.pool)
        .await
        .unwrap();
    let snippet_stale = f
        .call(
            "settings.propose",
            json!({
                "setting":"snippet",
                "snippet_id":snippet,
                "after":{"title":"Проект","body":"новый"},
                "reason":"каталог",
                "base_revision":snippet_revision,
                "read_proof":snippet_proof,
            }),
        )
        .await
        .unwrap_err();
    assert_refresh(&snippet_stale);
}

/// Несвязанная правка не гасит карточку, а обычный отказ остаётся возможным и повторяемым.
#[tokio::test]
async fn unrelated_edit_keeps_card_valid_and_denial_replays_without_effect() {
    let pool = canterlot_hub::testkit::db().await;
    let f = Fx::new(pool).await;
    let read = f.read_setting("hibernate").await;
    assert_eq!(f.set_billing("claude", Some(5)).await, 200);
    let card = f
        .call(
            "settings.propose",
            json!({
                "setting":"hibernate",
                "after":{"idle_minutes":30},
                "reason":"без связи",
                "base_revision":read["revision"],
                "read_proof":proof_of(&read),
                "operation_key":"unrelated-op",
            }),
        )
        .await
        .unwrap();
    let request: Uuid = serde_json::from_value(card["request_id"].clone()).unwrap();
    assert_eq!(f.set_billing("claude", Some(7)).await, 200);
    f.allow(request).await;
    assert_eq!(f.request_state(request).await, "decision_applied");
    assert_eq!(
        f.get("/api/v1/hibernate-settings").await["idle_minutes"],
        30
    );

    let next = f.read_setting("hibernate").await;
    let denied = f
        .call(
            "settings.propose",
            json!({
                "setting":"hibernate",
                "after":{"idle_minutes":120},
                "reason":"отказ",
                "base_revision":next["revision"],
                "read_proof":proof_of(&next),
                "operation_key":"denied-op",
            }),
        )
        .await
        .unwrap();
    let denied_request: Uuid = serde_json::from_value(denied["request_id"].clone()).unwrap();
    assert_eq!(f.decide(denied_request, "deny").await, 200);
    f.run_job_by_action("settings_change", Utc::now()).await;
    assert_eq!(f.request_state(denied_request).await, "declined");
    assert_eq!(
        f.get("/api/v1/hibernate-settings").await["idle_minutes"],
        30
    );
    let replay = f
        .call(
            "settings.propose",
            json!({
                "setting":"hibernate",
                "after":{"idle_minutes":120},
                "reason":"отказ",
                "base_revision":next["revision"],
                "read_proof":"stale",
                "operation_key":"denied-op",
            }),
        )
        .await
        .unwrap();
    assert_eq!(replay["request_id"], denied_request.to_string());
    assert_eq!(replay["status"], "declined");
    assert_eq!(request_count(&f.pool).await, 2);
}

/// Устаревшее первое согласие на SettingsChange фиксируется уже при согласии
/// неавторизующим результатом и не применяется даже после восстановления роли/цели.
#[tokio::test]
async fn stale_allow_at_consent_records_non_authorizing_result_even_after_restore() {
    let pool = canterlot_hub::testkit::db().await;
    let f = Fx::new(pool).await;
    let read = f.read_setting("hibernate").await;
    let (role_card, _) = f
        .proposal(
            "settings.propose",
            json!({
                "setting":"hibernate",
                "after":{"idle_minutes":30},
                "reason":"роль до решения",
                "base_revision":read["revision"],
                "read_proof":proof_of(&read),
            }),
        )
        .await;
    let original_pending: Value =
        sqlx::query_scalar("select pending_settings from conversations where id=$1")
            .bind(f.conversation)
            .fetch_one(&f.pool)
            .await
            .unwrap();
    sqlx::query(
        "update conversations set pending_settings=jsonb_set(coalesce(pending_settings,'{}'),'{permission_mode}','\"read_only\"') where id=$1",
    )
    .bind(f.conversation)
    .execute(&f.pool)
    .await
    .unwrap();
    assert_eq!(f.decide(role_card, "allow").await, 200);
    assert_eq!(f.request_state(role_card).await, "decision_saved");
    let reason: Option<String> =
        sqlx::query_scalar("select reason from settings_consent_rejections where request_id=$1")
            .bind(role_card)
            .fetch_optional(&f.pool)
            .await
            .unwrap();
    assert_eq!(reason.as_deref(), Some("setting_changed"));
    // Восстановление роли до задания всё равно не открывает применение.
    sqlx::query("update conversations set pending_settings=$2 where id=$1")
        .bind(f.conversation)
        .bind(original_pending)
        .execute(&f.pool)
        .await
        .unwrap();
    f.run_job_by_action("settings_change", Utc::now()).await;
    assert_eq!(f.request_state(role_card).await, "setting_changed");
    assert_eq!(
        f.get("/api/v1/hibernate-settings").await["idle_minutes"],
        60
    );
    sqlx::query(
        "delete from scheduled_jobs where payload->>'action' in ('settings_change','note')",
    )
    .execute(&f.pool)
    .await
    .unwrap();

    // Цель отчёта расписания меняется и восстанавливается после согласия.
    let target = testkit::seed_conversation(&f.pool, f.owner, f.machine).await;
    let schedule_id = Uuid::now_v7();
    sqlx::query(
        "insert into schedules(id,owner_id,name,cron,timezone,target,prompt,next_fire_at,memory_domain)
         values($1,$2,'Отчёт','0 3 * * *','Europe/Moscow',$3,'текст',now()+interval '1 day','work')",
    )
    .bind(schedule_id)
    .bind(f.owner)
    .bind(json!({"kind":"session_report","conversation_id":target}))
    .execute(&f.pool)
    .await
    .unwrap();
    let schedule_read = f
        .call(
            "settings.read",
            json!({"setting":"schedule","schedule_id":schedule_id}),
        )
        .await
        .unwrap();
    let mut after = schedule_read["value"].clone();
    after["name"] = json!("Не должно примениться");
    let (target_card, _) = f
        .proposal(
            "settings.propose",
            json!({
                "setting":"schedule",
                "schedule_id":schedule_id,
                "after":after,
                "reason":"цель до решения",
                "base_revision":schedule_read["revision"],
                "read_proof":proof_of(&schedule_read),
            }),
        )
        .await;
    sqlx::query("update conversations set memory_domain='personal' where id=$1")
        .bind(target)
        .execute(&f.pool)
        .await
        .unwrap();
    assert_eq!(f.decide(target_card, "allow").await, 200);
    let target_reason: Option<String> =
        sqlx::query_scalar("select reason from settings_consent_rejections where request_id=$1")
            .bind(target_card)
            .fetch_optional(&f.pool)
            .await
            .unwrap();
    assert_eq!(target_reason.as_deref(), Some("setting_changed"));
    sqlx::query("update conversations set memory_domain='work' where id=$1")
        .bind(target)
        .execute(&f.pool)
        .await
        .unwrap();
    f.run_job_by_action("settings_change", Utc::now()).await;
    assert_eq!(f.request_state(target_card).await, "setting_changed");
    let stored_name: String = sqlx::query_scalar("select name from schedules where id=$1")
        .bind(schedule_id)
        .fetch_one(&f.pool)
        .await
        .unwrap();
    assert_eq!(stored_name, "Отчёт");
}

/// Свежее согласие проходит, но дрейф после него блокируется при записи; отказ
/// остаётся доступен и ничего не меняет.
#[tokio::test]
async fn fresh_consent_then_drift_blocked_at_write_and_denial_possible() {
    let pool = canterlot_hub::testkit::db().await;
    let f = Fx::new(pool).await;
    let read = f.read_setting("hibernate").await;
    let (card, _) = f
        .proposal(
            "settings.propose",
            json!({
                "setting":"hibernate",
                "after":{"idle_minutes":30},
                "reason":"свежее согласие",
                "base_revision":read["revision"],
                "read_proof":proof_of(&read),
            }),
        )
        .await;
    assert_eq!(f.decide(card, "allow").await, 200);
    let markers: i64 =
        sqlx::query_scalar("select count(*) from settings_consent_rejections where request_id=$1")
            .bind(card)
            .fetch_one(&f.pool)
            .await
            .unwrap();
    assert_eq!(markers, 0);
    f.put("/api/v1/hibernate-settings", json!({"idle_minutes":30}))
        .await;
    f.run_job_by_action("settings_change", Utc::now()).await;
    assert_eq!(f.request_state(card).await, "setting_changed");
    assert_eq!(
        f.get("/api/v1/hibernate-settings").await["idle_minutes"],
        30
    );
    sqlx::query(
        "delete from scheduled_jobs where payload->>'action' in ('settings_change','note')",
    )
    .execute(&f.pool)
    .await
    .unwrap();

    let next = f.read_setting("hibernate").await;
    let (denied, _) = f
        .proposal(
            "settings.propose",
            json!({
                "setting":"hibernate",
                "after":{"idle_minutes":120},
                "reason":"отказ",
                "base_revision":next["revision"],
                "read_proof":proof_of(&next),
            }),
        )
        .await;
    f.put("/api/v1/hibernate-settings", json!({"idle_minutes":60}))
        .await;
    assert_eq!(f.decide(denied, "deny").await, 200);
    f.run_job_by_action("settings_change", Utc::now()).await;
    assert_eq!(f.request_state(denied).await, "declined");
    assert_eq!(
        f.get("/api/v1/hibernate-settings").await["idle_minutes"],
        60
    );
    sqlx::query(
        "delete from scheduled_jobs where payload->>'action' in ('settings_change','note')",
    )
    .execute(&f.pool)
    .await
    .unwrap();

    // Положительный контроль: свежее согласие и отсутствие дрейфа применяют значение.
    let fresh = f.read_setting("hibernate").await;
    let (applied, _) = f
        .proposal(
            "settings.propose",
            json!({
                "setting":"hibernate",
                "after":{"idle_minutes":120},
                "reason":"успех",
                "base_revision":fresh["revision"],
                "read_proof":proof_of(&fresh),
            }),
        )
        .await;
    assert_eq!(f.decide(applied, "allow").await, 200);
    f.run_job_by_action("settings_change", Utc::now()).await;
    assert_eq!(f.request_state(applied).await, "decision_applied");
    assert_eq!(
        f.get("/api/v1/hibernate-settings").await["idle_minutes"],
        120
    );
}

/// Повтор успешного решения после срока возвращает тот же исход без новых
/// заданий/событий; изменённое намерение с тем же ключом конфликтует.
#[tokio::test]
async fn decision_retry_after_expiry_no_duplicates_and_changed_intent_conflicts() {
    let pool = canterlot_hub::testkit::db().await;
    let f = Fx::new(pool).await;
    let read = f.read_setting("hibernate").await;
    let (request, _) = f
        .proposal(
            "settings.propose",
            json!({
                "setting":"hibernate",
                "after":{"idle_minutes":30},
                "reason":"решение",
                "base_revision":read["revision"],
                "read_proof":proof_of(&read),
            }),
        )
        .await;
    let path = format!(
        "/api/v1/conversations/{}/requests/{request}/decision",
        f.conversation
    );
    let body = json!({"kind":"permission","behavior":"allow","message":null});
    let first = f
        .client
        .send(Method::POST, &path, Some("decision-a"), Some(body.clone()))
        .await;
    assert_eq!(u16::from(first.status), 200);
    let first_json: Value = serde_json::from_slice(&first.body).unwrap();
    let jobs = |pool: PgPool| async move {
        sqlx::query_scalar::<_, i64>(
            "select count(*) from scheduled_jobs
              where kind='session_task' and payload->>'action'='settings_change'
                and payload->>'request_id'=$1",
        )
        .bind(request.to_string())
        .fetch_one(&pool)
        .await
        .unwrap()
    };
    let events = |pool: PgPool| async move {
        sqlx::query_scalar::<_, i64>(
            "select count(*) from events
              where kind='request_decided' and conversation_id=$1
                and payload->>'request_id'=$2",
        )
        .bind(f.conversation)
        .bind(request.to_string())
        .fetch_one(&pool)
        .await
        .unwrap()
    };
    assert_eq!(jobs(f.pool.clone()).await, 1);
    assert_eq!(events(f.pool.clone()).await, 1);
    sqlx::query("update requests set expires_at=now()-interval '1 minute' where id=$1")
        .bind(request)
        .execute(&f.pool)
        .await
        .unwrap();
    let replay = f
        .client
        .send(Method::POST, &path, Some("decision-a"), Some(body.clone()))
        .await;
    assert_eq!(u16::from(replay.status), 200);
    let replay_json: Value = serde_json::from_slice(&replay.body).unwrap();
    assert_eq!(replay_json, first_json);
    assert_eq!(jobs(f.pool.clone()).await, 1);
    assert_eq!(events(f.pool.clone()).await, 1);

    // После утраты кэша ключа решение всё равно сверяется с сохранённым исходом запроса.
    let deleted = sqlx::query("delete from idempotency_keys where owner_id=$1 and key=$2")
        .bind(f.owner)
        .bind("decision-a")
        .execute(&f.pool)
        .await
        .unwrap();
    assert_eq!(deleted.rows_affected(), 1);
    let changed = f
        .client
        .send(
            Method::POST,
            &path,
            Some("decision-a"),
            Some(json!({"kind":"permission","behavior":"deny","message":null})),
        )
        .await;
    assert_eq!(u16::from(changed.status), 409);
    let changed_json: Value = serde_json::from_slice(&changed.body).unwrap();
    assert_eq!(changed_json["error"]["code"], "idempotency_conflict");
    let durable = f
        .client
        .send(Method::POST, &path, Some("decision-a"), Some(body))
        .await;
    assert_eq!(u16::from(durable.status), 200);
    let durable_json: Value = serde_json::from_slice(&durable.body).unwrap();
    assert_eq!(durable_json, first_json);
    assert_eq!(jobs(f.pool.clone()).await, 1);
    assert_eq!(events(f.pool.clone()).await, 1);
    let other_tab = f
        .client
        .send(
            Method::POST,
            &path,
            Some("decision-b"),
            Some(json!({"kind":"permission","behavior":"allow","message":null})),
        )
        .await;
    assert_eq!(u16::from(other_tab.status), 409);
    assert_eq!(jobs(f.pool.clone()).await, 1);
    assert_eq!(events(f.pool.clone()).await, 1);
}

/// Прямая запись владельца меняет и возвращает значение, удерживая строку: задание
/// после свежего согласия обязано увидеть сдвиг поколения после ожидания и не применить.
#[tokio::test]
async fn hibernate_direct_writer_change_restore_under_lock_rejects_stale_job() {
    use canterlot_hub::hibernate::HibernateSettings;
    let pool = canterlot_hub::testkit::db().await;
    let f = Fx::new(pool).await;
    f.put("/api/v1/hibernate-settings", json!({"idle_minutes":60}))
        .await;
    let read = f.read_setting("hibernate").await;
    let (request, _) = f
        .proposal(
            "settings.propose",
            json!({
                "setting":"hibernate",
                "after":{"idle_minutes":120},
                "reason":"до прямого писателя",
                "base_revision":read["revision"],
                "read_proof":proof_of(&read),
            }),
        )
        .await;
    assert_eq!(f.decide(request, "allow").await, 200);
    let (job_id, payload): (Uuid, Value) = sqlx::query_as(
        "select id,payload from scheduled_jobs
          where kind='session_task' and state='pending'
            and payload->>'action'='settings_change'
            and payload->>'request_id'=$1 order by id limit 1",
    )
    .bind(request.to_string())
    .fetch_one(&f.pool)
    .await
    .unwrap();
    let mut holder = f.pool.begin().await.unwrap();
    canterlot_hub::hibernate::replace_settings_in_tx(
        &mut holder,
        f.owner,
        &HibernateSettings {
            idle_minutes: Some(30),
        },
    )
    .await
    .unwrap();
    canterlot_hub::hibernate::replace_settings_in_tx(
        &mut holder,
        f.owner,
        &HibernateSettings {
            idle_minutes: Some(60),
        },
    )
    .await
    .unwrap();
    let holder_pid = pid(&mut holder).await;
    let task = tokio::spawn(settings_job(
        f.pool.clone(),
        f.context.clone(),
        f.owner,
        f.conversation,
        job_id,
        payload,
    ));
    waiting_behind(&f.pool, holder_pid, 1).await;
    holder.commit().await.unwrap();
    let _ = task.await.unwrap();
    assert_eq!(f.request_state(request).await, "setting_changed");
    assert_eq!(
        f.get("/api/v1/hibernate-settings").await["idle_minutes"],
        60
    );
    let closed: i64 = sqlx::query_scalar(
        "select count(*) from events
          where kind='request_closed' and conversation_id=$1
            and payload->>'request_id'=$2",
    )
    .bind(f.conversation)
    .bind(request.to_string())
    .fetch_one(&f.pool)
    .await
    .unwrap();
    assert_eq!(closed, 1, "single finalization");
}

/// Первая вставка отсутствующей строки держит владельца: задание не проскакивает
/// мимо SELECT FOR UPDATE и не перезаписывает только что появившееся значение.
#[tokio::test]
async fn hibernate_missing_row_first_write_blocks_stale_job() {
    use canterlot_hub::hibernate::HibernateSettings;
    let pool = canterlot_hub::testkit::db().await;
    let f = Fx::new(pool).await;
    let read = f.read_setting("hibernate").await;
    let (request, _) = f
        .proposal(
            "settings.propose",
            json!({
                "setting":"hibernate",
                "after":{"idle_minutes":120},
                "reason":"до первой записи",
                "base_revision":read["revision"],
                "read_proof":proof_of(&read),
            }),
        )
        .await;
    assert_eq!(f.decide(request, "allow").await, 200);
    let (job_id, payload): (Uuid, Value) = sqlx::query_as(
        "select id,payload from scheduled_jobs
          where kind='session_task' and state='pending'
            and payload->>'action'='settings_change'
            and payload->>'request_id'=$1 order by id limit 1",
    )
    .bind(request.to_string())
    .fetch_one(&f.pool)
    .await
    .unwrap();
    let mut holder = f.pool.begin().await.unwrap();
    canterlot_hub::hibernate::replace_settings_in_tx(
        &mut holder,
        f.owner,
        &HibernateSettings {
            idle_minutes: Some(30),
        },
    )
    .await
    .unwrap();
    let holder_pid = pid(&mut holder).await;
    let task = tokio::spawn(settings_job(
        f.pool.clone(),
        f.context.clone(),
        f.owner,
        f.conversation,
        job_id,
        payload,
    ));
    waiting_behind(&f.pool, holder_pid, 1).await;
    holder.commit().await.unwrap();
    let _ = task.await.unwrap();
    assert_eq!(f.request_state(request).await, "setting_changed");
    assert_eq!(
        f.get("/api/v1/hibernate-settings").await["idle_minutes"],
        30
    );
}

/// Срок перепроверяется после ожидания строки: держатель только блокирует
/// строку настроек, не меняя значение и не беря owner-lock; срок истекает во время ожидания.
#[tokio::test]
async fn hibernate_expiry_rechecked_after_blocked_resource_lock() {
    let pool = canterlot_hub::testkit::db().await;
    let f = Fx::new(pool).await;
    f.put("/api/v1/hibernate-settings", json!({"idle_minutes":60}))
        .await;
    let read = f.read_setting("hibernate").await;
    let (request, _) = f
        .proposal(
            "settings.propose",
            json!({
                "setting":"hibernate",
                "after":{"idle_minutes":120},
                "reason":"срок после ожидания",
                "base_revision":read["revision"],
                "read_proof":proof_of(&read),
            }),
        )
        .await;
    assert_eq!(f.decide(request, "allow").await, 200);
    let (job_id, payload): (Uuid, Value) = sqlx::query_as(
        "select id,payload from scheduled_jobs
          where kind='session_task' and state='pending'
            and payload->>'action'='settings_change'
            and payload->>'request_id'=$1 order by id limit 1",
    )
    .bind(request.to_string())
    .fetch_one(&f.pool)
    .await
    .unwrap();
    let mut holder = f.pool.begin().await.unwrap();
    sqlx::query("select 1 from hibernate_settings where owner_id=$1 for update")
        .bind(f.owner)
        .fetch_one(&mut *holder)
        .await
        .unwrap();
    let holder_pid = pid(&mut holder).await;
    let deadline: chrono::DateTime<Utc> =
        sqlx::query_scalar("select clock_timestamp() + interval '2 seconds'")
            .fetch_one(&f.pool)
            .await
            .unwrap();
    sqlx::query("update requests set expires_at=$2 where id=$1")
        .bind(request)
        .bind(deadline)
        .execute(&f.pool)
        .await
        .unwrap();
    let task = tokio::spawn(settings_job(
        f.pool.clone(),
        f.context.clone(),
        f.owner,
        f.conversation,
        job_id,
        payload,
    ));
    waiting_behind(&f.pool, holder_pid, 1).await;
    let still_live: bool = sqlx::query_scalar("select clock_timestamp() < $1")
        .bind(deadline)
        .fetch_one(&f.pool)
        .await
        .unwrap();
    assert!(still_live, "the job must wait while the deadline is live");
    let crossed = tokio::time::timeout(std::time::Duration::from_secs(10), async {
        loop {
            let crossed: bool = sqlx::query_scalar("select clock_timestamp() >= $1")
                .bind(deadline)
                .fetch_one(&f.pool)
                .await
                .unwrap();
            if crossed {
                break true;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("deadline predicate must become true within the safety bound");
    assert!(crossed, "the deadline must have crossed");
    holder.commit().await.unwrap();
    let _ = task.await.unwrap();
    assert_eq!(f.request_state(request).await, "expired");
    assert_eq!(
        f.get("/api/v1/hibernate-settings").await["idle_minutes"],
        60
    );
    let closed: i64 = sqlx::query_scalar(
        "select count(*) from events
          where kind='request_closed' and conversation_id=$1
            and payload->>'request_id'=$2",
    )
    .bind(f.conversation)
    .bind(request.to_string())
    .fetch_one(&f.pool)
    .await
    .unwrap();
    assert_eq!(closed, 1, "single finalization");
}

/// Согласие владельца по HTTP ждёт прямого писателя, затем фиксирует устаревший
/// результат в durable-маркере; задание только финализирует его безопасным отказом.
#[tokio::test]
async fn hibernate_allow_waits_for_direct_writer_and_records_stale_consent() {
    use canterlot_hub::hibernate::HibernateSettings;
    let pool = canterlot_hub::testkit::db().await;
    let f = Fx::new(pool).await;
    f.put("/api/v1/hibernate-settings", json!({"idle_minutes":60}))
        .await;
    let read = f.read_setting("hibernate").await;
    let (request, _) = f
        .proposal(
            "settings.propose",
            json!({
                "setting":"hibernate",
                "after":{"idle_minutes":120},
                "reason":"согласие против писателя",
                "base_revision":read["revision"],
                "read_proof":proof_of(&read),
            }),
        )
        .await;
    let path = format!(
        "/api/v1/conversations/{}/requests/{request}/decision",
        f.conversation
    );
    let mut holder = f.pool.begin().await.unwrap();
    for minutes in [30, 60] {
        canterlot_hub::hibernate::replace_settings_in_tx(
            &mut holder,
            f.owner,
            &HibernateSettings {
                idle_minutes: Some(minutes),
            },
        )
        .await
        .unwrap();
    }
    let holder_pid = pid(&mut holder).await;
    let client = f.client.clone();
    let task = tokio::spawn(async move {
        client
            .send(
                Method::POST,
                &path,
                Some("consent-key"),
                Some(json!({"kind":"permission","behavior":"allow","message":null})),
            )
            .await
    });
    let observed_wait = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            if task.is_finished() {
                return false;
            }
            let waiting: i64 = sqlx::query_scalar(
                "select count(*) from pg_stat_activity
                  where datname=current_database() and $1=any(pg_blocking_pids(pid))",
            )
            .bind(holder_pid)
            .fetch_one(&f.pool)
            .await
            .unwrap();
            if waiting > 0 {
                return true;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("decision must settle or wait behind the holder");
    holder.commit().await.unwrap();
    let response = task.await.unwrap();
    assert!(observed_wait, "decision must wait for the direct writer");
    assert_eq!(u16::from(response.status), 200);
    let body: Value = serde_json::from_slice(&response.body).unwrap();
    assert_eq!(body["request_id"], request.to_string());
    assert!(body["winner_decision_id"].is_string());
    assert_eq!(body["state"], "decision_saved");
    assert_eq!(
        body["decision"],
        json!({"kind":"permission","behavior":"allow","message":null})
    );
    let marker: Option<String> =
        sqlx::query_scalar("select reason from settings_consent_rejections where request_id=$1")
            .bind(request)
            .fetch_optional(&f.pool)
            .await
            .unwrap();
    assert_eq!(marker.as_deref(), Some("setting_changed"));
    let decided: Value = sqlx::query_scalar(
        "select payload from events
          where kind='request_decided' and conversation_id=$1
            and payload->>'request_id'=$2 order by scope_seq limit 1",
    )
    .bind(f.conversation)
    .bind(request.to_string())
    .fetch_one(&f.pool)
    .await
    .unwrap();
    assert_eq!(decided["request_id"], request.to_string());
    assert!(decided["winner_decision_id"].is_string());
    assert_eq!(
        decided["decision"],
        json!({"kind":"permission","behavior":"allow","message":null})
    );
    f.run_job_by_action("settings_change", Utc::now()).await;
    assert_eq!(f.request_state(request).await, "setting_changed");
    assert_eq!(
        f.get("/api/v1/hibernate-settings").await["idle_minutes"],
        60
    );
    let closed: i64 = sqlx::query_scalar(
        "select count(*) from events
          where kind='request_closed' and conversation_id=$1
            and payload->>'request_id'=$2",
    )
    .bind(f.conversation)
    .bind(request.to_string())
    .fetch_one(&f.pool)
    .await
    .unwrap();
    assert_eq!(closed, 1, "single finalization");
}

/// Свежее согласие после прямой записи применяется; отказ и повтор того же ключа
/// по-прежнему не создают лишних эффектов.
#[tokio::test]
async fn hibernate_fresh_allow_denial_and_replay_stay_safe() {
    use canterlot_hub::hibernate::HibernateSettings;
    let pool = canterlot_hub::testkit::db().await;
    let f = Fx::new(pool).await;
    let mut holder = f.pool.begin().await.unwrap();
    canterlot_hub::hibernate::replace_settings_in_tx(
        &mut holder,
        f.owner,
        &HibernateSettings {
            idle_minutes: Some(30),
        },
    )
    .await
    .unwrap();
    holder.commit().await.unwrap();

    let read = f.read_setting("hibernate").await;
    assert_eq!(read["value"]["idle_minutes"], 30);
    let (applied, _) = f
        .proposal(
            "settings.propose",
            json!({
                "setting":"hibernate",
                "after":{"idle_minutes":120},
                "reason":"свежее согласие",
                "base_revision":read["revision"],
                "read_proof":proof_of(&read),
            }),
        )
        .await;
    assert_eq!(f.decide(applied, "allow").await, 200);
    f.run_job_by_action("settings_change", Utc::now()).await;
    assert_eq!(f.request_state(applied).await, "decision_applied");
    assert_eq!(
        f.get("/api/v1/hibernate-settings").await["idle_minutes"],
        120
    );
    sqlx::query(
        "delete from scheduled_jobs where payload->>'action' in ('settings_change','note')",
    )
    .execute(&f.pool)
    .await
    .unwrap();

    let next = f.read_setting("hibernate").await;
    let (denied, _) = f
        .proposal(
            "settings.propose",
            json!({
                "setting":"hibernate",
                "after":{"idle_minutes":240},
                "reason":"обычный отказ",
                "base_revision":next["revision"],
                "read_proof":proof_of(&next),
            }),
        )
        .await;
    let path = format!(
        "/api/v1/conversations/{}/requests/{denied}/decision",
        f.conversation
    );
    let body = json!({"kind":"permission","behavior":"deny","message":null});
    let first = f
        .client
        .send(Method::POST, &path, Some("deny-op"), Some(body.clone()))
        .await;
    assert_eq!(u16::from(first.status), 200);
    let first_json: Value = serde_json::from_slice(&first.body).unwrap();
    sqlx::query("update requests set expires_at=now()-interval '1 minute' where id=$1")
        .bind(denied)
        .execute(&f.pool)
        .await
        .unwrap();
    let replay = f
        .client
        .send(Method::POST, &path, Some("deny-op"), Some(body))
        .await;
    assert_eq!(u16::from(replay.status), 200);
    assert_eq!(
        serde_json::from_slice::<Value>(&replay.body).unwrap(),
        first_json
    );
    let events: i64 = sqlx::query_scalar(
        "select count(*) from events
          where kind='request_decided' and conversation_id=$1
            and payload->>'request_id'=$2",
    )
    .bind(f.conversation)
    .bind(denied.to_string())
    .fetch_one(&f.pool)
    .await
    .unwrap();
    assert_eq!(events, 1);
    sqlx::query("update requests set expires_at=now()+interval '1 hour' where id=$1")
        .bind(denied)
        .execute(&f.pool)
        .await
        .unwrap();
    f.run_job_by_action("settings_change", Utc::now()).await;
    assert_eq!(f.request_state(denied).await, "declined");
    assert_eq!(
        f.get("/api/v1/hibernate-settings").await["idle_minutes"],
        120
    );
}

/// Настоящая потеря конфигурации облака в HTTP при живом сервисе задания:
/// согласие фиксирует устаревший результат, задание только финализирует отказ.
#[tokio::test]
async fn cloud_consent_configuration_loss_marks_stale_without_budget_mutation() {
    let pool = canterlot_hub::testkit::db().await;
    let f = Fx::new_cloud_http_missing(pool).await;
    let current = f.read_setting("cloud_budget").await;
    let revision = current["revision"].as_i64().unwrap();
    let (request, _) = f
        .proposal(
            "settings.propose",
            json!({
                "setting":"cloud_budget",
                "reason":"потеря конфигурации облака",
                "base_revision":revision,
                "after":{"monthly_budget_kopecks":100_000,"auto_mode":false},
            }),
        )
        .await;
    assert_eq!(f.decide(request, "allow").await, 200);
    assert_eq!(f.request_state(request).await, "decision_saved");
    let marker: Option<String> =
        sqlx::query_scalar("select reason from settings_consent_rejections where request_id=$1")
            .bind(request)
            .fetch_optional(&f.pool)
            .await
            .unwrap();
    assert_eq!(marker.as_deref(), Some("setting_changed"));
    f.run_job_by_action("settings_change", Utc::now()).await;
    assert_eq!(f.request_state(request).await, "setting_changed");
    let stored: (i64, i64) =
        sqlx::query_as("select monthly_budget_kopecks,revision from cloud_budget where singleton")
            .fetch_one(&f.pool)
            .await
            .unwrap();
    assert_eq!(stored, (0, 0));
    let read = f.read_setting("cloud_budget").await;
    assert_eq!(read["value"]["monthly_budget_kopecks"], 0);
    assert_eq!(read["revision"], 0);
    let closed: i64 = sqlx::query_scalar(
        "select count(*) from events
          where kind='request_closed' and conversation_id=$1
            and payload->>'request_id'=$2",
    )
    .bind(f.conversation)
    .bind(request.to_string())
    .fetch_one(&f.pool)
    .await
    .unwrap();
    assert_eq!(closed, 1, "single finalization");
}

async fn pending_settings_job(pool: &PgPool, request: Uuid) -> (Uuid, Value) {
    sqlx::query_as(
        "select id,payload from scheduled_jobs
          where kind='session_task' and state='pending'
            and payload->>'action'='settings_change'
            and payload->>'request_id'=$1 order by id limit 1",
    )
    .bind(request.to_string())
    .fetch_one(pool)
    .await
    .unwrap()
}

async fn set_go_permissions(f: &Fx, account: &str, auto: bool, delegates: bool) {
    let mut tx = f.pool.begin().await.unwrap();
    let current =
        canterlot_hub::go_policy::load_account_permissions_in_tx(&mut tx, f.owner, account)
            .await
            .unwrap();
    canterlot_hub::go_policy::save_account_permissions_in_tx(
        &mut tx,
        f.owner,
        account,
        auto,
        delegates,
        current.revision,
        Utc::now(),
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();
}

async fn schedule_note_text(f: &Fx) -> String {
    sqlx::query_scalar(
        "select payload->>'text' from scheduled_jobs
          where kind='session_task' and payload->>'action'='note' order by id desc limit 1",
    )
    .fetch_one(&f.pool)
    .await
    .unwrap()
}

/// Задание правки расписания сначала ждёт строку расписания, а не держит owner-lock:
/// иначе прямой писатель строки, ждущий owner, образовал бы цикл.
#[tokio::test]
async fn schedule_job_waits_on_row_before_owner_lock() {
    let pool = canterlot_hub::testkit::db().await;
    let f = Fx::new(pool).await;
    let id = f.seed_schedule("Строка", Some("work"), None).await;
    let current = f.read_schedule(Some(id)).await;
    let base_revision = current["revision"].as_i64().unwrap();
    let mut after = current["value"].clone();
    after["name"] = json!("Правка после строки");
    let (request, _) = f
        .proposal(
            "settings.propose",
            schedule_proposal(after, Some(id), base_revision),
        )
        .await;
    assert_eq!(f.decide(request, "allow").await, 200);
    let (job_id, payload) = pending_settings_job(&f.pool, request).await;
    let mut holder = f.pool.begin().await.unwrap();
    sqlx::query("select id from schedules where id=$1 for update")
        .bind(id)
        .fetch_one(&mut *holder)
        .await
        .unwrap();
    let holder_pid = pid(&mut holder).await;
    let task = tokio::spawn(settings_job(
        f.pool.clone(),
        f.context.clone(),
        f.owner,
        f.conversation,
        job_id,
        payload,
    ));
    waiting_behind(&f.pool, holder_pid, 1).await;
    let owner_free: bool = sqlx::query_scalar(
        "select pg_try_advisory_xact_lock(hashtextextended('canterlot:attributes:'||$1::text,0))",
    )
    .bind(f.owner)
    .fetch_one(&f.pool)
    .await
    .unwrap();
    holder.commit().await.unwrap();
    let _ = task.await.unwrap();
    assert!(
        owner_free,
        "the job must wait for the schedule row before taking the owner lock"
    );
    assert_eq!(f.request_state(request).await, "decision_applied");
    let stored: String = sqlx::query_scalar("select name from schedules where id=$1")
        .bind(id)
        .fetch_one(&f.pool)
        .await
        .unwrap();
    assert_eq!(stored, "Правка после строки");
}

/// Срок перепроверяется после ожидания строки расписания: задание не применяет
/// правку, если 24 часа истекли, пока держатель строки не отпускал lock.
#[tokio::test]
async fn schedule_job_rechecks_deadline_after_row_wait() {
    let pool = canterlot_hub::testkit::db().await;
    let f = Fx::new(pool).await;
    let id = f.seed_schedule("Строка", Some("work"), None).await;
    let current = f.read_schedule(Some(id)).await;
    let base_revision = current["revision"].as_i64().unwrap();
    let mut after = current["value"].clone();
    after["name"] = json!("Поздняя правка");
    let (request, _) = f
        .proposal(
            "settings.propose",
            schedule_proposal(after, Some(id), base_revision),
        )
        .await;
    assert_eq!(f.decide(request, "allow").await, 200);
    let (job_id, payload) = pending_settings_job(&f.pool, request).await;
    let mut holder = f.pool.begin().await.unwrap();
    sqlx::query("select id from schedules where id=$1 for update")
        .bind(id)
        .fetch_one(&mut *holder)
        .await
        .unwrap();
    let holder_pid = pid(&mut holder).await;
    let deadline: chrono::DateTime<Utc> =
        sqlx::query_scalar("select clock_timestamp() + interval '2 seconds'")
            .fetch_one(&f.pool)
            .await
            .unwrap();
    sqlx::query("update requests set expires_at=$2 where id=$1")
        .bind(request)
        .bind(deadline)
        .execute(&f.pool)
        .await
        .unwrap();
    let task = tokio::spawn(settings_job(
        f.pool.clone(),
        f.context.clone(),
        f.owner,
        f.conversation,
        job_id,
        payload,
    ));
    waiting_behind(&f.pool, holder_pid, 1).await;
    let still_live: bool = sqlx::query_scalar("select clock_timestamp() < $1")
        .bind(deadline)
        .fetch_one(&f.pool)
        .await
        .unwrap();
    assert!(still_live, "the job must wait while the deadline is live");
    let crossed = tokio::time::timeout(std::time::Duration::from_secs(10), async {
        loop {
            let crossed: bool = sqlx::query_scalar("select clock_timestamp() >= $1")
                .bind(deadline)
                .fetch_one(&f.pool)
                .await
                .unwrap();
            if crossed {
                break true;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("deadline predicate must become true within the safety bound");
    assert!(crossed, "the deadline must have crossed");
    holder.commit().await.unwrap();
    let _ = task.await.unwrap();
    assert_eq!(f.request_state(request).await, "expired");
    let stored: String = sqlx::query_scalar("select name from schedules where id=$1")
        .bind(id)
        .fetch_one(&f.pool)
        .await
        .unwrap();
    assert_eq!(stored, "Строка");
    let closed: Vec<Option<String>> = sqlx::query_scalar(
        "select payload->>'reason' from events
          where kind='request_closed' and conversation_id=$1
            and payload->>'request_id'=$2",
    )
    .bind(f.conversation)
    .bind(request.to_string())
    .fetch_all(&f.pool)
    .await
    .unwrap();
    assert_eq!(closed, vec![Some("expired".to_owned())]);
}

/// Создание расписания: отзыв и возврат доступа к целевой машине после открытия
/// карточки не проходит первое согласие и не создаёт расписание.
#[tokio::test]
async fn schedule_create_target_revoke_restore_before_consent_is_stale() {
    let pool = canterlot_hub::testkit::db().await;
    let f = Fx::new(pool).await;
    let remote = f.add_machine(true).await;
    let (request, _) = f
        .proposal(
            "settings.propose",
            schedule_proposal(schedule_value(remote, "/tmp/w"), None, 0),
        )
        .await;
    f.set_accepts(remote, false).await;
    f.set_accepts(remote, true).await;
    assert_eq!(f.decide(request, "allow").await, 200);
    assert_eq!(f.request_state(request).await, "decision_saved");
    let marker: Option<String> =
        sqlx::query_scalar("select reason from settings_consent_rejections where request_id=$1")
            .bind(request)
            .fetch_optional(&f.pool)
            .await
            .unwrap();
    assert_eq!(marker.as_deref(), Some("setting_changed"));
    f.run_job_by_action("settings_change", Utc::now()).await;
    assert_eq!(f.request_state(request).await, "setting_changed");
    let count: i64 = sqlx::query_scalar("select count(*) from schedules where owner_id=$1")
        .bind(f.owner)
        .fetch_one(&f.pool)
        .await
        .unwrap();
    assert_eq!(count, 0);
}

/// Создание расписания: отзыв и возврат доступа после согласия всё равно
/// перепроверяются при записи и закрывают карточку как устаревшую.
#[tokio::test]
async fn schedule_create_target_revoke_restore_after_consent_blocks_write() {
    let pool = canterlot_hub::testkit::db().await;
    let f = Fx::new(pool).await;
    let remote = f.add_machine(true).await;
    let (request, _) = f
        .proposal(
            "settings.propose",
            schedule_proposal(schedule_value(remote, "/tmp/w"), None, 0),
        )
        .await;
    assert_eq!(f.decide(request, "allow").await, 200);
    assert_eq!(f.request_state(request).await, "decision_saved");
    let marker: Option<String> =
        sqlx::query_scalar("select reason from settings_consent_rejections where request_id=$1")
            .bind(request)
            .fetch_optional(&f.pool)
            .await
            .unwrap();
    assert_eq!(marker, None, "first consent was valid");
    f.set_accepts(remote, false).await;
    f.set_accepts(remote, true).await;
    f.run_job_by_action("settings_change", Utc::now()).await;
    assert_eq!(f.request_state(request).await, "setting_changed");
    let count: i64 = sqlx::query_scalar("select count(*) from schedules where owner_id=$1")
        .bind(f.owner)
        .fetch_one(&f.pool)
        .await
        .unwrap();
    assert_eq!(count, 0);
}

/// Перенос существующего расписания на другую машину: отзыв и возврат доступа
/// к новой целевой машине до согласия инвалидирует карточку.
#[tokio::test]
async fn schedule_retarget_revoke_restore_before_consent_is_stale() {
    let pool = canterlot_hub::testkit::db().await;
    let f = Fx::new(pool).await;
    let id = f.seed_schedule("Старое", Some("work"), None).await;
    let current = f.read_schedule(Some(id)).await;
    let base_revision = current["revision"].as_i64().unwrap();
    let remote = f.add_machine(true).await;
    let mut after = current["value"].clone();
    after["name"] = json!("На другой машине");
    after["target"]["machine_id"] = json!(remote);
    let (request, _) = f
        .proposal(
            "settings.propose",
            schedule_proposal(after, Some(id), base_revision),
        )
        .await;
    f.set_accepts(remote, false).await;
    f.set_accepts(remote, true).await;
    assert_eq!(f.decide(request, "allow").await, 200);
    let marker: Option<String> =
        sqlx::query_scalar("select reason from settings_consent_rejections where request_id=$1")
            .bind(request)
            .fetch_optional(&f.pool)
            .await
            .unwrap();
    assert_eq!(marker.as_deref(), Some("setting_changed"));
    f.run_job_by_action("settings_change", Utc::now()).await;
    assert_eq!(f.request_state(request).await, "setting_changed");
    let stored: (String, i64, Value) =
        sqlx::query_as("select name,revision,target from schedules where id=$1")
            .bind(id)
            .fetch_one(&f.pool)
            .await
            .unwrap();
    assert_eq!(stored.0, "Старое");
    assert_eq!(stored.1, base_revision);
    assert_eq!(stored.2["machine_id"], json!(f.machine));
}

/// Перенос расписания: отзыв и возврат доступа к новой цели после согласия
/// блокирует запись и оставляет прежнюю цель.
#[tokio::test]
async fn schedule_retarget_revoke_restore_after_consent_blocks_write() {
    let pool = canterlot_hub::testkit::db().await;
    let f = Fx::new(pool).await;
    let id = f.seed_schedule("Старое", Some("work"), None).await;
    let current = f.read_schedule(Some(id)).await;
    let base_revision = current["revision"].as_i64().unwrap();
    let remote = f.add_machine(true).await;
    let mut after = current["value"].clone();
    after["name"] = json!("На другой машине");
    after["target"]["machine_id"] = json!(remote);
    let (request, _) = f
        .proposal(
            "settings.propose",
            schedule_proposal(after, Some(id), base_revision),
        )
        .await;
    assert_eq!(f.decide(request, "allow").await, 200);
    let marker: Option<String> =
        sqlx::query_scalar("select reason from settings_consent_rejections where request_id=$1")
            .bind(request)
            .fetch_optional(&f.pool)
            .await
            .unwrap();
    assert_eq!(marker, None, "first consent was valid");
    f.set_accepts(remote, false).await;
    f.set_accepts(remote, true).await;
    f.run_job_by_action("settings_change", Utc::now()).await;
    assert_eq!(f.request_state(request).await, "setting_changed");
    let stored: (String, i64, Value) =
        sqlx::query_as("select name,revision,target from schedules where id=$1")
            .bind(id)
            .fetch_one(&f.pool)
            .await
            .unwrap();
    assert_eq!(stored.0, "Старое");
    assert_eq!(stored.1, base_revision);
    assert_eq!(stored.2["machine_id"], json!(f.machine));
}

/// Цель «отчёт из сессии»: отзыв и возврат доступа к разговору-источнику после
/// предложения делает согласие устаревшим.
#[tokio::test]
async fn schedule_report_target_revoke_restore_before_consent_is_stale() {
    let pool = canterlot_hub::testkit::db().await;
    let f = Fx::new(pool).await;
    let parent = canterlot_hub::testkit::seed_conversation(&f.pool, f.owner, f.machine).await;
    let mut value = schedule_value(f.machine, "/tmp/w");
    value["target"] = json!({"kind": "session_report", "conversation_id": parent});
    let (request, _) = f
        .proposal("settings.propose", schedule_proposal(value, None, 0))
        .await;
    sqlx::query("update conversations set trashed_at=clock_timestamp() where id=$1")
        .bind(parent)
        .execute(&f.pool)
        .await
        .unwrap();
    sqlx::query("update conversations set trashed_at=null where id=$1")
        .bind(parent)
        .execute(&f.pool)
        .await
        .unwrap();
    assert_eq!(f.decide(request, "allow").await, 200);
    let marker: Option<String> =
        sqlx::query_scalar("select reason from settings_consent_rejections where request_id=$1")
            .bind(request)
            .fetch_optional(&f.pool)
            .await
            .unwrap();
    assert_eq!(marker.as_deref(), Some("setting_changed"));
    f.run_job_by_action("settings_change", Utc::now()).await;
    assert_eq!(f.request_state(request).await, "setting_changed");
    let count: i64 = sqlx::query_scalar("select count(*) from schedules where owner_id=$1")
        .bind(f.owner)
        .fetch_one(&f.pool)
        .await
        .unwrap();
    assert_eq!(count, 0);
}

/// Несвязанное обновление машины, не меняющее доступ, не инвалидирует карточку.
#[tokio::test]
async fn schedule_target_unrelated_machine_update_keeps_proposal_valid() {
    let pool = canterlot_hub::testkit::db().await;
    let f = Fx::new(pool).await;
    let remote = f.add_machine(true).await;
    let (request, _) = f
        .proposal(
            "settings.propose",
            schedule_proposal(schedule_value(remote, "/tmp/w"), None, 0),
        )
        .await;
    sqlx::query("update machines set reported_at=clock_timestamp() where id=$1")
        .bind(remote)
        .execute(&f.pool)
        .await
        .unwrap();
    f.allow(request).await;
    assert_eq!(f.request_state(request).await, "decision_applied");
    let stored: Vec<(Uuid, Value)> =
        sqlx::query_as("select id,target from schedules where owner_id=$1")
            .bind(f.owner)
            .fetch_all(&f.pool)
            .await
            .unwrap();
    assert_eq!(stored.len(), 1);
    assert_eq!(stored[0].1["machine_id"], json!(remote));
}

/// Разрешение Go отозвали и вернули до первого согласия: карточка фиксирует
/// отказ по pin-у уже при согласии и не создаёт расписание.
#[tokio::test]
async fn schedule_go_pin_revoke_restore_before_consent_is_rejected() {
    let pool = canterlot_hub::testkit::db().await;
    let f = Fx::new(pool).await;
    f.activate_go_pair("go-primary", true, true).await;
    let mut after = schedule_value(f.machine, "/tmp/w");
    after["go_intent"] = json!({"kind": "explicit", "account": "go-primary"});
    let (request, _) = f
        .proposal("settings.propose", schedule_proposal(after, None, 0))
        .await;
    set_go_permissions(&f, "go-primary", true, false).await;
    set_go_permissions(&f, "go-primary", true, true).await;
    assert_eq!(f.decide(request, "allow").await, 200);
    let marker: Option<String> =
        sqlx::query_scalar("select reason from settings_consent_rejections where request_id=$1")
            .bind(request)
            .fetch_optional(&f.pool)
            .await
            .unwrap();
    assert_eq!(marker.as_deref(), Some("go_permission_revoked"));
    f.run_job_by_action("settings_change", Utc::now()).await;
    assert_eq!(f.request_state(request).await, "decision_not_applied");
    let note = schedule_note_text(&f).await;
    assert!(note.contains("go_permission_revoked"), "{note}");
    let count: i64 = sqlx::query_scalar("select count(*) from schedules where owner_id=$1")
        .bind(f.owner)
        .fetch_one(&f.pool)
        .await
        .unwrap();
    assert_eq!(count, 0);
}

/// Разрешение Go отозвали после согласия, затем вернули: запись всё равно
/// отклоняется по сохранённому pin-у и расписание не создаётся.
#[tokio::test]
async fn schedule_go_pin_revoke_restore_after_consent_blocks_write() {
    let pool = canterlot_hub::testkit::db().await;
    let f = Fx::new(pool).await;
    f.activate_go_pair("go-primary", true, true).await;
    let mut after = schedule_value(f.machine, "/tmp/w");
    after["go_intent"] = json!({"kind": "explicit", "account": "go-primary"});
    let (request, _) = f
        .proposal("settings.propose", schedule_proposal(after, None, 0))
        .await;
    assert_eq!(f.decide(request, "allow").await, 200);
    let marker: Option<String> =
        sqlx::query_scalar("select reason from settings_consent_rejections where request_id=$1")
            .bind(request)
            .fetch_optional(&f.pool)
            .await
            .unwrap();
    assert_eq!(marker, None, "first consent was valid");
    set_go_permissions(&f, "go-primary", true, false).await;
    set_go_permissions(&f, "go-primary", true, true).await;
    f.run_job_by_action("settings_change", Utc::now()).await;
    assert_eq!(f.request_state(request).await, "decision_not_applied");
    let note = schedule_note_text(&f).await;
    assert!(note.contains("go_permission_revoked"), "{note}");
    let count: i64 = sqlx::query_scalar("select count(*) from schedules where owner_id=$1")
        .bind(f.owner)
        .fetch_one(&f.pool)
        .await
        .unwrap();
    assert_eq!(count, 0);
}

/// Действительный Go pin: явный выбор сохраняется и расписание создаётся.
#[tokio::test]
async fn schedule_go_pin_valid_control_applies() {
    let pool = canterlot_hub::testkit::db().await;
    let f = Fx::new(pool).await;
    f.activate_go_pair("go-primary", true, true).await;
    let mut after = schedule_value(f.machine, "/tmp/w");
    after["go_intent"] = json!({"kind": "explicit", "account": "go-primary"});
    let (request, _) = f
        .proposal("settings.propose", schedule_proposal(after, None, 0))
        .await;
    f.allow(request).await;
    assert_eq!(f.request_state(request).await, "decision_applied");
    let stored: Vec<(Option<String>, Option<String>)> =
        sqlx::query_as("select go_intent,go_account from schedules where owner_id=$1")
            .bind(f.owner)
            .fetch_all(&f.pool)
            .await
            .unwrap();
    assert_eq!(
        stored,
        vec![(Some("explicit".to_owned()), Some("go-primary".to_owned()))]
    );
}

/// Удалённое после согласия расписание не пересоздаётся и закрывается одним
/// устаревшим итогом.
#[tokio::test]
async fn schedule_deleted_after_consent_finalizes_stale_without_recreate() {
    let pool = canterlot_hub::testkit::db().await;
    let f = Fx::new(pool).await;
    let id = f.seed_schedule("Удалить", Some("work"), None).await;
    let current = f.read_schedule(Some(id)).await;
    let base_revision = current["revision"].as_i64().unwrap();
    let mut after = current["value"].clone();
    after["name"] = json!("После удаления");
    let (request, _) = f
        .proposal(
            "settings.propose",
            schedule_proposal(after, Some(id), base_revision),
        )
        .await;
    assert_eq!(f.decide(request, "allow").await, 200);
    sqlx::query("delete from schedules where id=$1")
        .bind(id)
        .execute(&f.pool)
        .await
        .unwrap();
    f.run_job_by_action("settings_change", Utc::now()).await;
    assert_eq!(f.request_state(request).await, "setting_changed");
    let count: i64 = sqlx::query_scalar("select count(*) from schedules where owner_id=$1")
        .bind(f.owner)
        .fetch_one(&f.pool)
        .await
        .unwrap();
    assert_eq!(count, 0);
    let closed: Vec<Option<String>> = sqlx::query_scalar(
        "select payload->>'reason' from events
          where kind='request_closed' and conversation_id=$1
            and payload->>'request_id'=$2",
    )
    .bind(f.conversation)
    .bind(request.to_string())
    .fetch_all(&f.pool)
    .await
    .unwrap();
    assert_eq!(closed, vec![Some("setting_changed".to_owned())]);
}

async fn consent_rejection_reason(f: &Fx, request: Uuid) -> Option<String> {
    sqlx::query_scalar("select reason from settings_consent_rejections where request_id=$1")
        .bind(request)
        .fetch_optional(&f.pool)
        .await
        .unwrap()
}

/// Недоступная цель при первом согласии на создание расписания оставляет
/// неавторизующий след; возврат доступа до задания и повтора не открывает запись.
#[tokio::test]
async fn schedule_blocked_create_target_records_consent_rejection_and_no_write_after_restore() {
    let pool = canterlot_hub::testkit::db().await;
    let f = Fx::new(pool).await;
    let remote = f.add_machine(true).await;
    let (request, _) = f
        .proposal(
            "settings.propose",
            schedule_proposal(schedule_value(remote, "/tmp/w"), None, 0),
        )
        .await;
    f.set_accepts(remote, false).await;
    assert_eq!(f.decide(request, "allow").await, 200);
    assert_eq!(
        consent_rejection_reason(&f, request).await.as_deref(),
        Some("target_blocked")
    );
    assert_eq!(f.request_state(request).await, "decision_saved");
    f.set_accepts(remote, true).await;
    assert_eq!(
        f.decide(request, "allow").await,
        200,
        "replay stays non-authorizing"
    );
    assert_eq!(
        consent_rejection_reason(&f, request).await.as_deref(),
        Some("target_blocked")
    );
    f.run_job_by_action("settings_change", Utc::now()).await;
    assert_eq!(f.request_state(request).await, "decision_not_applied");
    let note = schedule_note_text(&f).await;
    assert!(note.contains("target_blocked"), "{note}");
    let count: i64 = sqlx::query_scalar("select count(*) from schedules where owner_id=$1")
        .bind(f.owner)
        .fetch_one(&f.pool)
        .await
        .unwrap();
    assert_eq!(count, 0);
}

/// Недоступная новая цель при первом согласии на перенос расписания оставляет
/// неавторизующий след; возврат доступа до задания и повтора не меняет строку.
#[tokio::test]
async fn schedule_blocked_retarget_target_records_consent_rejection_and_no_write_after_restore() {
    let pool = canterlot_hub::testkit::db().await;
    let f = Fx::new(pool).await;
    let id = f.seed_schedule("Старое", Some("work"), None).await;
    let current = f.read_schedule(Some(id)).await;
    let base_revision = current["revision"].as_i64().unwrap();
    let remote = f.add_machine(true).await;
    let mut after = current["value"].clone();
    after["name"] = json!("На недоступной машине");
    after["target"]["machine_id"] = json!(remote);
    let (request, _) = f
        .proposal(
            "settings.propose",
            schedule_proposal(after, Some(id), base_revision),
        )
        .await;
    f.set_accepts(remote, false).await;
    assert_eq!(f.decide(request, "allow").await, 200);
    assert_eq!(
        consent_rejection_reason(&f, request).await.as_deref(),
        Some("target_blocked")
    );
    assert_eq!(f.request_state(request).await, "decision_saved");
    f.set_accepts(remote, true).await;
    assert_eq!(
        f.decide(request, "allow").await,
        200,
        "replay stays non-authorizing"
    );
    assert_eq!(
        consent_rejection_reason(&f, request).await.as_deref(),
        Some("target_blocked")
    );
    f.run_job_by_action("settings_change", Utc::now()).await;
    assert_eq!(f.request_state(request).await, "decision_not_applied");
    let stored: (String, i64, Value) =
        sqlx::query_as("select name,revision,target from schedules where id=$1")
            .bind(id)
            .fetch_one(&f.pool)
            .await
            .unwrap();
    assert_eq!(stored.0, "Старое");
    assert_eq!(stored.1, base_revision);
    assert_eq!(stored.2["machine_id"], json!(f.machine));
}

/// Недоступный разговор-источник отчёта при первом согласии оставляет
/// неавторизующий след; возврат разговора до задания не создаёт расписание.
#[tokio::test]
async fn schedule_blocked_report_target_records_consent_rejection_and_no_write_after_restore() {
    let pool = canterlot_hub::testkit::db().await;
    let f = Fx::new(pool).await;
    let parent = canterlot_hub::testkit::seed_conversation(&f.pool, f.owner, f.machine).await;
    let mut value = schedule_value(f.machine, "/tmp/w");
    value["target"] = json!({"kind": "session_report", "conversation_id": parent});
    let (request, _) = f
        .proposal("settings.propose", schedule_proposal(value, None, 0))
        .await;
    sqlx::query("update conversations set trashed_at=clock_timestamp() where id=$1")
        .bind(parent)
        .execute(&f.pool)
        .await
        .unwrap();
    assert_eq!(f.decide(request, "allow").await, 200);
    assert_eq!(
        consent_rejection_reason(&f, request).await.as_deref(),
        Some("target_blocked")
    );
    assert_eq!(f.request_state(request).await, "decision_saved");
    sqlx::query("update conversations set trashed_at=null where id=$1")
        .bind(parent)
        .execute(&f.pool)
        .await
        .unwrap();
    assert_eq!(
        f.decide(request, "allow").await,
        200,
        "replay stays non-authorizing"
    );
    assert_eq!(
        consent_rejection_reason(&f, request).await.as_deref(),
        Some("target_blocked")
    );
    f.run_job_by_action("settings_change", Utc::now()).await;
    assert_eq!(f.request_state(request).await, "decision_not_applied");
    let count: i64 = sqlx::query_scalar("select count(*) from schedules where owner_id=$1")
        .bind(f.owner)
        .fetch_one(&f.pool)
        .await
        .unwrap();
    assert_eq!(count, 0);
}

async fn cross_deadline(pool: &PgPool, deadline: chrono::DateTime<Utc>) {
    let still_live: bool = sqlx::query_scalar("select clock_timestamp() < $1")
        .bind(deadline)
        .fetch_one(pool)
        .await
        .unwrap();
    assert!(still_live, "the job must wait while the deadline is live");
    let crossed = tokio::time::timeout(std::time::Duration::from_secs(10), async {
        loop {
            let crossed: bool = sqlx::query_scalar("select clock_timestamp() >= $1")
                .bind(deadline)
                .fetch_one(pool)
                .await
                .unwrap();
            if crossed {
                break true;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("deadline predicate must become true within the safety bound");
    assert!(crossed, "the deadline must have crossed");
}

async fn advisory_waiter_appears(pool: &PgPool, holder_pid: i32) -> bool {
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            let chain: bool = sqlx::query_scalar(
                "select exists(
                   select 1
                     from pg_locks l
                     join pg_database db on db.oid=l.database
                     join pg_stat_activity w on w.pid=l.pid
                       and w.datname=current_database()
                     join pg_stat_activity d on d.datname=current_database()
                    where db.datname=current_database()
                      and l.locktype='advisory' and not l.granted
                      and d.pid = any(pg_blocking_pids(w.pid))
                      and $1 = any(pg_blocking_pids(d.pid))
                 )",
            )
            .bind(holder_pid)
            .fetch_one(pool)
            .await
            .unwrap();
            if chain {
                break true;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap_or(false)
}

fn routing_alt() -> Value {
    json!({"task_types":{"review":{"title":"Прямая правка","candidates":[
        {"harness":"claude_code","model":"sonnet[1m]"}],"expected_minutes":30}}})
}

/// Ожидание строки владельца не должно применять политику маршрутизации после истечения срока.
#[tokio::test]
async fn routing_row_wait_after_deadline_expires_without_write() {
    let pool = canterlot_hub::testkit::db().await;
    let f = Fx::new(pool).await;
    let base: i64 = sqlx::query_scalar("select routing_policy_revision from owners where id=$1")
        .bind(f.owner)
        .fetch_one(&f.pool)
        .await
        .unwrap();
    let (request, _) = f
        .proposal(
            "settings.propose_routing",
            json!({"policy":routing(),"reason":"срок на строке","base_revision":base}),
        )
        .await;
    assert_eq!(f.decide(request, "allow").await, 200);
    let (job_id, payload) = pending_settings_job(&f.pool, request).await;
    let mut holder = f.pool.begin().await.unwrap();
    sqlx::query("select 1 from owners where id=$1 for update")
        .bind(f.owner)
        .fetch_one(&mut *holder)
        .await
        .unwrap();
    let holder_pid = pid(&mut holder).await;
    let deadline: chrono::DateTime<Utc> =
        sqlx::query_scalar("select clock_timestamp() + interval '3 seconds'")
            .fetch_one(&f.pool)
            .await
            .unwrap();
    sqlx::query("update requests set expires_at=$2 where id=$1")
        .bind(request)
        .bind(deadline)
        .execute(&f.pool)
        .await
        .unwrap();
    let task = tokio::spawn(settings_job(
        f.pool.clone(),
        f.context.clone(),
        f.owner,
        f.conversation,
        job_id,
        payload,
    ));
    waiting_behind(&f.pool, holder_pid, 1).await;
    cross_deadline(&f.pool, deadline).await;
    holder.commit().await.unwrap();
    let _ = task.await.unwrap();
    assert_eq!(f.request_state(request).await, "expired");
    let stored: Option<Value> = sqlx::query_scalar("select routing_policy from owners where id=$1")
        .bind(f.owner)
        .fetch_one(&f.pool)
        .await
        .unwrap();
    assert_eq!(stored, None);
    let rev: i64 = sqlx::query_scalar("select routing_policy_revision from owners where id=$1")
        .bind(f.owner)
        .fetch_one(&f.pool)
        .await
        .unwrap();
    assert_eq!(rev, base);
    let changed: i64 =
        sqlx::query_scalar("select count(*) from events where kind='routing_policy_changed'")
            .fetch_one(&f.pool)
            .await
            .unwrap();
    assert_eq!(changed, 0);
}

/// Ожидание строки владельца не должно применять белый список после истечения срока.
#[tokio::test]
async fn whitelist_row_wait_after_deadline_expires_without_write() {
    let pool = canterlot_hub::testkit::db().await;
    let f = Fx::new(pool).await;
    let (request, _) = f
        .proposal("settings.propose_whitelist", whitelist_args("haiku"))
        .await;
    assert_eq!(f.decide(request, "allow").await, 200);
    let (job_id, payload) = pending_settings_job(&f.pool, request).await;
    let mut holder = f.pool.begin().await.unwrap();
    sqlx::query("select 1 from owners where id=$1 for update")
        .bind(f.owner)
        .fetch_one(&mut *holder)
        .await
        .unwrap();
    let holder_pid = pid(&mut holder).await;
    let deadline: chrono::DateTime<Utc> =
        sqlx::query_scalar("select clock_timestamp() + interval '3 seconds'")
            .fetch_one(&f.pool)
            .await
            .unwrap();
    sqlx::query("update requests set expires_at=$2 where id=$1")
        .bind(request)
        .bind(deadline)
        .execute(&f.pool)
        .await
        .unwrap();
    let task = tokio::spawn(settings_job(
        f.pool.clone(),
        f.context.clone(),
        f.owner,
        f.conversation,
        job_id,
        payload,
    ));
    waiting_behind(&f.pool, holder_pid, 1).await;
    cross_deadline(&f.pool, deadline).await;
    holder.commit().await.unwrap();
    let _ = task.await.unwrap();
    assert_eq!(f.request_state(request).await, "expired");
    let stored: Option<Value> =
        sqlx::query_scalar("select spawn_whitelist from owners where id=$1")
            .bind(f.owner)
            .fetch_one(&f.pool)
            .await
            .unwrap();
    assert_eq!(stored, None);
    let rev: i64 = sqlx::query_scalar("select spawn_whitelist_revision from owners where id=$1")
        .bind(f.owner)
        .fetch_one(&f.pool)
        .await
        .unwrap();
    assert_eq!(rev, 0);
    let changed: i64 =
        sqlx::query_scalar("select count(*) from events where kind='spawn_whitelist_changed'")
            .fetch_one(&f.pool)
            .await
            .unwrap();
    assert_eq!(changed, 0);
}

/// Новая настройка OpenCode ждёт строку машины и не пишет после истечения срока.
#[tokio::test]
async fn opencode_new_machine_wait_after_deadline_expires_without_write() {
    let pool = canterlot_hub::testkit::db().await;
    let f = Fx::new(pool).await;
    let machine = f.add_machine(false).await;
    let read = f
        .call("settings.opencode", json!({"machine_id": machine}))
        .await
        .unwrap();
    let (request, _) = f
        .proposal(
            "settings.propose_opencode",
            opencode_args(machine, only_free(), &read["revision"]),
        )
        .await;
    assert_eq!(f.decide(request, "allow").await, 200);
    let (job_id, payload) = pending_settings_job(&f.pool, request).await;
    let mut holder = f.pool.begin().await.unwrap();
    sqlx::query("select id from machines where id=$1 for update")
        .bind(machine)
        .fetch_one(&mut *holder)
        .await
        .unwrap();
    let holder_pid = pid(&mut holder).await;
    let deadline: chrono::DateTime<Utc> =
        sqlx::query_scalar("select clock_timestamp() + interval '3 seconds'")
            .fetch_one(&f.pool)
            .await
            .unwrap();
    sqlx::query("update requests set expires_at=$2 where id=$1")
        .bind(request)
        .bind(deadline)
        .execute(&f.pool)
        .await
        .unwrap();
    let task = tokio::spawn(settings_job(
        f.pool.clone(),
        f.context.clone(),
        f.owner,
        f.conversation,
        job_id,
        payload,
    ));
    waiting_behind(&f.pool, holder_pid, 1).await;
    cross_deadline(&f.pool, deadline).await;
    holder.commit().await.unwrap();
    let _ = task.await.unwrap();
    assert_eq!(f.request_state(request).await, "expired");
    assert_eq!(stored_opencode(&f, machine).await, None);
}

/// Существующая настройка OpenCode ждёт строку каталога и не пишет после истечения срока.
#[tokio::test]
async fn opencode_existing_catalog_wait_after_deadline_expires_without_write() {
    let pool = canterlot_hub::testkit::db().await;
    let f = Fx::new(pool).await;
    let machine = f.add_machine(false).await;
    f.put(
        &format!("/api/v1/machines/{machine}/opencode-catalog"),
        json!({"providers":["anthropic"]}),
    )
    .await;
    let read = f
        .call("settings.opencode", json!({"machine_id": machine}))
        .await
        .unwrap();
    let (request, _) = f
        .proposal(
            "settings.propose_opencode",
            opencode_args(machine, only_free(), &read["revision"]),
        )
        .await;
    assert_eq!(f.decide(request, "allow").await, 200);
    let (job_id, payload) = pending_settings_job(&f.pool, request).await;
    let mut holder = f.pool.begin().await.unwrap();
    sqlx::query("select 1 from machine_opencode_catalog where machine_id=$1 for update")
        .bind(machine)
        .fetch_one(&mut *holder)
        .await
        .unwrap();
    let holder_pid = pid(&mut holder).await;
    let deadline: chrono::DateTime<Utc> =
        sqlx::query_scalar("select clock_timestamp() + interval '3 seconds'")
            .fetch_one(&f.pool)
            .await
            .unwrap();
    sqlx::query("update requests set expires_at=$2 where id=$1")
        .bind(request)
        .bind(deadline)
        .execute(&f.pool)
        .await
        .unwrap();
    let task = tokio::spawn(settings_job(
        f.pool.clone(),
        f.context.clone(),
        f.owner,
        f.conversation,
        job_id,
        payload,
    ));
    waiting_behind(&f.pool, holder_pid, 1).await;
    cross_deadline(&f.pool, deadline).await;
    holder.commit().await.unwrap();
    let _ = task.await.unwrap();
    assert_eq!(f.request_state(request).await, "expired");
    let stored = stored_opencode(&f, machine).await.expect("old setting");
    assert_eq!(stored["providers"], json!(["anthropic"]));
    assert_eq!(stored["only_free"], false);
}

/// Прямой писатель политики держит owner-lock: первое согласие ждёт его и видит новую политику.
#[tokio::test]
async fn routing_direct_writer_serializes_with_first_consent() {
    let pool = canterlot_hub::testkit::db().await;
    let f = Fx::new(pool).await;
    let (request, _) = f
        .proposal(
            "settings.propose_routing",
            json!({"policy":routing(),"reason":"гонка","base_revision":0}),
        )
        .await;
    let mut holder = f.pool.begin().await.unwrap();
    sqlx::query("select 1 from owners where id=$1 for update")
        .bind(f.owner)
        .fetch_one(&mut *holder)
        .await
        .unwrap();
    let holder_pid = pid(&mut holder).await;
    let direct_client = f.client.clone();
    let direct = tokio::spawn(async move {
        direct_client
            .send(
                Method::PUT,
                "/api/v1/routing-policy",
                Some("direct-routing"),
                Some(json!({"policy":routing_alt(),"revision":0})),
            )
            .await
    });
    waiting_behind(&f.pool, holder_pid, 1).await;
    let decision_client = f.client.clone();
    let path = format!(
        "/api/v1/conversations/{}/requests/{request}/decision",
        f.conversation
    );
    let allow = tokio::spawn(async move {
        decision_client
            .send(
                Method::POST,
                &path,
                Some(&format!("decision-{request}")),
                Some(json!({"kind":"permission","behavior":"allow","message":null})),
            )
            .await
    });
    let observed = advisory_waiter_appears(&f.pool, holder_pid).await;
    holder.commit().await.unwrap();
    assert_eq!(u16::from(direct.await.unwrap().status), 200);
    assert_eq!(u16::from(allow.await.unwrap().status), 200);
    assert!(
        observed,
        "consent must wait behind the direct writer owner lock"
    );
    assert_eq!(
        consent_rejection_reason(&f, request).await.as_deref(),
        Some("setting_changed")
    );
    f.run_job_by_action("settings_change", Utc::now()).await;
    assert_eq!(f.request_state(request).await, "setting_changed");
    let stored: Option<Value> = sqlx::query_scalar("select routing_policy from owners where id=$1")
        .bind(f.owner)
        .fetch_one(&f.pool)
        .await
        .unwrap();
    let expected: canterlot_hub::session_tools::routing::Policy =
        serde_json::from_value(routing_alt()).unwrap();
    assert_eq!(stored, Some(serde_json::to_value(expected).unwrap()));
}

/// Прямой писатель политики сериализуется с заданием: старое задание не перезаписывает его.
#[tokio::test]
async fn routing_direct_writer_serializes_with_job() {
    let pool = canterlot_hub::testkit::db().await;
    let f = Fx::new(pool).await;
    let (request, _) = f
        .proposal(
            "settings.propose_routing",
            json!({"policy":routing(),"reason":"гонка","base_revision":0}),
        )
        .await;
    assert_eq!(f.decide(request, "allow").await, 200);
    let (job_id, payload) = pending_settings_job(&f.pool, request).await;
    let mut holder = f.pool.begin().await.unwrap();
    sqlx::query("select 1 from owners where id=$1 for update")
        .bind(f.owner)
        .fetch_one(&mut *holder)
        .await
        .unwrap();
    let holder_pid = pid(&mut holder).await;
    let direct_client = f.client.clone();
    let direct = tokio::spawn(async move {
        direct_client
            .send(
                Method::PUT,
                "/api/v1/routing-policy",
                Some("direct-routing-job"),
                Some(json!({"policy":routing_alt(),"revision":0})),
            )
            .await
    });
    waiting_behind(&f.pool, holder_pid, 1).await;
    let task = tokio::spawn(settings_job(
        f.pool.clone(),
        f.context.clone(),
        f.owner,
        f.conversation,
        job_id,
        payload,
    ));
    let observed = advisory_waiter_appears(&f.pool, holder_pid).await;
    holder.commit().await.unwrap();
    assert_eq!(u16::from(direct.await.unwrap().status), 200);
    let _ = task.await.unwrap();
    assert!(
        observed,
        "job must wait behind the direct writer owner lock"
    );
    assert_eq!(f.request_state(request).await, "setting_changed");
    let stored: Option<Value> = sqlx::query_scalar("select routing_policy from owners where id=$1")
        .bind(f.owner)
        .fetch_one(&f.pool)
        .await
        .unwrap();
    let expected: canterlot_hub::session_tools::routing::Policy =
        serde_json::from_value(routing_alt()).unwrap();
    assert_eq!(stored, Some(serde_json::to_value(expected).unwrap()));
}

/// Прямой писатель белого списка держит owner-lock: первое согласие ждёт его и видит новый список.
#[tokio::test]
async fn whitelist_direct_writer_serializes_with_first_consent() {
    let pool = canterlot_hub::testkit::db().await;
    let f = Fx::new(pool).await;
    let (request, _) = f
        .proposal("settings.propose_whitelist", whitelist_args("haiku"))
        .await;
    let mut holder = f.pool.begin().await.unwrap();
    sqlx::query("select 1 from owners where id=$1 for update")
        .bind(f.owner)
        .fetch_one(&mut *holder)
        .await
        .unwrap();
    let holder_pid = pid(&mut holder).await;
    let direct_client = f.client.clone();
    let direct = tokio::spawn(async move {
        direct_client
            .send(
                Method::PUT,
                "/api/v1/spawn-whitelist",
                Some("direct-whitelist"),
                Some(json!({"entries":[{"harness":"claude_code","model":"sonnet"}]})),
            )
            .await
    });
    waiting_behind(&f.pool, holder_pid, 1).await;
    let decision_client = f.client.clone();
    let path = format!(
        "/api/v1/conversations/{}/requests/{request}/decision",
        f.conversation
    );
    let allow = tokio::spawn(async move {
        decision_client
            .send(
                Method::POST,
                &path,
                Some(&format!("decision-{request}")),
                Some(json!({"kind":"permission","behavior":"allow","message":null})),
            )
            .await
    });
    let observed = advisory_waiter_appears(&f.pool, holder_pid).await;
    holder.commit().await.unwrap();
    assert_eq!(u16::from(direct.await.unwrap().status), 200);
    assert_eq!(u16::from(allow.await.unwrap().status), 200);
    assert!(
        observed,
        "consent must wait behind the direct writer owner lock"
    );
    assert_eq!(
        consent_rejection_reason(&f, request).await.as_deref(),
        Some("setting_changed")
    );
    f.run_job_by_action("settings_change", Utc::now()).await;
    assert_eq!(f.request_state(request).await, "setting_changed");
    let stored: Option<Value> =
        sqlx::query_scalar("select spawn_whitelist from owners where id=$1")
            .bind(f.owner)
            .fetch_one(&f.pool)
            .await
            .unwrap();
    assert_eq!(
        stored,
        Some(json!([{"harness":"claude_code","model":"sonnet"}]))
    );
}

/// Прямая правка OpenCode сериализуется с заданием: старое задание не перезаписывает новую настройку.
#[tokio::test]
async fn opencode_direct_writer_serializes_with_job() {
    let pool = canterlot_hub::testkit::db().await;
    let f = Fx::new(pool).await;
    let machine = f.add_machine(false).await;
    f.put(
        &format!("/api/v1/machines/{machine}/opencode-catalog"),
        json!({"providers":["anthropic"]}),
    )
    .await;
    let read = f
        .call("settings.opencode", json!({"machine_id": machine}))
        .await
        .unwrap();
    let (request, _) = f
        .proposal(
            "settings.propose_opencode",
            opencode_args(machine, only_free(), &read["revision"]),
        )
        .await;
    assert_eq!(f.decide(request, "allow").await, 200);
    let (job_id, payload) = pending_settings_job(&f.pool, request).await;
    let mut holder = f.pool.begin().await.unwrap();
    sqlx::query("select 1 from machine_opencode_catalog where machine_id=$1 for update")
        .bind(machine)
        .fetch_one(&mut *holder)
        .await
        .unwrap();
    let holder_pid = pid(&mut holder).await;
    let direct_client = f.client.clone();
    let direct = tokio::spawn(async move {
        direct_client
            .send(
                Method::PUT,
                &format!("/api/v1/machines/{machine}/opencode-catalog"),
                Some("direct-opencode-job"),
                Some(json!({"providers":["openrouter"]})),
            )
            .await
    });
    waiting_behind(&f.pool, holder_pid, 1).await;
    let task = tokio::spawn(settings_job(
        f.pool.clone(),
        f.context.clone(),
        f.owner,
        f.conversation,
        job_id,
        payload,
    ));
    let observed = advisory_waiter_appears(&f.pool, holder_pid).await;
    holder.commit().await.unwrap();
    assert_eq!(u16::from(direct.await.unwrap().status), 200);
    let _ = task.await.unwrap();
    assert!(
        observed,
        "job must wait behind the direct writer owner lock"
    );
    assert_eq!(f.request_state(request).await, "setting_changed");
    let stored = stored_opencode(&f, machine).await.expect("direct setting");
    assert_eq!(stored["providers"], json!(["openrouter"]));
}

/// Сброс и возврат прежней настройки OpenCode после открытия карточки гасят согласие.
#[tokio::test]
async fn opencode_reset_and_restore_invalidate_consent_without_overwrite() {
    let pool = canterlot_hub::testkit::db().await;
    let f = Fx::new(pool).await;
    let machine = f.add_machine(false).await;
    let path = format!("/api/v1/machines/{machine}/opencode-catalog");
    f.put(&path, json!({"providers":["anthropic"]})).await;
    let read = f
        .call("settings.opencode", json!({"machine_id": machine}))
        .await
        .unwrap();
    let (request, _) = f
        .proposal(
            "settings.propose_opencode",
            opencode_args(machine, only_free(), &read["revision"]),
        )
        .await;
    let reset = f.client.send(Method::DELETE, &path, None, None).await;
    assert_eq!(u16::from(reset.status), 200);
    assert_eq!(stored_opencode(&f, machine).await, None);
    f.put(&path, json!({"providers":["anthropic"]})).await;
    assert_eq!(f.decide(request, "allow").await, 200);
    assert_eq!(
        consent_rejection_reason(&f, request).await.as_deref(),
        Some("setting_changed")
    );
    f.run_job_by_action("settings_change", Utc::now()).await;
    assert_eq!(f.request_state(request).await, "setting_changed");
    let stored = stored_opencode(&f, machine)
        .await
        .expect("restored setting");
    assert_eq!(stored["providers"], json!(["anthropic"]));
    assert_eq!(stored["only_free"], false);
}

/// Несвязанное обновление машины не инвалидирует действительное согласие OpenCode.
#[tokio::test]
async fn opencode_unrelated_machine_update_keeps_proposal_valid() {
    let pool = canterlot_hub::testkit::db().await;
    let f = Fx::new(pool).await;
    let machine = f.add_machine(false).await;
    let read = f
        .call("settings.opencode", json!({"machine_id": machine}))
        .await
        .unwrap();
    let (request, _) = f
        .proposal(
            "settings.propose_opencode",
            opencode_args(machine, only_free(), &read["revision"]),
        )
        .await;
    sqlx::query("update machines set reported_at=clock_timestamp() where id=$1")
        .bind(machine)
        .execute(&f.pool)
        .await
        .unwrap();
    f.allow(request).await;
    assert_eq!(f.request_state(request).await, "decision_applied");
    let stored = stored_opencode(&f, machine).await.expect("setting");
    assert_eq!(stored["only_free"], true);
}

/// Ожидание строки пресета не должно применять правку после истечения срока.
#[tokio::test]
async fn preset_row_wait_after_deadline_expires_without_write() {
    let pool = canterlot_hub::testkit::db().await;
    let f = Fx::new(pool).await;
    let preset = f.new_preset().await;
    let (request, _) = f
        .proposal(
            "settings.propose_preset",
            json!({"id":preset.to_string(),"reason":"срок на строке","base_revision":1,"text":"новый текст"}),
        )
        .await;
    assert_eq!(f.decide(request, "allow").await, 200);
    let (job_id, payload) = pending_settings_job(&f.pool, request).await;
    let mut holder = f.pool.begin().await.unwrap();
    sqlx::query("select id from instruction_presets where id=$1 for update")
        .bind(preset)
        .fetch_one(&mut *holder)
        .await
        .unwrap();
    let holder_pid = pid(&mut holder).await;
    let deadline: chrono::DateTime<Utc> =
        sqlx::query_scalar("select clock_timestamp() + interval '3 seconds'")
            .fetch_one(&f.pool)
            .await
            .unwrap();
    sqlx::query("update requests set expires_at=$2 where id=$1")
        .bind(request)
        .bind(deadline)
        .execute(&f.pool)
        .await
        .unwrap();
    let task = tokio::spawn(settings_job(
        f.pool.clone(),
        f.context.clone(),
        f.owner,
        f.conversation,
        job_id,
        payload,
    ));
    waiting_behind(&f.pool, holder_pid, 1).await;
    cross_deadline(&f.pool, deadline).await;
    holder.commit().await.unwrap();
    let _ = task.await.unwrap();
    assert_eq!(f.request_state(request).await, "expired");
    let revision: i64 = sqlx::query_scalar("select revision from instruction_presets where id=$1")
        .bind(preset)
        .fetch_one(&f.pool)
        .await
        .unwrap();
    assert_eq!(revision, 1);
    let text: (String, i64) = sqlx::query_as(
        "select text,(select count(*) from instruction_preset_revisions where preset_id=$1)
           from instruction_preset_revisions where preset_id=$1 and revision=1",
    )
    .bind(preset)
    .fetch_one(&f.pool)
    .await
    .unwrap();
    assert_eq!(text, ("старый текст".to_owned(), 1));
    let events: i64 =
        sqlx::query_scalar("select count(*) from events where kind='instruction_preset_changed'")
            .fetch_one(&f.pool)
            .await
            .unwrap();
    assert_eq!(events, 0);
    let closed: Vec<Option<String>> = sqlx::query_scalar(
        "select payload->>'reason' from events
          where kind='request_closed' and conversation_id=$1
            and payload->>'request_id'=$2",
    )
    .bind(f.conversation)
    .bind(request.to_string())
    .fetch_all(&f.pool)
    .await
    .unwrap();
    assert_eq!(closed, vec![Some("expired".to_owned())]);
}

/// Ожидание строки заготовки не должно применять правку после истечения срока.
#[tokio::test]
async fn snippet_row_wait_after_deadline_expires_without_write() {
    let pool = canterlot_hub::testkit::db().await;
    let f = Fx::new(pool).await;
    let (create, _) = f
        .proposal(
            "settings.propose",
            json!({"setting":"snippet","reason":"новая","base_revision":0,
                   "after":{"title":"Проверка","body":"запусти тесты"}}),
        )
        .await;
    f.allow(create).await;
    let list = f.get("/api/v1/message-snippets").await;
    let id: Uuid = serde_json::from_value(list[0]["id"].clone()).unwrap();
    let (request, _) = f
        .proposal(
            "settings.propose",
            json!({"setting":"snippet","snippet_id":id,"reason":"правка","base_revision":1,
                   "after":{"title":"Проверка","body":"новое тело"}}),
        )
        .await;
    assert_eq!(f.decide(request, "allow").await, 200);
    let (job_id, payload) = pending_settings_job(&f.pool, request).await;
    let mut holder = f.pool.begin().await.unwrap();
    sqlx::query("select id from message_snippets where id=$1 for update")
        .bind(id)
        .fetch_one(&mut *holder)
        .await
        .unwrap();
    let holder_pid = pid(&mut holder).await;
    let deadline: chrono::DateTime<Utc> =
        sqlx::query_scalar("select clock_timestamp() + interval '3 seconds'")
            .fetch_one(&f.pool)
            .await
            .unwrap();
    sqlx::query("update requests set expires_at=$2 where id=$1")
        .bind(request)
        .bind(deadline)
        .execute(&f.pool)
        .await
        .unwrap();
    let task = tokio::spawn(settings_job(
        f.pool.clone(),
        f.context.clone(),
        f.owner,
        f.conversation,
        job_id,
        payload,
    ));
    waiting_behind(&f.pool, holder_pid, 1).await;
    cross_deadline(&f.pool, deadline).await;
    holder.commit().await.unwrap();
    let _ = task.await.unwrap();
    assert_eq!(f.request_state(request).await, "expired");
    let stored: (String, i64) =
        sqlx::query_as("select body,revision from message_snippets where id=$1")
            .bind(id)
            .fetch_one(&f.pool)
            .await
            .unwrap();
    assert_eq!(stored, ("запусти тесты".to_owned(), 1));
    let events: i64 =
        sqlx::query_scalar("select count(*) from events where kind='message_snippet_changed'")
            .fetch_one(&f.pool)
            .await
            .unwrap();
    assert_eq!(events, 1, "only the creation event exists");
    let closed: Vec<Option<String>> = sqlx::query_scalar(
        "select payload->>'reason' from events
          where kind='request_closed' and conversation_id=$1
            and payload->>'request_id'=$2",
    )
    .bind(f.conversation)
    .bind(request.to_string())
    .fetch_all(&f.pool)
    .await
    .unwrap();
    assert_eq!(closed, vec![Some("expired".to_owned())]);
}

/// Создание заготовки ждёт строку владельца и не пишет после истечения срока.
#[tokio::test]
async fn snippet_create_owner_wait_after_deadline_expires_without_write() {
    let pool = canterlot_hub::testkit::db().await;
    let f = Fx::new(pool).await;
    let (request, _) = f
        .proposal(
            "settings.propose",
            json!({"setting":"snippet","reason":"новая","base_revision":0,
                   "after":{"title":"Проверка","body":"запусти тесты"}}),
        )
        .await;
    assert_eq!(f.decide(request, "allow").await, 200);
    let (job_id, payload) = pending_settings_job(&f.pool, request).await;
    let mut holder = f.pool.begin().await.unwrap();
    sqlx::query("select id from owners where id=$1 for update")
        .bind(f.owner)
        .fetch_one(&mut *holder)
        .await
        .unwrap();
    let holder_pid = pid(&mut holder).await;
    let deadline: chrono::DateTime<Utc> =
        sqlx::query_scalar("select clock_timestamp() + interval '3 seconds'")
            .fetch_one(&f.pool)
            .await
            .unwrap();
    sqlx::query("update requests set expires_at=$2 where id=$1")
        .bind(request)
        .bind(deadline)
        .execute(&f.pool)
        .await
        .unwrap();
    let task = tokio::spawn(settings_job(
        f.pool.clone(),
        f.context.clone(),
        f.owner,
        f.conversation,
        job_id,
        payload,
    ));
    waiting_behind(&f.pool, holder_pid, 1).await;
    cross_deadline(&f.pool, deadline).await;
    holder.commit().await.unwrap();
    let _ = task.await.unwrap();
    assert_eq!(f.request_state(request).await, "expired");
    let count: i64 = sqlx::query_scalar("select count(*) from message_snippets where owner_id=$1")
        .bind(f.owner)
        .fetch_one(&f.pool)
        .await
        .unwrap();
    assert_eq!(count, 0);
    let events: i64 =
        sqlx::query_scalar("select count(*) from events where kind='message_snippet_changed'")
            .fetch_one(&f.pool)
            .await
            .unwrap();
    assert_eq!(events, 0);
    let closed: Vec<Option<String>> = sqlx::query_scalar(
        "select payload->>'reason' from events
          where kind='request_closed' and conversation_id=$1
            and payload->>'request_id'=$2",
    )
    .bind(f.conversation)
    .bind(request.to_string())
    .fetch_all(&f.pool)
    .await
    .unwrap();
    assert_eq!(closed, vec![Some("expired".to_owned())]);
}

/// Правка и возврат прежнего заголовка пресета под ожиданием гасят карточку.
#[tokio::test]
async fn preset_change_restore_while_blocked_stays_setting_changed() {
    let pool = canterlot_hub::testkit::db().await;
    let f = Fx::new(pool).await;
    let preset = f.new_preset().await;
    let (request, _) = f
        .proposal(
            "settings.propose_preset",
            json!({"id":preset.to_string(),"reason":"гонка","base_revision":1,"text":"новый текст"}),
        )
        .await;
    assert_eq!(f.decide(request, "allow").await, 200);
    let (job_id, payload) = pending_settings_job(&f.pool, request).await;
    let mut holder = f.pool.begin().await.unwrap();
    sqlx::query("select id from instruction_presets where id=$1 for update")
        .bind(preset)
        .fetch_one(&mut *holder)
        .await
        .unwrap();
    let holder_pid = pid(&mut holder).await;
    let task = tokio::spawn(settings_job(
        f.pool.clone(),
        f.context.clone(),
        f.owner,
        f.conversation,
        job_id,
        payload,
    ));
    waiting_behind(&f.pool, holder_pid, 1).await;
    sqlx::query("update instruction_presets set title='Временное' where id=$1")
        .bind(preset)
        .execute(&mut *holder)
        .await
        .unwrap();
    sqlx::query("update instruction_presets set title='Проект' where id=$1")
        .bind(preset)
        .execute(&mut *holder)
        .await
        .unwrap();
    holder.commit().await.unwrap();
    let _ = task.await.unwrap();
    assert_eq!(f.request_state(request).await, "setting_changed");
    let revision: i64 = sqlx::query_scalar("select revision from instruction_presets where id=$1")
        .bind(preset)
        .fetch_one(&f.pool)
        .await
        .unwrap();
    assert_eq!(revision, 1);
    let text: String = sqlx::query_scalar(
        "select text from instruction_preset_revisions where preset_id=$1 and revision=1",
    )
    .bind(preset)
    .fetch_one(&f.pool)
    .await
    .unwrap();
    assert_eq!(text, "старый текст");
}

/// Правка и возврат прежнего тела заготовки под ожиданием гасят карточку.
#[tokio::test]
async fn snippet_change_restore_while_blocked_stays_setting_changed() {
    let pool = canterlot_hub::testkit::db().await;
    let f = Fx::new(pool).await;
    let (create, _) = f
        .proposal(
            "settings.propose",
            json!({"setting":"snippet","reason":"новая","base_revision":0,
                   "after":{"title":"Проверка","body":"запусти тесты"}}),
        )
        .await;
    f.allow(create).await;
    let list = f.get("/api/v1/message-snippets").await;
    let id: Uuid = serde_json::from_value(list[0]["id"].clone()).unwrap();
    let (request, _) = f
        .proposal(
            "settings.propose",
            json!({"setting":"snippet","snippet_id":id,"reason":"гонка","base_revision":1,
                   "after":{"title":"Проверка","body":"новое тело"}}),
        )
        .await;
    assert_eq!(f.decide(request, "allow").await, 200);
    let (job_id, payload) = pending_settings_job(&f.pool, request).await;
    let mut holder = f.pool.begin().await.unwrap();
    sqlx::query("select id from message_snippets where id=$1 for update")
        .bind(id)
        .fetch_one(&mut *holder)
        .await
        .unwrap();
    let holder_pid = pid(&mut holder).await;
    let task = tokio::spawn(settings_job(
        f.pool.clone(),
        f.context.clone(),
        f.owner,
        f.conversation,
        job_id,
        payload,
    ));
    waiting_behind(&f.pool, holder_pid, 1).await;
    sqlx::query("update message_snippets set body='временное' where id=$1")
        .bind(id)
        .execute(&mut *holder)
        .await
        .unwrap();
    sqlx::query("update message_snippets set body='запусти тесты' where id=$1")
        .bind(id)
        .execute(&mut *holder)
        .await
        .unwrap();
    holder.commit().await.unwrap();
    let _ = task.await.unwrap();
    assert_eq!(f.request_state(request).await, "setting_changed");
    let stored: (String, i64) =
        sqlx::query_as("select body,revision from message_snippets where id=$1")
            .bind(id)
            .fetch_one(&f.pool)
            .await
            .unwrap();
    assert_eq!(stored, ("запусти тесты".to_owned(), 1));
    let events: i64 =
        sqlx::query_scalar("select count(*) from events where kind='message_snippet_changed'")
            .fetch_one(&f.pool)
            .await
            .unwrap();
    assert_eq!(events, 1, "no update event from the blocked card");
}

/// Сырые зависимости словаря диктовки перепроверяются под замком после ожидания.
#[tokio::test]
async fn dictation_raw_change_restore_while_blocked_stays_setting_changed() {
    let pool = canterlot_hub::testkit::db().await;
    let f = Fx::new(pool).await;
    sqlx::query(
        "insert into dictation_terms(owner_id,position,pattern,replacement)
         values($1,0,'мейн','main')",
    )
    .bind(f.owner)
    .execute(&f.pool)
    .await
    .unwrap();
    let current = f.read_setting("dictation_terms").await;
    let revision = current["revision"].as_i64().unwrap();
    let (request, _) = f
        .proposal(
            "settings.propose",
            json!({"setting":"dictation_terms","reason":"гонка","base_revision":revision,
                   "read_proof":proof_of(&current),
                   "after":{"terms":[{"pattern":"мейн","replacement":"main2"}]}}),
        )
        .await;
    assert_eq!(f.decide(request, "allow").await, 200);
    let (job_id, payload) = pending_settings_job(&f.pool, request).await;
    let mut holder = f.pool.begin().await.unwrap();
    sqlx::query("select id from owners where id=$1 for update")
        .bind(f.owner)
        .fetch_one(&mut *holder)
        .await
        .unwrap();
    let holder_pid = pid(&mut holder).await;
    let task = tokio::spawn(settings_job(
        f.pool.clone(),
        f.context.clone(),
        f.owner,
        f.conversation,
        job_id,
        payload,
    ));
    waiting_behind(&f.pool, holder_pid, 1).await;
    sqlx::query(
        "update dictation_terms set replacement='temporary' where owner_id=$1 and pattern='мейн'",
    )
    .bind(f.owner)
    .execute(&mut *holder)
    .await
    .unwrap();
    sqlx::query(
        "update dictation_terms set replacement='main' where owner_id=$1 and pattern='мейн'",
    )
    .bind(f.owner)
    .execute(&mut *holder)
    .await
    .unwrap();
    holder.commit().await.unwrap();
    let _ = task.await.unwrap();
    assert_eq!(f.request_state(request).await, "setting_changed");
    let stored: Vec<(String, String)> =
        sqlx::query_as("select pattern,replacement from dictation_terms where owner_id=$1")
            .bind(f.owner)
            .fetch_all(&f.pool)
            .await
            .unwrap();
    assert_eq!(stored, vec![("мейн".to_owned(), "main".to_owned())]);
}

/// Действительные правки пресета, заготовки и словаря проходят с новыми замками.
#[tokio::test]
async fn text_locks_valid_controls_apply() {
    let pool = canterlot_hub::testkit::db().await;
    let f = Fx::new(pool).await;
    let preset = f.new_preset().await;
    let (preset_request, _) = f
        .proposal(
            "settings.propose_preset",
            json!({"id":preset.to_string(),"reason":"правка","base_revision":1,"text":"новый текст"}),
        )
        .await;
    f.allow(preset_request).await;
    assert_eq!(f.request_state(preset_request).await, "decision_applied");
    let preset_text: String = sqlx::query_scalar(
        "select text from instruction_preset_revisions where preset_id=$1 and revision=2",
    )
    .bind(preset)
    .fetch_one(&f.pool)
    .await
    .unwrap();
    assert_eq!(preset_text, "новый текст");

    let (create, _) = f
        .proposal(
            "settings.propose",
            json!({"setting":"snippet","reason":"новая","base_revision":0,
                   "after":{"title":"Проверка","body":"запусти тесты"}}),
        )
        .await;
    f.allow(create).await;
    let list = f.get("/api/v1/message-snippets").await;
    let id: Uuid = serde_json::from_value(list[0]["id"].clone()).unwrap();
    let (edit, _) = f
        .proposal(
            "settings.propose",
            json!({"setting":"snippet","snippet_id":id,"reason":"правка","base_revision":1,
                   "after":{"title":"Проверка","body":"новое тело"}}),
        )
        .await;
    f.allow(edit).await;
    assert_eq!(f.request_state(edit).await, "decision_applied");
    let snippet: (String, i64) =
        sqlx::query_as("select body,revision from message_snippets where id=$1")
            .bind(id)
            .fetch_one(&f.pool)
            .await
            .unwrap();
    assert_eq!(snippet, ("новое тело".to_owned(), 2));

    let (dictation, _, _) = f
        .propose_now(
            "dictation_terms",
            json!({"terms":[{"pattern":"мейн","replacement":"main"}]}),
        )
        .await;
    f.allow(dictation).await;
    assert_eq!(f.request_state(dictation).await, "decision_applied");
    let view = f.get("/api/v1/dictation/terms").await;
    assert_eq!(
        view["terms"],
        json!([{"pattern":"мейн","replacement":"main"}])
    );
}

/// Ожидание строки облака не должно применять бюджет после истечения срока.
#[tokio::test]
async fn cloud_budget_row_wait_after_deadline_expires_without_write() {
    let pool = canterlot_hub::testkit::db().await;
    let f = Fx::new_cloud(pool).await;
    let before: (i64, bool, i64) = sqlx::query_as(
        "select monthly_budget_kopecks,auto_mode,revision from cloud_budget where singleton",
    )
    .fetch_one(&f.pool)
    .await
    .unwrap();
    let (request, _, _) = f
        .propose_now(
            "cloud_budget",
            json!({"monthly_budget_kopecks":100_000,"auto_mode":false}),
        )
        .await;
    assert_eq!(f.decide(request, "allow").await, 200);
    let (job_id, payload) = pending_settings_job(&f.pool, request).await;
    let mut holder = f.pool.begin().await.unwrap();
    sqlx::query("select 1 from cloud_budget where singleton for update")
        .fetch_one(&mut *holder)
        .await
        .unwrap();
    let holder_pid = pid(&mut holder).await;
    let deadline: chrono::DateTime<Utc> =
        sqlx::query_scalar("select clock_timestamp() + interval '3 seconds'")
            .fetch_one(&f.pool)
            .await
            .unwrap();
    sqlx::query("update requests set expires_at=$2 where id=$1")
        .bind(request)
        .bind(deadline)
        .execute(&f.pool)
        .await
        .unwrap();
    let task = tokio::spawn(settings_job(
        f.pool.clone(),
        f.context.clone(),
        f.owner,
        f.conversation,
        job_id,
        payload,
    ));
    let observed_wait = cloud_job_waits_behind(&f.pool, holder_pid, || task.is_finished()).await;
    let observed_while_live = if observed_wait {
        let live: bool = sqlx::query_scalar("select clock_timestamp() < $1")
            .bind(deadline)
            .fetch_one(&f.pool)
            .await
            .unwrap();
        if live {
            cross_deadline(&f.pool, deadline).await;
        }
        live
    } else {
        false
    };
    holder.commit().await.unwrap();
    let _ = task.await.unwrap();
    assert!(observed_wait, "the job must wait for the cloud row");
    assert!(
        observed_while_live,
        "the job must wait while the deadline is live"
    );
    assert_eq!(f.request_state(request).await, "expired");
    let after: (i64, bool, i64) = sqlx::query_as(
        "select monthly_budget_kopecks,auto_mode,revision from cloud_budget where singleton",
    )
    .fetch_one(&f.pool)
    .await
    .unwrap();
    assert_eq!(after, before);
    let closed: Vec<Option<String>> = sqlx::query_scalar(
        "select payload->>'reason' from events
          where kind='request_closed' and conversation_id=$1
            and payload->>'request_id'=$2",
    )
    .bind(f.conversation)
    .bind(request.to_string())
    .fetch_all(&f.pool)
    .await
    .unwrap();
    assert_eq!(closed, vec![Some("expired".to_owned())]);
}

/// Первое согласие на бюджет, истёкшее во время ожидания строки облака, закрывается
/// как RequestNotOpen expired без решения, события решения и задания применения.
#[tokio::test]
async fn cloud_budget_first_consent_expired_while_waiting_returns_not_open() {
    let pool = canterlot_hub::testkit::db().await;
    let f = Fx::new_cloud(pool).await;
    let before: (i64, bool, i64) = sqlx::query_as(
        "select monthly_budget_kopecks,auto_mode,revision from cloud_budget where singleton",
    )
    .fetch_one(&f.pool)
    .await
    .unwrap();
    let (request, _, _) = f
        .propose_now(
            "cloud_budget",
            json!({"monthly_budget_kopecks":100_000,"auto_mode":false}),
        )
        .await;
    let mut holder = f.pool.begin().await.unwrap();
    sqlx::query("select 1 from cloud_budget where singleton for update")
        .fetch_one(&mut *holder)
        .await
        .unwrap();
    let holder_pid = pid(&mut holder).await;
    let deadline: chrono::DateTime<Utc> =
        sqlx::query_scalar("select clock_timestamp() + interval '3 seconds'")
            .fetch_one(&f.pool)
            .await
            .unwrap();
    sqlx::query("update requests set expires_at=$2 where id=$1")
        .bind(request)
        .bind(deadline)
        .execute(&f.pool)
        .await
        .unwrap();
    let client = f.client.clone();
    let path = format!(
        "/api/v1/conversations/{}/requests/{request}/decision",
        f.conversation
    );
    let allow = tokio::spawn(async move {
        client
            .send(
                Method::POST,
                &path,
                Some(&format!("decision-{request}")),
                Some(json!({"kind":"permission","behavior":"allow","message":null})),
            )
            .await
    });
    let observed_wait = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            if allow.is_finished() {
                return false;
            }
            if any_waiting(&f.pool, holder_pid).await {
                return true;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("decision must settle or wait behind the holder");
    let still_live: bool = sqlx::query_scalar("select clock_timestamp() < $1")
        .bind(deadline)
        .fetch_one(&f.pool)
        .await
        .unwrap();
    assert!(
        still_live,
        "the request must wait while the deadline is live"
    );
    cross_deadline(&f.pool, deadline).await;
    holder.commit().await.unwrap();
    let response = allow.await.unwrap();
    assert!(observed_wait, "first consent must wait for the cloud row");
    assert_eq!(u16::from(response.status), 409);
    let body: Value = serde_json::from_slice(&response.body).unwrap();
    assert_eq!(body["error"]["code"], "request_not_open");
    assert_eq!(body["error"]["details"]["current_state"], "open");
    assert_eq!(body["error"]["details"]["reason"], "expired");
    let stored: (String, Option<Value>) =
        sqlx::query_as("select state,decision_payload from requests where id=$1")
            .bind(request)
            .fetch_one(&f.pool)
            .await
            .unwrap();
    assert_eq!(stored, ("open".to_owned(), None));
    let decided: i64 = sqlx::query_scalar(
        "select count(*) from events
          where kind='request_decided' and conversation_id=$1
            and payload->>'request_id'=$2",
    )
    .bind(f.conversation)
    .bind(request.to_string())
    .fetch_one(&f.pool)
    .await
    .unwrap();
    assert_eq!(decided, 0);
    let jobs: i64 = sqlx::query_scalar(
        "select count(*) from scheduled_jobs
          where kind='session_task' and state='pending'
            and payload->>'action'='settings_change'
            and payload->>'request_id'=$1",
    )
    .bind(request.to_string())
    .fetch_one(&f.pool)
    .await
    .unwrap();
    assert_eq!(jobs, 0);
    let after: (i64, bool, i64) = sqlx::query_as(
        "select monthly_budget_kopecks,auto_mode,revision from cloud_budget where singleton",
    )
    .fetch_one(&f.pool)
    .await
    .unwrap();
    assert_eq!(after, before);
}

/// Ожидание строки облака не должно снимать блок после истечения срока.
#[tokio::test]
async fn cloud_block_row_wait_after_deadline_expires_without_write() {
    let pool = canterlot_hub::testkit::db().await;
    let f = Fx::new_cloud(pool).await;
    sqlx::query(
        "update cloud_budget
            set provider_block_code='quota',provider_block_at='2026-12-07T00:00:00Z'
          where singleton",
    )
    .execute(&f.pool)
    .await
    .unwrap();
    let blocked = f.read_setting("cloud_block").await;
    let base_revision = blocked["revision"].as_i64().unwrap();
    let (request, _) = f
        .proposal(
            "settings.propose",
            json!({"setting":"cloud_block","reason":"квота снята","base_revision":base_revision,
                   "after":null}),
        )
        .await;
    assert_eq!(f.decide(request, "allow").await, 200);
    let (job_id, payload) = pending_settings_job(&f.pool, request).await;
    let mut holder = f.pool.begin().await.unwrap();
    sqlx::query("select 1 from cloud_budget where singleton for update")
        .fetch_one(&mut *holder)
        .await
        .unwrap();
    let holder_pid = pid(&mut holder).await;
    let deadline: chrono::DateTime<Utc> =
        sqlx::query_scalar("select clock_timestamp() + interval '3 seconds'")
            .fetch_one(&f.pool)
            .await
            .unwrap();
    sqlx::query("update requests set expires_at=$2 where id=$1")
        .bind(request)
        .bind(deadline)
        .execute(&f.pool)
        .await
        .unwrap();
    let task = tokio::spawn(settings_job(
        f.pool.clone(),
        f.context.clone(),
        f.owner,
        f.conversation,
        job_id,
        payload,
    ));
    let observed_wait = cloud_job_waits_behind(&f.pool, holder_pid, || task.is_finished()).await;
    let observed_while_live = if observed_wait {
        let live: bool = sqlx::query_scalar("select clock_timestamp() < $1")
            .bind(deadline)
            .fetch_one(&f.pool)
            .await
            .unwrap();
        if live {
            cross_deadline(&f.pool, deadline).await;
        }
        live
    } else {
        false
    };
    holder.commit().await.unwrap();
    let _ = task.await.unwrap();
    assert!(observed_wait, "the job must wait for the cloud row");
    assert!(
        observed_while_live,
        "the job must wait while the deadline is live"
    );
    assert_eq!(f.request_state(request).await, "expired");
    let block = f.get("/api/v1/cloud/budget").await;
    assert_eq!(block["provider_block_code"], "quota");
    assert_eq!(block["provider_block_at"], "2026-12-07T00:00:00Z");
    let closed: Vec<Option<String>> = sqlx::query_scalar(
        "select payload->>'reason' from events
          where kind='request_closed' and conversation_id=$1
            and payload->>'request_id'=$2",
    )
    .bind(f.conversation)
    .bind(request.to_string())
    .fetch_all(&f.pool)
    .await
    .unwrap();
    assert_eq!(closed, vec![Some("expired".to_owned())]);
}

/// Первое согласие на снятие блока ждёт строку облака; смена и возврат того же
/// кода и времени оставляют неавторизующий след и не снимают блок.
#[tokio::test]
async fn cloud_block_first_consent_waits_and_stays_refused_after_restore() {
    let pool = canterlot_hub::testkit::db().await;
    let f = Fx::new_cloud(pool).await;
    sqlx::query(
        "update cloud_budget
            set provider_block_code='quota',provider_block_at='2026-12-07T00:00:00Z'
          where singleton",
    )
    .execute(&f.pool)
    .await
    .unwrap();
    let blocked = f.read_setting("cloud_block").await;
    let base_revision = blocked["revision"].as_i64().unwrap();
    let (request, _) = f
        .proposal(
            "settings.propose",
            json!({"setting":"cloud_block","reason":"квота снята","base_revision":base_revision,
                   "after":null}),
        )
        .await;
    let mut holder = f.pool.begin().await.unwrap();
    sqlx::query("select 1 from cloud_budget where singleton for update")
        .fetch_one(&mut *holder)
        .await
        .unwrap();
    let holder_pid = pid(&mut holder).await;
    let client = f.client.clone();
    let path = format!(
        "/api/v1/conversations/{}/requests/{request}/decision",
        f.conversation
    );
    let allow = tokio::spawn(async move {
        client
            .send(
                Method::POST,
                &path,
                Some(&format!("decision-{request}")),
                Some(json!({"kind":"permission","behavior":"allow","message":null})),
            )
            .await
    });
    let observed_wait = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            if allow.is_finished() {
                return false;
            }
            if any_waiting(&f.pool, holder_pid).await {
                return true;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("decision must settle or wait behind the holder");
    sqlx::query(
        "update cloud_budget
            set provider_block_code='temporary',provider_block_at='2026-12-08T00:00:00Z'
          where singleton",
    )
    .execute(&mut *holder)
    .await
    .unwrap();
    sqlx::query(
        "update cloud_budget
            set provider_block_code='quota',provider_block_at='2026-12-07T00:00:00Z'
          where singleton",
    )
    .execute(&mut *holder)
    .await
    .unwrap();
    holder.commit().await.unwrap();
    let response = allow.await.unwrap();
    assert_eq!(u16::from(response.status), 200);
    assert!(observed_wait, "first consent must wait for the cloud row");
    assert_eq!(
        consent_rejection_reason(&f, request).await.as_deref(),
        Some("setting_changed")
    );
    f.run_job_by_action("settings_change", Utc::now()).await;
    assert_eq!(f.request_state(request).await, "setting_changed");
    let block = f.get("/api/v1/cloud/budget").await;
    assert_eq!(block["provider_block_code"], "quota");
    assert_eq!(block["provider_block_at"], "2026-12-07T00:00:00Z");
}

/// Смена и возврат бюджета под ожиданием задания гасят карточку по поколению.
#[tokio::test]
async fn cloud_budget_change_restore_while_blocked_stays_setting_changed() {
    let pool = canterlot_hub::testkit::db().await;
    let f = Fx::new_cloud(pool).await;
    let before: (i64, bool, i64) = sqlx::query_as(
        "select monthly_budget_kopecks,auto_mode,revision from cloud_budget where singleton",
    )
    .fetch_one(&f.pool)
    .await
    .unwrap();
    let (request, _, _) = f
        .propose_now(
            "cloud_budget",
            json!({"monthly_budget_kopecks":100_000,"auto_mode":false}),
        )
        .await;
    assert_eq!(f.decide(request, "allow").await, 200);
    let (job_id, payload) = pending_settings_job(&f.pool, request).await;
    let mut holder = f.pool.begin().await.unwrap();
    sqlx::query("select 1 from cloud_budget where singleton for update")
        .fetch_one(&mut *holder)
        .await
        .unwrap();
    let holder_pid = pid(&mut holder).await;
    let task = tokio::spawn(settings_job(
        f.pool.clone(),
        f.context.clone(),
        f.owner,
        f.conversation,
        job_id,
        payload,
    ));
    let observed_wait = cloud_job_waits_behind(&f.pool, holder_pid, || task.is_finished()).await;
    sqlx::query("update cloud_budget set monthly_budget_kopecks=$1 where singleton")
        .bind(before.0 + 50_000)
        .execute(&mut *holder)
        .await
        .unwrap();
    sqlx::query("update cloud_budget set monthly_budget_kopecks=$1 where singleton")
        .bind(before.0)
        .execute(&mut *holder)
        .await
        .unwrap();
    holder.commit().await.unwrap();
    let _ = task.await.unwrap();
    assert!(observed_wait, "the job must wait for the cloud row");
    assert_eq!(f.request_state(request).await, "setting_changed");
    let after: (i64, bool, i64) = sqlx::query_as(
        "select monthly_budget_kopecks,auto_mode,revision from cloud_budget where singleton",
    )
    .fetch_one(&f.pool)
    .await
    .unwrap();
    assert_eq!(after, before);
}

/// Несвязанные поля облака не гасят действительные бюджета и блока.
#[tokio::test]
async fn cloud_unrelated_runtime_changes_keep_valid_controls() {
    let pool = canterlot_hub::testkit::db().await;
    let f = Fx::new_cloud(pool).await;
    let (budget, _, _) = f
        .propose_now(
            "cloud_budget",
            json!({"monthly_budget_kopecks":100_000,"auto_mode":false}),
        )
        .await;
    sqlx::query(
        "update cloud_budget
            set alert_80_month='2026-01', quote_carrier=null, quote_rank=1,
                quote_at=clock_timestamp()
          where singleton",
    )
    .execute(&f.pool)
    .await
    .unwrap();
    f.allow(budget).await;
    assert_eq!(f.request_state(budget).await, "decision_applied");
    let view = f.get("/api/v1/cloud/budget").await;
    assert_eq!(view["monthly_budget_kopecks"], 100_000);

    sqlx::query(
        "update cloud_budget
            set provider_block_code='quota',provider_block_at='2026-12-07T00:00:00Z'
          where singleton",
    )
    .execute(&f.pool)
    .await
    .unwrap();
    let blocked = f.read_setting("cloud_block").await;
    let (clear, _) = f
        .proposal(
            "settings.propose",
            json!({"setting":"cloud_block","reason":"квота снята",
                   "base_revision":blocked["revision"],"after":null}),
        )
        .await;
    sqlx::query(
        "update cloud_budget set alert_100_month='2026-02', quote_at=clock_timestamp()
          where singleton",
    )
    .execute(&f.pool)
    .await
    .unwrap();
    f.allow(clear).await;
    assert_eq!(f.request_state(clear).await, "decision_applied");
    assert_eq!(
        f.get("/api/v1/cloud/budget").await["provider_block_code"],
        Value::Null
    );
}

/// Приватная управляемая функция времени только в клоне тестовой БД: схема и новые
/// соединения теста, без изменения настроек сервера, ролей или общей базы.
async fn controlled_clock_pools() -> (PgPool, PgPool) {
    use sqlx::postgres::PgPoolOptions;
    let base = canterlot_hub::testkit::db().await;
    sqlx::query("create schema controlled_clock")
        .execute(&base)
        .await
        .unwrap();
    sqlx::query("create table controlled_clock.now_state(ts timestamptz not null)")
        .execute(&base)
        .await
        .unwrap();
    sqlx::query(
        "insert into controlled_clock.now_state(ts)
         values (pg_catalog.clock_timestamp() + interval '1 hour')",
    )
    .execute(&base)
    .await
    .unwrap();
    sqlx::query(
        "create function controlled_clock.clock_timestamp() returns timestamptz
         language plpgsql volatile as $$
         begin
           return (select ts from controlled_clock.now_state limit 1);
         end
         $$",
    )
    .execute(&base)
    .await
    .unwrap();
    let controlled = PgPoolOptions::new()
        .max_connections(10)
        .idle_timeout(Some(std::time::Duration::from_secs(1)))
        .after_connect(|conn, _| {
            Box::pin(async move {
                sqlx::query("set search_path to controlled_clock, public, pg_catalog")
                    .execute(&mut *conn)
                    .await?;
                Ok(())
            })
        })
        .connect_with((*base.connect_options()).clone())
        .await
        .unwrap();
    (base, controlled)
}

/// Срок нового предложения SettingsChange ставится по управляемым часам БД.
#[tokio::test]
async fn settings_change_proposal_ttl_uses_controlled_db_clock() {
    let (_base, controlled) = controlled_clock_pools().await;
    let f = Fx::new_cloud(controlled).await;
    let (request, _, _) = f
        .propose_now(
            "cloud_budget",
            json!({"monthly_budget_kopecks":80_000,"auto_mode":false}),
        )
        .await;
    let deadline_from_db: bool = sqlx::query_scalar(
        "select expires_at = (select ts + interval '24 hours' from controlled_clock.now_state)
           from requests where id=$1",
    )
    .bind(request)
    .fetch_one(&f.pool)
    .await
    .unwrap();
    assert!(deadline_from_db, "proposal TTL must use the database clock");
}

/// Отказ на просроченное предложение SettingsChange под расходящимися часами БД
/// даёт 409 RequestNotOpen expired без сохранённого решения и события.
#[tokio::test]
async fn settings_change_first_deny_expired_uses_controlled_db_clock() {
    let (_base, controlled) = controlled_clock_pools().await;
    let f = Fx::new_cloud(controlled).await;
    let before: (i64, bool, i64) = sqlx::query_as(
        "select monthly_budget_kopecks,auto_mode,revision from cloud_budget where singleton",
    )
    .fetch_one(&f.pool)
    .await
    .unwrap();
    let (request, _, _) = f
        .propose_now(
            "cloud_budget",
            json!({"monthly_budget_kopecks":80_000,"auto_mode":false}),
        )
        .await;
    sqlx::query(
        "update requests
            set expires_at=(select ts - interval '1 minute' from controlled_clock.now_state)
          where id=$1",
    )
    .bind(request)
    .execute(&f.pool)
    .await
    .unwrap();
    let (past_controlled, future_catalog): (bool, bool) = sqlx::query_as(
        "select expires_at <= clock_timestamp(),
                expires_at > pg_catalog.clock_timestamp()
           from requests where id=$1",
    )
    .bind(request)
    .fetch_one(&f.pool)
    .await
    .unwrap();
    assert!(
        past_controlled && future_catalog,
        "expiration must be past on controlled DB clock and future on catalog clock"
    );
    let path = format!(
        "/api/v1/conversations/{}/requests/{request}/decision",
        f.conversation
    );
    let response = f
        .client
        .send(
            Method::POST,
            &path,
            Some(&format!("decision-{request}")),
            Some(json!({"kind":"permission","behavior":"deny","message":null})),
        )
        .await;
    assert_eq!(u16::from(response.status), 409);
    let body: Value = serde_json::from_slice(&response.body).unwrap();
    assert_eq!(body["error"]["code"], "request_not_open");
    assert_eq!(body["error"]["details"]["current_state"], "open");
    assert_eq!(body["error"]["details"]["reason"], "expired");
    let stored: (String, Option<Value>) =
        sqlx::query_as("select state,decision_payload from requests where id=$1")
            .bind(request)
            .fetch_one(&f.pool)
            .await
            .unwrap();
    assert_eq!(stored, ("open".to_owned(), None));
    let decided: i64 = sqlx::query_scalar(
        "select count(*) from events
          where kind='request_decided' and conversation_id=$1
            and payload->>'request_id'=$2",
    )
    .bind(f.conversation)
    .bind(request.to_string())
    .fetch_one(&f.pool)
    .await
    .unwrap();
    assert_eq!(decided, 0);
    let jobs: i64 = sqlx::query_scalar(
        "select count(*) from scheduled_jobs
          where kind='session_task' and state='pending'
            and payload->>'action'='settings_change'
            and payload->>'request_id'=$1",
    )
    .bind(request.to_string())
    .fetch_one(&f.pool)
    .await
    .unwrap();
    assert_eq!(jobs, 0);
    let after: (i64, bool, i64) = sqlx::query_as(
        "select monthly_budget_kopecks,auto_mode,revision from cloud_budget where singleton",
    )
    .fetch_one(&f.pool)
    .await
    .unwrap();
    assert_eq!(after, before);
}

/// При управляемых часах БД срок предложения ставится по БД; первое согласие после
/// срока является 409 RequestNotOpen expired без сохранённого решения и задания.
#[tokio::test]
async fn settings_change_first_consent_uses_controlled_db_clock() {
    let (_base, controlled) = controlled_clock_pools().await;
    let f = Fx::new_cloud(controlled).await;
    let before: (i64, bool, i64) = sqlx::query_as(
        "select monthly_budget_kopecks,auto_mode,revision from cloud_budget where singleton",
    )
    .fetch_one(&f.pool)
    .await
    .unwrap();
    let (request, _, _) = f
        .propose_now(
            "cloud_budget",
            json!({"monthly_budget_kopecks":80_000,"auto_mode":false}),
        )
        .await;
    sqlx::query(
        "update requests
            set expires_at=(select ts - interval '1 minute' from controlled_clock.now_state)
          where id=$1",
    )
    .bind(request)
    .execute(&f.pool)
    .await
    .unwrap();
    let (past_controlled, future_catalog): (bool, bool) = sqlx::query_as(
        "select expires_at <= clock_timestamp(),
                expires_at > pg_catalog.clock_timestamp()
           from requests where id=$1",
    )
    .bind(request)
    .fetch_one(&f.pool)
    .await
    .unwrap();
    assert!(
        past_controlled && future_catalog,
        "expiration must be past on controlled DB clock and future on catalog clock"
    );
    let path = format!(
        "/api/v1/conversations/{}/requests/{request}/decision",
        f.conversation
    );
    let response = f
        .client
        .send(
            Method::POST,
            &path,
            Some(&format!("decision-{request}")),
            Some(json!({"kind":"permission","behavior":"allow","message":null})),
        )
        .await;
    assert_eq!(u16::from(response.status), 409);
    let body: Value = serde_json::from_slice(&response.body).unwrap();
    assert_eq!(body["error"]["code"], "request_not_open");
    assert_eq!(body["error"]["details"]["current_state"], "open");
    assert_eq!(body["error"]["details"]["reason"], "expired");
    let stored: (String, Option<Value>) =
        sqlx::query_as("select state,decision_payload from requests where id=$1")
            .bind(request)
            .fetch_one(&f.pool)
            .await
            .unwrap();
    assert_eq!(stored, ("open".to_owned(), None));
    let decided: i64 = sqlx::query_scalar(
        "select count(*) from events
          where kind='request_decided' and conversation_id=$1
            and payload->>'request_id'=$2",
    )
    .bind(f.conversation)
    .bind(request.to_string())
    .fetch_one(&f.pool)
    .await
    .unwrap();
    assert_eq!(decided, 0);
    let jobs: i64 = sqlx::query_scalar(
        "select count(*) from scheduled_jobs
          where kind='session_task' and state='pending'
            and payload->>'action'='settings_change'
            and payload->>'request_id'=$1",
    )
    .bind(request.to_string())
    .fetch_one(&f.pool)
    .await
    .unwrap();
    assert_eq!(jobs, 0);
    let after: (i64, bool, i64) = sqlx::query_as(
        "select monthly_budget_kopecks,auto_mode,revision from cloud_budget where singleton",
    )
    .fetch_one(&f.pool)
    .await
    .unwrap();
    assert_eq!(after, before);
}

/// Задержанное применение после срока по управляемым часам БД закрывается expired
/// без изменения бюджета, даже если часы хаба ещё не прошли срок.
#[tokio::test]
async fn settings_change_delayed_apply_uses_controlled_db_clock() {
    let (_base, controlled) = controlled_clock_pools().await;
    let f = Fx::new_cloud(controlled).await;
    let before: (i64, bool, i64) = sqlx::query_as(
        "select monthly_budget_kopecks,auto_mode,revision from cloud_budget where singleton",
    )
    .fetch_one(&f.pool)
    .await
    .unwrap();
    let (request, _, _) = f
        .propose_now(
            "cloud_budget",
            json!({"monthly_budget_kopecks":80_000,"auto_mode":false}),
        )
        .await;
    assert_eq!(f.decide(request, "allow").await, 200);
    let (job_id, payload) = pending_settings_job(&f.pool, request).await;
    sqlx::query("update controlled_clock.now_state set ts=ts + interval '25 hours'")
        .execute(&f.pool)
        .await
        .unwrap();
    let task = tokio::spawn(settings_job(
        f.pool.clone(),
        f.context.clone(),
        f.owner,
        f.conversation,
        job_id,
        payload,
    ));
    let _ = task.await.unwrap();
    assert_eq!(f.request_state(request).await, "expired");
    let after: (i64, bool, i64) = sqlx::query_as(
        "select monthly_budget_kopecks,auto_mode,revision from cloud_budget where singleton",
    )
    .fetch_one(&f.pool)
    .await
    .unwrap();
    assert_eq!(after, before);
}

/// Сохранённый повтор решения после срока по часам БД возвращает исходный ответ.
#[tokio::test]
async fn settings_change_replay_after_deadline_returns_saved_original() {
    let (_base, controlled) = controlled_clock_pools().await;
    let f = Fx::new_cloud(controlled).await;
    let (request, _, _) = f
        .propose_now(
            "cloud_budget",
            json!({"monthly_budget_kopecks":80_000,"auto_mode":false}),
        )
        .await;
    let path = format!(
        "/api/v1/conversations/{}/requests/{request}/decision",
        f.conversation
    );
    let key = format!("decision-{request}");
    let body = json!({"kind":"permission","behavior":"allow","message":null});
    let first = f
        .client
        .send(Method::POST, &path, Some(&key), Some(body.clone()))
        .await;
    assert_eq!(u16::from(first.status), 200);
    let first_json: Value = serde_json::from_slice(&first.body).unwrap();
    assert_eq!(first_json["state"], "decision_saved");
    sqlx::query("update controlled_clock.now_state set ts=ts + interval '25 hours'")
        .execute(&f.pool)
        .await
        .unwrap();
    let replay = f
        .client
        .send(Method::POST, &path, Some(&key), Some(body))
        .await;
    assert_eq!(u16::from(replay.status), 200);
    let replay_json: Value = serde_json::from_slice(&replay.body).unwrap();
    assert_eq!(replay_json, first_json);
    let decided: i64 = sqlx::query_scalar(
        "select count(*) from events
          where kind='request_decided' and conversation_id=$1
            and payload->>'request_id'=$2",
    )
    .bind(f.conversation)
    .bind(request.to_string())
    .fetch_one(&f.pool)
    .await
    .unwrap();
    assert_eq!(decided, 1);
}

/// Штатный помощник задания передаёт настроенную облачную службу: действительные
/// бюджет и снятие блока доводятся до decision_applied без подмены конфигурации.
#[tokio::test]
async fn cloud_settings_job_preserves_configured_service() {
    let pool = canterlot_hub::testkit::db().await;
    let f = Fx::new_cloud(pool).await;
    let before: (i64, bool, i64) = sqlx::query_as(
        "select monthly_budget_kopecks,auto_mode,revision from cloud_budget where singleton",
    )
    .fetch_one(&f.pool)
    .await
    .unwrap();
    let (budget_request, _, _) = f
        .propose_now(
            "cloud_budget",
            json!({"monthly_budget_kopecks":80_000,"auto_mode":false}),
        )
        .await;
    assert_eq!(f.decide(budget_request, "allow").await, 200);
    let (job_id, payload) = pending_settings_job(&f.pool, budget_request).await;
    let _ = settings_job(
        f.pool.clone(),
        f.context.clone(),
        f.owner,
        f.conversation,
        job_id,
        payload,
    )
    .await;
    assert_eq!(f.request_state(budget_request).await, "decision_applied");
    let after_budget: (i64, bool, i64) = sqlx::query_as(
        "select monthly_budget_kopecks,auto_mode,revision from cloud_budget where singleton",
    )
    .fetch_one(&f.pool)
    .await
    .unwrap();
    assert_eq!(after_budget, (80_000, false, before.2 + 1));

    sqlx::query(
        "update cloud_budget
            set provider_block_code='quota',provider_block_at='2026-12-07T00:00:00Z'
          where singleton",
    )
    .execute(&f.pool)
    .await
    .unwrap();
    let blocked = f.read_setting("cloud_block").await;
    let (block_request, _) = f
        .proposal(
            "settings.propose",
            json!({"setting":"cloud_block","reason":"квота снята",
                   "base_revision":blocked["revision"],"after":null}),
        )
        .await;
    assert_eq!(f.decide(block_request, "allow").await, 200);
    let (job_id, payload) = pending_settings_job(&f.pool, block_request).await;
    let _ = settings_job(
        f.pool.clone(),
        f.context.clone(),
        f.owner,
        f.conversation,
        job_id,
        payload,
    )
    .await;
    assert_eq!(f.request_state(block_request).await, "decision_applied");
    let view = f.get("/api/v1/cloud/budget").await;
    assert_eq!(view["monthly_budget_kopecks"], 80_000);
    assert_eq!(view["provider_block_code"], Value::Null);
    assert_eq!(view["revision"], before.2 + 1);
}

#[tokio::test]
async fn settings_change_cases() {
    let pool = canterlot_hub::testkit::db().await;
    Snapshot::take(&pool).await;
    run_cases!(pool.clone(), before = restore;
        routing_proposal_allow_applies_with_events_and_note,
        agent_cannot_decide_a_settings_proposal,
        a_setting_has_one_open_proposal_per_conversation,
        a_preset_proposal_with_a_secret_is_refused,
        settings_proposals_are_capped_per_hour,
        provider_billing_proposal_allow_applies,
        a_stale_settings_revision_is_refused,
        an_identical_setting_is_refused,
        owner_change_closes_the_card_as_setting_changed,
        the_hour_limit_is_shared_with_the_older_tools,
        settings_read_lists_the_ids,
        limit_display_proposal_allow_applies,
        limit_thresholds_leave_the_reserve_alone,
        prompt_suggestions_proposal_applies_with_the_pwa_event,
        agent_reminders_proposal_allow_applies,
        claude_auto_memory_proposal_allow_applies,
        dictation_terms_proposal_applies_and_refuses_secrets,
        hibernate_proposal_applies_only_offered_values,
        owner_reserve_decrease_is_capped,
        limit_thresholds_cannot_carry_the_reserve,
        snippet_proposal_creates_and_updates,
        schedule_create_applies,
        schedule_http_go_intent_transport_strict_and_stable,
        schedule_go_intent_mcp_consent_and_apply,
        schedule_go_intent_mcp_legacy_old_shape,
        schedule_go_intent_mcp_owner_change_closes_card,
        schedule_edit_pause_and_resume_apply,
        schedule_owner_change_closes_as_setting_changed,
        schedule_guardrails_refuse_at_open,
        an_owner_only_schedule_cannot_be_edited,
        schedule_guard_rechecks_at_apply,
        session_report_schedule_is_allowed,
        a_delegate_cannot_propose_a_schedule,
        schedule_reads_stay_in_the_callers_domain,
        a_route_candidate_cannot_lift_the_mode,
        a_report_target_must_be_in_the_callers_domain,
        a_secret_in_the_reason_or_workdir_is_refused,
        a_blank_precheck_is_stored_as_none,
        a_name_only_edit_keeps_the_next_fire,
        an_agent_schedule_is_rechecked_at_fire,
        cloud_budget_proposal_applies,
        cloud_budget_negative_is_refused,
        cloud_budget_owner_change_closes_as_setting_changed,
        cloud_block_clears_only_when_blocked,
        cloud_settings_are_refused_when_not_configured,
        opencode_catalog_proposal_applies_on_allow,
        opencode_v1_read_keeps_provider_totals_unknown,
        declined_and_expired_opencode_proposals_change_nothing,
        opencode_proposals_are_checked_before_the_card,
        owner_change_closes_the_opencode_card,
    );
}

async fn settings_job(
    pool: PgPool,
    context: ToolContext,
    owner: Uuid,
    conversation: Uuid,
    job_id: Uuid,
    payload: Value,
) -> canterlot_hub::crunch::JobOutcome {
    let job = ClaimedJob {
        id: job_id,
        kind: JobKind::SessionTask,
        owner_id: owner,
        conversation_id: Some(conversation),
        run_at: Utc::now(),
        payload,
        attempts: 0,
    };
    let mut tx = pool.begin().await.unwrap();
    let outcome = session_tools::jobs::run_in_tx_with_cloud(
        &mut tx,
        &job,
        Utc::now(),
        Uuid::now_v7(),
        Some(&context.registry),
        &context.settle,
        &Thresholds::from(&canterlot_hub::config::ActivityConfig::default()),
        None,
        context.cloud.as_ref(),
        None,
        &LimitsConfig::default(),
        std::time::Duration::from_secs(60),
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();
    outcome
}

async fn any_waiting(pool: &PgPool, holder: i32) -> bool {
    sqlx::query_scalar(
        "select exists(select 1 from pg_stat_activity
          where datname=current_database() and $1 = any(pg_blocking_pids(pid)))",
    )
    .bind(holder)
    .fetch_one(pool)
    .await
    .unwrap()
}

async fn cloud_job_waits_behind(
    pool: &PgPool,
    holder_pid: i32,
    finished: impl Fn() -> bool,
) -> bool {
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            if finished() {
                return false;
            }
            if any_waiting(pool, holder_pid).await {
                return true;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("job must settle or wait behind the holder")
}

async fn observe_weekly(
    pool: &PgPool,
    owner: Uuid,
    machine: Uuid,
    provider: &str,
    used: u16,
    resets_at: chrono::DateTime<Utc>,
    now: chrono::DateTime<Utc>,
) {
    let mut tx = pool.begin().await.unwrap();
    canterlot_hub::limits::record_observation_in_tx(
        &mut tx,
        owner,
        &canterlot_hub::limits::Observation {
            provider: provider.into(),
            account: "owner".into(),
            window: canterlot_hub::limits::Window::Weekly,
            used_permille: used,
            resets_at: Some(resets_at),
            observed_at: now,
            source: canterlot_hub::limits::ObservationSource::Session,
            data_confidence: canterlot_hub::limits::DataConfidence::Exact,
            machine_id: machine,
            execution_id: None,
        },
        now,
        &LimitsConfig::default(),
        Uuid::now_v7(),
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();
}

async fn reserve_approval_fixture(f: &Fx) -> (Uuid, Uuid, Value) {
    sqlx::query("update conversations set harness='codex',model='gpt-6.1' where id=$1")
        .bind(f.conversation)
        .execute(&f.pool)
        .await
        .unwrap();
    testkit::offer_provider(&f.pool, f.machine, "codex").await;
    testkit::offer_provider(&f.pool, f.machine, "claude").await;
    sqlx::query("delete from provider_limits where provider in ('codex','claude')")
        .execute(&f.pool)
        .await
        .unwrap();
    let saved = f
        .put(
            "/api/v1/limit-settings",
            json!({"settings":{"warn_remaining_pct":20,"danger_remaining_pct":5,"reserve_remaining_pct":0}}),
        )
        .await;
    assert_eq!(saved["settings"]["reserve_remaining_pct"], 0);
    let (request, _, _) = f
        .propose_now("owner_reserve", json!({"reserve_remaining_pct":10}))
        .await;
    assert_eq!(f.decide(request, "allow").await, 200);
    let (job_id, payload): (Uuid, Value) = sqlx::query_as(
        "select id,payload from scheduled_jobs
          where kind='session_task' and state='pending'
            and payload->>'action'='settings_change' order by id limit 1",
    )
    .fetch_one(&f.pool)
    .await
    .unwrap();
    (request, job_id, payload)
}

/// Первое наблюдение создало новую строку пары после предварительного захвата,
/// пока правило резерва держит пару и ждёт очередь родителя. Решение о резерве
/// не ждёт пару под очередью и не теряет одобрение: повтор после освобождения
/// применяет настройку и свежий расход.
#[tokio::test]
async fn reserve_approval_does_not_wait_on_new_pair_under_parent_queue() {
    let pool = canterlot_hub::testkit::db().await;
    let f = Fx::new(pool).await;
    let (request, job_id, payload) = reserve_approval_fixture(&f).await;
    let mut hold = f.pool.begin().await.unwrap();
    sqlx::query("select conversation_id from queue_state where conversation_id=$1 for update")
        .bind(f.conversation)
        .fetch_one(&mut *hold)
        .await
        .unwrap();
    let hold_pid = pid(&mut hold).await;
    let mut task = tokio::spawn(settings_job(
        f.pool.clone(),
        f.context.clone(),
        f.owner,
        f.conversation,
        job_id,
        payload.clone(),
    ));
    waiting_behind(&f.pool, hold_pid, 1).await;
    let now = Utc::now();
    sqlx::query(
        "insert into provider_limits(provider,account,weekly_used_permille,weekly_resets_at,
                weekly_observed_at)
         values('codex','owner',980,$1,$2)",
    )
    .bind(now + chrono::TimeDelta::days(2))
    .bind(now)
    .execute(&f.pool)
    .await
    .unwrap();
    let mut pair_holder = f.pool.begin().await.unwrap();
    sqlx::query(
        "select provider from provider_limits where provider='codex' and account='owner' for update",
    )
    .fetch_one(&mut *pair_holder)
    .await
    .unwrap();
    let pair_pid = pid(&mut pair_holder).await;
    hold.commit().await.unwrap();
    let outcome = tokio::select! {
        joined = &mut task => Some(joined.unwrap()),
        _ = async {
            loop {
                if any_waiting(&f.pool, pair_pid).await {
                    break;
                }
                tokio::task::yield_now().await;
            }
        } => None,
    };
    let outcome = match outcome {
        Some(outcome) => outcome,
        None => {
            assert_free(
                &mut pair_holder,
                "select conversation_id from queue_state where conversation_id=$1 for update nowait",
                f.conversation,
            )
            .await;
            task.abort();
            panic!("settings approval waited for the new pair under the parent queue");
        }
    };
    assert!(
        matches!(outcome, canterlot_hub::crunch::JobOutcome::Retry { .. }),
        "{outcome:?}"
    );
    assert_eq!(f.request_state(request).await, "decision_saved");
    assert_eq!(
        f.get("/api/v1/limit-settings").await["settings"]["reserve_remaining_pct"],
        0
    );
    assert_free(
        &mut pair_holder,
        "select conversation_id from queue_state where conversation_id=$1 for update nowait",
        f.conversation,
    )
    .await;
    pair_holder.rollback().await.unwrap();

    let outcome = settings_job(
        f.pool.clone(),
        f.context.clone(),
        f.owner,
        f.conversation,
        job_id,
        payload,
    )
    .await;
    assert!(
        matches!(outcome, canterlot_hub::crunch::JobOutcome::Done(_)),
        "{outcome:?}"
    );
    assert_eq!(f.request_state(request).await, "decision_applied");
    assert_eq!(
        f.get("/api/v1/limit-settings").await["settings"]["reserve_remaining_pct"],
        10
    );
    let active: bool = sqlx::query_scalar(
        "select weekly_reserve_active from provider_limits
          where provider='codex' and account='owner'",
    )
    .fetch_one(&f.pool)
    .await
    .unwrap();
    assert!(active, "fresh observation was not skipped");
    let held: bool = sqlx::query_scalar(
        "select exists(select 1 from queue_state q, jsonb_array_elements(q.hold_reasons) h
          where q.conversation_id=$1 and h->>'reason'='weekly_reserve'
            and h->>'provider'='codex')",
    )
    .bind(f.conversation)
    .fetch_one(&f.pool)
    .await
    .unwrap();
    assert!(held, "the active weekly reserve holds the conversation");
    let empty: i64 =
        sqlx::query_scalar("select count(*) from provider_limits where provider='claude'")
            .fetch_one(&f.pool)
            .await
            .unwrap();
    assert_eq!(empty, 0, "no invented empty provider row");
}

/// Свежая строка новой пары, появившаяся после предварительного захвата и уже
/// свободная, обрабатывается тем же пересчётом без пропуска и без пустых строк.
#[tokio::test]
async fn reserve_approval_reapplies_to_newly_observed_pair_after_prelock() {
    let pool = canterlot_hub::testkit::db().await;
    let f = Fx::new(pool).await;
    let (request, job_id, payload) = reserve_approval_fixture(&f).await;
    let mut hold = f.pool.begin().await.unwrap();
    sqlx::query("select conversation_id from queue_state where conversation_id=$1 for update")
        .bind(f.conversation)
        .fetch_one(&mut *hold)
        .await
        .unwrap();
    let hold_pid = pid(&mut hold).await;
    let task = tokio::spawn(settings_job(
        f.pool.clone(),
        f.context.clone(),
        f.owner,
        f.conversation,
        job_id,
        payload,
    ));
    waiting_behind(&f.pool, hold_pid, 1).await;
    let now = Utc::now();
    sqlx::query(
        "insert into provider_limits(provider,account,weekly_used_permille,weekly_resets_at,
                weekly_observed_at)
         values('codex','owner',980,$1,$2)",
    )
    .bind(now + chrono::TimeDelta::days(2))
    .bind(now)
    .execute(&f.pool)
    .await
    .unwrap();
    hold.commit().await.unwrap();
    let outcome = task.await.unwrap();
    assert!(
        matches!(outcome, canterlot_hub::crunch::JobOutcome::Done(_)),
        "{outcome:?}"
    );
    assert_eq!(f.request_state(request).await, "decision_applied");
    let active: bool = sqlx::query_scalar(
        "select weekly_reserve_active from provider_limits
          where provider='codex' and account='owner'",
    )
    .fetch_one(&f.pool)
    .await
    .unwrap();
    assert!(active, "fresh observation was not skipped");
    let held: bool = sqlx::query_scalar(
        "select exists(select 1 from queue_state q, jsonb_array_elements(q.hold_reasons) h
          where q.conversation_id=$1 and h->>'reason'='weekly_reserve'
            and h->>'provider'='codex')",
    )
    .bind(f.conversation)
    .fetch_one(&f.pool)
    .await
    .unwrap();
    assert!(held);
    let empty: i64 =
        sqlx::query_scalar("select count(*) from provider_limits where provider='claude'")
            .fetch_one(&f.pool)
            .await
            .unwrap();
    assert_eq!(empty, 0, "no invented empty provider row");
}

/// Предварительный захват пересобирает отсортированный набор, если во время
/// ожидания одной пары появилась строка другой, которая сортируется раньше.
#[tokio::test]
async fn reserve_prelock_retries_when_a_new_row_appears_in_sorted_order() {
    let pool = canterlot_hub::testkit::db().await;
    let f = Fx::new(pool).await;
    let (_request, job_id, payload) = reserve_approval_fixture(&f).await;
    let now = Utc::now();
    sqlx::query(
        "insert into provider_limits(provider,account,weekly_used_permille,weekly_resets_at,
                weekly_observed_at)
         values('codex','owner',980,$1,$2)",
    )
    .bind(now + chrono::TimeDelta::days(2))
    .bind(now)
    .execute(&f.pool)
    .await
    .unwrap();
    let mut holder = f.pool.begin().await.unwrap();
    sqlx::query(
        "select provider from provider_limits where provider='codex' and account='owner' for update",
    )
    .fetch_one(&mut *holder)
    .await
    .unwrap();
    let holder_pid = pid(&mut holder).await;
    let task = tokio::spawn(settings_job(
        f.pool.clone(),
        f.context.clone(),
        f.owner,
        f.conversation,
        job_id,
        payload,
    ));
    waiting_behind(&f.pool, holder_pid, 1).await;
    // Новая строка claude сортируется раньше codex и появилась после чтения набора.
    observe_weekly(
        &f.pool,
        f.owner,
        f.machine,
        "claude",
        980,
        now + chrono::TimeDelta::days(2),
        now,
    )
    .await;
    holder.commit().await.unwrap();
    let outcome = task.await.unwrap();
    assert!(
        matches!(outcome, canterlot_hub::crunch::JobOutcome::Done(_)),
        "{outcome:?}"
    );
    let active: Vec<(String, bool)> = sqlx::query_as(
        "select provider,weekly_reserve_active from provider_limits
          where provider in ('claude','codex') order by provider",
    )
    .fetch_all(&f.pool)
    .await
    .unwrap();
    assert_eq!(
        active,
        vec![("claude".to_owned(), true), ("codex".to_owned(), true)],
        "both sorted pairs were included"
    );
}

/// Первое наблюдение отсутствующей пары под старым (выключенным) резервом,
/// не успевшее зафиксироваться до последнего скана смены настроек, после
/// включения резерва обязано пройти стадию уже по новым настройкам.
#[tokio::test]
async fn first_observation_under_old_policy_applies_enabled_reserve_after_wait() {
    let pool = canterlot_hub::testkit::db().await;
    let f = Fx::new(pool).await;
    sqlx::query("update conversations set harness='codex',model='gpt-6.1' where id=$1")
        .bind(f.conversation)
        .execute(&f.pool)
        .await
        .unwrap();
    testkit::offer_provider(&f.pool, f.machine, "codex").await;
    testkit::offer_provider(&f.pool, f.machine, "claude").await;
    sqlx::query("delete from provider_limits where provider in ('codex','claude')")
        .execute(&f.pool)
        .await
        .unwrap();
    let saved = f
        .put(
            "/api/v1/limit-settings",
            json!({"settings":{"warn_remaining_pct":20,"danger_remaining_pct":5,"reserve_remaining_pct":0}}),
        )
        .await;
    assert_eq!(saved["settings"]["reserve_remaining_pct"], 0);
    let (request, _, _) = f
        .propose_now("owner_reserve", json!({"reserve_remaining_pct":5}))
        .await;
    assert_eq!(f.decide(request, "allow").await, 200);
    let (job_id, payload): (Uuid, Value) = sqlx::query_as(
        "select id,payload from scheduled_jobs
          where kind='session_task' and state='pending'
            and payload->>'action'='settings_change' order by id limit 1",
    )
    .fetch_one(&f.pool)
    .await
    .unwrap();

    let mut hold = f.pool.begin().await.unwrap();
    sqlx::query("select conversation_id from queue_state where conversation_id=$1 for update")
        .bind(f.conversation)
        .fetch_one(&mut *hold)
        .await
        .unwrap();
    let hold_pid = pid(&mut hold).await;
    let settings_task = tokio::spawn(settings_job(
        f.pool.clone(),
        f.context.clone(),
        f.owner,
        f.conversation,
        job_id,
        payload,
    ));
    waiting_behind(&f.pool, hold_pid, 1).await;

    let now = Utc::now();
    let resets = now + chrono::TimeDelta::days(2);
    let (reached_tx, mut reached_rx) = tokio::sync::oneshot::channel::<()>();
    let (commit_tx, commit_rx) = tokio::sync::oneshot::channel::<()>();
    let obs_pool = f.pool.clone();
    let owner = f.owner;
    let machine = f.machine;
    let observation = tokio::spawn(async move {
        let mut tx = obs_pool.begin().await.unwrap();
        canterlot_hub::limits::record_observation_in_tx(
            &mut tx,
            owner,
            &canterlot_hub::limits::Observation {
                provider: "codex".into(),
                account: "owner".into(),
                window: canterlot_hub::limits::Window::Weekly,
                used_permille: 955,
                resets_at: Some(resets),
                observed_at: now,
                source: canterlot_hub::limits::ObservationSource::Session,
                data_confidence: canterlot_hub::limits::DataConfidence::Exact,
                machine_id: machine,
                execution_id: None,
            },
            now,
            &LimitsConfig::default(),
            Uuid::now_v7(),
        )
        .await
        .unwrap();
        let _ = reached_tx.send(());
        let _ = commit_rx.await;
        tx.commit().await.unwrap();
    });
    let reached_before_settings = tokio::select! {
        _ = &mut reached_rx => true,
        _ = waiting_behind(&f.pool, hold_pid, 2) => false,
    };
    hold.commit().await.unwrap();
    let outcome = settings_task.await.unwrap();
    assert!(
        matches!(outcome, canterlot_hub::crunch::JobOutcome::Done(_)),
        "{outcome:?}"
    );
    if !reached_before_settings {
        let _ = (&mut reached_rx).await;
    }
    let _ = commit_tx.send(());
    observation.await.unwrap();

    let row: Option<(Option<i32>, bool)> = sqlx::query_as(
        "select weekly_used_permille,weekly_reserve_active from provider_limits
          where provider='codex' and account='owner'",
    )
    .fetch_optional(&f.pool)
    .await
    .unwrap();
    assert_eq!(
        row,
        Some((Some(955), true)),
        "the uncommitted first observation staged under the old policy must re-stage under the new threshold"
    );
    assert_eq!(f.request_state(request).await, "decision_applied");
    let rule_jobs: i64 = sqlx::query_scalar(
        "select count(*) from scheduled_jobs
          where kind='limit_rule' and state='pending'
            and payload->>'provider'='codex'
            and coalesce(payload->>'account','owner')='owner'",
    )
    .fetch_one(&f.pool)
    .await
    .unwrap();
    assert_eq!(
        rule_jobs, 1,
        "a rule job is pending for the enabled reserve"
    );
    let empty: i64 =
        sqlx::query_scalar("select count(*) from provider_limits where provider='claude'")
            .fetch_one(&f.pool)
            .await
            .unwrap();
    assert_eq!(empty, 0, "no invented empty provider row");

    let mut rule = f.pool.begin().await.unwrap();
    canterlot_hub::crunch::apply_weekly_rule_in_tx(
        &mut rule,
        f.owner,
        "codex",
        "owner",
        &LimitsConfig::default(),
        Utc::now(),
        Uuid::now_v7(),
    )
    .await
    .unwrap();
    rule.commit().await.unwrap();
    let held: bool = sqlx::query_scalar(
        "select exists(select 1 from queue_state q, jsonb_array_elements(q.hold_reasons) h
          where q.conversation_id=$1 and h->>'reason'='weekly_reserve'
            and h->>'provider'='codex')",
    )
    .bind(f.conversation)
    .fetch_one(&f.pool)
    .await
    .unwrap();
    assert!(held, "the enabled weekly reserve holds the conversation");
}

/// Поздняя строка пары, появившаяся после последнего скана набора, не должна
/// заставлять пересчёт ждать её под очередью родителя.
#[tokio::test]
async fn late_row_after_last_lock_scan_does_not_wait_under_parent_queue() {
    let pool = canterlot_hub::testkit::db().await;
    let f = Fx::new(pool).await;
    sqlx::query("update conversations set harness='codex',model='gpt-6.1' where id=$1")
        .bind(f.conversation)
        .execute(&f.pool)
        .await
        .unwrap();
    testkit::offer_provider(&f.pool, f.machine, "codex").await;
    sqlx::query(
        "insert into machine_harnesses(machine_id,harness,provider,title,account)
         values($1,'claude_code','claude','claude_code','owner')
         on conflict(machine_id,harness) do update set provider=excluded.provider,account=excluded.account",
    )
    .bind(f.machine)
    .execute(&f.pool)
    .await
    .unwrap();
    sqlx::query("delete from provider_limits where provider in ('codex','claude')")
        .execute(&f.pool)
        .await
        .unwrap();
    let now = Utc::now();
    let resets = now + chrono::TimeDelta::days(2);
    sqlx::query(
        "insert into provider_limits(provider,account,weekly_used_permille,weekly_resets_at,
                weekly_observed_at)
         values('claude','owner',980,$1,$2)",
    )
    .bind(resets)
    .bind(now)
    .execute(&f.pool)
    .await
    .unwrap();
    let saved = f
        .put(
            "/api/v1/limit-settings",
            json!({"settings":{"warn_remaining_pct":20,"danger_remaining_pct":5,"reserve_remaining_pct":0}}),
        )
        .await;
    assert_eq!(saved["settings"]["reserve_remaining_pct"], 0);
    let other = testkit::seed_conversation(&f.pool, f.owner, f.machine).await;
    sqlx::query("update conversations set harness='claude_code',model='claude-sonnet' where id=$1")
        .bind(other)
        .execute(&f.pool)
        .await
        .unwrap();
    let (request, _, _) = f
        .propose_now("owner_reserve", json!({"reserve_remaining_pct":10}))
        .await;
    assert_eq!(f.decide(request, "allow").await, 200);
    let (job_id, payload): (Uuid, Value) = sqlx::query_as(
        "select id,payload from scheduled_jobs
          where kind='session_task' and state='pending'
            and payload->>'action'='settings_change' order by id limit 1",
    )
    .fetch_one(&f.pool)
    .await
    .unwrap();

    let mut barrier = f.pool.begin().await.unwrap();
    sqlx::query("select conversation_id from queue_state where conversation_id=$1 for update")
        .bind(other)
        .fetch_one(&mut *barrier)
        .await
        .unwrap();
    let barrier_pid = pid(&mut barrier).await;
    let mut task = tokio::spawn(settings_job(
        f.pool.clone(),
        f.context.clone(),
        f.owner,
        f.conversation,
        job_id,
        payload,
    ));
    // Пересчёт уже взял существующие строки (claude) и стоит в теле правила на
    // очереди другого разговора — после последней проверки набора строк.
    waiting_behind(&f.pool, barrier_pid, 1).await;
    sqlx::query(
        "insert into provider_limits(provider,account,weekly_used_permille,weekly_resets_at,
                weekly_observed_at)
         values('codex','owner',980,$1,$2)",
    )
    .bind(resets)
    .bind(now)
    .execute(&f.pool)
    .await
    .unwrap();
    let mut late_holder = f.pool.begin().await.unwrap();
    sqlx::query(
        "select provider from provider_limits where provider='codex' and account='owner' for update",
    )
    .fetch_one(&mut *late_holder)
    .await
    .unwrap();
    let late_pid = pid(&mut late_holder).await;
    barrier.rollback().await.unwrap();
    let outcome = tokio::select! {
        joined = &mut task => Some(joined.unwrap()),
        _ = async {
            loop {
                if any_waiting(&f.pool, late_pid).await {
                    break;
                }
                tokio::task::yield_now().await;
            }
        } => None,
    };
    let outcome = match outcome {
        Some(outcome) => outcome,
        None => {
            assert_free(
                &mut late_holder,
                "select conversation_id from queue_state where conversation_id=$1 for update nowait",
                f.conversation,
            )
            .await;
            task.abort();
            panic!("reserve reapply waited for a late row under the parent queue");
        }
    };
    assert!(
        matches!(outcome, canterlot_hub::crunch::JobOutcome::Done(_)),
        "{outcome:?}"
    );
    assert_free(
        &mut late_holder,
        "select conversation_id from queue_state where conversation_id=$1 for update nowait",
        f.conversation,
    )
    .await;
    late_holder.rollback().await.unwrap();
    let active: Vec<(String, bool)> = sqlx::query_as(
        "select provider,weekly_reserve_active from provider_limits
          where provider in ('claude','codex') order by provider",
    )
    .fetch_all(&f.pool)
    .await
    .unwrap();
    assert_eq!(
        active,
        vec![("claude".to_owned(), true), ("codex".to_owned(), false)],
        "only rows locked before the body were processed; the late row was not touched under the queue"
    );
    assert_eq!(f.request_state(request).await, "decision_applied");
}
