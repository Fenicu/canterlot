use std::{
    future::Future,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use axum::{
    Router,
    extract::DefaultBodyLimit,
    http::HeaderName,
    middleware::{from_fn, from_fn_with_state},
};
use canterlot_proto::release::ReleaseGates;
use tokio::net::TcpListener;
use tokio_util::sync::CancellationToken;
use utoipa_axum::router::OpenApiRouter;

use crate::{
    attachments::BlobStore,
    config::{
        ActivityConfig, AttachmentsConfig, AuthConfig, DeploymentKind, DictationConfig,
        GuardsConfig, HttpConfig, LimitsConfig, MachinesConfig, SessionToolsConfig,
    },
    dispatcher::Dispatcher,
    installation::Installation,
    session::Registry,
};

pub mod agent_reminders;
pub mod alarms;
pub mod attachments;
pub mod auth;
pub mod bookmarks;
pub mod claude_auto_memory;
pub mod cloud;
mod connection;
pub mod continuations;
pub mod conversations;
pub mod crunch;
pub mod dictation;
pub mod drafts;
pub mod enroll;
pub mod error;
pub mod extract;
pub mod go_accounts;
mod go_native_start;
pub mod groups;
pub mod health;
pub mod hibernate;
pub mod history;
pub mod hub_release;
pub mod inline_suggestion;
pub mod instructions;
pub mod jobs;
pub mod layers;
pub mod limit_display;
pub mod limit_settings;
pub mod limit_sources;
pub mod limits;
pub mod machines;
pub mod maintenance;
pub mod media;
pub mod memory;
pub mod message_snippets;
pub mod model_benchmarks;
pub mod model_usage;
pub mod nudge;
pub mod openapi;
pub mod opencode_catalog;
pub mod opencode_login;
pub mod plan;
pub mod presence;
pub mod presets;
pub mod preview;
pub mod prompt_suggestions;
pub mod provider_billing;
pub mod range;
pub mod routing;
pub mod scheduled;
pub mod schedules;
pub mod search;
pub mod secrets;
pub mod session_catalog;
pub mod session_tools;
pub mod signin;
pub mod signin_passkeys;
pub mod signin_qr;
pub mod snapshot;
pub mod spawn_queue;
pub mod suggestion_consent;
pub mod updates;
pub mod ws;

pub use crate::attachments::UPLOAD_CHUNK_BYTES;

const SHUTDOWN_GRACE: Duration = Duration::from_secs(10);
const MIN_PROXY_SECRET_BYTES: usize = 32;

/// Совпадение `If-None-Match` со слабым сравнением: `*` или тот же opaque-tag после снятия `W/`.
pub fn etag_matches(headers: &axum::http::HeaderMap, etag: &str) -> bool {
    use axum::http::header::IF_NONE_MATCH;
    headers.get_all(IF_NONE_MATCH).iter().any(|value| {
        let Ok(value) = value.to_str() else {
            return false;
        };
        value.split(',').any(|tag| {
            let tag = tag.trim();
            if tag == "*" {
                return true;
            }
            tag.trim_prefix("W/").trim() == etag
        })
    })
}

pub struct AppDeps {
    pub pool: sqlx::PgPool,
    pub registry: Registry,
    pub installation: Installation,
    pub dispatcher: Dispatcher,
    pub scheduler: crate::scheduler::Scheduler,
    /// Служба облачных окон: бюджеты и карточки предложений; `None`, когда облако выключено.
    pub cloud: Option<std::sync::Arc<crate::cloud::service::CloudService>>,
    pub http: HttpConfig,
    pub proxy_secret: Option<Vec<u8>>,
    pub limits: LimitsConfig,
    pub activity: ActivityConfig,
    /// Выключатель `[orchestrator.nudge]`: обновление проекции при отметке прочитанного.
    pub nudge_enabled: bool,
    /// Открытые у владельца чаты: откладывают пуши, пока прочтение не догонит событие.
    pub presence: crate::presence::Presence,
    /// `[orchestrator.routing] enabled`: выбор исполнителя новой сессии по политике.
    pub routing_enabled: bool,
    /// Свежесть показаний лимитов для предпросмотра маршрута.
    pub routing_stale: std::time::Duration,
    /// Пороги стража машины перед запуском.
    pub guards: GuardsConfig,
    /// Пределы межсессионных инструментов: пуск из очереди владельцем.
    pub session_tools: SessionToolsConfig,
    /// `[memory]`: пределы общей памяти для API владельца.
    pub memory: crate::config::MemoryConfig,
    /// Очередь запусков: срок элемента и пауза повтора.
    pub spawn_queue: crate::config::SpawnQueueConfig,
    /// Горизонт ожидания лимита для маршрута.
    pub routing_queue_horizon: Duration,
    pub machines: MachinesConfig,
    /// Коды привязки машин: CA, адрес gRPC и ссылка на `install.sh`.
    pub enroll: crate::enroll::EnrollSettings,
    pub attachments: AttachmentsConfig,
    pub blobs: Arc<dyn BlobStore>,
    pub manifest: PathBuf,
    /// `[auth]` после подстановки значений по умолчанию.
    pub auth: AuthConfig,
    /// `[dictation]`: живая диктовка через службу распознавания речи.
    pub dictation: DictationConfig,
    /// Сроки диктовки: контрактные умолчания, в тестах короче.
    pub dictation_timers: crate::dictation::Timers,
    /// Хеширование паролей: боевые параметры argon2, в тестах дешёвые.
    pub passwords: crate::owner_auth::password::Passwords,
    /// `[deployment] kind`: чем поставлен хаб.
    pub deployment: DeploymentKind,
    /// Проверка новых выпусков: последний известный и ручной запуск.
    pub release_check: Arc<crate::updates::Checker>,
    /// Ручка к циклу обновления справочных данных Artificial Analysis.
    pub model_benchmarks: crate::model_benchmarks::Handle,
    pub shutdown: CancellationToken,
}

#[derive(Clone)]
pub struct AppState {
    pub pool: sqlx::PgPool,
    pub registry: Registry,
    pub installation: Installation,
    pub dispatcher: Dispatcher,
    pub scheduler: crate::scheduler::Scheduler,
    pub cloud: Option<std::sync::Arc<crate::cloud::service::CloudService>>,
    pub http: Arc<HttpConfig>,
    pub proxy_secret: Option<Arc<Vec<u8>>>,
    /// Выпускные рубильники: только чтение кода, настройки их не меняют.
    pub release: ReleaseGates,
    pub limits: Arc<LimitsConfig>,
    pub activity: Arc<ActivityConfig>,
    pub nudge_enabled: bool,
    pub presence: crate::presence::Presence,
    pub routing_enabled: bool,
    pub routing_stale: std::time::Duration,
    pub guards: GuardsConfig,
    pub session_tools: SessionToolsConfig,
    pub memory: Arc<crate::config::MemoryConfig>,
    pub spawn_queue: crate::config::SpawnQueueConfig,
    pub routing_queue_horizon: Duration,
    pub machines: Arc<MachinesConfig>,
    pub enroll: Arc<crate::enroll::EnrollSettings>,
    pub attachments: Arc<AttachmentsConfig>,
    pub blobs: Arc<dyn BlobStore>,
    /// Тела загрузок вложений одновременно в обработке: не больше `max_concurrent_uploads`.
    pub upload_slots: Arc<tokio::sync::Semaphore>,
    pub manifest: Arc<PathBuf>,
    /// Заголовок старого прокси: его приход помечается `X-Canterlot-Proxy-Leak`.
    pub user_header: HeaderName,
    pub auth: Arc<AuthConfig>,
    pub dictation: Arc<DictationConfig>,
    pub dictation_timers: Arc<crate::dictation::Timers>,
    pub dictation_state: Arc<crate::dictation::State>,
    pub deployment: DeploymentKind,
    pub passwords: crate::owner_auth::password::Passwords,
    /// Проверка новых выпусков: последний известный и ручной запуск.
    pub release_check: Arc<crate::updates::Checker>,
    /// Ручка к циклу обновления справочных данных Artificial Analysis.
    pub model_benchmarks: crate::model_benchmarks::Handle,
    /// Место по IP из `[auth.geoip].path`; файл перечитывается при смене.
    pub geo: Arc<crate::owner_auth::geo::Geo>,
    /// Проверяющая сторона WebAuthn из `[auth]`; `None`, если origin для неё не годится.
    pub webauthn: Option<Arc<webauthn_rs::Webauthn>>,
    /// Одновременные долгие опросы входа по QR в этом процессе: всего и на корзину адресов.
    pub qr_polls: crate::owner_auth::qr::PollSlots,
    pub ws_tasks: tokio_util::task::TaskTracker,
    #[cfg(feature = "fault-injection")]
    pub ws_faults: crate::fault_injection::Faults,
    #[cfg(feature = "fault-injection")]
    pub auth_faults: crate::fault_injection::Faults,
    pub shutdown: CancellationToken,
}

impl AppState {
    pub fn new(deps: AppDeps) -> Self {
        deps.registry
            .set_metrics_stale_after(deps.machines.metrics_stale_after);
        let user_header = deps.http.leak_header();
        Self {
            pool: deps.pool,
            registry: deps.registry,
            installation: deps.installation,
            dispatcher: deps.dispatcher,
            scheduler: deps.scheduler,
            cloud: deps.cloud,
            http: Arc::new(deps.http),
            proxy_secret: deps.proxy_secret.map(Arc::new),
            release: ReleaseGates::RELEASE,
            limits: Arc::new(deps.limits),
            activity: Arc::new(deps.activity),
            nudge_enabled: deps.nudge_enabled,
            presence: deps.presence,
            routing_enabled: deps.routing_enabled,
            routing_stale: deps.routing_stale,
            guards: deps.guards,
            session_tools: deps.session_tools,
            memory: Arc::new(deps.memory),
            spawn_queue: deps.spawn_queue,
            routing_queue_horizon: deps.routing_queue_horizon,
            machines: Arc::new(deps.machines),
            enroll: Arc::new(deps.enroll),
            upload_slots: Arc::new(tokio::sync::Semaphore::new(
                deps.attachments.max_concurrent_uploads.max(1),
            )),
            attachments: Arc::new(deps.attachments),
            blobs: deps.blobs,
            manifest: Arc::new(deps.manifest),
            user_header,
            geo: Arc::new(crate::owner_auth::geo::Geo::open(&deps.auth.geoip.path)),
            webauthn: signin_passkeys::relying_party(&deps.auth),
            qr_polls: Default::default(),
            auth: Arc::new(deps.auth),
            dictation: Arc::new(deps.dictation),
            dictation_timers: Arc::new(deps.dictation_timers),
            dictation_state: Arc::new(crate::dictation::State::new()),
            deployment: deps.deployment,
            passwords: deps.passwords,
            release_check: deps.release_check,
            model_benchmarks: deps.model_benchmarks,
            ws_tasks: tokio_util::task::TaskTracker::new(),
            #[cfg(feature = "fault-injection")]
            ws_faults: Default::default(),
            #[cfg(feature = "fault-injection")]
            auth_faults: Default::default(),
            shutdown: deps.shutdown,
        }
    }

    /// Тестовый шов: только тесты, доказывающие положительный путь каталога.
    #[cfg(feature = "testkit")]
    pub fn with_project_skills_catalog_for_tests(mut self) -> Self {
        self.release = ReleaseGates::tests_with_project_skills_catalog();
        self
    }

    /// Тестовый шов положительного пути объявлений Go.
    #[cfg(feature = "testkit")]
    pub fn with_go_declarations_for_tests(mut self) -> Self {
        self.release = ReleaseGates::tests_with_go_declarations();
        self
    }

    /// Тестовый шов только прямого опроса Go, без объявлений.
    #[cfg(feature = "testkit")]
    pub fn with_go_usage_poll_for_tests(mut self) -> Self {
        self.release = ReleaseGates::tests_with_go_usage_poll();
        self
    }

    /// Тестовый шов совместного хаба: объявления и прямой опрос вместе.
    #[cfg(feature = "testkit")]
    pub fn with_go_declarations_and_usage_poll_for_tests(mut self) -> Self {
        self.release = ReleaseGates::tests_with_go_declarations_and_usage_poll();
        self
    }

    /// Тестовый шов: только тесты, доказывающие положительный путь
    /// именованного исполнения Go; объявления и прямой опрос выключены.
    #[cfg(feature = "testkit")]
    pub fn with_go_execution_for_tests(mut self) -> Self {
        self.release = ReleaseGates::tests_with_go_execution();
        self
    }

    /// Тестовый шов явно выключенных рубильников Go для отрицательных проверок.
    #[cfg(feature = "testkit")]
    pub fn with_go_off_for_tests(mut self) -> Self {
        self.release = ReleaseGates::tests_with_go_off();
        self
    }
}

/// Читает секрет прокси: пробелы и перевод строки по краям отбрасываются,
/// остаются видимые ASCII-символы длиной не менее 32 байт, чтобы заголовок мог его нести.
pub fn load_proxy_secret(path: &Path) -> Result<Vec<u8>, &'static str> {
    let bytes = std::fs::read(path).map_err(|_| "proxy_secret_file_error")?;
    let secret = bytes.trim_ascii();
    if secret.len() < MIN_PROXY_SECRET_BYTES || !secret.iter().all(|b| (0x21..=0x7e).contains(b)) {
        return Err("proxy_secret_invalid");
    }
    Ok(secret.to_vec())
}

/// Все маршруты, которые попадают и в роутер, и в документ OpenAPI; новые задачи сливают сюда свои.
pub fn api_routes() -> OpenApiRouter<AppState> {
    OpenApiRouter::new()
        .merge(health::routes())
        .merge(signin::routes())
        .merge(signin_qr::routes())
        .merge(signin_passkeys::routes())
        .merge(scheduled::routes())
        .merge(schedules::routes())
        .merge(alarms::routes())
        .merge(plan::routes())
        .merge(opencode_catalog::routes())
        .merge(opencode_login::routes())
        .merge(presence::routes())
        .merge(nudge::routes())
        .merge(routing::routes())
        .merge(search::routes())
        .merge(secrets::routes())
        .merge(conversations::routes())
        .merge(drafts::routes())
        .merge(bookmarks::routes())
        .merge(crunch::routes())
        .merge(groups::routes())
        .merge(presets::routes())
        .merge(message_snippets::routes())
        .merge(session_tools::routes())
        .merge(session_catalog::routes())
        .merge(spawn_queue::routes())
        .merge(suggestion_consent::routes())
        .merge(limit_settings::routes())
        .merge(limit_sources::routes())
        .merge(go_accounts::routes())
        .merge(go_native_start::routes())
        .merge(limit_display::routes())
        .merge(provider_billing::routes())
        .merge(prompt_suggestions::routes())
        .merge(continuations::routes())
        .merge(agent_reminders::routes())
        .merge(claude_auto_memory::routes())
        .merge(memory::routes())
        .merge(hibernate::routes())
        .merge(dictation::routes())
        .merge(machines::routes())
        .merge(model_benchmarks::routes())
        .merge(model_usage::routes())
        .merge(enroll::routes())
        .merge(jobs::routes())
        .merge(cloud::routes())
        .merge(updates::routes())
        .merge(hub_release::routes())
        .merge(limits::routes())
        .merge(maintenance::routes())
        .merge(snapshot::routes())
        .merge(history::routes())
        .merge(inline_suggestion::routes())
        .merge(instructions::routes())
        .merge(ws::routes())
        .merge(attachments::routes())
        .merge(media::routes())
}

pub fn router(state: AppState) -> Router {
    assemble(state, Router::new())
}

/// Точка расширения для тестов: пробные маршруты проходят через те же барьеры.
#[cfg(any(test, feature = "testkit"))]
pub fn router_with(state: AppState, extra: Router<AppState>) -> Router {
    assemble(state, extra)
}

fn assemble(state: AppState, extra: Router<AppState>) -> Router {
    Router::<AppState>::from(api_routes())
        .merge(extra)
        .method_not_allowed_fallback(layers::method_not_allowed)
        .fallback(layers::not_found)
        .layer(DefaultBodyLimit::max(state.http.max_json_body_bytes))
        .layer(from_fn_with_state(state.clone(), auth::identity_gate))
        .layer(from_fn_with_state(state.clone(), auth::csrf_gate))
        .layer(from_fn(auth::options_gate))
        .layer(from_fn(layers::panic_guard))
        .layer(from_fn(layers::response_headers))
        .layer(from_fn(layers::request_context))
        .with_state(state)
}

pub async fn serve(
    state: AppState,
    listener: TcpListener,
    shutdown: impl Future<Output = ()> + Send + 'static,
) -> std::io::Result<()> {
    let config = (*state.http).clone();
    let stopping = state.shutdown.clone();
    let drain = state.ws_tasks.clone();
    let tasks = state.ws_tasks.clone();
    let stop_after = stopping.clone();
    let result = serve_router(router(state), listener, config, async move {
        shutdown.await;
        stopping.cancel();
        drain.close();
        drain.wait().await;
    })
    .await;
    stop_after.cancel();
    tasks.close();
    tasks.wait().await;
    result
}

/// Обслуживает готовый роутер; адрес собеседника берётся из сокета (`ConnectInfo`).
/// После сигнала остановки открытые запросы получают `SHUTDOWN_GRACE`.
pub async fn serve_router(
    router: Router,
    listener: TcpListener,
    config: HttpConfig,
    shutdown: impl Future<Output = ()> + Send + 'static,
) -> std::io::Result<()> {
    connection::serve(router, listener, config, shutdown).await
}
