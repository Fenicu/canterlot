use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
};

use sqlx::{PgPool, types::Json};
use tokio::sync::{Notify, oneshot};
use uuid::Uuid;

use crate::model::HoldReason;

mod test_db;
pub use test_db::db;

pub const TEST_OWNER_LOGIN: &str = "owner";
pub const TEST_ORIGIN: &str = "https://chat.test";
/// Токен сеанса, заранее заведённого для владельца в каждой тестовой базе
/// (`test_app_deps`, `spawn_test_hub_with`). `as_owner()` несёт его в cookie.
pub const TEST_SESSION_TOKEN: &str = "canterlot-test-session-token-0123456789abcd";
/// Готовое значение заголовка `Cookie` для сырых запросов.
pub const TEST_SESSION_COOKIE: &str =
    "__Host-canterlot_session=canterlot-test-session-token-0123456789abcd";
pub const TEST_SESSION_ID: Uuid = Uuid::from_u128(0x0190_0000_0000_7000_8000_0000_0000_0001);

/// Заводит (или оживляет) тестовый сеанс владельца: свежий, без адреса.
/// Каждый тест получает свою базу (`db()` или `sqlx::test`), поэтому общий токен не пересекается между тестами.
/// Тест, который сбрасывает установку или сеансы, вызывает это снова.
pub async fn seed_test_session(pool: &PgPool, owner_id: Uuid) {
    sqlx::query(
        "insert into owner_sessions(id,owner_id,token_sha256,method,authenticated_at)
         values($1,$2,$3,'password',now())
         on conflict(id) do update set owner_id=excluded.owner_id,revoked_at=null,
           revoke_reason=null,last_seen_at=now(),authenticated_at=now()",
    )
    .bind(TEST_SESSION_ID)
    .bind(owner_id)
    .bind(crate::owner_auth::digest(
        crate::owner_auth::Secret::Session,
        TEST_SESSION_TOKEN,
    ))
    .execute(pool)
    .await
    .expect("seed test session");
}

/// Дешёвые параметры argon2 для тестов: боевые 64 МиБ слишком медленны без оптимизации.
pub fn test_passwords() -> crate::owner_auth::password::Passwords {
    crate::owner_auth::password::Passwords::new(8, 1, 1, 2, std::time::Duration::from_secs(5))
}

/// `[auth]` по умолчанию для заданных `allowed_origins`.
pub fn test_auth_config(http: &crate::config::HttpConfig) -> crate::config::AuthConfig {
    let mut auth = crate::config::AuthConfig::default();
    auth.resolve(&http.allowed_origins)
        .expect("test auth config");
    auth
}

type LimitsReportWaiters = HashMap<(Uuid, Option<u64>), oneshot::Sender<Result<(), tonic::Code>>>;
type LimitsReportReachedWaiters = HashMap<(Uuid, Option<u64>), oneshot::Sender<()>>;

#[derive(Clone, Default)]
pub(crate) struct LimitsReportCompletions {
    completions: Arc<Mutex<LimitsReportWaiters>>,
    #[cfg(feature = "testkit")]
    reached: Arc<Mutex<LimitsReportReachedWaiters>>,
}

impl LimitsReportCompletions {
    pub(crate) fn take(
        &self,
        connection: Uuid,
        first_observed_ms: Option<u64>,
    ) -> Option<oneshot::Sender<Result<(), tonic::Code>>> {
        self.completions
            .lock()
            .expect("limits report completion lock")
            .remove(&(connection, first_observed_ms))
    }

    #[cfg(feature = "testkit")]
    pub(crate) fn take_reached(
        &self,
        connection: Uuid,
        first_observed_ms: Option<u64>,
    ) -> Option<oneshot::Sender<()>> {
        self.reached
            .lock()
            .expect("limits report reached lock")
            .remove(&(connection, first_observed_ms))
    }
}

#[cfg(feature = "testkit")]
type LimitsSnapshotPauseKey = (Option<Uuid>, String, String);

#[cfg(feature = "testkit")]
type LimitsSnapshotPauseMap =
    Arc<Mutex<HashMap<LimitsSnapshotPauseKey, Arc<LimitsSnapshotPauseSlot>>>>;

#[cfg(feature = "testkit")]
#[derive(Default)]
struct LimitsSnapshotPauseSlot {
    state: Mutex<LimitsSnapshotPauseState>,
    notify: Notify,
}

#[cfg(feature = "testkit")]
#[derive(Default)]
struct LimitsSnapshotPauseState {
    entered: bool,
    released: bool,
    cancelled: bool,
}

#[cfg(feature = "testkit")]
impl LimitsSnapshotPauseSlot {
    async fn enter(&self) {
        {
            let mut state = self.state.lock().expect("limits snapshot pause state");
            state.entered = true;
        }
        self.notify.notify_waiters();
        loop {
            let notified = self.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            {
                let state = self.state.lock().expect("limits snapshot pause state");
                if state.released || state.cancelled {
                    return;
                }
            }
            notified.await;
        }
    }
}

/// Одноразовая пауза публикации снимка лимитов в `limits_boundary` для
/// точной пары (`provider`, `account`) и конкретного реестра.
///
/// Пауза расходуется один раз и снимается при удалении наблюдателя.
#[cfg(feature = "testkit")]
pub struct LimitsSnapshotPause {
    pauses: LimitsSnapshotPauses,
    key: LimitsSnapshotPauseKey,
    slot: Arc<LimitsSnapshotPauseSlot>,
}

#[cfg(feature = "testkit")]
impl LimitsSnapshotPause {
    /// Дождаться, что выбранная публикация дошла до точки паузы. Повторное
    /// ожидание после входа возвращается сразу; уведомление не теряется.
    pub async fn entered(&self) {
        loop {
            let notified = self.slot.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            {
                let state = self.slot.state.lock().expect("limits snapshot pause state");
                if state.entered || state.cancelled {
                    return;
                }
            }
            notified.await;
        }
    }

    /// Отпустить выбранную публикацию. Безопасно вызывать до входа: вход
    /// тогда не задержится. Повторный вызов ничего не ломает.
    pub fn release(&self) {
        {
            let mut state = self.slot.state.lock().expect("limits snapshot pause state");
            state.released = true;
        }
        self.slot.notify.notify_waiters();
    }
}

#[cfg(feature = "testkit")]
impl Drop for LimitsSnapshotPause {
    fn drop(&mut self) {
        self.pauses.remove(&self.key, &self.slot);
        {
            let mut state = self.slot.state.lock().expect("limits snapshot pause state");
            state.cancelled = true;
            state.released = true;
        }
        self.slot.notify.notify_waiters();
    }
}

#[cfg(feature = "testkit")]
#[derive(Clone, Default)]
pub(crate) struct LimitsSnapshotPauses(LimitsSnapshotPauseMap);

#[cfg(feature = "testkit")]
impl LimitsSnapshotPauses {
    fn arm(&self, machine: Option<Uuid>, provider: &str, account: &str) -> LimitsSnapshotPause {
        let key = (machine, provider.to_owned(), account.to_owned());
        let slot = Arc::new(LimitsSnapshotPauseSlot::default());
        let previous = self
            .0
            .lock()
            .expect("limits snapshot pauses lock")
            .insert(key.clone(), slot.clone());
        assert!(
            previous.is_none(),
            "duplicate limits snapshot pause observer"
        );
        LimitsSnapshotPause {
            pauses: self.clone(),
            key,
            slot,
        }
    }

    fn take(
        &self,
        machine: Option<Uuid>,
        provider: &str,
        account: &str,
    ) -> Option<Arc<LimitsSnapshotPauseSlot>> {
        self.0
            .lock()
            .expect("limits snapshot pauses lock")
            .remove(&(machine, provider.to_owned(), account.to_owned()))
    }

    fn remove(&self, key: &LimitsSnapshotPauseKey, slot: &Arc<LimitsSnapshotPauseSlot>) {
        let mut pauses = self.0.lock().expect("limits snapshot pauses lock");
        if pauses
            .get(key)
            .is_some_and(|current| Arc::ptr_eq(current, slot))
        {
            pauses.remove(key);
        }
    }
}

#[cfg(feature = "testkit")]
impl crate::session::Registry {
    /// Вооружить одноразовую наблюдаемую паузу перед повторной проверкой
    /// каналов в публикации снимка этой пары на этом реестре.
    pub fn testkit_pause_limits_snapshot(
        &self,
        provider: &str,
        account: &str,
    ) -> LimitsSnapshotPause {
        self.limits_snapshot_pauses.arm(None, provider, account)
    }

    /// Точка входа реальной публикации: забирает паузу ровно один раз.
    pub(crate) async fn testkit_pause_limits_snapshot_publication(
        &self,
        provider: &str,
        account: &str,
    ) {
        if let Some(slot) = self.limits_snapshot_pauses.take(None, provider, account) {
            slot.enter().await;
        }
    }

    /// Одноразовая пауза перед выбором пути публикации для машины и пары.
    pub fn testkit_pause_limits_snapshot_decision(
        &self,
        machine: Uuid,
        provider: &str,
        account: &str,
    ) -> LimitsSnapshotPause {
        self.limits_snapshot_pauses
            .arm(Some(machine), provider, account)
    }

    pub(crate) async fn testkit_pause_at_limits_snapshot_decision(
        &self,
        machine: Uuid,
        provider: &str,
        account: &str,
    ) {
        if let Some(slot) = self
            .limits_snapshot_pauses
            .take(Some(machine), provider, account)
        {
            slot.enter().await;
        }
    }

    /// Поколение и ожидание синхронизации на одном живом соединении.
    pub fn testkit_report_sync_state(
        &self,
        machine: Uuid,
        connection: Uuid,
    ) -> Option<(u64, bool)> {
        let scope = self.live_connection_scope(machine, connection)?;
        Some((scope.report_generation, scope.report_sync_pending))
    }
}

pub struct TestHub {
    #[cfg(feature = "fault-injection")]
    pub faults: crate::fault_injection::Faults,
    pub addr: std::net::SocketAddr,
    pub http_addr: Option<std::net::SocketAddr>,
    pub app: Option<crate::http::AppState>,
    pub pki: tls::TestPki,
    pub installation: crate::installation::Installation,
    pub registry: crate::session::Registry,
    pub dispatcher: crate::dispatcher::Dispatcher,
    pub shutdown: tokio::sync::oneshot::Sender<()>,
    pub join: tokio::task::JoinHandle<Result<(), tonic::transport::Error>>,
    limits_report_completions: LimitsReportCompletions,
}

impl TestHub {
    pub fn http_addr(&self) -> std::net::SocketAddr {
        self.http_addr.expect("the test hub was started with HTTP")
    }

    pub fn app(&self) -> &crate::http::AppState {
        self.app
            .as_ref()
            .expect("the test hub was started with HTTP")
    }

    /// Ждёт окончания обработки одного отчёта, даже если его данные не изменили БД.
    /// Перед отправкой указать время первого наблюдения или `None` для отчёта без наблюдений.
    pub fn limits_report_completion(
        &self,
        connection: Uuid,
        first_observed_ms: Option<u64>,
    ) -> oneshot::Receiver<Result<(), tonic::Code>> {
        let (sender, receiver) = oneshot::channel();
        let previous = self
            .limits_report_completions
            .completions
            .lock()
            .expect("limits report completion lock")
            .insert((connection, first_observed_ms), sender);
        assert!(
            previous.is_none(),
            "duplicate limits report completion observer"
        );
        receiver
    }

    /// Одноразовый неблокирующий сигнал, что входящий `LimitsReport` этого
    /// соединения уже дошёл до обработчика, до вызова `apply_limits_report`.
    /// Не ждёт решения, блокировок и commit; отменяется вместе с приёмником.
    #[cfg(feature = "testkit")]
    pub fn limits_report_reached(
        &self,
        connection: Uuid,
        first_observed_ms: Option<u64>,
    ) -> oneshot::Receiver<()> {
        let (sender, receiver) = oneshot::channel();
        let previous = self
            .limits_report_completions
            .reached
            .lock()
            .expect("limits report reached lock")
            .insert((connection, first_observed_ms), sender);
        assert!(
            previous.is_none(),
            "duplicate limits report reached observer"
        );
        receiver
    }

    /// То же вооружение паузы, что и на реестре; область — реестр этого хаба.
    #[cfg(feature = "testkit")]
    pub fn testkit_pause_limits_snapshot(
        &self,
        provider: &str,
        account: &str,
    ) -> LimitsSnapshotPause {
        self.registry
            .testkit_pause_limits_snapshot(provider, account)
    }
}

/// Конфигурация HTTP для тестов: доверен только 127.0.0.1, владелец `owner`.
pub fn test_http_config() -> crate::config::HttpConfig {
    crate::config::HttpConfig {
        trusted_proxies: vec!["127.0.0.1/32".parse().expect("test proxy network")],
        owner_login: TEST_OWNER_LOGIN.into(),
        allowed_origins: vec![TEST_ORIGIN.into()],
        ..Default::default()
    }
}

/// Установка с манифестом во временном каталоге; каталог должен жить, пока жив хаб.
/// Каталог теста с манифестом и хранилищем вложений. Вложения пишут и синхронизируют
/// файлы, а на общем диске под чужими сборками каждый fsync стоит до секунд: если есть
/// `/dev/shm`, каталог берётся там, иначе в `TMPDIR`. Удаляется вместе с `TempDir`.
pub fn scratch_dir() -> std::io::Result<tempfile::TempDir> {
    let shm = std::path::Path::new("/dev/shm");
    if shm.is_dir()
        && let Ok(directory) = tempfile::Builder::new()
            .prefix("canterlot-test-")
            .tempdir_in(shm)
    {
        return Ok(directory);
    }
    tempfile::tempdir()
}

async fn test_installation(
    pool: &PgPool,
) -> (
    crate::installation::Installation,
    std::path::PathBuf,
    tempfile::TempDir,
) {
    use crate::installation;
    let directory = scratch_dir().expect("test installation directory");
    let manifest = directory.path().join("manifest");
    let existing: Option<installation::Installation> =
        sqlx::query_as("select installation_id, restore_generation, owner_id from installation")
            .fetch_optional(pool)
            .await
            .expect("test installation lookup");
    if let Some(existing) = existing {
        std::fs::write(&manifest, format!(
            "installation_id = \"{}\"\nrestore_generation = \"{}\"\nrestore_in_progress = false\n",
            existing.installation_id, existing.restore_generation,
        )).expect("test manifest");
    } else {
        installation::init(pool, &manifest)
            .await
            .expect("test installation init");
    }
    let installation = installation::check(pool, &manifest)
        .await
        .expect("test installation check");
    (installation, manifest, directory)
}

/// Зависимости HTTP-слоя для тестов, которые собирают `AppState` сами.
pub async fn test_app_deps(
    pool: PgPool,
    http: crate::config::HttpConfig,
    proxy_secret: Option<Vec<u8>>,
) -> (crate::http::AppDeps, tempfile::TempDir) {
    let (installation, manifest, directory) = test_installation(&pool).await;
    seed_test_session(&pool, installation.owner_id).await;
    let (attachments, blobs) = test_blob_store(directory.path());
    let timers = crate::config::HubTimers::default();
    let (dispatcher, _rx) = crate::dispatcher::Dispatcher::channel();
    let pricing: std::collections::BTreeMap<String, crate::config::PriceConfig> =
        Default::default();
    let named_authority: std::sync::Arc<dyn crate::go_named::NamedAuthority> =
        std::sync::Arc::new(crate::go_policy::PolicyNamedAuthority::new(
            crate::pricing::PriceBook::with_overrides(&pricing),
        ));
    let registry =
        crate::session::Registry::new(timers).with_named_authority(named_authority.clone());
    let scheduler =
        crate::scheduler::Scheduler::new(pool.clone(), dispatcher.clone(), Default::default())
            .with_limits(registry.clone(), Default::default())
            .with_named_authority(named_authority);
    let deps = crate::http::AppDeps {
        pool: pool.clone(),
        registry,
        installation,
        dispatcher,
        scheduler,
        cloud: None,
        http: http.clone(),
        proxy_secret,
        limits: Default::default(),
        activity: Default::default(),
        nudge_enabled: true,
        presence: Default::default(),
        routing_enabled: true,
        routing_stale: std::time::Duration::from_secs(1800),
        guards: Default::default(),
        session_tools: Default::default(),
        memory: Default::default(),
        spawn_queue: Default::default(),
        routing_queue_horizon: std::time::Duration::from_secs(6 * 3600),
        machines: Default::default(),
        enroll: Default::default(),
        attachments,
        blobs,
        manifest,
        auth: test_auth_config(&http),
        dictation: Default::default(),
        dictation_timers: Default::default(),
        passwords: test_passwords(),
        deployment: Default::default(),
        release_check: std::sync::Arc::new(crate::updates::Checker::new(
            pool,
            &Default::default(),
            Default::default(),
        )),
        model_benchmarks: Default::default(),
        shutdown: tokio_util::sync::CancellationToken::new(),
    };
    (deps, directory)
}

/// Хранилище вложений во временном каталоге теста.
pub fn test_blob_store(
    directory: &std::path::Path,
) -> (
    crate::config::AttachmentsConfig,
    std::sync::Arc<dyn crate::attachments::BlobStore>,
) {
    let config = crate::config::AttachmentsConfig {
        blob_dir: directory.join("attachments"),
        ..Default::default()
    };
    let store = crate::attachments::LocalBlobStore::open(
        &config,
        std::sync::Arc::new(crate::attachments::NoTrace),
    )
    .expect("test blob store");
    (config, std::sync::Arc::new(store))
}

/// Параметры тестового хаба: всё, что настраивает настоящий `serve`.
#[derive(Default)]
pub struct TestHubOptions {
    pub timers: crate::config::HubTimers,
    pub http: Option<crate::config::HttpConfig>,
    pub limits: crate::config::LimitsConfig,
    pub activity: crate::config::ActivityConfig,
    pub scheduler: crate::config::SchedulerConfig,
    pub session_tools: crate::config::SessionToolsConfig,
    pub orchestrator: crate::config::OrchestratorConfig,
    pub machines: crate::config::MachinesConfig,
    /// `[dictation]` тестового хаба; настройка службы речи и её таймеры.
    pub dictation: Option<crate::config::DictationConfig>,
    pub dictation_timers: Option<crate::dictation::Timers>,
    pub attachments: Option<(
        crate::config::AttachmentsConfig,
        std::sync::Arc<dyn crate::attachments::BlobStore>,
    )>,
    pub addr: Option<std::net::SocketAddr>,
    pub pki: Option<tls::TestPki>,
    /// Явное включение прямого опроса Go на тестовом хабе.
    pub go_usage_poll: Option<crate::go_usage::GoUsageSchedulerConfig>,
    /// Согласование на тестовом Control без подключения отправителя команд.
    pub test_go_native_execution: bool,
    /// Свои цены моделей, как `[pricing]` в `serve`: шов политики Go строится из них.
    pub pricing: std::collections::BTreeMap<String, crate::config::PriceConfig>,
    #[cfg(feature = "fault-injection")]
    pub faults: crate::fault_injection::Faults,
}

pub async fn spawn_test_hub(pool: PgPool, timers: crate::config::HubTimers) -> TestHub {
    spawn_test_hub_with(
        pool,
        TestHubOptions {
            timers,
            ..Default::default()
        },
    )
    .await
}

/// Хаб с gRPC и HTTP на случайных портах loopback; HTTP использует `http`.
pub async fn spawn_test_hub_http(
    pool: PgPool,
    timers: crate::config::HubTimers,
    http: crate::config::HttpConfig,
) -> TestHub {
    spawn_test_hub_with(
        pool,
        TestHubOptions {
            timers,
            http: Some(http),
            ..Default::default()
        },
    )
    .await
}

#[cfg(feature = "fault-injection")]
pub async fn spawn_test_hub_with_faults(
    pool: PgPool,
    timers: crate::config::HubTimers,
    addr: Option<std::net::SocketAddr>,
    pki: tls::TestPki,
    faults: crate::fault_injection::Faults,
) -> TestHub {
    spawn_test_hub_with(
        pool,
        TestHubOptions {
            timers,
            addr,
            pki: Some(pki),
            faults,
            ..Default::default()
        },
    )
    .await
}

#[cfg(feature = "fault-injection")]
pub async fn spawn_test_hub_with_attachment_store(
    pool: PgPool,
    timers: crate::config::HubTimers,
    addr: Option<std::net::SocketAddr>,
    pki: tls::TestPki,
    faults: crate::fault_injection::Faults,
    attachments: (
        crate::config::AttachmentsConfig,
        std::sync::Arc<dyn crate::attachments::BlobStore>,
    ),
) -> TestHub {
    spawn_test_hub_with(
        pool,
        TestHubOptions {
            timers,
            addr,
            pki: Some(pki),
            faults,
            attachments: Some(attachments),
            ..Default::default()
        },
    )
    .await
}

/// Хаб, собранный как `serve`: одни и те же лимиты, проектор и планировщик у ingest, фоновых служб и HTTP.
pub async fn spawn_test_hub_with(pool: PgPool, options: TestHubOptions) -> TestHub {
    use crate::{
        background::{Background, BackgroundDeps},
        dispatcher, grpc, ingest,
        session::Registry,
    };
    let TestHubOptions {
        timers,
        http,
        limits,
        activity,
        scheduler: scheduler_config,
        session_tools,
        orchestrator,
        machines,
        dictation: dictation_config,
        dictation_timers,
        attachments: attachment_store,
        addr,
        pki,
        go_usage_poll,
        test_go_native_execution,
        pricing,
        #[cfg(feature = "fault-injection")]
        faults,
    } = options;
    let listener =
        tokio::net::TcpListener::bind(addr.unwrap_or_else(|| "127.0.0.1:0".parse().unwrap()))
            .await
            .expect("test listener");
    let pki = pki.unwrap_or_else(tls::test_pki);
    let (installation, manifest, directory) = test_installation(&pool).await;
    seed_test_session(&pool, installation.owner_id).await;
    let (attachments, blobs) =
        attachment_store.unwrap_or_else(|| test_blob_store(directory.path()));
    let dictation = dictation_config.unwrap_or_default();
    let dictation_timers = dictation_timers.unwrap_or_default();
    let named_authority: std::sync::Arc<dyn crate::go_named::NamedAuthority> =
        std::sync::Arc::new(crate::go_policy::PolicyNamedAuthority::new(
            crate::pricing::PriceBook::with_overrides(&pricing),
        ));
    let mut registry = Registry::new(timers.clone()).with_named_authority(named_authority.clone());
    registry.set_metrics_stale_after(machines.metrics_stale_after);
    if test_go_native_execution {
        registry.schedule_release =
            canterlot_proto::release::ReleaseGates::tests_with_go_native_execution();
    }
    let (dispatcher, dispatch_rx) = dispatcher::Dispatcher::channel();
    let (secrets_ready, mut secrets_started) = tokio::sync::watch::channel(false);
    let mut state =
        grpc::HubGrpc::new(pool.clone(), registry.clone(), installation, timers.clone())
            .with_blob_store(blobs.clone())
            .with_limits(limits.clone())
            .with_go_usage_poll(go_usage_poll.clone())
            .with_test_go_native_execution(test_go_native_execution)
            .with_orchestrator(&orchestrator)
            .with_session_tools(session_tools.clone())
            .with_activity(&activity)
            .with_dispatcher(dispatcher.clone());
    let ingest = ingest::Ingest::new(pool.clone())
        .with_dispatcher(dispatcher.clone())
        .with_registry(registry.clone())
        .with_limits(limits.clone())
        .with_prices(crate::pricing::PriceBook::with_overrides(&pricing));
    #[cfg(feature = "fault-injection")]
    let ingest = {
        state.faults = faults.clone();
        let mut ingest = ingest;
        ingest.faults = faults.clone();
        ingest
    };
    let limits_report_completions = ingest.limits_report_completions.clone();
    state.ingest = std::sync::Arc::new(ingest);
    let cert = pki.server_cert_pem.clone();
    let key = pki.server_key_pem.clone();
    let addr = listener.local_addr().expect("test address");
    let (shutdown, stop) = tokio::sync::oneshot::channel();
    let root = tokio_util::sync::CancellationToken::new();
    let scheduler =
        crate::scheduler::Scheduler::new(pool.clone(), dispatcher.clone(), scheduler_config)
            .with_limits(registry.clone(), limits.clone())
            .with_named_authority(named_authority)
            .with_session_tools(session_tools.clone())
            .with_orchestrator(&orchestrator)
            .with_blobs(blobs.clone());
    #[cfg(feature = "fault-injection")]
    let scheduler = {
        let mut scheduler = scheduler;
        scheduler.faults = faults.clone();
        scheduler
    };
    let background = Background::start(BackgroundDeps {
        pool: pool.clone(),
        registry: registry.clone(),
        timers,
        dispatch_rx,
        scheduler: scheduler.clone(),
        activity: activity.clone(),
        hibernate: Default::default(),
        presence: Default::default(),
        machines: machines.clone(),
        session_tools: session_tools.clone(),
        jobs: Default::default(),
        nudge_enabled: true,
        lease_warn_hold: crate::config::OrchestratorConfig::default().lease_warn_hold(),
        attachments: Some((blobs.clone(), attachments.clone())),
        owner_push: None,
        provider_status: None,
        model_benchmarks: None,
        release_check: None,
        cloud: None,
        secrets_ready: Some(secrets_ready),
        go_usage_poll: go_usage_poll.map(|config| crate::go_usage::GoUsageBackground {
            config,
            limits: std::sync::Arc::new(limits.clone()),
            restore_generation: installation.restore_generation,
        }),
    });
    // Стартовая работа службы секретов идёт в фоне: дождёмся её, иначе тест
    // и служба будут наперегонки менять одни и те же строки.
    tokio::time::timeout(std::time::Duration::from_secs(30), async {
        secrets_started
            .wait_for(|ready| *ready)
            .await
            .expect("secret requests service stopped before it was ready");
    })
    .await
    .expect("secret requests startup did not finish within 30 s");
    let (http_addr, app, http_listener) = match http {
        Some(config) => {
            let secret = config
                .proxy_secret_file
                .as_deref()
                .map(|path| crate::http::load_proxy_secret(path).expect("test proxy secret"));
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
                .await
                .expect("test http listener");
            let auth = test_auth_config(&config);
            let app = crate::http::AppState::new(crate::http::AppDeps {
                pool: pool.clone(),
                registry: registry.clone(),
                installation,
                dispatcher: dispatcher.clone(),
                scheduler,
                cloud: None,
                http: config,
                proxy_secret: secret,
                limits,
                activity,
                nudge_enabled: true,
                presence: Default::default(),
                routing_enabled: orchestrator.routing.enabled,
                routing_stale: std::time::Duration::from_secs(1800),
                guards: orchestrator.guards.clone(),
                session_tools: session_tools.clone(),
                memory: Default::default(),
                spawn_queue: orchestrator.spawn_queue.clone(),
                routing_queue_horizon: orchestrator.routing.queue_horizon,
                machines,
                enroll: Default::default(),
                attachments,
                blobs,
                manifest,
                auth,
                dictation,
                dictation_timers,
                passwords: test_passwords(),
                deployment: Default::default(),
                release_check: std::sync::Arc::new(crate::updates::Checker::new(
                    pool.clone(),
                    &Default::default(),
                    Default::default(),
                )),
                model_benchmarks: Default::default(),
                shutdown: root.clone(),
            });
            (
                Some(listener.local_addr().expect("test http address")),
                Some(app),
                Some(listener),
            )
        }
        None => (None, None, None),
    };
    let http_app = app.clone();
    let root_for_http = root.clone();
    let join = tokio::spawn(async move {
        let _manifest_dir = directory;
        let trigger = root.clone();
        tokio::spawn(async move {
            let _ = stop.await;
            trigger.cancel();
        });
        #[cfg(feature = "fault-injection")]
        let serve = grpc::serve_test_with_goaway;
        #[cfg(not(feature = "fault-injection"))]
        let serve = grpc::serve_with_listener;
        let grpc_root = root.clone();
        let grpc_serving = async move {
            let result = serve(state, listener, &cert, &key, root.clone().cancelled_owned()).await;
            grpc_root.cancel();
            result
        };
        let http_root = root_for_http;
        let http_serving = async move {
            if let (Some(app), Some(listener)) = (http_app, http_listener) {
                crate::http::serve(app, listener, http_root.clone().cancelled_owned())
                    .await
                    .expect("test http server");
                http_root.cancel();
            }
        };
        let (result, ()) = tokio::join!(grpc_serving, http_serving);
        background.stop().await.expect("test background services");
        result
    });
    TestHub {
        #[cfg(feature = "fault-injection")]
        faults,
        addr,
        http_addr,
        app,
        pki,
        installation,
        registry,
        dispatcher,
        shutdown,
        join,
        limits_report_completions,
    }
}

pub mod tls {
    use rcgen::{BasicConstraints, CertificateParams, CertifiedIssuer, IsCa, KeyPair};

    #[derive(Clone)]
    pub struct TestPki {
        pub ca_pem: String,
        pub server_cert_pem: String,
        pub server_key_pem: String,
    }

    pub fn test_pki() -> TestPki {
        let mut params = CertificateParams::new(Vec::new()).expect("CA parameters");
        params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        let ca = CertifiedIssuer::self_signed(params, KeyPair::generate().expect("CA key"))
            .expect("CA certificate");
        let key = KeyPair::generate().expect("server key");
        let cert = CertificateParams::new(vec!["localhost".into()])
            .expect("server parameters")
            .signed_by(&key, &ca)
            .expect("server certificate");
        TestPki {
            ca_pem: ca.pem(),
            server_cert_pem: cert.pem(),
            server_key_pem: key.serialize_pem(),
        }
    }
}

/// Сеанс машины только в Registry, без gRPC: команды вниз читаются из `commands`.
pub struct FakeSession {
    pub commands: tokio::sync::mpsc::Receiver<canterlot_proto::worker::v1::ControlDown>,
    pub lease: FakeLease,
}

/// Пока жива, машина остаётся в Registry.
pub struct FakeLease {
    _control: crate::session::ControlLease,
    _data: Option<crate::session::DataLease>,
}

/// `data = false` оставляет машину `degraded`; часы машины совпадают с часами хаба.
pub fn fake_session(
    registry: &crate::session::Registry,
    machine_id: Uuid,
    capabilities: &[&str],
    data: bool,
) -> FakeSession {
    let connection = Uuid::now_v7();
    let (control, commands) = registry
        .register(machine_id, connection, Vec::new())
        .expect("free test machine slot");
    registry.mark_testkit_legacy_db_fallback(machine_id, connection);
    let capabilities: Vec<String> = capabilities.iter().map(|c| (*c).to_owned()).collect();
    assert!(registry.accept_control(&control, &capabilities).is_some());
    let data = data.then(|| {
        registry
            .attach_data(machine_id, connection, &[])
            .expect("test data lease")
    });
    let now = chrono::Utc::now();
    registry.observe_clock(machine_id, now.timestamp_millis() as u64, now);
    FakeSession {
        commands,
        lease: FakeLease {
            _control: control,
            _data: data,
        },
    }
}

pub struct Seed {
    pub owner_id: Uuid,
    pub machine_id: Uuid,
    pub conversation_id: Uuid,
}

impl Seed {
    pub fn credential_digest(&self) -> Vec<u8> {
        use sha2::{Digest, Sha256};
        Sha256::digest(self.machine_id.as_bytes()).to_vec()
    }
}

pub async fn seed(pool: &PgPool) -> Seed {
    let owner_id = Uuid::now_v7();
    let machine_id = Uuid::now_v7();
    sqlx::query("insert into owners (id) values ($1)")
        .bind(owner_id)
        .execute(pool)
        .await
        .expect("seed owner");
    sqlx::query("insert into machines (id, owner_id, name) values ($1, $2, 'synthetic')")
        .bind(machine_id)
        .bind(owner_id)
        .execute(pool)
        .await
        .expect("seed machine");
    use sha2::{Digest, Sha256};
    sqlx::query("insert into machine_credentials (machine_id, token_sha256) values ($1, $2)")
        .bind(machine_id)
        .bind(Sha256::digest(machine_id.as_bytes()).as_slice())
        .execute(pool)
        .await
        .expect("seed credential");
    let conversation_id = seed_conversation(pool, owner_id, machine_id).await;
    Seed {
        owner_id,
        machine_id,
        conversation_id,
    }
}

/// Харнесс провайдера в каталоге машины: лимиты провайдера без него клиентам не показываются.
pub async fn offer_provider(pool: &PgPool, machine_id: Uuid, provider: &str) {
    sqlx::query(
        "insert into machine_harnesses(machine_id,harness,provider,title) values($1,$2,$2,$2) on conflict do nothing",
    )
    .bind(machine_id)
    .bind(provider)
    .execute(pool)
    .await
    .expect("seed harness");
}

pub async fn seed_conversation(pool: &PgPool, owner_id: Uuid, machine_id: Uuid) -> Uuid {
    let conversation_id = Uuid::now_v7();
    let mut transaction = crate::db::begin(pool)
        .await
        .expect("begin seed conversation");
    sqlx::query(
        "insert into conversations (id, owner_id, machine_id, harness, workdir)
         values ($1, $2, $3, 'synthetic', '/tmp/w')",
    )
    .bind(conversation_id)
    .bind(owner_id)
    .bind(machine_id)
    .execute(&mut *transaction)
    .await
    .expect("seed conversation");
    sqlx::query("insert into queue_state (conversation_id, hold_reasons) values ($1, $2)")
        .bind(conversation_id)
        .bind(Json([HoldReason::NoLiveExecution]))
        .execute(&mut *transaction)
        .await
        .expect("seed queue state");
    // Разговоры без домена агентам друг другу не видны, поэтому посев даёт домен `work`, как
    // у обычного рабочего разговора. Схемы до появления домена (тесты миграций) его не знают.
    let has_domain: bool = sqlx::query_scalar(
        "select exists(select 1 from information_schema.columns
          where table_schema=current_schema() and table_name='conversations'
            and column_name='memory_domain')",
    )
    .fetch_one(&mut *transaction)
    .await
    .expect("probe memory_domain column");
    if has_domain {
        sqlx::query("update conversations set memory_domain='work' where id=$1")
            .bind(conversation_id)
            .execute(&mut *transaction)
            .await
            .expect("seed memory domain");
    }
    transaction
        .commit()
        .await
        .expect("commit seed conversation");
    conversation_id
}

/// Записать за последним исполнением разговора принятый агентом ввод.
pub async fn seed_recorded_turn(pool: &PgPool, conversation_id: Uuid) {
    let (owner_id, machine_id, execution_id, generation): (Uuid, Uuid, Uuid, i64) = sqlx::query_as(
        "select c.owner_id, c.machine_id, e.id, e.generation
             from conversations c join executions e on e.conversation_id = c.id
             where c.id = $1 order by e.generation desc limit 1",
    )
    .bind(conversation_id)
    .fetch_one(pool)
    .await
    .expect("seed recorded turn: execution");
    let command_id = Uuid::now_v7();
    sqlx::query(
        "insert into commands (id, machine_id, conversation_id, execution_id,
                               execution_generation, kind, payload, delivery_state)
         values ($1, $2, $3, $4, $5, 'deliver_input', '{}', 'completed')",
    )
    .bind(command_id)
    .bind(machine_id)
    .bind(conversation_id)
    .bind(execution_id)
    .bind(generation)
    .execute(pool)
    .await
    .expect("seed recorded turn: command");
    sqlx::query(
        "insert into inputs (id, conversation_id, owner_id, input_seq, idempotency_key,
                             content, state, command_id, received_at)
         select $1, $2, $3, coalesce(max(input_seq), 0) + 1, $4, '[]', 'accepted', $5,
                clock_timestamp()
         from inputs where conversation_id = $2",
    )
    .bind(Uuid::now_v7())
    .bind(conversation_id)
    .bind(owner_id)
    .bind(Uuid::now_v7().to_string())
    .bind(command_id)
    .execute(pool)
    .await
    .expect("seed recorded turn: input");
}

pub async fn seed_catalog(pool: &PgPool, machine_id: Uuid) {
    let owner: Uuid = sqlx::query_scalar("select owner_id from machines where id=$1")
        .bind(machine_id)
        .fetch_one(pool)
        .await
        .expect("catalog machine");
    let report = canterlot_proto::worker::v1::MachineReport {
        worker_version: "test".into(),
        allowed_roots: vec!["/tmp".into()],
        containment: "process_group".into(),
        os: "linux".into(),
        max_attachment_bytes: canterlot_proto::limits::MAX_ATTACHMENT_BYTES,
        max_attachments_per_input: canterlot_proto::limits::MAX_ATTACHMENTS_PER_INPUT as u32,
        harnesses: vec![canterlot_proto::worker::v1::HarnessInfo {
            harness: "synthetic".into(),
            provider: "claude".into(),
            title: "Тестовый".into(),
            images: true,
            settings_midsession: true,
            settings_midsession_effort: Some(true),
            permission_modes: vec!["bypass".into()],
            models: ["synthetic-small", "synthetic-large"]
                .into_iter()
                .map(|id| canterlot_proto::worker::v1::ModelInfo {
                    id: id.into(),
                    title: "Тестовая модель".into(),
                    efforts: vec!["low".into(), "high".into()],
                    ..Default::default()
                })
                .collect(),
            ..Default::default()
        }],
        home_dir: String::new(),
        worktree_root: String::new(),
        memory_work_roots: vec![],
        jobs_max_running: 0,
        missing_clis: vec![],

        go_declarations: None,
        go_native_catalog: None,
    };
    crate::machine_info::apply_report(pool, owner, machine_id, &report, Uuid::now_v7())
        .await
        .expect("seed catalog");
}

use axum::{
    Router,
    body::{Body, Bytes},
    extract::ConnectInfo,
    http::{HeaderMap, HeaderName, HeaderValue, Request, StatusCode},
};
pub use axum::{body::Body as RequestBody, http::Method};
use serde::de::DeserializeOwned;
use serde_json::Value;

pub struct TestResponse {
    pub status: StatusCode,
    pub headers: HeaderMap,
    pub body: Bytes,
}

impl TestResponse {
    pub fn json<T: DeserializeOwned>(&self) -> T {
        serde_json::from_slice(&self.body).expect("response body is JSON")
    }
}

#[derive(Clone)]
enum Target {
    InProcess {
        router: Router,
        peer: Option<std::net::SocketAddr>,
    },
    Socket {
        addr: std::net::SocketAddr,
        source: Option<std::net::IpAddr>,
    },
}

/// HTTP-клиент для тестов: напрямую в роутер (адрес собеседника задаётся) или по настоящему сокету
/// (исходный адрес можно выбрать из 127.0.0.0/8).
#[derive(Clone)]
pub struct TestClient {
    target: Target,
    headers: Vec<(HeaderName, HeaderValue)>,
}

impl TestClient {
    pub fn in_process(router: Router) -> Self {
        Self {
            target: Target::InProcess {
                router,
                peer: Some("127.0.0.1:40000".parse().expect("test peer")),
            },
            headers: Vec::new(),
        }
    }

    pub async fn over_socket(addr: std::net::SocketAddr) -> Self {
        Self {
            target: Target::Socket { addr, source: None },
            headers: Vec::new(),
        }
    }

    /// Добавляет заголовок; повторное имя даёт второе значение, а не замену.
    pub fn with_header(mut self, name: &str, value: &str) -> Self {
        self.headers.push((
            HeaderName::from_bytes(name.as_bytes()).expect("test header name"),
            HeaderValue::from_bytes(value.as_bytes()).expect("test header value"),
        ));
        self
    }

    /// Запрос владельца: cookie заранее заведённого сеанса, Origin и CSRF-заголовок.
    pub fn as_owner(self) -> Self {
        self.with_session(TEST_SESSION_TOKEN)
            .with_header("Origin", TEST_ORIGIN)
            .with_header("X-Canterlot-Client", "1")
    }

    /// Cookie сеанса с заданным токеном.
    pub fn with_session(self, token: &str) -> Self {
        self.with_header(
            "Cookie",
            &format!("{}={token}", crate::owner_auth::SESSION_COOKIE),
        )
    }

    /// Без заголовков с этим именем (например, чтобы сменить cookie владельца).
    pub fn without_header(mut self, name: &str) -> Self {
        self.headers
            .retain(|(header, _)| !header.as_str().eq_ignore_ascii_case(name));
        self
    }

    /// Адрес собеседника для запросов напрямую в роутер.
    pub fn with_peer(mut self, peer: std::net::SocketAddr) -> Self {
        if let Target::InProcess { peer: slot, .. } = &mut self.target {
            *slot = Some(peer);
        }
        self
    }

    /// Запрос без `ConnectInfo`, как при неверной сборке сервера.
    pub fn without_peer(mut self) -> Self {
        if let Target::InProcess { peer: slot, .. } = &mut self.target {
            *slot = None;
        }
        self
    }

    /// Исходный адрес сокета клиента.
    pub fn from_source(mut self, source: std::net::IpAddr) -> Self {
        if let Target::Socket { source: slot, .. } = &mut self.target {
            *slot = Some(source);
        }
        self
    }

    pub async fn send(
        &self,
        method: Method,
        path: &str,
        key: Option<&str>,
        body: Option<Value>,
    ) -> TestResponse {
        let bytes = body.map(|body| serde_json::to_vec(&body).expect("test body"));
        self.send_with(method, path, key, bytes).await
    }

    /// Тело как есть, с типом `application/json`.
    pub async fn send_raw(
        &self,
        method: Method,
        path: &str,
        key: Option<&str>,
        body: Vec<u8>,
    ) -> TestResponse {
        self.send_with(method, path, key, Some(body)).await
    }

    async fn send_with(
        &self,
        method: Method,
        path: &str,
        key: Option<&str>,
        body: Option<Vec<u8>>,
    ) -> TestResponse {
        let mut builder = Request::builder().method(method).uri(path);
        for (name, value) in &self.headers {
            builder = builder.header(name, value);
        }
        if let Some(key) = key {
            builder = builder.header(
                "idempotency-key",
                HeaderValue::from_bytes(key.as_bytes()).expect("test key"),
            );
        }
        let payload = match body {
            Some(bytes) => {
                builder = builder.header("content-type", "application/json");
                Body::from(bytes)
            }
            None => Body::empty(),
        };
        self.dispatch(builder.body(payload).expect("test request"), path)
            .await
    }

    /// Произвольное тело (например, поток для загрузки вложения) и дополнительные заголовки.
    pub async fn send_body(
        &self,
        method: Method,
        path: &str,
        headers: &[(&str, String)],
        body: Body,
    ) -> TestResponse {
        let mut builder = Request::builder().method(method).uri(path);
        for (name, value) in &self.headers {
            builder = builder.header(name, value);
        }
        for (name, value) in headers {
            builder = builder.header(
                HeaderName::from_bytes(name.as_bytes()).expect("test header name"),
                HeaderValue::from_str(value).expect("test header value"),
            );
        }
        self.dispatch(builder.body(body).expect("test request"), path)
            .await
    }

    async fn dispatch(&self, mut request: Request<Body>, path: &str) -> TestResponse {
        match &self.target {
            Target::InProcess { router, peer } => {
                use tower::ServiceExt;
                if let Some(peer) = peer {
                    request.extensions_mut().insert(ConnectInfo(*peer));
                }
                let response = router
                    .clone()
                    .oneshot(request)
                    .await
                    .expect("infallible router");
                let (parts, body) = response.into_parts();
                TestResponse {
                    status: parts.status,
                    headers: parts.headers,
                    body: axum::body::to_bytes(body, usize::MAX)
                        .await
                        .expect("response body"),
                }
            }
            Target::Socket { addr, source } => {
                use http_body_util::BodyExt;
                use hyper_util::{
                    client::legacy::{Client, connect::HttpConnector},
                    rt::TokioExecutor,
                };
                let mut connector = HttpConnector::new();
                connector.set_local_address(*source);
                let client: Client<_, Body> = Client::builder(TokioExecutor::new())
                    .pool_max_idle_per_host(0)
                    .build(connector);
                let (mut parts, body) = request.into_parts();
                parts.uri = format!("http://{addr}{path}").parse().expect("test uri");
                parts
                    .headers
                    .entry("host")
                    .or_insert(HeaderValue::from_str(&addr.to_string()).expect("test host"));
                let response = client
                    .request(Request::from_parts(parts, body))
                    .await
                    .expect("test socket request");
                let (parts, body) = response.into_parts();
                TestResponse {
                    status: parts.status,
                    headers: parts.headers,
                    body: body.collect().await.expect("response body").to_bytes(),
                }
            }
        }
    }
}

pub struct TestWs {
    pub stream: tokio_tungstenite::WebSocketStream<tokio::net::TcpStream>,
    pub close_code: Option<u16>,
}
impl TestWs {
    /// `session`: токен сеанса для cookie (`TEST_SESSION_TOKEN` у владельца).
    pub async fn connect(
        addr: std::net::SocketAddr,
        origin: &str,
        session: Option<&str>,
    ) -> Result<Self, tokio_tungstenite::tungstenite::Error> {
        use tokio_tungstenite::tungstenite::client::IntoClientRequest;
        let mut request = format!("ws://{addr}/api/v1/ws").into_client_request()?;
        request.headers_mut().insert("origin", origin.parse()?);
        request
            .headers_mut()
            .insert("sec-websocket-protocol", "canterlot.v1".parse()?);
        if let Some(token) = session {
            request.headers_mut().insert(
                "cookie",
                format!("{}={token}", crate::owner_auth::SESSION_COOKIE).parse()?,
            );
        }
        let socket = tokio::net::TcpStream::connect(addr).await?;
        let (stream, response) = tokio_tungstenite::client_async(request, socket).await?;
        assert_eq!(response.headers()["sec-websocket-protocol"], "canterlot.v1");
        assert_eq!(response.headers()["cache-control"], "no-store");
        assert!(response.headers().contains_key("x-server-time-ms"));
        Ok(Self {
            stream,
            close_code: None,
        })
    }
    pub async fn send(&mut self, value: Value) {
        use futures_util::SinkExt;
        assert!(
            self.stream
                .send(tokio_tungstenite::tungstenite::Message::Text(
                    value.to_string().into()
                ))
                .await
                .is_ok(),
            "WS send"
        );
    }
    pub async fn next(&mut self, timeout: std::time::Duration) -> Option<Value> {
        use futures_util::{SinkExt, StreamExt};
        use tokio_tungstenite::tungstenite::Message;
        tokio::time::timeout(timeout, async {
            loop {
                match self.stream.next().await {
                    Some(Ok(Message::Text(text))) => return serde_json::from_str(&text).ok(),
                    Some(Ok(Message::Close(frame))) => {
                        self.close_code = frame.map(|f| f.code.into());
                        let _ = self.stream.flush().await;
                        return None;
                    }
                    Some(Ok(Message::Ping(_))) => {
                        let _ = self.stream.flush().await;
                    }
                    Some(Ok(_)) => {}
                    _ => return None,
                }
            }
        })
        .await
        .ok()
        .flatten()
    }
    pub async fn close(mut self) {
        let _ = self.stream.close(None).await;
    }
}

/// Начать пробу готовности только для точного сохранённого головного ввода.
/// Проверка под замками идёт в транзакции, которая всегда откатывается до
/// ожидания ответа воркера.
pub async fn start_persisted_native_input_probe(
    pool: &sqlx::PgPool,
    registry: &crate::session::Registry,
    control: crate::go_native_approval::ExecutionControl,
    key: crate::go_native_approval::reservation::OperationKey<'_>,
    credential: &[u8],
    release: canterlot_proto::release::ReleaseGates,
    limits: &crate::config::LimitsConfig,
) -> Result<Option<crate::session::PendingPersistedInputProbe>, crate::session::NativeGrantError> {
    let binding = {
        let mut tx = crate::db::begin(pool).await?;
        let result =
            crate::go_native_approval::lifecycle::grant::load_persisted_input_probe_binding_in_tx(
                &mut tx, registry, control, key, limits,
            )
            .await;
        let rolled_back = tx.rollback().await;
        let binding = result?;
        rolled_back?;
        binding
    };
    let Some((binding, deadline)) = binding else {
        return Ok(None);
    };
    Ok(Some(registry.start_persisted_input_probe(
        release, binding, credential, deadline,
    )?))
}

pub use crate::session::{
    GrantFence, InputObservationCurrency, NativeGrantError, NativeInputObserver,
    PendingInputObservation, PendingPersistedInputProbe, PersistedInputGrant,
    PersistedInputReadinessTicket, ProvisionalInputObservation, RecordedInputObservation,
};

// Устойчивый резерв проверяется без подключения производственного отправителя.
pub use crate::go_native_approval::authority::{
    DelegationChange, DelegationState, OperationAuthority,
    grant_in_tx as grant_native_delegation_in_tx, read_in_tx as read_native_delegation_in_tx,
    revoke_in_tx as revoke_native_delegation_in_tx,
};
pub use crate::go_native_approval::reservation::{
    OperationKey as NativeOperationKey, Reservation as NativeReservation,
    ReservationError as NativeReservationError, reserve_in_tx as reserve_native_in_tx,
    revalidate_authority_in_tx as revalidate_native_authority_in_tx,
};

pub use crate::go_native_approval::reservation::issuance::{
    ReservedEligibility, TransferIntentResult,
    check_reserved_eligibility_in_tx as check_native_reserved_eligibility_in_tx,
    record_transfer_intent_in_tx as record_native_transfer_intent_in_tx,
};

pub use crate::go_native_approval::journal::applied_history::{
    AppliedHistory, AppliedHistoryRequest, applied_history_in_tx,
};
pub use crate::go_native_approval::journal::established_in_tx as native_start_established_in_tx;
pub use crate::go_native_approval::start::{
    NativeStartError, NativeStartRequest, NativeStartTicket, reserve as reserve_native_start,
};

pub use crate::go_native_approval::lifecycle::{
    NativeInputError, NativeInputOutcome, NativeInputRequest, NativeIssueOutcome,
    materialize_native_input_issue_in_tx, submit_native_input_in_tx,
};

/// Для проверки общего выбора до подключения потребителя делегатов.
/// Транзакция не выдаёт команды и не сохраняет результат.
pub async fn native_auto_delegate_grants(
    pool: &PgPool,
    registry: &crate::session::Registry,
    scope: crate::go_native_approval::Scope,
    model: &str,
    harness: &str,
    effort: &str,
) -> Result<Option<(Uuid, Uuid)>, crate::go_native_approval::ApprovalError> {
    use crate::go_native_approval::auto;
    let mut tx = crate::db::begin(pool).await?;
    let request = auto::Request {
        scope,
        delegate: true,
        model,
        workdir: "/tmp/synthetic",
        level: None,
        required_effort: Some(effort),
        expected_minutes: 35,
        route_revisions: Some((1, 1)),
        candidates: &[auto::Candidate {
            profile: None,
            index: 0,
            harness,
            effort: Some(effort),
            mode: "bypass",
        }],
    };
    let choice = auto::select_in_tx(&mut tx, registry, request, &Default::default()).await?;
    tx.rollback().await?;
    Ok(choice
        .ok()
        .and_then(|c| c.pin.delegation.map(|id| (c.pin.grant, id))))
}
