//! Бюджет облака, карточки предложений, автоматический режим и оповещения (этап C2b).
//! Всё против поддельного Яндекса: деньги и состояния проверяются в базе, а время — аргументом
//! прохода службы, без ожидания.

use std::{sync::Arc, time::Duration};

use canterlot_hub::{
    cloud::{
        budget,
        service::CloudService,
        windows::{self, CreateRefusal, CreateRequest, Trigger},
    },
    config::CloudConfig,
    crunch::JobOutcome,
    http::{self, AppState},
    machines,
    scheduler::{ClaimedJob, JobKind},
    session::Registry,
    session_tools::{
        Caller, ToolContext, ToolErrorCode,
        cloud_propose::{self, Source},
    },
    testkit::{self, Method, TestClient},
};
use canterlot_proto::requests::{DecisionPayload, PermissionBehavior};
use chrono::{DateTime, TimeDelta, TimeZone, Utc};
use serde_json::{Value, json};
use sqlx::PgPool;
use uuid::Uuid;

use crate::support::fake_yandex::{FOLDER, FakeYandex, SUBNET, ZONE, write_key_file};

const KEY: &str = "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIEXAMPLEEXAMPLEEXAMPLEEXAMPLEEXAMPLE0000";
/// Прерываемая машина 32 vCPU, 64 ГБ с диском 80 ГБ по ценам поддельного каталога: 1646
/// копеек в час за машину с адресом и 160 за диск.
const COMPUTE: i64 = 1646;
const DISK: i64 = 160;
const HOURLY: i64 = COMPUTE + DISK;
/// Профили окна в строке базы: тот же вид, что пишет служба.
const PROFILES: &str = r#"[{"cores":32,"memory_gb":64,"disk_gb":80,"compute_kopecks_per_hour":1646,"disk_kopecks_per_hour":160}]"#;

type TestResult = Result<(), Box<dyn std::error::Error + Send + Sync>>;

fn now_micros() -> DateTime<Utc> {
    Utc.timestamp_micros(Utc::now().timestamp_micros())
        .single()
        .unwrap()
}

fn cloud_config(carrier: Uuid) -> CloudConfig {
    toml::from_str(&format!(
        r#"
provider = "yandex"
key_file = "key.json"
folder_id = "{FOLDER}"
zone = "{ZONE}"
subnet_id = "{SUBNET}"
runner_public_key = "{KEY}"
carrier_machine_id = "{carrier}"

[[profile]]
cores = 32
memory_gb = 64
disk_gb = 80
"#
    ))
    .unwrap()
}

/// Клиент Яндекса, который смотрит на поддельный сервер. Каждый вызов даёт новый клиент со
/// своим кэшем цен, как после перезапуска хаба.
fn provider(fake: &FakeYandex, dir: &tempfile::TempDir) -> Arc<canterlot_hub::cloud::YandexClient> {
    let mut config = canterlot_hub::cloud::YandexConfig::new(
        dir.path().join("yandex-key.json"),
        FOLDER,
        ZONE,
        SUBNET,
    );
    config.iam_url = fake.base_url.clone();
    config.compute_url = fake.base_url.clone();
    config.operation_url = fake.base_url.clone();
    config.billing_url = fake.base_url.clone();
    config.request_timeout = Duration::from_secs(3);
    config.rate_limit = canterlot_hub::cloud::rate_limit::RateLimit {
        max: 10_000,
        per: Duration::from_secs(1),
    };
    config.max_rate_limit_retries = 1;
    config.default_backoff = Duration::from_millis(5);
    // Один тест растягивает переоценку штатной паузой на 429; остальные её не ждут.
    config.max_backoff = Duration::from_secs(5);
    Arc::new(canterlot_hub::cloud::YandexClient::new(config).unwrap())
}

struct Rig {
    pool: PgPool,
    _fake: FakeYandex,
    service: Arc<CloudService>,
    registry: Registry,
    owner: Uuid,
    carrier: Uuid,
    config: CloudConfig,
    _dir: tempfile::TempDir,
}

impl Rig {
    async fn new(pool: PgPool) -> Self {
        Self::with_config(pool, |_| {}).await
    }

    async fn with_config(pool: PgPool, tweak: impl FnOnce(&mut CloudConfig)) -> Self {
        let owner = crate::runners_hub::owner(&pool).await;
        let carrier = machines::add(&pool, owner, "carrier").await.unwrap();
        machines::set_carrier(&pool, carrier.machine_id, true)
            .await
            .unwrap();
        let fake = FakeYandex::start().await;
        crate::auth_pushes::enable(&pool).await;
        let dir = tempfile::tempdir().unwrap();
        write_key_file(dir.path());
        let provider = provider(&fake, &dir);
        let mut config = cloud_config(carrier.machine_id);
        tweak(&mut config);
        let registry = Registry::new(Default::default());
        let service = CloudService::new(pool.clone(), registry.clone(), provider, config.clone());
        Rig {
            pool,
            _fake: fake,
            service,
            registry,
            owner,
            carrier: carrier.machine_id,
            config,
            _dir: dir,
        }
    }

    async fn set_budget(&self, kopecks: i64, auto: bool) {
        sqlx::query(
            "update cloud_budget set monthly_budget_kopecks = $1, auto_mode = $2 where singleton",
        )
        .bind(kopecks)
        .bind(auto)
        .execute(&self.pool)
        .await
        .unwrap();
    }

    async fn set_block(&self, code: Option<&str>) {
        sqlx::query(
            "update cloud_budget set provider_block_code=$1, provider_block_at=case when $1 is null then null else now() end where singleton",
        )
        .bind(code)
        .execute(&self.pool)
        .await
        .unwrap();
    }

    /// Окно с заданным состоянием и ценой: для расчёта расхода месяца.
    async fn insert_window(&self, state: &str, final_cost: Option<i64>, reservation: i64) -> Uuid {
        let id = Uuid::now_v7();
        let month = windows::month_of(Utc::now());
        sqlx::query(
            "insert into cloud_windows (id, name, state, trigger, folder_id, preemptible,
                                         host_key_public, compute_kopecks_per_hour,
                                         disk_kopecks_per_hour, price_hourly_kopecks,
                                         reservation_kopecks, final_cost_kopecks, month,
                                         hard_cap_minutes, created_at, profiles, create_called_at)
             values ($1, 'canterlot-runner-' || $1::text, $2, 'owner', $7, true,
                     'ssh-ed25519 AAAA', $8, $9, $3, $4, $5, $6, 60, now(), $10::jsonb, now())",
        )
        .bind(id)
        .bind(state)
        .bind(HOURLY)
        .bind(reservation)
        .bind(final_cost)
        .bind(&month)
        .bind(FOLDER)
        .bind(COMPUTE)
        .bind(DISK)
        .bind(PROFILES)
        .execute(&self.pool)
        .await
        .unwrap();
        id
    }

    async fn seed_waiting(&self, minutes: i32) -> Uuid {
        let id = Uuid::now_v7();
        sqlx::query(
            "insert into jobs (id, owner_id, domain, remote, shell, timeout_seconds, state,
                               labels, carrier_id, expected_minutes)
             values ($1, $2, 'personal', true, 'true', 600, 'waiting_runner',
                     array['cloud','kernel-6.12'], $3, $4)",
        )
        .bind(id)
        .bind(self.owner)
        .bind(self.carrier)
        .bind(minutes)
        .execute(&self.pool)
        .await
        .unwrap();
        id
    }

    /// Ожидающая задача под гейт с теми же метками: оценка короткая, как у настоящих гейтов.
    async fn seed_waiting_gate(&self, minutes: i32) -> Uuid {
        let id = self.seed_waiting(minutes).await;
        sqlx::query("update jobs set lease = 'gate' where id = $1")
            .bind(id)
            .execute(&self.pool)
            .await
            .unwrap();
        id
    }

    /// Раннер недоступен непрерывно: свежие наблюдения каждые две минуты до `minutes`.
    async fn run_offline(&self, runner: Uuid, t0: DateTime<Utc>, minutes: i64) {
        for minute in (0..=minutes).step_by(2) {
            let at = t0 + TimeDelta::minutes(minute);
            self.observe_at(runner, at).await;
            self.service.tick(at).await;
        }
    }

    /// Ожидающая задача под гейт с исходниками: её расставляет и `place_carrier`.
    async fn gate_job(&self, placement: &[&str], minutes: i32) -> Uuid {
        let id = Uuid::now_v7();
        let placement: Vec<String> = placement.iter().map(|kind| (*kind).to_owned()).collect();
        sqlx::query(
            "insert into jobs (id, owner_id, domain, remote, shell, timeout_seconds, state,
                               labels, placement, carrier_id, expected_minutes, lease,
                               source_repo, source_rev, source_domain)
             values ($1, $2, 'personal', true, 'true', 600, 'waiting_runner',
                     array['cloud','kernel-6.12'], $3, $4, $5, 'gate', '/srv/src/app',
                     '0123456789abcdef0123456789abcdef01234567', 'personal')",
        )
        .bind(id)
        .bind(self.owner)
        .bind(&placement)
        .bind(self.carrier)
        .bind(minutes)
        .execute(&self.pool)
        .await
        .unwrap();
        id
    }

    async fn job_state(&self, id: Uuid) -> String {
        sqlx::query_scalar("select state from jobs where id = $1")
            .bind(id)
            .fetch_one(&self.pool)
            .await
            .unwrap()
    }

    async fn job_machine(&self, id: Uuid) -> Option<Uuid> {
        sqlx::query_scalar("select machine_id from jobs where id = $1")
            .bind(id)
            .fetch_one(&self.pool)
            .await
            .unwrap()
    }

    async fn place(&self) -> usize {
        canterlot_hub::inplace_jobs::place::place_carrier(&self.pool, &self.registry, self.carrier)
            .await
            .unwrap()
    }

    /// Машина может брать задачи на месте: возможность, метки облака, ранг и число мест.
    async fn placeable(&self, machine: Uuid, rank: i32, slots: i32) {
        sqlx::query(
            "update machines set capabilities = array['jobs_inplace_v1','runners_v1'],
               rank = $2, jobs_max_running = $3, labels = array['cloud','kernel-6.12']
              where id = $1",
        )
        .bind(machine)
        .bind(rank)
        .bind(slots)
        .execute(&self.pool)
        .await
        .unwrap();
    }

    /// Занять место машины идущей задачей.
    async fn occupy(&self, machine: Uuid) {
        sqlx::query(
            "insert into jobs (id, owner_id, domain, remote, shell, timeout_seconds, state,
                               machine_id, workdir, carrier_id, labels, source_repo, source_rev,
                               source_domain)
             values ($1, $2, 'personal', true, 'true', 600, 'running', $3, '/srv/work', $4,
                     array['cloud'], '/srv/src/app',
                     '0123456789abcdef0123456789abcdef01234567', 'personal')",
        )
        .bind(Uuid::now_v7())
        .bind(self.owner)
        .bind(machine)
        .bind(self.carrier)
        .execute(&self.pool)
        .await
        .unwrap();
    }

    async fn windows_count(&self) -> i64 {
        sqlx::query_scalar("select count(*) from cloud_windows")
            .fetch_one(&self.pool)
            .await
            .unwrap()
    }

    async fn static_runner(&self, name: &str) -> Uuid {
        let machine = machines::add(&self.pool, self.owner, name).await.unwrap();
        sqlx::query(
            "update machines set role='runner', parent_machine_id=$2, root_dir='/srv/runner',
                                 rank=20, labels=array['cloud','kernel-6.12'], accepts_remote_work=true,
                                 capabilities=array['jobs_inplace_v1'], jobs_max_running=1
              where id=$1",
        )
        .bind(machine.machine_id)
        .bind(self.carrier)
        .execute(&self.pool)
        .await
        .unwrap();
        machine.machine_id
    }

    async fn observe(&self, runner: Uuid, reachable: bool, age: TimeDelta) {
        sqlx::query(
            "insert into runner_observations (machine_id, reachable, consecutive_failures, observed_at, carrier_id)
             values ($1, $2, 3, now() - ($3::bigint * interval '1 second'), $4)
             on conflict (machine_id) do update set reachable=excluded.reachable,
               consecutive_failures=excluded.consecutive_failures, observed_at=excluded.observed_at",
        )
        .bind(runner)
        .bind(reachable)
        .bind(age.num_seconds())
        .bind(self.carrier)
        .execute(&self.pool)
        .await
        .unwrap();
    }

    /// Наблюдение, свежее относительно модельного времени прохода.
    async fn observe_at(&self, runner: Uuid, at: DateTime<Utc>) {
        sqlx::query(
            "insert into runner_observations (machine_id, reachable, consecutive_failures, observed_at, carrier_id)
             values ($1, false, 3, $2, $3)
             on conflict (machine_id) do update set reachable=false,
               consecutive_failures=3, observed_at=excluded.observed_at",
        )
        .bind(runner)
        .bind(at)
        .bind(self.carrier)
        .execute(&self.pool)
        .await
        .unwrap();
    }

    async fn card(&self, hours: u32, reason: &str, source: Source) -> Uuid {
        let mut conn = self.pool.acquire().await.unwrap();
        let mut proposer = cloud_propose::system_proposer(&mut conn, self.owner, self.carrier)
            .await
            .unwrap();
        proposer.source = source;
        let pricing = self.service.pricing().await.unwrap();
        cloud_propose::open_in_tx(
            &mut conn,
            &self.config,
            &pricing,
            &proposer,
            hours * 60,
            reason.to_owned(),
            None,
        )
        .await
        .unwrap()
        .request_id
    }

    async fn decision(&self, request: Uuid, allow: bool) {
        let payload = serde_json::to_value(DecisionPayload::Permission {
            behavior: if allow {
                PermissionBehavior::Allow
            } else {
                PermissionBehavior::Deny
            },
            message: None,
        })
        .unwrap();
        sqlx::query("update requests set state='decision_saved', decision_payload=$2 where id=$1")
            .bind(request)
            .bind(payload)
            .execute(&self.pool)
            .await
            .unwrap();
    }

    async fn approve(&self, request: Uuid) -> cloud_propose::ApproveOutcome {
        self.approve_with(self.service.as_ref(), request).await
    }

    /// Служба с новым клиентом: цены ещё не прочитаны, первый же расчёт идёт к провайдеру.
    fn cold_service(&self) -> Arc<CloudService> {
        CloudService::new(
            self.pool.clone(),
            self.registry.clone(),
            provider(&self._fake, &self._dir),
            self.config.clone(),
        )
    }

    async fn approve_with(
        &self,
        service: &CloudService,
        request: Uuid,
    ) -> cloud_propose::ApproveOutcome {
        let parent: Uuid = sqlx::query_scalar("select conversation_id from requests where id=$1")
            .bind(request)
            .fetch_one(&self.pool)
            .await
            .unwrap();
        let mut conn = self.pool.acquire().await.unwrap();
        cloud_propose::approve_in_tx(&mut conn, service, request, parent, Uuid::now_v7())
            .await
            .unwrap()
    }

    async fn request_state(&self, request: Uuid) -> String {
        sqlx::query_scalar("select state from requests where id=$1")
            .bind(request)
            .fetch_one(&self.pool)
            .await
            .unwrap()
    }

    async fn windows_for(&self, proposal: Uuid) -> i64 {
        sqlx::query_scalar("select count(*) from cloud_windows where proposal_id=$1")
            .bind(proposal)
            .fetch_one(&self.pool)
            .await
            .unwrap()
    }

    async fn push_count(&self, code: &str) -> i64 {
        sqlx::query_scalar("select count(*) from owner_pushes where payload->>'code' = $1")
            .bind(code)
            .fetch_one(&self.pool)
            .await
            .unwrap()
    }

    fn tool_context(&self) -> ToolContext {
        ToolContext {
            pool: self.pool.clone(),
            config: Default::default(),
            memory: Default::default(),
            limits: Default::default(),
            settle: canterlot_hub::session_tools::settle::SettleConfig {
                nudge_enabled: true,
                ..Default::default()
            },
            alarms_enabled: true,
            nudge_enabled: true,
            routing_enabled: true,
            routing_stale: Duration::from_secs(1800),
            routing_queue_horizon: Duration::from_secs(6 * 3600),
            spawn_queue: Default::default(),
            guards: Default::default(),
            dispatcher: None,
            cloud: Some(self.service.clone()),
            registry: self.registry.clone(),
            shutdown: tokio_util::sync::CancellationToken::new(),
        }
    }

    async fn caller(&self) -> Caller {
        let conversation = testkit::seed_conversation(&self.pool, self.owner, self.carrier).await;
        let execution = Uuid::now_v7();
        sqlx::query(
            "insert into executions (id, conversation_id, generation, state) values ($1, $2, 1, 'running')",
        )
        .bind(execution)
        .bind(conversation)
        .execute(&self.pool)
        .await
        .unwrap();
        Caller {
            owner_id: self.owner,
            conversation_id: conversation,
            execution_id: execution,
            machine_id: self.carrier,
            call_id: Uuid::now_v7(),
        }
    }
}

struct Api {
    client: TestClient,
}

impl Api {
    async fn new(pool: PgPool, cloud: Option<Arc<CloudService>>) -> Self {
        let (mut deps, _) =
            testkit::test_app_deps(pool.clone(), testkit::test_http_config(), None).await;
        deps.cloud = cloud;
        let router = http::router(AppState::new(deps));
        Self {
            client: TestClient::in_process(router).as_owner(),
        }
    }

    async fn send(
        &self,
        method: Method,
        path: &str,
        body: Option<Value>,
        key: &str,
    ) -> (u16, Value) {
        let response = self.client.send(method, path, Some(key), body).await;
        let status = response.status.as_u16();
        let value = if response.body.is_empty() {
            Value::Null
        } else {
            serde_json::from_slice(&response.body).unwrap()
        };
        (status, value)
    }
}

#[tokio::test]
async fn budget_http_reads_spent_and_remaining_and_put_checks_revision() -> TestResult {
    let pool = canterlot_hub::testkit::db().await;
    let rig = Rig::new(pool.clone()).await;
    rig.set_budget(10_000, false).await;
    rig.insert_window("ended", Some(1_000), 1_000).await;
    rig.insert_window("ready", None, 2_000).await;

    let api = Api::new(pool, Some(rig.service.clone())).await;
    let (status, view) = api
        .send(Method::GET, "/api/v1/cloud/budget", None, "")
        .await;
    assert_eq!(status, 200, "{view}");
    assert_eq!(view["monthly_budget_kopecks"], 10_000);
    assert_eq!(
        view["spent_kopecks"], 3_000,
        "ended final + live reservation"
    );
    assert_eq!(view["remaining_kopecks"], 7_000);
    assert_eq!(view["revision"], 0);
    assert_eq!(view["auto_mode"], false);
    assert_eq!(view["configured"], true, "облако настроено на хабе");
    // Профиль в новом виде: размеры машины и две ставки часа.
    assert_eq!(
        view["profiles"][0],
        json!({
            "cores": 32,
            "memory_gb": 64,
            "disk_gb": 80,
            "compute_kopecks_per_hour": COMPUTE,
            "disk_kopecks_per_hour": DISK,
        })
    );

    let body = json!({"monthly_budget_kopecks": 20_000, "auto_mode": true, "base_revision": 0});
    let (status, updated) = api
        .send(
            Method::PUT,
            "/api/v1/cloud/budget",
            Some(body.clone()),
            "key-1",
        )
        .await;
    assert_eq!(status, 200, "{updated}");
    assert_eq!(updated["revision"], 1);
    assert_eq!(updated["monthly_budget_kopecks"], 20_000);
    assert_eq!(updated["auto_mode"], true);

    let (status, stale) = api
        .send(Method::PUT, "/api/v1/cloud/budget", Some(body), "key-2")
        .await;
    assert_eq!(status, 409, "{stale}");
    assert_eq!(stale["error"]["code"], "stale_revision");
    let (_, check) = api
        .send(Method::GET, "/api/v1/cloud/budget", None, "")
        .await;
    assert_eq!(check["revision"], 1, "a stale put changes nothing");
    assert_eq!(check["auto_mode"], true);

    rig.set_block(Some("account_blocked")).await;
    let (_, blocked) = api
        .send(Method::GET, "/api/v1/cloud/budget", None, "")
        .await;
    assert_eq!(blocked["provider_block_code"], "account_blocked");
    let (status, _) = api
        .send(
            Method::POST,
            "/api/v1/cloud/budget/clear-block",
            None,
            "clear-1",
        )
        .await;
    assert_eq!(status, 200);
    let (_, cleared) = api
        .send(Method::GET, "/api/v1/cloud/budget", None, "")
        .await;
    assert_eq!(cleared["provider_block_code"], Value::Null);
    Ok(())
}

#[tokio::test]
async fn owner_form_and_agent_tool_create_cards_not_windows() -> TestResult {
    let pool = canterlot_hub::testkit::db().await;
    let rig = Rig::new(pool.clone()).await;
    rig.set_budget(1_000_000, false).await;
    let api = Api::new(pool.clone(), Some(rig.service.clone())).await;

    let (status, opened) = api
        .send(
            Method::POST,
            "/api/v1/cloud/proposals",
            Some(json!({"hours": 2, "reason": "сборка"})),
            "propose-1",
        )
        .await;
    assert_eq!(status, 200, "{opened}");
    let request = Uuid::parse_str(opened["request_id"].as_str().unwrap())?;
    let kind: String = sqlx::query_scalar("select kind from requests where id=$1")
        .bind(request)
        .fetch_one(&rig.pool)
        .await?;
    assert_eq!(kind, "cloud_window");
    assert!(opened["reservation_kopecks"].as_i64().unwrap() > 0);
    assert_eq!(opened["over_budget"], false);
    assert_eq!(
        rig.windows_for(request).await,
        0,
        "a card creates no window"
    );

    // Второй вызов с тем же ключом идемпотентен; новый ключ упирается в открытую карточку.
    let (_, again) = api
        .send(
            Method::POST,
            "/api/v1/cloud/proposals",
            Some(json!({"hours": 2, "reason": "сборка"})),
            "propose-1",
        )
        .await;
    assert_eq!(again, opened);
    let (status, _) = api
        .send(
            Method::POST,
            "/api/v1/cloud/proposals",
            Some(json!({"hours": 2, "reason": "ещё"})),
            "propose-2",
        )
        .await;
    assert_eq!(status, 409);

    // Инструмент агента регистрируется и создаёт карточку для своего разговора.
    // Одновременно открытых карточек не бывает, поэтому первую закрываем.
    sqlx::query("update requests set state='declined' where id=$1")
        .bind(request)
        .execute(&rig.pool)
        .await?;
    assert!(canterlot_hub::session_tools::is_tool("runners.propose"));
    let context = rig.tool_context();
    let caller = rig.caller().await;
    let answer = canterlot_hub::session_tools::call(
        &context,
        &caller,
        "runners.propose",
        json!({"hours": 1, "reason": "нужен раннер"}),
    )
    .await
    .expect("the runner_propose tool succeeds");
    assert!(answer["request_id"].is_string());
    let agent_card = Uuid::parse_str(answer["request_id"].as_str().unwrap())?;
    let conversation: Uuid = sqlx::query_scalar("select conversation_id from requests where id=$1")
        .bind(agent_card)
        .fetch_one(&rig.pool)
        .await?;
    assert_eq!(conversation, caller.conversation_id);
    let bad = canterlot_hub::session_tools::call(
        &context,
        &caller,
        "runners.propose",
        json!({"hours": 5, "reason": "слишком много"}),
    )
    .await;
    assert!(bad.is_err(), "hours outside 1..=4 are refused");
    Ok(())
}

#[tokio::test]
async fn approving_a_card_creates_exactly_one_window_even_twice() -> TestResult {
    let pool = canterlot_hub::testkit::db().await;
    let rig = Rig::new(pool).await;
    rig.set_budget(1_000_000, false).await;
    let request = rig.card(2, "сборка", Source::Owner).await;
    rig.decision(request, true).await;

    let first = rig.approve(request).await;
    let window = match first {
        cloud_propose::ApproveOutcome::Created(window) => window,
        other => panic!("expected a window, got {other:?}"),
    };
    assert_eq!(rig.windows_for(request).await, 1);
    let (trigger, proposal): (String, Uuid) =
        sqlx::query_as("select trigger, proposal_id from cloud_windows where id=$1")
            .bind(window)
            .fetch_one(&rig.pool)
            .await?;
    assert_eq!(trigger, Trigger::Card.as_str());
    assert_eq!(proposal, request);
    assert_eq!(rig.request_state(request).await, "decision_applied");
    assert_eq!(
        rig.approve(request).await,
        cloud_propose::ApproveOutcome::AlreadyDecided
    );
    assert_eq!(
        rig.windows_for(request).await,
        1,
        "a second approval creates no window"
    );
    Ok(())
}

#[tokio::test]
async fn expired_card_is_closed_without_a_window() -> TestResult {
    let pool = canterlot_hub::testkit::db().await;
    let rig = Rig::new(pool).await;
    rig.set_budget(1_000_000, false).await;
    let request = rig.card(2, "сборка", Source::Agent).await;
    sqlx::query("update requests set expires_at = now() - interval '1 minute' where id=$1")
        .bind(request)
        .execute(&rig.pool)
        .await?;
    rig.decision(request, true).await;
    assert_eq!(
        rig.approve(request).await,
        cloud_propose::ApproveOutcome::Expired
    );
    assert_eq!(rig.request_state(request).await, "expired");
    assert_eq!(rig.windows_for(request).await, 0);
    Ok(())
}

#[tokio::test]
async fn card_outdated_issues_a_fresh_card_with_the_new_numbers() -> TestResult {
    let pool = canterlot_hub::testkit::db().await;
    let rig = Rig::new(pool).await;
    rig.set_budget(1_000_000, false).await;
    let request = rig.card(2, "сборка", Source::Agent).await;
    let old: Value = sqlx::query_scalar("select request_payload from requests where id=$1")
        .bind(request)
        .fetch_one(&rig.pool)
        .await?;
    assert_eq!(old["over_budget"], false);
    // Бюджет упал: резерв больше не помещается, признак перерасхода изменился.
    rig.set_budget(0, false).await;
    rig.decision(request, true).await;

    let fresh = match rig.approve(request).await {
        cloud_propose::ApproveOutcome::Outdated(fresh) => fresh,
        other => panic!("expected a fresh card, got {other:?}"),
    };
    assert_ne!(fresh, request);
    let payload: Value = sqlx::query_scalar("select request_payload from requests where id=$1")
        .bind(fresh)
        .fetch_one(&rig.pool)
        .await?;
    assert_eq!(payload["over_budget"], true);
    assert_eq!(payload["reason"], "сборка");
    assert_eq!(payload["source"], "repriced");
    assert_eq!(rig.request_state(request).await, "decision_not_applied");
    assert_eq!(
        rig.windows_for(request).await,
        0,
        "no window on an outdated card"
    );
    Ok(())
}

#[tokio::test]
async fn a_changed_remaining_budget_makes_the_card_outdated() -> TestResult {
    let pool = canterlot_hub::testkit::db().await;
    let rig = Rig::new(pool).await;
    rig.set_budget(1_000_000, false).await;
    let request = rig.card(2, "сборка", Source::Agent).await;
    let old: Value = sqlx::query_scalar("select request_payload from requests where id=$1")
        .bind(request)
        .fetch_one(&rig.pool)
        .await?;
    let old_remaining = old["remaining_kopecks"].as_i64().unwrap();
    assert_eq!(old["over_budget"], false);
    // Расход месяца вырос на копейки: признак перерасхода не меняется, остаток — да.
    rig.insert_window("ended", Some(100), 100).await;
    rig.decision(request, true).await;
    let fresh = match rig.approve(request).await {
        cloud_propose::ApproveOutcome::Outdated(fresh) => fresh,
        other => panic!("expected a fresh card, got {other:?}"),
    };
    let payload: Value = sqlx::query_scalar("select request_payload from requests where id=$1")
        .bind(fresh)
        .fetch_one(&rig.pool)
        .await?;
    assert_eq!(payload["over_budget"], false);
    assert_eq!(
        payload["remaining_kopecks"].as_i64(),
        Some(old_remaining - 100),
        "the new card shows the current remainder"
    );
    assert_eq!(rig.request_state(request).await, "decision_not_applied");
    assert_eq!(rig.windows_for(request).await, 0);
    Ok(())
}

#[tokio::test]
async fn a_card_that_expires_during_the_price_call_is_not_approved() -> TestResult {
    let pool = canterlot_hub::testkit::db().await;
    let rig = Rig::new(pool).await;
    rig.set_budget(1_000_000, false).await;
    let request = rig.card(2, "сборка", Source::Owner).await;
    let deadline = now_micros() + TimeDelta::seconds(1);
    sqlx::query(
        "update requests
            set expires_at = $2,
                request_payload = jsonb_set(request_payload, '{expires_at}', to_jsonb($3::text))
          where id = $1",
    )
    .bind(request)
    .bind(deadline)
    .bind(deadline.to_rfc3339())
    .execute(&rig.pool)
    .await?;
    rig.decision(request, true).await;
    // Переоценка ждёт ответа провайдера дольше срока карточки: пауза на 429 — штатный путь.
    // Кэш цен пуст (хаб перезапустился), поэтому расчёт действительно идёт в каталог SKU.
    {
        let mut state = rig._fake.control();
        state.rate_limit_next = 1;
        state.retry_after = Some("2".to_owned());
    }
    let cold = rig.cold_service();
    assert_eq!(
        rig.approve_with(&cold, request).await,
        cloud_propose::ApproveOutcome::Expired
    );
    assert_eq!(rig.request_state(request).await, "expired");
    assert_eq!(
        rig.windows_for(request).await,
        0,
        "no window after the deadline"
    );
    Ok(())
}

#[tokio::test]
async fn a_card_that_expires_while_waiting_for_the_budget_lock_is_not_approved() -> TestResult {
    let pool = canterlot_hub::testkit::db().await;
    let rig = Rig::new(pool).await;
    rig.set_budget(1_000_000, false).await;
    let request = rig.card(2, "сборка", Source::Owner).await;
    let deadline = now_micros() + TimeDelta::milliseconds(2_500);
    sqlx::query(
        "update requests
            set expires_at = $2,
                request_payload = jsonb_set(request_payload, '{expires_at}', to_jsonb($3::text))
          where id = $1",
    )
    .bind(request)
    .bind(deadline)
    .bind(deadline.to_rfc3339())
    .execute(&rig.pool)
    .await?;
    rig.decision(request, true).await;
    // Чужая транзакция держит строку `cloud_budget`, пока карточка не истечёт: одобрение
    // ждёт её на замке, и срок проверяется ещё раз уже под замком, по часам базы.
    let (ready, wait) = tokio::sync::oneshot::channel::<()>();
    let holder = {
        let pool = rig.pool.clone();
        tokio::spawn(async move {
            let mut tx = canterlot_hub::db::begin(&pool).await.unwrap();
            sqlx::query("select 1 from cloud_budget where singleton for update")
                .execute(&mut *tx)
                .await
                .unwrap();
            ready.send(()).unwrap();
            // Замок держится дольше остатка срока карточки; ждём в базе, не в тесте.
            sqlx::query("select pg_sleep(4)")
                .execute(&mut *tx)
                .await
                .unwrap();
            tx.rollback().await.unwrap();
        })
    };
    wait.await?;
    let outcome = rig.approve(request).await;
    holder.await?;
    assert_eq!(outcome, cloud_propose::ApproveOutcome::Expired);
    assert_eq!(rig.request_state(request).await, "expired");
    assert_eq!(
        rig.windows_for(request).await,
        0,
        "no window after the deadline"
    );
    Ok(())
}

#[tokio::test]
async fn over_budget_card_passes_only_with_its_exact_reservation() -> TestResult {
    let pool = canterlot_hub::testkit::db().await;
    let rig = Rig::new(pool).await;
    rig.set_budget(0, false).await;
    let request = rig.card(2, "перерасход", Source::Owner).await;
    let payload: Value = sqlx::query_scalar("select request_payload from requests where id=$1")
        .bind(request)
        .fetch_one(&rig.pool)
        .await?;
    assert_eq!(payload["over_budget"], true);
    let reservation = payload["reservation_kopecks"].as_i64().unwrap();
    rig.decision(request, true).await;
    // Согласие ровно на резерв: единственный путь, где бюджет можно превысить.
    let created = rig.approve(request).await;
    assert!(
        matches!(created, cloud_propose::ApproveOutcome::Created(_)),
        "{created:?}"
    );
    let stored: i64 =
        sqlx::query_scalar("select reservation_kopecks from cloud_windows where proposal_id=$1")
            .bind(request)
            .fetch_one(&rig.pool)
            .await?;
    assert_eq!(stored, reservation);
    Ok(())
}

#[tokio::test]
async fn a_provider_refusal_closes_the_card_without_a_window() -> TestResult {
    let pool = canterlot_hub::testkit::db().await;
    let rig = Rig::new(pool).await;
    rig.set_budget(1_000_000, false).await;
    let request = rig.card(2, "сборка", Source::Hub).await;
    // Живое окно уже есть: create_in_tx откажет, а карточка закроется с кодом отказа.
    rig.insert_window("ready", None, 1_000).await;
    rig.decision(request, true).await;
    assert_eq!(
        rig.approve(request).await,
        cloud_propose::ApproveOutcome::Refused("live_window_exists".to_owned())
    );
    assert_eq!(rig.request_state(request).await, "decision_not_applied");
    assert_eq!(rig.windows_for(request).await, 0);
    Ok(())
}

#[tokio::test]
async fn declining_a_card_reports_to_the_proposer() -> TestResult {
    let pool = canterlot_hub::testkit::db().await;
    let rig = Rig::new(pool).await;
    rig.set_budget(1_000_000, false).await;
    let request = rig.card(2, "сборка", Source::Agent).await;
    rig.decision(request, false).await;
    let parent: Uuid = sqlx::query_scalar("select conversation_id from requests where id=$1")
        .bind(request)
        .fetch_one(&rig.pool)
        .await?;
    let job = ClaimedJob {
        id: Uuid::now_v7(),
        kind: JobKind::SessionTask,
        owner_id: rig.owner,
        conversation_id: Some(parent),
        run_at: Utc::now(),
        payload: json!({"action": "cloud_window", "request_id": request}),
        attempts: 0,
    };
    let mut conn = rig.pool.acquire().await?;
    let outcome = cloud_propose::run_job(
        &mut conn,
        Some(&rig.service),
        &job,
        parent,
        Utc::now(),
        Uuid::now_v7(),
    )
    .await?;
    assert!(matches!(outcome, JobOutcome::Done(_)));
    assert_eq!(rig.request_state(request).await, "declined");
    assert_eq!(rig.windows_for(request).await, 0);
    let note: String = sqlx::query_scalar(
        "select payload->>'text' from scheduled_jobs
          where conversation_id=$1 and payload->>'action'='note' order by run_at desc limit 1",
    )
    .bind(parent)
    .fetch_one(&rig.pool)
    .await?;
    assert!(
        note.contains("[canterlot]") && note.contains("declined"),
        "{note}"
    );
    Ok(())
}

#[tokio::test]
async fn prepare_is_validated_before_the_card_opens() -> TestResult {
    let pool = canterlot_hub::testkit::db().await;
    let rig = Rig::new(pool).await;
    rig.set_budget(1_000_000, false).await;
    let context = rig.tool_context();
    let caller = rig.caller().await;
    let too_many: Vec<String> = (0..41).map(|i| format!("pkg{i}")).collect();
    for (prepare, needle) in [
        (json!({"packages": too_many}), "40"),
        (json!({"packages": ["Bad_Name"]}), "Bad_Name"),
        (json!({"script": "a".repeat(16_385)}), "16384"),
        (json!({"script": "echo\0"}), "NUL"),
    ] {
        let error = canterlot_hub::session_tools::call(
            &context,
            &caller,
            "runners.propose",
            json!({"hours": 1, "reason": "проверка", "prepare": prepare}),
        )
        .await
        .expect_err("an invalid preparation is refused");
        assert_eq!(error.code, ToolErrorCode::InvalidArguments);
        assert!(
            error.message.starts_with("invalid_prepare:"),
            "{}",
            error.message
        );
        assert!(error.message.contains(needle), "{}", error.message);
    }
    // Неверный аргумент отказывает до окна: карточки нет.
    let cards: i64 =
        sqlx::query_scalar("select count(*) from requests where kind = 'cloud_window'")
            .fetch_one(&rig.pool)
            .await?;
    assert_eq!(cards, 0);
    Ok(())
}

#[tokio::test]
async fn empty_prepare_opens_the_card_without_it() -> TestResult {
    let pool = canterlot_hub::testkit::db().await;
    let rig = Rig::new(pool).await;
    rig.set_budget(1_000_000, false).await;
    let context = rig.tool_context();
    let caller = rig.caller().await;
    let answer = canterlot_hub::session_tools::call(
        &context,
        &caller,
        "runners.propose",
        json!({"hours": 1, "reason": "проверка", "prepare": {"packages": [], "script": ""}}),
    )
    .await
    .expect("an empty preparation is no preparation");
    let request = Uuid::parse_str(answer["request_id"].as_str().unwrap())?;
    let payload: Value = sqlx::query_scalar("select request_payload from requests where id=$1")
        .bind(request)
        .fetch_one(&rig.pool)
        .await?;
    assert!(payload.get("prepare").is_none(), "{payload}");
    Ok(())
}

#[tokio::test]
async fn an_approved_card_stores_its_prepare() -> TestResult {
    let pool = canterlot_hub::testkit::db().await;
    let rig = Rig::new(pool).await;
    rig.set_budget(1_000_000, false).await;
    let context = rig.tool_context();
    let caller = rig.caller().await;
    let answer = canterlot_hub::session_tools::call(
        &context,
        &caller,
        "runners.propose",
        json!({
            "hours": 1,
            "reason": "сборка",
            "prepare": {"packages": ["git", "git", "jq"], "script": "echo hi\n"},
        }),
    )
    .await
    .expect("the card with preparation opens");
    let request = Uuid::parse_str(answer["request_id"].as_str().unwrap())?;
    let payload: Value = sqlx::query_scalar("select request_payload from requests where id=$1")
        .bind(request)
        .fetch_one(&rig.pool)
        .await?;
    assert_eq!(
        payload["prepare"],
        json!({"packages": ["git", "jq"], "script": "echo hi\n"}),
        "the card shows the approved preparation, packages deduplicated in order"
    );
    rig.decision(request, true).await;
    let window = match rig.approve(request).await {
        cloud_propose::ApproveOutcome::Created(window) => window,
        other => panic!("expected a window, got {other:?}"),
    };
    let stored: Option<Value> = sqlx::query_scalar("select prepare from cloud_windows where id=$1")
        .bind(window)
        .fetch_one(&rig.pool)
        .await?;
    assert_eq!(
        stored,
        Some(json!({"packages": ["git", "jq"], "script": "echo hi\n"}))
    );
    Ok(())
}

#[tokio::test]
async fn prepare_failure_closes_the_window_and_tells_the_owner_and_the_agent() -> TestResult {
    let pool = canterlot_hub::testkit::db().await;
    let rig = Rig::new(pool).await;
    rig.set_budget(1_000_000, false).await;
    let request = rig.card(1, "сборка", Source::Agent).await;
    rig.decision(request, true).await;
    let window = match rig.approve(request).await {
        cloud_propose::ApproveOutcome::Created(window) => window,
        other => panic!("expected a window, got {other:?}"),
    };
    let mut conn = rig.pool.acquire().await?;
    let machine = windows::ensure_cloud_machine(&mut conn, &rig.config, true).await?;
    sqlx::query(
        "update cloud_windows set state = 'identified', instance_id = 'fhmfakeinstance0001',
                attach_sent_at = now()
          where id = $1",
    )
    .bind(window)
    .execute(&mut *conn)
    .await?;
    // Чужая машина: факт не про это окно.
    assert!(
        !windows::apply_prepare_failed_in_tx(
            &mut conn,
            window,
            rig.carrier,
            Uuid::now_v7(),
            9,
            "someone else",
            Utc::now()
        )
        .await?
    );
    // Чужой отправитель: номер окна и строки раннера известны, но журнал прислала не
    // несущая — окно остаётся `identified`, пуша и заметки нет.
    assert!(
        !windows::apply_prepare_failed_in_tx(
            &mut conn,
            window,
            Uuid::now_v7(),
            machine,
            8,
            "foreign carrier",
            Utc::now()
        )
        .await?
    );
    assert_eq!(
        windows::load(&mut conn, window).await?.unwrap().state,
        "identified"
    );
    let applied = windows::apply_prepare_failed_in_tx(
        &mut conn,
        window,
        rig.carrier,
        machine,
        3,
        "line\nboom",
        Utc::now(),
    )
    .await?;
    assert!(applied);
    drop(conn);

    let row: (String, Option<String>, Option<String>, Option<String>) = sqlx::query_as(
        "select state, delete_reason, last_error, prepare_output from cloud_windows where id=$1",
    )
    .bind(window)
    .fetch_one(&rig.pool)
    .await?;
    assert_eq!(
        row,
        (
            "deleting".to_owned(),
            Some("prepare_failed".to_owned()),
            Some("prepare_failed:3".to_owned()),
            Some("line\nboom".to_owned()),
        )
    );
    let push: Value = sqlx::query_scalar(
        "select payload from owner_pushes where kind = 'cloud_alert' and payload->>'code' = 'prepare_failed'",
    )
    .fetch_one(&rig.pool)
    .await?;
    assert_eq!(push["window_id"], window.to_string());
    assert_eq!(push["exit_code"], 3);
    let parent: Uuid = sqlx::query_scalar("select conversation_id from requests where id=$1")
        .bind(request)
        .fetch_one(&rig.pool)
        .await?;
    let note: String = sqlx::query_scalar(
        "select payload->>'text' from scheduled_jobs
          where conversation_id=$1 and payload->>'action'='note'
            and payload->>'dedupe_key' like '%prepare_failed'",
    )
    .bind(parent)
    .fetch_one(&rig.pool)
    .await?;
    assert!(
        note.contains(&format!(
            "Cloud window {window} preparation failed (exit 3); the window is being deleted."
        )),
        "{note}"
    );
    assert!(note.ends_with("line\nboom"), "{note}");

    // Повтор факта и факт для законченного окна ничего не меняют.
    let mut conn = rig.pool.acquire().await?;
    assert!(
        !windows::apply_prepare_failed_in_tx(
            &mut conn,
            window,
            rig.carrier,
            machine,
            3,
            "again",
            Utc::now()
        )
        .await?
    );
    sqlx::query("update cloud_windows set state = 'ended' where id = $1")
        .bind(window)
        .execute(&mut *conn)
        .await?;
    assert!(
        !windows::apply_prepare_failed_in_tx(
            &mut conn,
            window,
            rig.carrier,
            machine,
            4,
            "late",
            Utc::now()
        )
        .await?
    );
    let pushes: i64 = sqlx::query_scalar(
        "select count(*) from owner_pushes where payload->>'code' = 'prepare_failed'",
    )
    .fetch_one(&rig.pool)
    .await?;
    assert_eq!(pushes, 1);
    let notes: i64 = sqlx::query_scalar(
        "select count(*) from scheduled_jobs where payload->>'dedupe_key' like '%prepare_failed'",
    )
    .fetch_one(&rig.pool)
    .await?;
    assert_eq!(notes, 1);
    Ok(())
}

#[tokio::test]
async fn auto_mode_requires_continuous_unavailability_and_pushes_the_reservation() -> TestResult {
    let pool = canterlot_hub::testkit::db().await;
    let rig = Rig::new(pool).await;
    rig.set_budget(1_000_000, true).await;
    let _carrier = testkit::fake_session(&rig.registry, rig.carrier, &["runners_v1"], true);
    let runner = rig.static_runner("runner-a").await;
    rig.seed_waiting(60).await;
    let t0 = now_micros();

    // Свежее наблюдение «offline»: первая отметка ещё не даёт десяти минут.
    rig.observe(runner, false, TimeDelta::seconds(10)).await;
    rig.service.tick(t0).await;
    assert_eq!(rig.windows_for(Uuid::nil()).await, 0);
    assert_eq!(
        sqlx::query_scalar::<_, String>(
            "select state from cloud_windows order by created_at desc limit 1"
        )
        .fetch_optional(&rig.pool)
        .await?,
        None,
        "a single fresh offline observation is not enough"
    );

    // Наблюдения врозь одиннадцать минут: непрерывность не доказана, период начинается заново.
    rig.observe_at(runner, t0 + TimeDelta::minutes(11) - TimeDelta::seconds(10))
        .await;
    rig.service.tick(t0 + TimeDelta::minutes(11)).await;
    assert_eq!(
        sqlx::query_scalar::<_, String>(
            "select state from cloud_windows order by created_at desc limit 1"
        )
        .fetch_optional(&rig.pool)
        .await?,
        None,
        "a gap in observations breaks the continuous period"
    );

    // Свежие наблюдения каждые две минуты: десять минут подряд дают окно.
    for minutes in [13, 15, 17, 19] {
        let at = t0 + TimeDelta::minutes(minutes);
        rig.observe_at(runner, at).await;
        rig.service.tick(at).await;
        assert!(no_windows(&rig.pool).await?, "still early at {minutes} min");
    }
    let at = t0 + TimeDelta::minutes(21);
    rig.observe_at(runner, at).await;
    rig.service.tick(at).await;
    let (trigger, cap): (String, i32) = sqlx::query_as(
        "select trigger, hard_cap_minutes from cloud_windows order by created_at desc limit 1",
    )
    .fetch_one(&rig.pool)
    .await?;
    assert_eq!(trigger, Trigger::Auto.as_str());
    assert_eq!(cap, 90, "min(240, estimate 60 + 30)");
    assert_eq!(rig.push_count("auto_started").await, 1);
    assert_eq!(
        rig.push_count("auto_started").await,
        1,
        "the push is not repeated"
    );
    Ok(())
}

#[tokio::test]
async fn hub_start_restarts_the_unavailability_clock() -> TestResult {
    let pool = canterlot_hub::testkit::db().await;
    let rig = Rig::new(pool).await;
    rig.set_budget(1_000_000, true).await;
    let _carrier = testkit::fake_session(&rig.registry, rig.carrier, &["runners_v1"], true);
    let runner = rig.static_runner("runner-a").await;
    rig.seed_waiting(60).await;
    let t0 = now_micros();
    // Период «висит» с прошлого запуска хаба: после перезапуска его не продолжают.
    sqlx::query("insert into cloud_auto_unavailable (machine_id, since) values ($1, $2)")
        .bind(runner)
        .bind(t0 - TimeDelta::minutes(20))
        .execute(&rig.pool)
        .await?;

    rig.observe_at(runner, t0).await;
    rig.service.tick(t0).await;
    assert!(
        no_windows(&rig.pool).await?,
        "the first tick of a hub start clears the old period"
    );
    for minutes in [2, 4, 6, 8] {
        let at = t0 + TimeDelta::minutes(minutes);
        rig.observe_at(runner, at).await;
        rig.service.tick(at).await;
        assert!(no_windows(&rig.pool).await?, "still early at {minutes} min");
    }
    let at = t0 + TimeDelta::minutes(10);
    rig.observe_at(runner, at).await;
    rig.service.tick(at).await;
    assert_eq!(
        sqlx::query_scalar::<_, String>(
            "select trigger from cloud_windows order by created_at desc limit 1"
        )
        .fetch_one(&rig.pool)
        .await?,
        Trigger::Auto.as_str()
    );
    Ok(())
}

#[tokio::test]
async fn auto_mode_does_not_start_when_a_runner_is_online_unknown_or_short_offline() -> TestResult {
    let pool = canterlot_hub::testkit::db().await;
    let rig = Rig::new(pool).await;
    rig.set_budget(1_000_000, true).await;
    let _carrier = testkit::fake_session(&rig.registry, rig.carrier, &["runners_v1"], true);
    let runner = rig.static_runner("runner-a").await;
    rig.seed_waiting(60).await;
    let t0 = now_micros();

    // `unknown`: нет свежего наблюдения.
    rig.service.tick(t0).await;
    assert!(no_windows(&rig.pool).await?);
    // `online`: живая сессия раннера сбрасывает период.
    let _session = testkit::fake_session(&rig.registry, runner, &[], true);
    rig.observe(runner, false, TimeDelta::seconds(10)).await;
    rig.service.tick(t0 + TimeDelta::minutes(12)).await;
    assert!(no_windows(&rig.pool).await?);
    drop(_session);
    // Offline только девять минут.
    sqlx::query("delete from cloud_auto_unavailable")
        .execute(&rig.pool)
        .await?;
    rig.observe_at(runner, t0 + TimeDelta::minutes(13) - TimeDelta::seconds(10))
        .await;
    rig.service.tick(t0 + TimeDelta::minutes(13)).await;
    sqlx::query("update cloud_auto_unavailable set since = $1")
        .bind(t0 + TimeDelta::minutes(5))
        .execute(&rig.pool)
        .await?;
    rig.observe_at(runner, t0 + TimeDelta::minutes(14) - TimeDelta::seconds(10))
        .await;
    rig.service.tick(t0 + TimeDelta::minutes(14)).await;
    assert!(no_windows(&rig.pool).await?);
    Ok(())
}

async fn no_windows(pool: &PgPool) -> Result<bool, sqlx::Error> {
    let count: i64 = sqlx::query_scalar("select count(*) from cloud_windows")
        .fetch_one(pool)
        .await?;
    Ok(count == 0)
}

async fn card_count(pool: &PgPool) -> Result<i64, sqlx::Error> {
    sqlx::query_scalar("select count(*) from requests where kind='cloud_window'")
        .fetch_one(pool)
        .await
}

#[tokio::test]
async fn auto_mode_is_blocked_by_zero_budget_a_block_and_a_live_window() -> TestResult {
    let pool = canterlot_hub::testkit::db().await;
    let rig = Rig::new(pool).await;
    let _carrier = testkit::fake_session(&rig.registry, rig.carrier, &["runners_v1"], true);
    let runner = rig.static_runner("runner-a").await;
    rig.observe(runner, false, TimeDelta::seconds(10)).await;
    rig.seed_waiting(120).await;
    let t0 = now_micros();

    rig.set_budget(0, true).await;
    rig.service.tick(t0).await;
    assert!(no_windows(&rig.pool).await?);

    rig.set_budget(10, true).await; // резерв не помещается
    rig.service.tick(t0 + TimeDelta::minutes(1)).await;
    assert!(no_windows(&rig.pool).await?);

    rig.set_budget(1_000_000, true).await;
    rig.set_block(Some("account_blocked")).await;
    rig.service.tick(t0 + TimeDelta::minutes(2)).await;
    assert!(no_windows(&rig.pool).await?);
    rig.set_block(None).await;

    rig.insert_window("ready", None, 1_000).await;
    rig.service.tick(t0 + TimeDelta::minutes(3)).await;
    assert_eq!(
        sqlx::query_scalar::<_, i64>("select count(*) from cloud_windows")
            .fetch_one(&rig.pool)
            .await?,
        1,
        "only the pre-existing live window"
    );
    Ok(())
}

#[tokio::test]
async fn automatic_create_rechecks_its_conditions_under_the_budget_lock() -> TestResult {
    let pool = canterlot_hub::testkit::db().await;
    let rig = Rig::new(pool).await;
    let _carrier = testkit::fake_session(&rig.registry, rig.carrier, &["runners_v1"], true);
    let runner = rig.static_runner("runner-a").await;
    rig.seed_waiting(60).await;
    let request = || CreateRequest {
        trigger: Trigger::Auto,
        proposal_id: None,
        replaces_window_id: None,
        hard_cap_minutes: 90,
        consent_over_budget_kopecks: None,
        prepare: None,
    };

    // Условия проверены до транзакции, а включить режим успели выключить: окна нет.
    rig.set_budget(1_000_000, false).await;
    assert!(
        matches!(
            rig.service.create(request()).await,
            Err(CreateRefusal::AutoConditionsChanged)
        ),
        "auto_mode is rechecked under the budget lock"
    );

    // Режим включён, но ожидающей работы уже нет.
    rig.set_budget(1_000_000, true).await;
    sqlx::query("update jobs set state = 'canceled' where state = 'waiting_runner'")
        .execute(&rig.pool)
        .await?;
    assert!(
        matches!(
            rig.service.create(request()).await,
            Err(CreateRefusal::AutoConditionsChanged)
        ),
        "demand is rechecked under the budget lock"
    );

    // Очередь вернулась, но статичный раннер на связи: недоступность не подтверждена.
    sqlx::query("update jobs set state = 'waiting_runner' where state = 'canceled'")
        .execute(&rig.pool)
        .await?;
    let _online = testkit::fake_session(&rig.registry, runner, &[], true);
    assert!(
        matches!(
            rig.service.create(request()).await,
            Err(CreateRefusal::AutoConditionsChanged)
        ),
        "runner unavailability is rechecked under the budget lock"
    );
    assert!(no_windows(&rig.pool).await?);
    Ok(())
}

#[tokio::test]
async fn automatic_create_reads_the_runner_clock_in_the_database() -> TestResult {
    let pool = canterlot_hub::testkit::db().await;
    let rig = Rig::new(pool).await;
    rig.set_budget(1_000_000, true).await;
    let _carrier = testkit::fake_session(&rig.registry, rig.carrier, &["runners_v1"], true);
    let runner = rig.static_runner("runner-a").await;
    rig.seed_waiting(60).await;
    let real = now_micros();
    // Наблюдение и период недоступности — по часам базы: десять минут уже прошли.
    rig.observe_at(runner, real).await;
    sqlx::query(
        "insert into cloud_auto_unavailable (machine_id, since, checked_at)
         values ($1, $2, $3)",
    )
    .bind(runner)
    .bind(real - TimeDelta::minutes(11))
    .bind(real)
    .execute(&rig.pool)
    .await?;
    let pricing = rig.service.pricing().await.unwrap();
    let mut conn = rig.pool.acquire().await?;
    // Транзакция создания получает время прохода на десять минут раньше настоящего: под
    // замком бюджета условия проверяются по часам базы, а не по этой метке.
    let created = windows::create_in_tx(
        &mut conn,
        &rig.config,
        pricing,
        CreateRequest {
            trigger: Trigger::Auto,
            proposal_id: None,
            replaces_window_id: None,
            hard_cap_minutes: 120,
            consent_over_budget_kopecks: None,
            prepare: None,
        },
        Some(windows::AutoGuard {
            registry: &rig.registry,
            now: real - TimeDelta::minutes(10),
        }),
    )
    .await;
    assert!(created.is_ok(), "the window is created: {created:?}");
    Ok(())
}

#[tokio::test]
async fn cloud_demand_uses_the_placement_predicate() -> TestResult {
    let pool = canterlot_hub::testkit::db().await;
    let rig = Rig::new(pool).await;
    rig.set_budget(1_000_000, true).await;
    let job = Uuid::now_v7();
    sqlx::query(
        "insert into jobs (id, owner_id, domain, remote, shell, timeout_seconds, state, labels,
                           placement, carrier_id, expected_minutes)
         values ($1, $2, 'personal', true, 'true', 600, 'waiting_runner',
                 array['cloud','kernel-6.12'], array['runner'], $3, 60)",
    )
    .bind(job)
    .bind(rig.owner)
    .bind(rig.carrier)
    .execute(&rig.pool)
    .await?;
    let mut conn = rig.pool.acquire().await?;
    assert_eq!(
        budget::waiting_cloud_minutes(&mut conn, &rig.config).await?,
        0,
        "a runner-only job is not cloud demand"
    );
    sqlx::query(
        "update jobs set placement = '{local,runner,cloud}', requested_machine_id = $2
          where id = $1",
    )
    .bind(job)
    .bind(rig.carrier)
    .execute(&mut *conn)
    .await?;
    assert_eq!(
        budget::waiting_cloud_minutes(&mut conn, &rig.config).await?,
        0,
        "a job named for another machine is not cloud demand"
    );
    sqlx::query("update jobs set placement = '{cloud}', requested_machine_id = null where id = $1")
        .bind(job)
        .execute(&mut *conn)
        .await?;
    assert_eq!(
        budget::waiting_cloud_minutes(&mut conn, &rig.config).await?,
        60,
        "the cloud can take this job"
    );
    Ok(())
}

#[tokio::test]
async fn cloud_placement_jobs_are_admitted_when_cloud_is_configured() -> TestResult {
    let pool = canterlot_hub::testkit::db().await;
    let rig = Rig::new(pool.clone()).await;
    rig.set_budget(1_000_000, false).await;
    let _carrier = testkit::fake_session(
        &rig.registry,
        rig.carrier,
        &["runners_v1", "jobs_inplace_v1"],
        true,
    );
    let caller = rig.caller().await;
    let context = rig.tool_context();
    sqlx::query(
        "update conversations set permission_mode = 'bypass', memory_domain = 'personal',
                workdir = '/srv/w' where id = $1",
    )
    .bind(caller.conversation_id)
    .execute(&rig.pool)
    .await?;
    sqlx::query(
        "update machines set capabilities = array['jobs_inplace_v1','runners_v1'],
                allowed_roots = '[\"/srv\"]' where id = $1",
    )
    .bind(rig.carrier)
    .execute(&rig.pool)
    .await?;

    let first_args = json!({
        "machine": "auto", "shell": "true", "wait_seconds": 0,
        "source": {"repo": "/srv/src/app", "rev": "0123456789abcdef0123456789abcdef01234567"},
        "placement": ["cloud"], "expected_minutes": 60,
    });
    let answer = canterlot_hub::session_tools::call(&context, &caller, "job.run", first_args)
        .await
        .expect("cloud-only work waits for the configured profile");
    assert_eq!(answer["state"], "waiting_runner", "{answer}");
    let first_id = Uuid::parse_str(answer["job_id"].as_str().expect("job id"))?;

    // Другое намерение под тем же вызовом — конфликт, а не тихий повтор первой задачи.
    let second_args = json!({
        "machine": "auto", "shell": "true", "wait_seconds": 0,
        "source": {"repo": "/srv/src/app", "rev": "0123456789abcdef0123456789abcdef01234567"},
        "labels": ["cloud", "kernel-6.12"], "expected_minutes": 30,
    });
    let conflict =
        canterlot_hub::session_tools::call(&context, &caller, "job.run", second_args.clone())
            .await
            .expect_err("changed execution arguments under the same call_id conflict");
    assert_eq!(conflict.code, ToolErrorCode::InvalidArguments);
    let before: Vec<(Uuid, String)> =
        sqlx::query_as("select id, state from jobs order by created_at, id")
            .fetch_all(&rig.pool)
            .await?;
    assert_eq!(before.len(), 1, "a conflict creates no job");
    assert_eq!(before[0].0, first_id);
    assert_eq!(before[0].1, "waiting_runner");

    // Метки, которые есть только у облачного профиля, тоже дают ожидание, а не отказ.
    // Это отдельная заявка того же разговора и исполнения с новым идентификатором вызова.
    let second_caller = Caller {
        owner_id: caller.owner_id,
        conversation_id: caller.conversation_id,
        execution_id: caller.execution_id,
        machine_id: caller.machine_id,
        call_id: Uuid::now_v7(),
    };
    let answer =
        canterlot_hub::session_tools::call(&context, &second_caller, "job.run", second_args)
            .await
            .expect("cloud-profile labels are satisfiable");
    assert_eq!(answer["state"], "waiting_runner", "{answer}");
    let second_id = Uuid::parse_str(answer["job_id"].as_str().expect("job id"))?;
    assert_ne!(second_id, first_id);

    let stored: Vec<(Uuid, Vec<String>, Vec<String>, i32)> = sqlx::query_as(
        "select id, placement, labels, expected_minutes from jobs order by created_at, id",
    )
    .fetch_all(&rig.pool)
    .await?;
    assert_eq!(stored.len(), 2, "both distinct submissions are stored");
    let first = stored
        .iter()
        .find(|row| row.0 == first_id)
        .expect("first job row");
    assert_eq!(first.1, vec!["cloud".to_owned()]);
    assert!(first.2.is_empty());
    assert_eq!(first.3, 60);
    let second = stored
        .iter()
        .find(|row| row.0 == second_id)
        .expect("second job row");
    assert_eq!(
        second.1,
        vec!["local".to_owned(), "runner".to_owned(), "cloud".to_owned()]
    );
    assert_eq!(second.2, vec!["cloud".to_owned(), "kernel-6.12".to_owned()]);
    assert_eq!(second.3, 30);
    Ok(())
}

#[tokio::test]
async fn hub_issues_one_card_per_episode_of_waiting_work() -> TestResult {
    let pool = canterlot_hub::testkit::db().await;
    let rig = Rig::new(pool).await;
    rig.set_budget(1_000_000, false).await;
    rig.seed_waiting(60).await;
    let t0 = now_micros();

    rig.service.tick(t0).await;
    assert_eq!(card_count(&rig.pool).await?, 1);
    let payload: Value = sqlx::query_scalar(
        "select request_payload from requests where kind='cloud_window' order by created_at desc limit 1",
    )
    .fetch_one(&rig.pool)
    .await?;
    assert_eq!(payload["source"], "hub");
    assert_eq!(
        payload["hard_cap_minutes"], 90,
        "min(240, 60 minutes of work + 30)"
    );
    let active: bool = sqlx::query_scalar("select active from cloud_auto_episode where singleton")
        .fetch_one(&rig.pool)
        .await?;
    assert!(active);

    rig.service.tick(t0 + TimeDelta::minutes(1)).await;
    assert_eq!(
        card_count(&rig.pool).await?,
        1,
        "no second card while the queue persists"
    );

    sqlx::query("delete from jobs where state='waiting_runner'")
        .execute(&rig.pool)
        .await?;
    rig.service.tick(t0 + TimeDelta::minutes(2)).await;
    let active: bool = sqlx::query_scalar("select active from cloud_auto_episode where singleton")
        .fetch_one(&rig.pool)
        .await?;
    assert!(!active, "the episode ends when the queue is empty");

    rig.seed_waiting(60).await;
    rig.service.tick(t0 + TimeDelta::minutes(3)).await;
    assert_eq!(
        card_count(&rig.pool).await?,
        2,
        "a refilled queue starts a new episode"
    );
    Ok(())
}

#[tokio::test]
async fn automatic_start_alert_is_keyed_by_the_window_not_the_month() -> TestResult {
    let pool = canterlot_hub::testkit::db().await;
    let rig = Rig::new(pool).await;
    rig.set_budget(1_000_000, true).await;
    let _carrier = testkit::fake_session(&rig.registry, rig.carrier, &["runners_v1"], true);
    let runner = rig.static_runner("runner-a").await;
    rig.seed_waiting(60).await;
    let t0 = now_micros();

    // Непрерывная недоступность: свежее наблюдение на каждом проходе.
    for step in 0..=5 {
        let at = t0 + TimeDelta::minutes(2 * step);
        rig.observe_at(runner, at).await;
        rig.service.tick(at).await;
    }
    assert_eq!(rig.push_count("auto_started").await, 1);
    // Окно закрывается по-настоящему: удаление сервера и подтверждённое отсутствие. Прямая
    // запись `failed` при живом сервере закрытым окном не является: сверка возвращает
    // сервер окну как поздний снос, и он держит бюджет и новые создания.
    let first: Uuid = sqlx::query_scalar("select id from cloud_windows")
        .fetch_one(&rig.pool)
        .await?;
    let deleting_at = t0 + TimeDelta::minutes(11);
    windows::request_delete(&rig.pool, first, windows::REASON_OWNER, deleting_at).await?;
    rig.service.tick(deleting_at).await;
    let settled: (String, Option<DateTime<Utc>>, Option<i64>) = sqlx::query_as(
        "select state, server_gone_at, final_cost_kopecks from cloud_windows where id = $1",
    )
    .bind(first)
    .fetch_one(&rig.pool)
    .await?;
    assert_eq!(settled.0, "ended", "the first window is fully closed");
    assert!(settled.1.is_some(), "absence of the server is confirmed");
    assert!(settled.2.is_some(), "the final cost is settled");

    // Очередь и недоступность остаются: второе окно в том же месяце.
    let at = t0 + TimeDelta::minutes(12);
    rig.observe_at(runner, at).await;
    rig.service.tick(at).await;
    assert_eq!(
        sqlx::query_scalar::<_, i64>("select count(*) from cloud_windows")
            .fetch_one(&rig.pool)
            .await?,
        2,
        "a second automatic window in the same month"
    );
    assert_eq!(
        rig.push_count("auto_started").await,
        2,
        "each window gets its own alert"
    );
    Ok(())
}

fn create_posts(rig: &Rig) -> usize {
    rig._fake
        .requests()
        .iter()
        .filter(|request| request.method == "POST" && request.path == "/compute/v1/instances")
        .count()
}

/// Раннер автоматического окна не подключается: окно уходит по `ready_timeout`. Следующее
/// автоматическое окно ждёт растущую паузу, а владелец узнаёт о каждой неудаче.
#[tokio::test]
async fn auto_mode_backs_off_after_a_window_that_never_became_ready() -> TestResult {
    let pool = canterlot_hub::testkit::db().await;
    let rig = Rig::new(pool).await;
    rig.set_budget(1_000_000, true).await;
    let _carrier = testkit::fake_session(&rig.registry, rig.carrier, &["runners_v1"], true);
    let runner = rig.static_runner("runner-a").await;
    rig.seed_waiting(60).await;
    let t0 = now_micros();
    // Три часа модельного времени, проход раз в минуту. Раннер облака не подключается.
    for minute in 0..=180 {
        let at = t0 + TimeDelta::minutes(minute);
        rig.observe_at(runner, at).await;
        rig.service.tick(at).await;
    }
    let rows: Vec<(String, Option<String>, DateTime<Utc>)> = sqlx::query_as(
        "select state, delete_reason, created_at from cloud_windows order by created_at",
    )
    .fetch_all(&rig.pool)
    .await?;
    // Было семь окон за три часа; с паузами 30 и 60 минут их три, четвёртое ждёт 120 минут.
    assert_eq!(rows.len(), 3, "{rows:#?}");
    for row in &rows {
        assert_eq!(row.0, "ended", "{rows:#?}");
        assert_eq!(row.1.as_deref(), Some("ready_timeout"), "{rows:#?}");
    }
    let ended: Vec<DateTime<Utc>> = sqlx::query_scalar(
        "select delete_confirmed_at from cloud_windows
          where delete_confirmed_at is not null order by created_at",
    )
    .fetch_all(&rig.pool)
    .await?;
    assert!(rows[1].2 - ended[0] >= TimeDelta::minutes(30), "{rows:#?}");
    assert!(rows[2].2 - ended[1] >= TimeDelta::minutes(60), "{rows:#?}");
    assert_eq!(rig.push_count("auto_started").await, 3);
    assert_eq!(
        rig.push_count("auto_failed").await,
        3,
        "one push per window that ended without a ready runner"
    );
    let failures: Vec<i64> = sqlx::query_scalar(
        "select (payload->>'failures')::bigint from owner_pushes
          where payload->>'code' = 'auto_failed' and payload->>'reason' = 'ready_timeout'
          order by 1",
    )
    .fetch_all(&rig.pool)
    .await?;
    assert_eq!(failures, [1, 2, 3]);
    Ok(())
}

/// Провайдер отвечает на создание определённым отказом: окно заканчивается `failed` без
/// расхода. Раньше следующий же проход создавал новое окно и снова звал провайдера.
#[tokio::test]
async fn auto_mode_backs_off_after_a_definite_create_refusal() -> TestResult {
    use crate::support::fake_yandex::CreateMode;
    let pool = canterlot_hub::testkit::db().await;
    let rig = Rig::new(pool).await;
    rig.set_budget(1_000_000, true).await;
    let _carrier = testkit::fake_session(&rig.registry, rig.carrier, &["runners_v1"], true);
    let runner = rig.static_runner("runner-a").await;
    rig.seed_waiting(60).await;
    rig._fake.control().create = CreateMode::Error {
        http: 400,
        code: 3,
        message: "Illegal argument subnetId".into(),
    };
    let t0 = now_micros();
    // Десять минут набирается недоступность раннера, затем двадцать минут проходов по 10 секунд.
    for step in 0..=(30 * 6) {
        let at = t0 + TimeDelta::seconds(10 * step);
        rig.observe_at(runner, at).await;
        rig.service.tick(at).await;
    }
    let windows: i64 = sqlx::query_scalar("select count(*) from cloud_windows")
        .fetch_one(&rig.pool)
        .await?;
    assert_eq!(windows, 1, "one window, then the pause");
    assert_eq!(create_posts(&rig), 1);
    assert_eq!(rig.push_count("auto_started").await, 1);
    assert_eq!(rig.push_count("auto_failed").await, 1);

    // Пауза прошла: вторая попытка, после неё пауза вдвое длиннее.
    for step in 0..=(35 * 6) {
        let at = t0 + TimeDelta::minutes(30) + TimeDelta::seconds(10 * step);
        rig.observe_at(runner, at).await;
        rig.service.tick(at).await;
    }
    assert_eq!(create_posts(&rig), 2);
    assert_eq!(rig.push_count("auto_failed").await, 2);
    Ok(())
}

/// Окно, которое стало готовым, серию неудач обрывает; окно, удалённое владельцем, неудачей
/// не считается.
#[tokio::test]
async fn auto_backoff_counts_only_windows_that_failed_on_their_own() -> TestResult {
    let pool = canterlot_hub::testkit::db().await;
    let rig = Rig::new(pool).await;
    let now = now_micros();
    let rig = &rig;
    let ended = |trigger: &'static str, minutes_ago: i64, ready: bool, reason: &'static str| async move {
        let id = rig.insert_window("ended", Some(0), 0).await;
        let at = now - TimeDelta::minutes(minutes_ago);
        sqlx::query(
            "update cloud_windows set trigger = $2, created_at = $3, delete_confirmed_at = $3,
                    delete_reason = $4, ready_at = case when $5 then $3 end
              where id = $1",
        )
        .bind(id)
        .bind(trigger)
        .bind(at)
        .bind(reason)
        .bind(ready)
        .execute(&rig.pool)
        .await
        .unwrap();
        id
    };
    let backoff = || async {
        let mut conn = rig.pool.acquire().await.unwrap();
        budget::auto_backoff(&mut conn, now).await.unwrap()
    };
    assert_eq!(backoff().await, None, "no windows, no pause");

    ended("auto", 300, false, "ready_timeout").await;
    ended("auto", 200, true, "idle").await;
    assert_eq!(backoff().await, None, "a ready window ends the streak");

    ended("auto", 100, false, "owner").await;
    assert_eq!(
        backoff().await,
        None,
        "the owner's own deletion is not a failure"
    );

    let first = ended("auto", 90, false, "ready_timeout").await;
    let state = backoff().await.expect("one failure");
    assert_eq!((state.window_id, state.failures), (first, 1));
    assert_eq!(
        state.retry_at,
        now - TimeDelta::minutes(90) + TimeDelta::minutes(30)
    );

    // Окно владельца без готовности серию не продолжает и не обрывает.
    ended("owner", 60, false, "ready_timeout").await;
    let last = ended("auto", 10, false, "vm_broken").await;
    let state = backoff().await.expect("two failures");
    assert_eq!((state.window_id, state.failures), (last, 2));
    assert_eq!(state.reason, "vm_broken");
    assert_eq!(
        state.retry_at,
        now - TimeDelta::minutes(10) + TimeDelta::minutes(60)
    );
    assert_eq!(budget::auto_retry_delay(1), TimeDelta::minutes(30));
    assert_eq!(budget::auto_retry_delay(4), TimeDelta::hours(4));
    assert_eq!(budget::auto_retry_delay(40), TimeDelta::hours(24));
    Ok(())
}

#[tokio::test]
async fn budget_marker_rolls_back_with_its_push() -> TestResult {
    let pool = canterlot_hub::testkit::db().await;
    let rig = Rig::new(pool).await;
    rig.set_budget(10_000, false).await;
    rig.insert_window("ended", Some(8_000), 8_000).await;
    sqlx::query(
        "create function cloud_budget_test_fail_push() returns trigger as $$
         begin
             raise exception 'injected push failure';
         end;
         $$ language plpgsql",
    )
    .execute(&rig.pool)
    .await?;
    sqlx::query(
        "create trigger cloud_budget_test_fail_push before insert on owner_pushes
           for each row when (new.payload->>'code' = 'budget_80')
           execute function cloud_budget_test_fail_push()",
    )
    .execute(&rig.pool)
    .await?;
    let t0 = now_micros();
    rig.service.tick(t0).await;
    assert_eq!(rig.push_count("budget_80").await, 0);
    let mark: Option<String> =
        sqlx::query_scalar("select alert_80_month from cloud_budget where singleton")
            .fetch_one(&rig.pool)
            .await?;
    assert_eq!(
        mark, None,
        "the month marker must not outlive a failed outbox insert"
    );

    sqlx::query("drop trigger cloud_budget_test_fail_push on owner_pushes")
        .execute(&rig.pool)
        .await?;
    rig.service.tick(t0 + TimeDelta::minutes(1)).await;
    assert_eq!(
        rig.push_count("budget_80").await,
        1,
        "the alert goes out once the push can be stored"
    );
    Ok(())
}

#[tokio::test]
async fn only_one_open_cloud_card_can_exist() -> TestResult {
    let pool = canterlot_hub::testkit::db().await;
    let rig = Rig::new(pool).await;
    rig.set_budget(1_000_000, false).await;
    let first = rig.card(1, "первая", Source::Agent).await;
    // Проверки `has_open_card` мало: два одновременных предложения проходят её вместе.
    // База держит правило сама.
    let duplicate = sqlx::query(
        "insert into requests (id, conversation_id, execution_id, generation, kind,
                               native_request_id, state, request_payload, expires_at)
         select $1, conversation_id, execution_id, generation, kind,
                'cloud_window:' || $1::text, state, request_payload, expires_at
           from requests where id = $2",
    )
    .bind(Uuid::now_v7())
    .bind(first)
    .execute(&rig.pool)
    .await;
    assert!(
        duplicate.is_err(),
        "a second open cloud_window card must be refused by the database"
    );
    assert_eq!(card_count(&rig.pool).await?, 1);
    Ok(())
}

#[tokio::test]
async fn a_failed_hub_card_leaves_no_request_or_expiry_job() -> TestResult {
    let pool = canterlot_hub::testkit::db().await;
    let rig = Rig::new(pool).await;
    rig.set_budget(0, false).await;
    rig.seed_waiting(60).await;
    sqlx::query(
        "create function cloud_episode_test_fail() returns trigger as $$
         begin
             raise exception 'injected episode failure';
         end;
         $$ language plpgsql",
    )
    .execute(&rig.pool)
    .await?;
    sqlx::query(
        "create trigger cloud_episode_test_fail before update on cloud_auto_episode
           for each row execute function cloud_episode_test_fail()",
    )
    .execute(&rig.pool)
    .await?;
    rig.service.tick(now_micros()).await;
    assert_eq!(
        card_count(&rig.pool).await?,
        0,
        "the card rolls back with the episode marker"
    );
    let expiry: i64 = sqlx::query_scalar(
        "select count(*) from scheduled_jobs where payload->>'action' = 'cloud_window_expire'",
    )
    .fetch_one(&rig.pool)
    .await?;
    assert_eq!(expiry, 0, "its expiry job rolls back too");
    Ok(())
}

/// Одобренное окно ждёт сверки каталога, а списки провайдера не читаются. Заявка не живёт
/// вечно: через четверть часа она заканчивается без машины, и возвращение провайдера через
/// часы уже ничего не создаёт.
#[tokio::test]
async fn a_create_intent_expires_instead_of_posting_hours_later() -> TestResult {
    let pool = canterlot_hub::testkit::db().await;
    let rig = Rig::new(pool).await;
    rig.set_budget(1_000_000, false).await;
    let _carrier = testkit::fake_session(&rig.registry, rig.carrier, &["runners_v1"], true);
    let id = rig
        .service
        .create(CreateRequest {
            trigger: Trigger::Owner,
            proposal_id: None,
            replaces_window_id: None,
            hard_cap_minutes: 120,
            consent_over_budget_kopecks: None,
            prepare: None,
        })
        .await
        .expect("window created");
    // Списки каталога отвечают 500: сверка не проходит, создание ждёт.
    rig._fake.control().list_fail_folder = Some(FOLDER.to_owned());
    let state = || async {
        sqlx::query_as::<_, (String, Option<String>)>(
            "select state, last_error from cloud_windows where id = $1",
        )
        .bind(id)
        .fetch_one(&rig.pool)
        .await
        .unwrap()
    };
    let t0 = now_micros();
    for minute in [0, 5, 10] {
        rig.service.tick(t0 + TimeDelta::minutes(minute)).await;
    }
    assert_eq!(state().await.0, "create_intent", "still inside the wait");
    rig.service.tick(t0 + TimeDelta::minutes(16)).await;
    assert_eq!(
        state().await,
        ("failed".to_owned(), Some("expired".to_owned()))
    );
    assert_eq!(rig.push_count("intent_expired").await, 1);

    // Через двенадцать часов списки снова читаются: создавать уже нечего.
    rig._fake.control().list_fail_folder = None;
    let late = t0 + TimeDelta::hours(12);
    rig.service.tick(late).await;
    rig.service.tick(late + TimeDelta::seconds(10)).await;
    assert_eq!(create_posts(&rig), 0);
    assert_eq!(state().await.0, "failed");
    assert_eq!(rig.push_count("intent_expired").await, 1);
    Ok(())
}

/// Машина не удаляется, и окно тарифицируется дольше, чем покрывает резерв: расход месяца и
/// пуши о бюджете считают его по набежавшей цене, а не ждут конца окна.
#[tokio::test]
async fn a_live_window_over_its_reserve_counts_by_its_cost_so_far() -> TestResult {
    let pool = canterlot_hub::testkit::db().await;
    let rig = Rig::new(pool).await;
    rig.set_budget(20_000, false).await;
    let now = now_micros();
    let month = windows::month_of(now);
    let stuck = rig.insert_window("deleting", None, 1_000).await;
    let mut conn = rig.pool.acquire().await?;
    assert_eq!(
        windows::spent_in_month(&mut conn, &month, now).await?,
        1_000,
        "a fresh window is counted by its reserve"
    );
    // Вызов создания был десять часов назад: машина и диск всё ещё в каталоге.
    sqlx::query("update cloud_windows set create_called_at = $2 where id = $1")
        .bind(stuck)
        .bind(now - TimeDelta::hours(10))
        .execute(&rig.pool)
        .await?;
    assert_eq!(
        windows::spent_in_month(&mut conn, &month, now).await?,
        10 * HOURLY
    );
    assert_eq!(budget::maybe_alert(&rig.pool, now, 20_000).await?, 1);
    assert_eq!(rig.push_count("budget_80").await, 1);
    Ok(())
}

#[tokio::test]
async fn budget_alerts_fire_once_per_month_and_never_for_zero() -> TestResult {
    let pool = canterlot_hub::testkit::db().await;
    let rig = Rig::new(pool).await;
    rig.set_budget(10_000, false).await;
    let t0 = now_micros();
    rig.insert_window("ended", Some(8_000), 8_000).await;
    rig.service.tick(t0).await;
    assert_eq!(rig.push_count("budget_80").await, 1);
    assert_eq!(rig.push_count("budget_100").await, 0);

    rig.insert_window("ended", Some(2_000), 2_000).await;
    rig.service.tick(t0 + TimeDelta::minutes(1)).await;
    assert_eq!(rig.push_count("budget_100").await, 1);
    rig.service.tick(t0 + TimeDelta::minutes(2)).await;
    assert_eq!(
        rig.push_count("budget_80").await,
        1,
        "80 % is not repeated in the same month"
    );
    assert_eq!(rig.push_count("budget_100").await, 1);

    // Новый месяц: метки сброшены, оповещения уходят снова.
    let next = Utc.with_ymd_and_hms(2027, 1, 5, 12, 0, 0).unwrap();
    let month = windows::month_of(next);
    let year: i32 = month[..4].parse()?;
    let mon: u32 = month[5..].parse()?;
    let _ = (year, mon);
    sqlx::query(
        "insert into cloud_windows (id, name, state, trigger, folder_id, preemptible,
                                     host_key_public, price_hourly_kopecks,
                                     reservation_kopecks, final_cost_kopecks, month, hard_cap_minutes, created_at, profiles)
         values ($1, 'canterlot-runner-' || $1::text, 'ended', 'owner', $6, true,
                 'ssh-ed25519 AAAA', $2, $3, $3, $4, 60, $5, $7::jsonb)",
    )
    .bind(Uuid::now_v7())
    .bind(HOURLY)
    .bind(10_000_i64)
    .bind(&month)
    .bind(next)
    .bind(FOLDER)
    .bind(PROFILES)
    .execute(&rig.pool)
    .await?;
    rig.service.tick(next).await;
    assert_eq!(
        rig.push_count("budget_100").await,
        2,
        "a new month alerts again"
    );

    rig.set_budget(0, false).await;
    rig.service.tick(next + TimeDelta::minutes(1)).await;
    assert_eq!(
        rig.push_count("budget_100").await,
        2,
        "zero budget never alerts"
    );
    Ok(())
}

#[tokio::test]
async fn system_conversation_refuses_message_start_and_resume() -> TestResult {
    let pool = canterlot_hub::testkit::db().await;
    let rig = Rig::new(pool.clone()).await;
    rig.set_budget(1_000_000, false).await;
    let api = Api::new(pool, Some(rig.service.clone())).await;
    let (status, opened) = api
        .send(
            Method::POST,
            "/api/v1/cloud/proposals",
            Some(json!({"hours": 2, "reason": "карточка"})),
            "propose-1",
        )
        .await;
    assert_eq!(status, 200, "{opened}");
    let request = Uuid::parse_str(opened["request_id"].as_str().unwrap())?;
    let conversation: Uuid = sqlx::query_scalar("select conversation_id from requests where id=$1")
        .bind(request)
        .fetch_one(&rig.pool)
        .await?;
    let harness: String = sqlx::query_scalar("select harness from conversations where id=$1")
        .bind(conversation)
        .fetch_one(&rig.pool)
        .await?;
    assert_eq!(harness, "cloud");

    for (path, body) in [
        (
            format!("/api/v1/conversations/{conversation}/inputs"),
            Some(json!({"content": [{"type": "text", "text": "привет"}]})),
        ),
        (
            format!("/api/v1/conversations/{conversation}/executions"),
            None,
        ),
        (
            format!("/api/v1/conversations/{conversation}/resume"),
            Some(json!({"continue_queue": false})),
        ),
    ] {
        let (status, answer) = api
            .send(Method::POST, &path, body, &Uuid::now_v7().to_string())
            .await;
        assert_eq!(status, 409, "{path}: {answer}");
        assert_eq!(answer["error"]["code"], "system_conversation", "{path}");
    }
    Ok(())
}

#[tokio::test]
async fn system_conversation_refuses_an_agent_send() -> TestResult {
    let pool = canterlot_hub::testkit::db().await;
    let rig = Rig::new(pool.clone()).await;
    rig.card(2, "карточка", Source::Owner).await;
    let conversation: Uuid = sqlx::query_scalar(
        "select conversation_id from requests where kind='cloud_window' limit 1",
    )
    .fetch_one(&rig.pool)
    .await?;
    let context = rig.tool_context();
    let caller = rig.caller().await;
    let error = canterlot_hub::session_tools::call(
        &context,
        &caller,
        "sessions.send",
        json!({"session_id": conversation, "text": "привет"}),
    )
    .await
    .unwrap_err();
    assert_eq!(error.code, ToolErrorCode::SystemConversation);
    Ok(())
}

#[tokio::test]
async fn system_conversation_is_hidden_from_lists_but_its_card_is_visible() -> TestResult {
    let pool = canterlot_hub::testkit::db().await;
    let rig = Rig::new(pool.clone()).await;
    rig.set_budget(1_000_000, false).await;
    let api = Api::new(pool, Some(rig.service.clone())).await;
    let (status, opened) = api
        .send(
            Method::POST,
            "/api/v1/cloud/proposals",
            Some(json!({"hours": 2, "reason": "карточка"})),
            "propose-1",
        )
        .await;
    assert_eq!(status, 200, "{opened}");
    let request = Uuid::parse_str(opened["request_id"].as_str().unwrap())?;
    let conversation: Uuid = sqlx::query_scalar("select conversation_id from requests where id=$1")
        .bind(request)
        .fetch_one(&rig.pool)
        .await?;

    let (status, list) = api
        .send(Method::GET, "/api/v1/conversations", None, "")
        .await;
    assert_eq!(status, 200);
    let items = list["items"].as_array().unwrap();
    assert!(
        !items
            .iter()
            .any(|item| item["id"] == conversation.to_string())
    );
    assert_eq!(list["counts"]["all"], 0);

    let (status, snapshot) = api
        .send(Method::GET, "/api/v1/snapshot/conversations", None, "")
        .await;
    assert_eq!(status, 200, "{snapshot}");
    let items = snapshot["data"]["items"].as_array().unwrap();
    assert!(
        !items
            .iter()
            .any(|item| item["id"] == conversation.to_string())
    );
    let cards = snapshot["data"]["cloud_cards"].as_array().unwrap();
    assert_eq!(cards.len(), 1);
    assert_eq!(cards[0]["id"], request.to_string());

    // Карточка остаётся доступной и для решения по requests.
    let (status, detail) = api
        .send(
            Method::GET,
            &format!("/api/v1/conversations/{conversation}/snapshot"),
            None,
            "",
        )
        .await;
    assert_eq!(status, 200, "{detail}");
    let requests = detail["data"]["open_requests"].as_array().unwrap();
    assert!(requests.iter().any(|row| row["id"] == request.to_string()));
    Ok(())
}

#[tokio::test]
async fn trashing_the_system_conversation_closes_its_card_without_errors() -> TestResult {
    let pool = canterlot_hub::testkit::db().await;
    let rig = Rig::new(pool.clone()).await;
    rig.set_budget(1_000_000, false).await;
    let api = Api::new(pool, Some(rig.service.clone())).await;
    let (status, opened) = api
        .send(
            Method::POST,
            "/api/v1/cloud/proposals",
            Some(json!({"hours": 2, "reason": "карточка"})),
            "propose-1",
        )
        .await;
    assert_eq!(status, 200, "{opened}");
    let request = Uuid::parse_str(opened["request_id"].as_str().unwrap())?;
    let conversation: Uuid = sqlx::query_scalar("select conversation_id from requests where id=$1")
        .bind(request)
        .fetch_one(&rig.pool)
        .await?;
    let (status, _) = api
        .send(
            Method::DELETE,
            &format!("/api/v1/conversations/{conversation}"),
            None,
            "trash-1",
        )
        .await;
    assert_eq!(status, 204);
    assert_eq!(
        rig.request_state(request).await,
        "closed_without_decision",
        "the card closes with its conversation, the way a settings card does"
    );
    let (status, snapshot) = api
        .send(Method::GET, "/api/v1/snapshot/conversations", None, "")
        .await;
    assert_eq!(status, 200);
    let cards = snapshot["data"]["cloud_cards"].as_array().unwrap();
    assert!(cards.is_empty());
    Ok(())
}

#[tokio::test]
async fn hub_card_cap_is_clamped_to_four_hours() -> TestResult {
    let pool = canterlot_hub::testkit::db().await;
    let rig = Rig::new(pool).await;
    rig.set_budget(1_000_000, false).await;
    rig.seed_waiting(600).await;
    rig.service.tick(now_micros()).await;
    let payload: Value = sqlx::query_scalar(
        "select request_payload from requests where kind='cloud_window' order by created_at desc limit 1",
    )
    .fetch_one(&rig.pool)
    .await?;
    assert_eq!(payload["hard_cap_minutes"], 240, "min(240, 600 + 30)");
    Ok(())
}

#[tokio::test]
async fn the_card_carries_the_profiles_with_their_two_rates() -> TestResult {
    let pool = canterlot_hub::testkit::db().await;
    let rig = Rig::new(pool).await;
    rig.set_budget(1_000_000, false).await;
    let request = rig.card(2, "сборка", Source::Owner).await;
    let payload: Value = sqlx::query_scalar("select request_payload from requests where id = $1")
        .bind(request)
        .fetch_one(&rig.pool)
        .await?;
    assert_eq!(
        payload["profiles"],
        json!([{
            "cores": 32,
            "memory_gb": 64,
            "disk_gb": 80,
            "compute_kopecks_per_hour": COMPUTE,
            "disk_kopecks_per_hour": DISK,
        }])
    );
    // Цена часа карточки — обе ставки вместе, по ней и резерв: 2 ч + 30 + 30 мин и час запаса.
    assert_eq!(payload["hourly_kopecks"], HOURLY);
    assert_eq!(payload["reservation_kopecks"], 4 * HOURLY);
    Ok(())
}

#[tokio::test]
async fn owner_proposal_hours_are_bounded_before_multiplication() -> TestResult {
    let pool = canterlot_hub::testkit::db().await;
    let rig = Rig::new(pool.clone()).await;
    rig.set_budget(1_000_000, false).await;
    let api = Api::new(pool, Some(rig.service.clone())).await;
    for hours in [0u32, 5, u32::MAX] {
        let (status, answer) = api
            .send(
                Method::POST,
                "/api/v1/cloud/proposals",
                Some(json!({"hours": hours, "reason": "долго"})),
                &format!("bounds-{hours}"),
            )
            .await;
        assert_eq!(status, 422, "{hours}: {answer}");
        assert_eq!(
            answer["error"]["code"], "cloud_hours_out_of_range",
            "{hours}: {answer}"
        );
    }
    assert_eq!(card_count(&rig.pool).await?, 0, "no card is created");
    Ok(())
}

#[tokio::test]
async fn runners_list_shows_live_window_cost_and_budget_remainder() -> TestResult {
    let pool = canterlot_hub::testkit::db().await;
    let rig = Rig::new(pool).await;
    rig.set_budget(1_000_000, false).await;
    let window = rig.insert_window("ready", None, 11_380).await;
    // Создание вызвано час назад: оценка расхода идёт по секундам с этого момента.
    sqlx::query(
        "update cloud_windows set create_called_at = now() - interval '1 hour' where id = $1",
    )
    .bind(window)
    .execute(&rig.pool)
    .await?;
    let context = rig.tool_context();
    let caller = rig.caller().await;
    let answer = canterlot_hub::session_tools::inplace_jobs::runners(&context, &caller, json!({}))
        .await
        .expect("runners_list succeeds");
    assert_eq!(answer["budget_monthly_kopecks"], 1_000_000);
    assert_eq!(answer["budget_remaining_kopecks"], 988_620);
    let windows = answer["cloud_windows"].as_array().unwrap();
    assert_eq!(windows.len(), 1);
    assert_eq!(windows[0]["state"], "ready");
    assert_eq!(windows[0]["reservation_kopecks"], 11_380);
    let cost = windows[0]["cost_so_far_kopecks"].as_i64().unwrap();
    assert!(
        (HOURLY..HOURLY + 10).contains(&cost),
        "an hour at both rates, per second: {cost}"
    );
    assert!(windows[0]["hard_cap_at"].is_null());
    assert!(windows[0]["uptime_seconds"].as_i64().unwrap() >= 0);
    Ok(())
}

/// Расстановка задач под гейт читает снимок профиля: служба кладёт его на каждом проходе,
/// даже когда ожидающей работы нет и окно не нужно.
#[tokio::test]
async fn every_pass_publishes_the_quote_the_placement_reads() -> TestResult {
    let pool = canterlot_hub::testkit::db().await;
    let rig = Rig::with_config(pool, |config| config.rank = 20).await;
    let mut conn = rig.pool.acquire().await?;
    assert_eq!(budget::fresh_quote(&mut conn, rig.carrier).await?, None);
    rig.service.tick(now_micros()).await;
    let quote = budget::fresh_quote(&mut conn, rig.carrier)
        .await?
        .expect("a fresh quote after a pass");
    assert_eq!(quote.rank, 20);
    assert_eq!(quote.labels, rig.config.labels);
    assert_eq!(quote.hourly_kopecks, Some(HOURLY));
    assert_eq!(quote.drain_grace_minutes, rig.config.drain_grace_minutes());
    assert_eq!(
        quote.teardown_margin_minutes,
        rig.config.teardown_margin_minutes()
    );
    // Чужая несущая снимка не видит.
    assert_eq!(budget::fresh_quote(&mut conn, Uuid::now_v7()).await?, None);
    Ok(())
}

/// Гейт идёт 10–15 минут по оценке, но при недоступном раннере владелец хочет его в облаке:
/// окно открывается ради одной такой задачи, когда раннер недоступен десять минут подряд, и
/// живёт не меньше `GATE_MIN_CAP_MINUTES`.
#[tokio::test]
async fn a_short_gate_job_opens_a_window_with_the_gate_cap_once_the_runner_is_down() -> TestResult {
    let pool = canterlot_hub::testkit::db().await;
    let rig = Rig::new(pool).await;
    rig.set_budget(1_000_000, true).await;
    let _carrier = testkit::fake_session(&rig.registry, rig.carrier, &["runners_v1"], true);
    let runner = rig.static_runner("runner-a").await;
    rig.seed_waiting_gate(12).await;
    let t0 = now_micros();
    rig.run_offline(runner, t0, 9).await;
    assert!(
        no_windows(&rig.pool).await?,
        "ten minutes of downtime not reached"
    );
    rig.run_offline(runner, t0 + TimeDelta::minutes(10), 2)
        .await;
    let (trigger, cap): (String, i32) = sqlx::query_as(
        "select trigger, hard_cap_minutes from cloud_windows order by created_at desc limit 1",
    )
    .fetch_one(&rig.pool)
    .await?;
    assert_eq!(trigger, Trigger::Auto.as_str());
    assert_eq!(
        cap,
        i32::try_from(budget::GATE_MIN_CAP_MINUTES)?,
        "estimate 12 + 30 is below the gate minimum"
    );
    Ok(())
}

/// Другие условия остаются: бюджет и режим не пускают окно и ради гейта, а короткая работа
/// без гейта по-прежнему ничего не открывает.
#[tokio::test]
async fn short_work_without_the_gate_lease_or_without_budget_opens_no_window() -> TestResult {
    let pool = canterlot_hub::testkit::db().await;
    let rig = Rig::new(pool).await;
    rig.set_budget(1_000_000, true).await;
    let _carrier = testkit::fake_session(&rig.registry, rig.carrier, &["runners_v1"], true);
    let runner = rig.static_runner("runner-a").await;
    let plain = rig.seed_waiting(12).await;
    let t0 = now_micros();
    rig.run_offline(runner, t0, 30).await;
    assert!(
        no_windows(&rig.pool).await?,
        "a 12-minute job without the gate lease"
    );
    // Тот же простой, но работа под гейт и автоматика выключена: окна нет.
    sqlx::query("update jobs set lease = 'gate' where id = $1")
        .bind(plain)
        .execute(&rig.pool)
        .await?;
    rig.set_budget(1_000_000, false).await;
    rig.run_offline(runner, t0 + TimeDelta::minutes(32), 30)
        .await;
    assert!(no_windows(&rig.pool).await?, "auto mode off");
    // И карточки нет: короткий гейт часто лишь ждёт занятый раннер.
    assert_eq!(card_count(&rig.pool).await?, 0);
    Ok(())
}

#[derive(Clone, Default)]
struct Capture(Arc<std::sync::Mutex<Vec<u8>>>);

impl std::io::Write for Capture {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for Capture {
    type Writer = Capture;

    fn make_writer(&'a self) -> Capture {
        self.clone()
    }
}

/// Цену не удалось получить: служба пишет об этом один раз за промежуток отказа, а не на
/// каждом проходе, снимок для расстановки остаётся без цены (облако не запустимо), а когда
/// цена вернулась, следующий отказ снова слышен.
#[tokio::test]
async fn a_pricing_failure_is_logged_once_per_episode_and_the_quote_has_no_price() -> TestResult {
    let pool = canterlot_hub::testkit::db().await;
    let capture = Capture::default();
    let subscriber = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::WARN)
        .with_writer(capture.clone())
        .finish();
    let _guard = tracing::subscriber::set_default(subscriber);
    let rig = Rig::new(pool).await;
    rig._fake.control().skus.clear();
    let t0 = now_micros();
    for pass in 0..5 {
        rig.service.tick(t0 + TimeDelta::seconds(10 * pass)).await;
    }
    let logs = String::from_utf8(capture.0.lock().unwrap().clone())?;
    let episode = logs.matches("cloud_auto_pricing").count();
    assert_eq!(episode, 1, "{logs}");
    assert_eq!(logs.matches("cloud_profile_unpriced").count(), 0, "{logs}");
    let mut conn = rig.pool.acquire().await?;
    let quote = budget::fresh_quote(&mut conn, rig.carrier)
        .await?
        .expect("the quote is published without a price");
    assert_eq!(quote.hourly_kopecks, None);
    Ok(())
}

// ───────── Общее решение расстановки и автоматического режима ─────────

/// Гейт допускает `local` и `cloud`, а несущая выше облака на связи, но занята: расстановка
/// ждёт её, и окно для такой задачи не нужно. Раньше служба считала её облачным спросом,
/// статичных раннеров не было, и платное окно открывалось впустую.
#[tokio::test]
async fn a_gate_waiting_for_a_busy_higher_carrier_opens_no_window() -> TestResult {
    let pool = canterlot_hub::testkit::db().await;
    let rig = Rig::new(pool).await;
    rig.set_budget(1_000_000, true).await;
    let _carrier = testkit::fake_session(
        &rig.registry,
        rig.carrier,
        &["runners_v1", "jobs_inplace_v1"],
        true,
    );
    rig.placeable(rig.carrier, 50, 1).await;
    rig.occupy(rig.carrier).await;
    let job = rig.gate_job(&["local", "cloud"], 12).await;
    let t0 = now_micros();
    for minute in 0..=30 {
        rig.service.tick(t0 + TimeDelta::minutes(minute)).await;
        assert_eq!(rig.place().await, 0, "minute {minute}");
        assert_eq!(rig.job_state(job).await, "waiting_runner");
    }
    assert_eq!(
        rig.windows_count().await,
        0,
        "no window for a job placement will not send"
    );
    Ok(())
}

/// Раннер ни разу не наблюдался (`unknown`): служба не засчитает недоступность и окна не
/// откроет, значит, ждать облако нельзя, и задача идёт на свободную несущую.
#[tokio::test]
async fn a_gate_does_not_wait_for_the_cloud_while_a_runner_is_unknown() -> TestResult {
    let pool = canterlot_hub::testkit::db().await;
    let rig = Rig::with_config(pool, |config| config.rank = 20).await;
    rig.set_budget(1_000_000, true).await;
    let _carrier = testkit::fake_session(
        &rig.registry,
        rig.carrier,
        &["runners_v1", "jobs_inplace_v1"],
        true,
    );
    rig.placeable(rig.carrier, 10, 2).await;
    let runner = rig.static_runner("runner-a").await;
    rig.placeable(runner, 30, 1).await;
    let job = rig.gate_job(&["local", "runner", "cloud"], 12).await;
    let t0 = now_micros();
    rig.service.tick(t0).await;
    assert_eq!(rig.place().await, 1);
    assert_eq!(rig.job_machine(job).await, Some(rig.carrier));
    assert_eq!(rig.windows_count().await, 0);
    Ok(())
}

/// Наблюдаемый простой копит свои десять минут: задача ждёт облако на каждом проходе, окно
/// открывается к концу срока, а несущая за это время не занимается.
#[tokio::test]
async fn a_gate_waits_through_the_observed_outage_and_the_window_opens() -> TestResult {
    let pool = canterlot_hub::testkit::db().await;
    let rig = Rig::with_config(pool, |config| config.rank = 20).await;
    rig.set_budget(1_000_000, true).await;
    let _carrier = testkit::fake_session(
        &rig.registry,
        rig.carrier,
        &["runners_v1", "jobs_inplace_v1"],
        true,
    );
    rig.placeable(rig.carrier, 10, 2).await;
    let runner = rig.static_runner("runner-a").await;
    rig.placeable(runner, 30, 1).await;
    let job = rig.gate_job(&["local", "runner", "cloud"], 12).await;
    let t0 = now_micros();
    for minute in (0..=9).step_by(2) {
        let at = t0 + TimeDelta::minutes(minute);
        rig.observe_at(runner, at).await;
        rig.service.tick(at).await;
        assert_eq!(rig.place().await, 0, "minute {minute}");
        assert_eq!(rig.job_state(job).await, "waiting_runner");
        assert_eq!(rig.windows_count().await, 0, "minute {minute}");
    }
    for minute in [10, 12] {
        let at = t0 + TimeDelta::minutes(minute);
        rig.observe_at(runner, at).await;
        rig.service.tick(at).await;
    }
    assert_eq!(rig.windows_count().await, 1);
    assert_eq!(rig.place().await, 0);
    assert_eq!(rig.job_state(job).await, "waiting_runner");
    Ok(())
}

/// Раннер чужой несущей того же владельца не считается: он не может взять задачу этой
/// несущей, а ненаблюдаемый, он держал бы окно закрытым, пока задача ждёт облако.
#[tokio::test]
async fn a_runner_of_another_carrier_does_not_block_the_window() -> TestResult {
    let pool = canterlot_hub::testkit::db().await;
    let rig = Rig::with_config(pool, |config| config.rank = 20).await;
    rig.set_budget(1_000_000, true).await;
    let _carrier = testkit::fake_session(
        &rig.registry,
        rig.carrier,
        &["runners_v1", "jobs_inplace_v1"],
        true,
    );
    rig.placeable(rig.carrier, 10, 2).await;
    let runner = rig.static_runner("runner-a").await;
    rig.placeable(runner, 30, 1).await;
    let other = machines::add(&rig.pool, rig.owner, "other-carrier").await?;
    machines::set_carrier(&rig.pool, other.machine_id, true).await?;
    let foreign = rig.static_runner("runner-foreign").await;
    sqlx::query("update machines set parent_machine_id = $2 where id = $1")
        .bind(foreign)
        .bind(other.machine_id)
        .execute(&rig.pool)
        .await?;
    rig.gate_job(&["local", "runner", "cloud"], 12).await;
    let t0 = now_micros();
    for minute in (0..=12).step_by(2) {
        let at = t0 + TimeDelta::minutes(minute);
        rig.observe_at(runner, at).await;
        rig.service.tick(at).await;
    }
    assert_eq!(rig.windows_count().await, 1);
    Ok(())
}

/// Окно, которое служба не создаст (открытая карточка, окно в сносе, поздний снос), не
/// ждётся: задача идёт на свободную несущую.
#[tokio::test]
async fn a_gate_does_not_wait_for_a_window_the_service_cannot_create() -> TestResult {
    let pool = canterlot_hub::testkit::db().await;
    let rig = Rig::with_config(pool, |config| config.rank = 20).await;
    rig.set_budget(1_000_000, true).await;
    let _carrier = testkit::fake_session(
        &rig.registry,
        rig.carrier,
        &["runners_v1", "jobs_inplace_v1"],
        true,
    );
    rig.placeable(rig.carrier, 10, 2).await;
    let runner = rig.static_runner("runner-a").await;
    rig.placeable(runner, 30, 1).await;
    let t0 = now_micros();
    rig.observe_at(runner, t0).await;
    // Сначала порядок без помех: задача ждёт.
    let baseline = rig.gate_job(&["local", "runner", "cloud"], 12).await;
    rig.service.tick(t0).await;
    assert_eq!(rig.place().await, 0);
    assert_eq!(rig.job_state(baseline).await, "waiting_runner");
    sqlx::query("delete from jobs").execute(&rig.pool).await?;

    for case in ["open card", "draining window", "late cleanup"] {
        sqlx::query("delete from cloud_windows")
            .execute(&rig.pool)
            .await?;
        sqlx::query("delete from requests")
            .execute(&rig.pool)
            .await?;
        sqlx::query("delete from jobs").execute(&rig.pool).await?;
        match case {
            "open card" => {
                rig.card(1, "card", Source::Hub).await;
            }
            "draining window" => {
                rig.insert_window("draining", None, 1000).await;
            }
            _ => {
                rig.insert_window("late_cleanup", None, 1000).await;
            }
        }
        rig.observe_at(runner, t0).await;
        let job = rig.gate_job(&["local", "runner", "cloud"], 12).await;
        // Снимок остаётся с прохода выше: проход службы убрал бы поздний снос.
        assert_eq!(rig.place().await, 1, "{case}");
        assert_eq!(rig.job_machine(job).await, Some(rig.carrier), "{case}");
    }
    Ok(())
}

/// Окно уже создаётся (ранг облака 20), а статичный раннер ниже (ранг 10) на связи: занятое
/// окно ждётся, оно не пропускается из-за раннера, который лишь не даёт открыть новое.
#[tokio::test]
async fn an_incoming_window_is_waited_for_even_with_a_lower_runner_up() -> TestResult {
    let pool = canterlot_hub::testkit::db().await;
    let rig = Rig::with_config(pool, |config| config.rank = 20).await;
    rig.set_budget(1_000_000, true).await;
    let _carrier = testkit::fake_session(
        &rig.registry,
        rig.carrier,
        &["runners_v1", "jobs_inplace_v1"],
        true,
    );
    rig.placeable(rig.carrier, 5, 2).await;
    let runner = rig.static_runner("runner-low").await;
    rig.placeable(runner, 10, 1).await;
    let _session = testkit::fake_session(&rig.registry, runner, &["jobs_inplace_v1"], true);
    rig.insert_window("create_intent", None, 1000).await;
    let job = rig.gate_job(&["local", "runner", "cloud"], 12).await;
    rig.service.tick(now_micros()).await;
    assert_eq!(rig.place().await, 0);
    assert_eq!(rig.job_state(job).await, "waiting_runner");
    Ok(())
}

/// Строка облачной машины уже есть (учётные данные выданы), но возможности ещё не
/// сообщены, а ранг и метки в строке другие: окно на подходе, и задача его ждёт.
#[tokio::test]
async fn a_cloud_row_without_capabilities_still_stands_for_the_incoming_window() -> TestResult {
    let pool = canterlot_hub::testkit::db().await;
    let rig = Rig::with_config(pool, |config| config.rank = 20).await;
    rig.set_budget(1_000_000, true).await;
    let _carrier = testkit::fake_session(
        &rig.registry,
        rig.carrier,
        &["runners_v1", "jobs_inplace_v1"],
        true,
    );
    rig.placeable(rig.carrier, 10, 2).await;
    let cloud = rig.static_runner("cloud-row").await;
    sqlx::query(
        "update machines set rank = 0, labels = array['stale'], capabilities = '{}' where id = $1",
    )
    .bind(cloud)
    .execute(&rig.pool)
    .await?;
    sqlx::query("update cloud_budget set cloud_machine_id = $1 where singleton")
        .bind(cloud)
        .execute(&rig.pool)
        .await?;
    rig.insert_window("identified", None, 1000).await;
    let job = rig.gate_job(&["local", "cloud"], 12).await;
    rig.service.tick(now_micros()).await;
    assert_eq!(rig.place().await, 0);
    assert_eq!(rig.job_state(job).await, "waiting_runner");
    // Возможности сообщены, воркер на связи: задача идёт на облачную машину.
    sqlx::query(
        "update machines set capabilities = array['jobs_inplace_v1'], jobs_max_running = 1 where id = $1",
    )
    .bind(cloud)
    .execute(&rig.pool)
    .await?;
    let _session = testkit::fake_session(&rig.registry, cloud, &["jobs_inplace_v1"], true);
    assert_eq!(rig.place().await, 1);
    assert_eq!(rig.job_machine(job).await, Some(cloud));
    Ok(())
}

/// Предел и резерв окна берутся из спроса, прочитанного внутри транзакции создания: за время
/// между проходом и вставкой очередь могла сжаться до одного короткого гейта.
#[tokio::test]
async fn the_cap_and_the_reservation_follow_the_demand_read_at_creation() -> TestResult {
    let pool = canterlot_hub::testkit::db().await;
    let rig = Rig::new(pool).await;
    rig.set_budget(1_000_000, true).await;
    let _carrier = testkit::fake_session(
        &rig.registry,
        rig.carrier,
        &["runners_v1", "jobs_inplace_v1"],
        true,
    );
    rig.gate_job(&["cloud"], 12).await;
    let pricing = rig
        .service
        .pricing()
        .await
        .map_err(|error| error.to_string())?;
    let config = rig.config.clone();
    let registry = rig.registry.clone();
    let now = now_micros();
    let id = canterlot_hub::db::in_tx(&rig.pool, move |tx| {
        Box::pin(async move {
            windows::create_in_tx(
                tx,
                &config,
                pricing,
                CreateRequest {
                    trigger: Trigger::Auto,
                    proposal_id: None,
                    replaces_window_id: None,
                    // Служба считала по очереди в 240 минут, но она уже опустела.
                    hard_cap_minutes: 240,
                    consent_over_budget_kopecks: None,
                    prepare: None,
                },
                Some(windows::AutoGuard {
                    registry: &registry,
                    now,
                }),
            )
            .await
        })
    })
    .await
    .map_err(|error| error.to_string())?;
    let (cap, reservation): (i32, i64) = sqlx::query_as(
        "select hard_cap_minutes, reservation_kopecks from cloud_windows where id = $1",
    )
    .bind(id)
    .fetch_one(&rig.pool)
    .await?;
    assert_eq!(cap, i32::try_from(budget::GATE_MIN_CAP_MINUTES)?);
    let expected = windows::reservation_for(&rig.config, HOURLY, budget::GATE_MIN_CAP_MINUTES)
        .map_err(|error| error.to_string())?;
    assert_eq!(reservation, expected);
    Ok(())
}

/// Карточка, открытая между проходом и вставкой, закрывает автоматическое создание.
#[tokio::test]
async fn a_card_opened_before_the_insert_refuses_the_automatic_create() -> TestResult {
    let pool = canterlot_hub::testkit::db().await;
    let rig = Rig::new(pool).await;
    rig.set_budget(1_000_000, true).await;
    let _carrier = testkit::fake_session(
        &rig.registry,
        rig.carrier,
        &["runners_v1", "jobs_inplace_v1"],
        true,
    );
    rig.gate_job(&["cloud"], 12).await;
    rig.card(1, "owner card", Source::Hub).await;
    let pricing = rig
        .service
        .pricing()
        .await
        .map_err(|error| error.to_string())?;
    let config = rig.config.clone();
    let registry = rig.registry.clone();
    let now = now_micros();
    let outcome = canterlot_hub::db::in_tx(&rig.pool, move |tx| {
        Box::pin(async move {
            windows::create_in_tx(
                tx,
                &config,
                pricing,
                CreateRequest {
                    trigger: Trigger::Auto,
                    proposal_id: None,
                    replaces_window_id: None,
                    hard_cap_minutes: 90,
                    consent_over_budget_kopecks: None,
                    prepare: None,
                },
                Some(windows::AutoGuard {
                    registry: &registry,
                    now,
                }),
            )
            .await
        })
    })
    .await;
    assert!(
        matches!(outcome, Err(CreateRefusal::AutoConditionsChanged)),
        "{outcome:?}"
    );
    assert_eq!(rig.windows_count().await, 0);
    Ok(())
}

// ───────── Одно множество задач, которые отдаются облаку ─────────

/// Гейт `local,cloud` под облаком выше свободной несущей и обычная задача, подходящая
/// `unknown`-раннеру: окно нужно гейту, а раннер обычной задачи его не отменяет. Раньше служба
/// проверяла недоступность по объединению раннеров обеих задач, расстановка держала гейт, а
/// окно не открывалось.
#[tokio::test]
async fn a_mixed_queue_opens_a_window_for_the_gate_and_does_not_wait_on_the_other_jobs_runner()
-> TestResult {
    let pool = canterlot_hub::testkit::db().await;
    let rig = Rig::with_config(pool, |config| config.rank = 20).await;
    rig.set_budget(1_000_000, true).await;
    let _carrier = testkit::fake_session(
        &rig.registry,
        rig.carrier,
        &["runners_v1", "jobs_inplace_v1"],
        true,
    );
    rig.placeable(rig.carrier, 10, 2).await;
    let runner = rig.static_runner("runner-unknown").await;
    rig.placeable(runner, 30, 1).await;
    let gate = rig.gate_job(&["local", "cloud"], 12).await;
    rig.seed_waiting(12).await;
    rig.service.tick(now_micros()).await;
    assert_eq!(
        rig.windows_count().await,
        1,
        "the window opens for the gate"
    );
    rig.place().await;
    assert_eq!(
        rig.job_state(gate).await,
        "waiting_runner",
        "the gate waits for it"
    );
    Ok(())
}

/// При равных рангах облака и несущей платить за ничью незачем: задача идёт на несущую, а
/// окно не открывается, и когда строка облака уже есть.
#[tokio::test]
async fn an_equal_rank_prefers_the_carrier_to_the_cloud() -> TestResult {
    let pool = canterlot_hub::testkit::db().await;
    let rig = Rig::with_config(pool, |config| config.rank = 20).await;
    rig.set_budget(1_000_000, true).await;
    let _carrier = testkit::fake_session(
        &rig.registry,
        rig.carrier,
        &["runners_v1", "jobs_inplace_v1"],
        true,
    );
    rig.placeable(rig.carrier, 20, 2).await;
    let job = rig.gate_job(&["local", "cloud"], 12).await;
    rig.service.tick(now_micros()).await;
    assert_eq!(
        rig.windows_count().await,
        0,
        "no window is opened for a tie"
    );
    assert_eq!(rig.place().await, 1);
    assert_eq!(rig.job_machine(job).await, Some(rig.carrier));
    // Строка облака появилась, воркер на связи, ранг тот же: несущая по-прежнему впереди.
    let cloud = rig.static_runner("cloud-row").await;
    rig.placeable(cloud, 20, 1).await;
    sqlx::query("update cloud_budget set cloud_machine_id = $1 where singleton")
        .bind(cloud)
        .execute(&rig.pool)
        .await?;
    let _session = testkit::fake_session(&rig.registry, cloud, &["jobs_inplace_v1"], true);
    let second = rig.gate_job(&["local", "cloud"], 12).await;
    assert_eq!(rig.place().await, 1);
    assert_eq!(rig.job_machine(second).await, Some(rig.carrier));
    Ok(())
}

async fn blocked_backends(pool: &PgPool, at_least: i64) {
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let blocked: i64 = sqlx::query_scalar(
                "select count(*) from pg_stat_activity
                  where datname = current_database() and cardinality(pg_blocking_pids(pid)) > 0",
            )
            .fetch_one(pool)
            .await
            .unwrap();
            if blocked >= at_least {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the transaction reaches its lock");
}

/// Отмена задачи между чтением спроса и вставкой окна: создание держит ждущие задачи спроса
/// (`for share`), дожидается отмены и после неё видит пустой спрос.
#[tokio::test]
async fn a_cancel_racing_the_creation_is_seen_by_the_final_demand_read() -> TestResult {
    let pool = canterlot_hub::testkit::db().await;
    let rig = Rig::new(pool).await;
    rig.set_budget(1_000_000, true).await;
    let _carrier = testkit::fake_session(
        &rig.registry,
        rig.carrier,
        &["runners_v1", "jobs_inplace_v1"],
        true,
    );
    let job = rig.gate_job(&["cloud"], 12).await;
    let mut canceling = rig.pool.begin().await?;
    sqlx::query("update jobs set state = 'canceled', finished_at = now() where id = $1")
        .bind(job)
        .execute(&mut *canceling)
        .await?;
    let pricing = rig
        .service
        .pricing()
        .await
        .map_err(|error| error.to_string())?;
    let create = tokio::spawn({
        let (pool, config, registry) = (rig.pool.clone(), rig.config.clone(), rig.registry.clone());
        let now = now_micros();
        async move {
            canterlot_hub::db::in_tx(&pool, move |tx| {
                Box::pin(async move {
                    windows::create_in_tx(
                        tx,
                        &config,
                        pricing,
                        CreateRequest {
                            trigger: Trigger::Auto,
                            proposal_id: None,
                            replaces_window_id: None,
                            hard_cap_minutes: 90,
                            consent_over_budget_kopecks: None,
                            prepare: None,
                        },
                        Some(windows::AutoGuard {
                            registry: &registry,
                            now,
                        }),
                    )
                    .await
                })
            })
            .await
        }
    });
    blocked_backends(&rig.pool, 1).await;
    canceling.commit().await?;
    let outcome = create.await?;
    assert!(
        matches!(outcome, Err(CreateRefusal::AutoConditionsChanged)),
        "{outcome:?}"
    );
    assert_eq!(rig.windows_count().await, 0);
    Ok(())
}

/// Окно уже создаётся, а снимок цены устарел (хаб перезапущен, провайдер молчит): задача
/// под гейт всё равно ждёт окно, его профиль взят из самого окна.
#[tokio::test]
async fn an_incoming_window_is_waited_for_without_a_fresh_quote() -> TestResult {
    let pool = canterlot_hub::testkit::db().await;
    let rig = Rig::with_config(pool, |config| config.rank = 20).await;
    rig.set_budget(1_000_000, true).await;
    let _carrier = testkit::fake_session(
        &rig.registry,
        rig.carrier,
        &["runners_v1", "jobs_inplace_v1"],
        true,
    );
    rig.placeable(rig.carrier, 10, 2).await;
    let id = rig.insert_window("create_intent", None, 1000).await;
    sqlx::query(
        "update cloud_windows set cloud_carrier = $2, cloud_rank = 20,
           cloud_labels = array['cloud','kernel-6.12'] where id = $1",
    )
    .bind(id)
    .bind(rig.carrier)
    .execute(&rig.pool)
    .await?;
    let job = rig.gate_job(&["local", "cloud"], 12).await;
    assert_eq!(rig.place().await, 0, "there is no quote at all");
    assert_eq!(rig.job_state(job).await, "waiting_runner");
    Ok(())
}

/// Резерв в пуше об автоматическом старте — тот, что записан окном, а не посчитанный проходом.
#[tokio::test]
async fn the_creation_returns_the_committed_reservation() -> TestResult {
    let pool = canterlot_hub::testkit::db().await;
    let rig = Rig::new(pool).await;
    rig.set_budget(1_000_000, true).await;
    let _carrier = testkit::fake_session(
        &rig.registry,
        rig.carrier,
        &["runners_v1", "jobs_inplace_v1"],
        true,
    );
    rig.gate_job(&["cloud"], 12).await;
    let pricing = rig
        .service
        .pricing()
        .await
        .map_err(|error| error.to_string())?;
    let (config, registry) = (rig.config.clone(), rig.registry.clone());
    let now = now_micros();
    let (id, reservation) = canterlot_hub::db::in_tx(&rig.pool, move |tx| {
        Box::pin(async move {
            windows::create_detailed_in_tx(
                tx,
                &config,
                pricing,
                CreateRequest {
                    trigger: Trigger::Auto,
                    proposal_id: None,
                    replaces_window_id: None,
                    // Служба считала по большему пределу, чем нужен теперь.
                    hard_cap_minutes: 240,
                    consent_over_budget_kopecks: None,
                    prepare: None,
                },
                Some(windows::AutoGuard {
                    registry: &registry,
                    now,
                }),
            )
            .await
        })
    })
    .await
    .map_err(|error| error.to_string())?;
    let stored: i64 =
        sqlx::query_scalar("select reservation_kopecks from cloud_windows where id = $1")
            .bind(id)
            .fetch_one(&rig.pool)
            .await?;
    assert_eq!(reservation, stored);
    Ok(())
}

#[tokio::test]
async fn fenced_carrier_demand_does_not_open_window_or_block_other_machine() -> TestResult {
    use canterlot_hub::inplace_jobs::place;
    use canterlot_hub::maintenance::{self, MaintenanceOwner};

    let pool = canterlot_hub::testkit::db().await;
    let rig = Rig::new(pool).await;
    rig.set_budget(1_000_000, true).await;
    let _carrier = testkit::fake_session(&rig.registry, rig.carrier, &["runners_v1"], true);
    let job = Uuid::now_v7();
    sqlx::query(
        "insert into jobs (id, owner_id, domain, remote, shell, timeout_seconds, state, labels,
                           placement, carrier_id, expected_minutes)
         values ($1, $2, 'personal', true, 'true', 600, 'waiting_runner',
                 array['cloud','kernel-6.12'], array['cloud'], $3, 60)",
    )
    .bind(job)
    .bind(rig.owner)
    .bind(rig.carrier)
    .execute(&rig.pool)
    .await?;
    let spec = place::CloudSpec {
        rank: 20,
        labels: vec!["cloud".into(), "kernel-6.12".into()],
    };
    let now = Utc::now();
    let mut conn = rig.pool.acquire().await?;
    let before = place::cloud_demand(&mut conn, &rig.registry, rig.carrier, &spec, now).await?;
    assert_eq!(before.minutes, 60, "{before:?}");
    assert!(before.opens_window());
    drop(conn);

    let installation_id = Uuid::parse_str("00000000-0000-7000-8000-000000000701").unwrap();
    let restore_generation = Uuid::parse_str("00000000-0000-7000-8000-000000000702").unwrap();
    sqlx::query(
        "insert into installation(singleton, installation_id, restore_generation, owner_id)
         values(true, $1, $2, $3)
         on conflict (singleton) do nothing",
    )
    .bind(installation_id)
    .bind(restore_generation)
    .bind(rig.owner)
    .execute(&rig.pool)
    .await?;
    let (installation_id, restore_generation): (Uuid, Uuid) =
        sqlx::query_as("select installation_id, restore_generation from installation")
            .fetch_one(&rig.pool)
            .await?;
    assert_eq!(
        restore_generation,
        Uuid::parse_str("00000000-0000-7000-8000-000000000702").unwrap()
    );
    let owner = MaintenanceOwner {
        installation_id,
        operation_id: Uuid::now_v7(),
        round: 1,
        coordinator_id: Uuid::now_v7(),
        coordinator_generation: Uuid::now_v7(),
        carrier_id: rig.carrier,
    };
    maintenance::begin(&rig.pool, &owner, "upgrade").await?;

    let mut conn = rig.pool.acquire().await?;
    let fenced = place::cloud_demand(&mut conn, &rig.registry, rig.carrier, &spec, now).await?;
    assert_eq!(fenced.minutes, 0, "{fenced:?}");
    assert!(!fenced.opens_window());
    let pricing = rig
        .service
        .pricing()
        .await
        .map_err(|error| error.to_string())?;
    let (config, registry) = (rig.config.clone(), rig.registry.clone());
    let refused = canterlot_hub::db::in_tx(&rig.pool, move |tx| {
        Box::pin(async move {
            windows::create_detailed_in_tx(
                tx,
                &config,
                pricing,
                CreateRequest {
                    trigger: Trigger::Auto,
                    proposal_id: None,
                    replaces_window_id: None,
                    hard_cap_minutes: 90,
                    consent_over_budget_kopecks: None,
                    prepare: None,
                },
                Some(windows::AutoGuard {
                    registry: &registry,
                    now,
                }),
            )
            .await
        })
    })
    .await;
    assert!(
        matches!(refused, Err(CreateRefusal::AutoConditionsChanged)),
        "stale earlier demand must not reserve a cloud window under the fence: {refused:?}"
    );
    assert!(no_windows(&rig.pool).await?);
    let ended = rig.insert_window("ended", Some(0), 100).await;
    let pricing = rig
        .service
        .pricing()
        .await
        .map_err(|error| error.to_string())?;
    let config = rig.config.clone();
    let replacement = canterlot_hub::db::in_tx(&rig.pool, move |tx| {
        Box::pin(async move {
            windows::create_detailed_in_tx(
                tx,
                &config,
                pricing,
                CreateRequest {
                    trigger: Trigger::Owner,
                    proposal_id: None,
                    replaces_window_id: Some(ended),
                    hard_cap_minutes: 90,
                    consent_over_budget_kopecks: Some(1_000_000),
                    prepare: None,
                },
                None,
            )
            .await
        })
    })
    .await;
    assert!(
        matches!(replacement, Err(CreateRefusal::AutoConditionsChanged)),
        "a fenced carrier must not reserve a replacement window: {replacement:?}"
    );
    let windows_after: i64 = sqlx::query_scalar("select count(*) from cloud_windows")
        .fetch_one(&rig.pool)
        .await?;
    assert_eq!(windows_after, 1, "only the ended parent remains");

    // Независимая несущая не попадает под чужой состав и её спрос остаётся.
    let other = machines::add(&rig.pool, rig.owner, "carrier-2").await?;
    machines::set_carrier(&rig.pool, other.machine_id, true).await?;
    let other_job = Uuid::now_v7();
    sqlx::query(
        "insert into jobs (id, owner_id, domain, remote, shell, timeout_seconds, state, labels,
                           placement, carrier_id, expected_minutes)
         values ($1, $2, 'personal', true, 'true', 600, 'waiting_runner',
                 array['cloud','kernel-6.12'], array['cloud'], $3, 73)",
    )
    .bind(other_job)
    .bind(rig.owner)
    .bind(other.machine_id)
    .execute(&rig.pool)
    .await?;
    let independent =
        place::cloud_demand(&mut conn, &rig.registry, other.machine_id, &spec, now).await?;
    assert_eq!(independent.minutes, 73, "{independent:?}");
    assert!(independent.opens_window());
    Ok(())
}

async fn backend_blocked_by(pool: &PgPool, blocker: i32) -> i32 {
    let pool = pool.clone();
    tokio::time::timeout(Duration::from_secs(10), async move {
        loop {
            let pid: Option<i32> = sqlx::query_scalar(
                "select a.pid
                   from pg_stat_activity a
                  where a.datname = current_database()
                    and $1 = any(pg_blocking_pids(a.pid))
                  order by a.pid
                  limit 1",
            )
            .bind(blocker)
            .fetch_optional(&pool)
            .await
            .unwrap();
            if let Some(pid) = pid {
                return pid;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap()
}

#[tokio::test]
async fn auto_creation_takes_machine_admission_before_budget_lock() -> TestResult {
    let pool = canterlot_hub::testkit::db().await;
    let rig = Rig::new(pool).await;
    rig.set_budget(1_000_000, true).await;
    let pricing = rig
        .service
        .pricing()
        .await
        .map_err(|error| error.to_string())?;
    let mut blocker = rig.pool.begin().await?;
    let holder_pid: i32 = sqlx::query_scalar("select pg_backend_pid()")
        .fetch_one(&mut *blocker)
        .await?;
    sqlx::query("select pg_advisory_xact_lock(hashtextextended('canterlot:jobs:'||$1::text,0))")
        .bind(rig.carrier)
        .execute(&mut *blocker)
        .await?;

    let task_pool = rig.pool.clone();
    let (config, registry) = (rig.config.clone(), rig.registry.clone());
    let now = now_micros();
    let create = tokio::spawn(async move {
        canterlot_hub::db::in_tx(&task_pool, move |tx| {
            Box::pin(async move {
                windows::create_detailed_in_tx(
                    tx,
                    &config,
                    pricing,
                    CreateRequest {
                        trigger: Trigger::Auto,
                        proposal_id: None,
                        replaces_window_id: None,
                        hard_cap_minutes: 90,
                        consent_over_budget_kopecks: None,
                        prepare: None,
                    },
                    Some(windows::AutoGuard {
                        registry: &registry,
                        now,
                    }),
                )
                .await
            })
        })
        .await
    });
    let blocked_pid = backend_blocked_by(&rig.pool, holder_pid).await;
    assert_ne!(blocked_pid, holder_pid);

    // Пока создание ждёт машинный допуск, строка бюджета ещё не удерживается.
    let mut probe = rig.pool.begin().await?;
    let budget_free: Result<Option<i64>, sqlx::Error> = sqlx::query_scalar(
        "select monthly_budget_kopecks from cloud_budget where singleton for update nowait",
    )
    .fetch_optional(&mut *probe)
    .await;
    assert!(
        budget_free.is_ok(),
        "auto creation waited on the machine under the budget lock: {budget_free:?}"
    );
    probe.rollback().await?;
    blocker.commit().await?;
    let outcome = tokio::time::timeout(Duration::from_secs(10), create)
        .await
        .unwrap()
        .unwrap();
    assert!(
        matches!(outcome, Err(CreateRefusal::AutoConditionsChanged)),
        "no waiting demand must refuse with AutoConditionsChanged: {outcome:?}"
    );
    Ok(())
}
