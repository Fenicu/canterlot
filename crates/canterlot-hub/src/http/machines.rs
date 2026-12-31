use super::{
    AppState,
    auth::{IdempotencyKey, Owner},
    error::{ApiError, ErrorCode, ErrorDetails},
    extract::{ApiJson, ApiPath, ApiQuery},
};
use crate::{conversations, idempotency, machine_info::MissingHarnessView};
use axum::{Json, extract::State};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sqlx::{PgConnection, Row};
use std::time::Duration;
use utoipa::{IntoParams, ToSchema};
use utoipa_axum::{router::OpenApiRouter, routes};
use uuid::Uuid;

mod diagnostics;
mod management;
pub use management::MachineManagement;

pub fn routes() -> OpenApiRouter<AppState> {
    OpenApiRouter::new()
        .routes(routes!(list))
        .routes(routes!(get))
        .routes(routes!(recent))
        .routes(routes!(suggest))
        .routes(routes!(claude_histories))
        .routes(routes!(owner_overview))
        .routes(routes!(owner_file))
        .routes(routes!(write_owner_file))
        .routes(routes!(mcp_servers))
        .routes(routes!(set_mcp_delegation))
        .routes(routes!(add_mcp_server))
        .routes(routes!(edit_mcp_server))
        .routes(routes!(remove_mcp_server))
        .routes(routes!(set_mcp_server_enabled))
        .routes(routes!(set_remote_work))
        .merge(diagnostics::routes())
        .merge(management::routes())
}

/// Выключатель удалённой работы: принимает ли машина делегатов и команды других машин.
#[derive(Deserialize, Serialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct RemoteWorkBody {
    pub accepts_remote_work: bool,
}

/// Меняет выключатель только владелец и только здесь: ни инструмент агента, ни
/// `settings_propose_*` до него не доходят. Строка машины берётся `for update`, и запуск
/// делегата, читающий её `for share`, после выключения новый удалённый запуск не проведёт.
#[utoipa::path(put,path="/api/v1/machines/{id}/remote-work",tag="machines",params(("id"=Uuid,Path),("Idempotency-Key"=String,Header)),request_body=RemoteWorkBody,responses((status=200,description="Выключатель удалённой работы сохранён",body=RemoteWorkBody),(status=404,description="Машины нет у владельца")))]
async fn set_remote_work(
    State(s): State<AppState>,
    o: Owner,
    IdempotencyKey(key): IdempotencyKey,
    ApiPath(id): ApiPath<Uuid>,
    ApiJson(body): ApiJson<RemoteWorkBody>,
) -> Result<Json<RemoteWorkBody>, ApiError> {
    let owner = o.owner_id;
    let accepts = body.accepts_remote_work;
    let outcome = idempotency::run_in_tx(
        &s.pool,
        owner,
        &key,
        "put_machine_remote_work",
        &(id, &body),
        None,
        move |conn| {
            Box::pin(async move {
                match crate::machines::set_accepts_remote_work(conn, owner, id, accepts).await? {
                    Some(accepts_remote_work) => Ok::<_, ApiError>(RemoteWorkBody {
                        accepts_remote_work,
                    }),
                    None => Err(ApiError::new(ErrorCode::MachineNotFound)),
                }
            })
        },
    )
    .await?;
    // Выключили: ожидающие удалённые задачи этой машины закрываются сразу, не дожидаясь
    // следующего места. Уже ушедшие на машину команды доходят: срез — коммит диспетчеризации.
    // Отдельной транзакцией после коммита выключателя: порядок блокировок тот же, что у
    // диспетчеризации (замок машины, строки задач, строка машины).
    if !outcome.value.accepts_remote_work {
        crate::inplace_jobs::sweep::dispatch_machine(&s.pool, id).await?;
    } else {
        // Включили (для раннера: пауза снята): ожидающие раннер задачи могут встать на него.
        crate::inplace_jobs::sweep::place_for_machine(&s.pool, &s.registry, id).await?;
    }
    Ok(Json(outcome.value))
}

/// Дольше воркера: его собственный срок 2 с, ответ о пустом списке ещё должен дойти.
const SUGGEST_WAIT: Duration = Duration::from_secs(3);
/// Чтение файла владельца: воркер читает с диска, срок с запасом.
const OWNER_WAIT: Duration = Duration::from_secs(5);
/// Предел содержимого инструкции; воркер проверяет его же.
const MAX_OWNER_WRITE_BYTES: usize = 256 * 1024;
/// Правка может запускать команду Claude Code: срок с запасом.
const MCP_CONFIG_WAIT: Duration = Duration::from_secs(30);
/// История читается с диска машины; срок с запасом к листингу каталогов.
const HISTORY_WAIT: Duration = Duration::from_secs(4);
#[derive(Serialize, ToSchema)]
pub struct MachineView {
    pub id: Uuid,
    pub management: MachineManagement,
    pub name: String,
    /// Обычная машина: `available`, `degraded` или `unavailable` по связи её воркера. Раннер
    /// (`role = "runner"`): `online`, `offline` или `unknown` по правилу доступности раннера
    /// (воркер подключён; `offline` только при отключённом воркере, подключённой несущей,
    /// свежем наблюдении и не меньше чем трёх неудачах подряд).
    pub availability: String,
    pub availability_since: Option<String>,
    /// `worker` (обычная машина) или `runner` (раннер, которого ведёт несущая машина).
    pub role: String,
    /// Несущая машина раннера; у обычной машины `null`.
    pub parent_machine_id: Option<Uuid>,
    /// Ранг размещения раннера: больше — предпочтительнее; у обычной машины 0.
    pub rank: i32,
    /// Метки раннера (например `build-host`, `kernel-6.12`); у обычной машины пусто.
    pub labels: Vec<String>,
    /// Машина помечена несущей раннеров (`canterlot-hub machine set-carrier`).
    pub is_carrier: bool,
    /// Раннер: когда несущая сделала последнее наблюдение его достижимости (возраст берётся
    /// от этого времени); `null` у обычной машины и пока наблюдений нет.
    pub observed_at: Option<String>,
    /// Раннер: время хаба, с которого он `offline`; `null`, пока он в другом состоянии, и у
    /// обычной машины. По нему этап C отсчитывает десять минут недоступности.
    pub offline_since: Option<String>,
    pub heartbeat_age_ms: Option<u64>,
    pub capabilities: Vec<String>,
    pub os: Option<String>,
    pub allowed_roots: Vec<String>,
    pub home_dir: Option<String>,
    pub worker_version: Option<String>,
    pub containment: Option<String>,
    pub limits_ok: bool,
    /// Принимает ли машина делегатов и команды сессий других машин; включает владелец.
    pub accepts_remote_work: bool,
    pub harnesses: Vec<HarnessView>,
    /// CLI, обещанные образом контейнера и не установленные (`cli_missing_v1`): ни сессий, ни
    /// маршрутов на них нет. Пусто у машины без контейнера и у старого воркера.
    pub missing_harnesses: Vec<MissingHarnessView>,
    /// Конец входа провайдера на этой машине: по строке на провайдера с известной датой.
    pub credentials: Vec<CredentialView>,
    #[schema(value_type=Option<MetricsView>)]
    pub metrics: Option<Value>,
    pub sessions: Vec<SessionView>,
    pub warnings: Vec<MachineWarning>,
    /// Последний отчёт сторожа машины; нет — воркер без `watchdog_v1` или отчёта ещё не было.
    pub watch: Option<crate::machine_watch::WatchView>,
    /// Очередь тяжёлых задач (`resource_lease_v1`); `null` без свежего состояния.
    pub lease: Option<crate::leases::LeaseStateView>,
}
#[derive(Serialize, ToSchema)]
pub struct HarnessView {
    pub id: String,
    pub title: String,
    pub provider: String,
    /// Учётная запись лимитов харнесса (`account` в worker.toml); `owner` по умолчанию.
    pub account: String,
    pub images: bool,
    pub settings_midsession: bool,
    pub settings_midsession_effort: bool,
    /// Поддерживает ли харнесс цели.
    pub goals: bool,
    #[schema(value_type=Vec<String>)]
    pub permission_modes: Value,
    #[schema(value_type=Vec<ModelView>)]
    pub models: Value,
    /// Установленная версия CLI; `null`, если воркер старше `cli_versions_v1`.
    pub installed_version: Option<String>,
    /// Последний выпуск из реестра npm; `null`, если он неизвестен.
    pub latest_version: Option<String>,
    /// Минимальная поддерживаемая версия из кода адаптера.
    pub min_version: Option<String>,
    /// Команда обновления для способа установки; хаб её не выполняет.
    pub update_command: Option<String>,
    /// Почему песочница харнесса не работает на машине (сейчас только Codex): код вроде
    /// `bwrap_namespace_denied`; `null`, если работает или воркер старый.
    pub sandbox_unavailable: Option<String>,
    /// Вход провайдера по пометке воркера: `ok` или `required`.
    pub auth: String,
    /// Почему вход потерян: `sso_required`, если вход идёт через SSO и код устройства не
    /// поможет; `null` — обычная потеря входа или вход в порядке.
    pub auth_reason: Option<String>,
    /// Команды и навыки, которые CLI может выполнить; пусто без `slash_catalog_v1`.
    #[schema(value_type=Vec<CatalogView>)]
    pub catalog: Value,
}
#[derive(Serialize, ToSchema)]
pub struct CredentialView {
    pub provider: String,
    /// Конец входа провайдера на машине.
    pub expires_at: String,
    /// Когда машина сообщила дату: по ней видно, что вход обновили.
    pub observed_at: String,
}

#[derive(Serialize, ToSchema)]
pub struct SessionView {
    pub conversation_id: Uuid,
    pub title: String,
    pub activity_state: String,
}
#[derive(Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum MachineWarning {
    DiskUsageHigh,
    MetricsStale,
    LimitsMismatch,
    CjJournalStopped,
    SjJournalStopped,
    /// Журнал запечатан: хранилище машины потеряло записи выше курсора хаба.
    CjJournalSealed,
    /// Журнал сессии запечатан: её события не доставляются, нужно решение владельца.
    SjJournalSealed,
    /// Открыт эпизод `mem_low`.
    MemoryLow,
    /// Свежий отчёт сторожа называет процессы, пережившие свои исполнения.
    ProcessesLeaked,
    /// В принятом каталоге OpenCode машины пропали все модели `opencode-go/`.
    OpencodeGoMissing,
}
#[derive(Serialize, ToSchema)]
pub struct Workdirs {
    pub workdirs: Vec<String>,
}
#[derive(Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
pub struct SuggestParams {
    pub path: String,
}
#[derive(Serialize, ToSchema)]
pub struct ClaudeHistoryView {
    pub id: String,
    pub modified_at_ms: u64,
    pub size: u64,
    pub preview: String,
}
#[derive(Serialize, ToSchema)]
pub struct ClaudeHistoryList {
    pub histories: Vec<ClaudeHistoryView>,
}
#[derive(Deserialize, IntoParams)]
#[serde(deny_unknown_fields)]
#[into_params(parameter_in = Query)]
pub struct HistoryParams {
    pub workdir: String,
}
#[utoipa::path(get,path="/api/v1/machines/{id}/claude-histories",tag="machines",params(("id"=Uuid,Path),HistoryParams),responses((status=200,description="Беседы Claude Code рабочего каталога, свежие первыми; пусто, если машина не ответила",body=ClaudeHistoryList)))]
async fn claude_histories(
    State(s): State<AppState>,
    o: Owner,
    ApiPath(id): ApiPath<Uuid>,
    ApiQuery(p): ApiQuery<HistoryParams>,
) -> Result<Json<ClaudeHistoryList>, ApiError> {
    let mut conn = s.pool.acquire().await?;
    require_owned(&mut conn, o.owner_id, id).await?;
    drop(conn);
    if p.workdir.len() > conversations::MAX_WORKDIR_BYTES {
        return Ok(Json(ClaudeHistoryList {
            histories: Vec::new(),
        }));
    }
    let histories = s
        .registry
        .claude_histories(id, &p.workdir, HISTORY_WAIT)
        .await
        .into_iter()
        .map(|item| ClaudeHistoryView {
            id: item.id,
            modified_at_ms: item.modified_at_ms,
            size: item.size,
            preview: item.preview,
        })
        .collect();
    Ok(Json(ClaudeHistoryList { histories }))
}

/// Только живой реестр знает возраст heartbeat и текущие возможности. Без него раннер `unknown`.
pub(crate) async fn load_stored(
    conn: &mut PgConnection,
    config: &crate::config::MachinesConfig,
    registry: Option<&crate::session::Registry>,
    owner: Uuid,
    id: Uuid,
) -> Result<MachineView, sqlx::Error> {
    let r = sqlx::query(management::MACHINE_WITH_ACCESS)
        .bind(id)
        .bind(owner)
        .fetch_optional(&mut *conn)
        .await?
        .ok_or(sqlx::Error::RowNotFound)?;
    let resolutions = crate::model_resolution::machine_resolutions(&mut *conn, id).await?;
    let benchmarks = crate::model_benchmarks::Snapshot::load(&mut *conn).await?;
    let harnesses =
        sqlx::query("select * from machine_harnesses where machine_id=$1 order by harness")
            .bind(id)
            .fetch_all(&mut *conn)
            .await?
            .into_iter()
            .map(|h| -> Result<HarnessView, sqlx::Error> {
                let harness: String = h.try_get("harness")?;
                let mut models: Value = h.try_get("models")?;
                for model in models.as_array_mut().into_iter().flatten() {
                    let alias = model["id"].as_str().unwrap_or_default().to_owned();
                    if let Some(resolved) = resolutions.get(&(harness.clone(), alias.clone())) {
                        model["resolved"] = json!(resolved);
                    }
                    let resolved = resolutions
                        .get(&(harness.clone(), alias.clone()))
                        .map(|resolved| resolved.model.as_str());
                    if let Some(view) = benchmarks
                        .slug_for(&alias, resolved)
                        .and_then(|slug| benchmarks.view(&slug))
                    {
                        model["benchmarks"] = serde_json::to_value(view)
                            .map_err(|error| sqlx::Error::Encode(Box::new(error)))?;
                    }
                }
                let version = |column: &str| -> Result<Option<String>, sqlx::Error> {
                    let text: String = h.try_get(column)?;
                    Ok((!text.is_empty()).then_some(text))
                };
                let marks: sqlx::types::Json<Vec<crate::machine_info::AuthMark>> =
                    h.try_get("auth_required")?;
                Ok(HarnessView {
                    id: harness,
                    title: h.try_get("title")?,
                    provider: h.try_get("provider")?,
                    account: h.try_get("account")?,
                    images: h.try_get("images")?,
                    settings_midsession: h.try_get("settings_midsession")?,
                    settings_midsession_effort: h.try_get("settings_midsession_effort")?,
                    goals: h.try_get("goals")?,
                    permission_modes: h.try_get("permission_modes")?,
                    models,
                    installed_version: version("installed_version")?,
                    latest_version: version("latest_version")?,
                    min_version: version("min_version")?,
                    update_command: version("update_command")?,
                    sandbox_unavailable: version("sandbox_unavailable")?,
                    auth: if marks.0.is_empty() {
                        "ok".into()
                    } else {
                        "required".into()
                    },
                    auth_reason: marks
                        .0
                        .iter()
                        .find(|mark| !mark.reason.is_empty())
                        .map(|mark| mark.reason.clone()),
                    catalog: h.try_get("catalog")?,
                })
            })
            .collect::<Result<_, _>>()?;

    let credentials = sqlx::query(
        "select provider,expires_at,observed_at from provider_credentials where machine_id=$1 order by provider",
    )
    .bind(id)
    .fetch_all(&mut *conn)
    .await?
    .into_iter()
    .map(|c| -> Result<CredentialView, sqlx::Error> {
        Ok(CredentialView {
            provider: c.try_get("provider")?,
            expires_at: conversations::time(c.try_get("expires_at")?),
            observed_at: conversations::time(c.try_get("observed_at")?),
        })
    })
    .collect::<Result<_, _>>()?;

    let sessions=sqlx::query("select c.id,c.title,coalesce(d.activity_state,'idle') activity_state from conversations c left join conversation_derived d on d.conversation_id=c.id where c.machine_id=$1 and c.owner_id=$2 and c.trashed_at is null and c.side_of is null order by c.id").bind(id).bind(owner).fetch_all(&mut *conn).await?.into_iter().map(|p|->Result<SessionView,sqlx::Error>{Ok(SessionView{conversation_id:p.try_get("id")?,title:p.try_get("title")?,activity_state:p.try_get("activity_state")?})}).collect::<Result<_,_>>()?;
    let metrics=sqlx::query("select to_jsonb(mm)-'machine_id'-'sample_link'-'invalidated' value, observed_at,received_at,invalidated from machine_metrics mm where machine_id=$1").bind(id).fetch_optional(&mut *conn).await?;
    let mut warnings = Vec::new();
    let metrics = if let Some(m) = metrics {
        let mut v: Value = m.try_get("value")?;
        let at: Option<DateTime<Utc>> = m.try_get("observed_at")?;
        let received: Option<DateTime<Utc>> = m.try_get("received_at")?;
        let at = crate::machine_info::trusted_observation(at, received, Utc::now());
        v["observed_at"] = json!(at.map(conversations::time));
        v["received_at"] = json!(received.map(conversations::time));
        let disk_low = v["disks"].as_array().is_some_and(|ds| {
            ds.iter().any(|d| {
                d["total_bytes"].as_u64().unwrap_or(0) > 0
                    && d["free_bytes"].as_u64().unwrap_or(u64::MAX) <= config.disk_warn_bytes()
            })
        });
        if disk_low {
            warnings.push(MachineWarning::DiskUsageHigh)
        }
        if m.try_get::<bool, _>("invalidated")?
            || at.is_none_or(|at| {
                (Utc::now() - at)
                    .to_std()
                    .is_ok_and(|age| age >= config.metrics_stale_after)
            })
        {
            warnings.push(MachineWarning::MetricsStale)
        }
        Some(v)
    } else {
        warnings.push(MachineWarning::MetricsStale);
        None
    };
    let limits_ok: bool = r.try_get("limits_ok")?;
    if !limits_ok {
        warnings.push(MachineWarning::LimitsMismatch)
    }
    let sealed = crate::ingest::sealed_journals(&mut *conn, id).await?;
    for kind in crate::ingest::stopped_journals(&mut *conn, id).await? {
        let is_sealed = sealed.contains(&kind);
        warnings.push(match (kind.as_str(), is_sealed) {
            ("cj", true) => MachineWarning::CjJournalSealed,
            ("cj", false) => MachineWarning::CjJournalStopped,
            (_, true) => MachineWarning::SjJournalSealed,
            (_, false) => MachineWarning::SjJournalStopped,
        });
    }
    if crate::machine_watch::memory_low(&mut *conn, id).await? {
        warnings.push(MachineWarning::MemoryLow);
    }
    let watch = crate::machine_watch::view(&mut *conn, owner, id).await?;
    let lease = crate::leases::load(&mut *conn, id).await?;
    let watch_fresh = watch.as_ref().is_some_and(|w| {
        DateTime::parse_from_rfc3339(&w.observed_at).is_ok_and(|at| {
            (Utc::now() - at.with_timezone(&Utc)).num_seconds()
                <= crate::machine_watch::WATCH_FRESH_SECS
        })
    });
    if watch_fresh && watch.as_ref().is_some_and(|w| !w.leaked.is_empty()) {
        warnings.push(MachineWarning::ProcessesLeaked);
    }
    if crate::opencode_catalog::machine_go_missing(&mut *conn, id).await? {
        warnings.push(MachineWarning::OpencodeGoMissing);
    }
    let roots: sqlx::types::Json<Vec<String>> = r.try_get("allowed_roots")?;
    let role: String = r.try_get("role")?;
    let (availability, observed_at) = if role == crate::machines::ROLE_RUNNER {
        let (state, observed_at) = match registry {
            Some(registry) => {
                crate::machines::runner_availability_of(&mut *conn, registry, id, Utc::now())
                    .await?
            }
            None => (crate::machines::RunnerAvailability::Unknown, None),
        };
        (
            state.as_str().to_owned(),
            observed_at.map(conversations::time),
        )
    } else {
        (r.try_get("availability")?, None)
    };
    let offline_since = if availability == crate::machines::RunnerAvailability::Offline.as_str() {
        r.try_get::<Option<DateTime<Utc>>, _>("runner_offline_since")?
            .map(conversations::time)
    } else {
        None
    };
    Ok(MachineView {
        id,
        management: MachineManagement::from_machine(&r)?,
        name: r.try_get("name")?,
        availability,
        availability_since: r
            .try_get::<Option<DateTime<Utc>>, _>("availability_at")?
            .map(conversations::time),
        role,
        parent_machine_id: r.try_get("parent_machine_id")?,
        rank: r.try_get("rank")?,
        labels: r.try_get("labels")?,
        is_carrier: r.try_get("is_carrier")?,
        observed_at,
        offline_since,
        heartbeat_age_ms: registry
            .and_then(|r| r.session_info(id))
            .map(|i| i.last_heartbeat.elapsed().as_millis().min(u64::MAX as u128) as u64),
        capabilities: match registry.filter(|r| r.connection_id(id).is_some()) {
            Some(r) => r.capabilities(id),
            None => r.try_get("capabilities")?,
        },
        os: r.try_get("os")?,
        allowed_roots: roots.0,
        home_dir: r.try_get("home_dir")?,
        worker_version: r.try_get("worker_version")?,
        containment: r.try_get("containment")?,
        limits_ok,
        accepts_remote_work: r.try_get("accepts_remote_work")?,
        harnesses,
        missing_harnesses: r
            .try_get::<sqlx::types::Json<Vec<MissingHarnessView>>, _>("missing_harnesses")?
            .0,
        credentials,
        metrics,
        sessions,
        warnings,
        watch,
        lease,
    })
}
async fn load(
    conn: &mut PgConnection,
    s: &AppState,
    owner: Uuid,
    id: Uuid,
) -> Result<MachineView, ApiError> {
    load_stored(conn, &s.machines, Some(&s.registry), owner, id)
        .await
        .map_err(|e| match e {
            sqlx::Error::RowNotFound => ApiError::new(ErrorCode::NotFound),
            e => ApiError::from(e),
        })
}
#[utoipa::path(get,path="/api/v1/machines",tag="machines",responses((status=200,description="Машины владельца",body=Vec<MachineView>)))]
async fn list(State(s): State<AppState>, o: Owner) -> Result<Json<Vec<MachineView>>, ApiError> {
    let sc = s.clone();
    let pool = sc.pool.clone();
    let result = crate::db::in_tx(&pool, move |conn| {
        Box::pin(async move {
            sqlx::query("set transaction isolation level repeatable read read only")
                .execute(&mut *conn)
                .await?;
            let ids: Vec<Uuid> =
                sqlx::query_scalar("select id from machines where owner_id=$1 order by name,id")
                    .bind(o.owner_id)
                    .fetch_all(&mut *conn)
                    .await?;
            let mut result = Vec::new();
            for id in ids {
                result.push(load(&mut *conn, &sc, o.owner_id, id).await?);
            }
            Ok::<_, ApiError>(result)
        })
    })
    .await?;
    Ok(Json(result))
}
#[utoipa::path(get,path="/api/v1/machines/{id}",tag="machines",params(("id"=Uuid,Path)),responses((status=200,description="Машина",body=MachineView)))]
async fn get(
    State(s): State<AppState>,
    o: Owner,
    ApiPath(id): ApiPath<Uuid>,
) -> Result<Json<MachineView>, ApiError> {
    let sc = s.clone();
    let pool = sc.pool.clone();
    let view = crate::db::in_tx(&pool, move |conn| {
        Box::pin(async move {
            sqlx::query("set transaction isolation level repeatable read read only")
                .execute(&mut *conn)
                .await?;
            load(&mut *conn, &sc, o.owner_id, id).await
        })
    })
    .await?;
    Ok(Json(view))
}
#[utoipa::path(get,path="/api/v1/machines/{id}/workdirs/recent",tag="machines",params(("id"=Uuid,Path)),responses((status=200,description="Последние каталоги для экрана новой сессии",body=Workdirs)))]
async fn recent(
    State(s): State<AppState>,
    o: Owner,
    ApiPath(id): ApiPath<Uuid>,
) -> Result<Json<Workdirs>, ApiError> {
    let mut conn = s.pool.acquire().await?;
    require_owned(&mut conn, o.owner_id, id).await?;
    Ok(Json(Workdirs {
        workdirs: conversations::recent_workdirs(&mut conn, o.owner_id, id, 3).await?,
    }))
}
#[utoipa::path(get,path="/api/v1/machines/{id}/workdirs/suggest",tag="machines",params(("id"=Uuid,Path),SuggestParams),responses((status=200,description="Существующие каталоги машины по введённому пути; пустой список, если машина не ответила",body=Workdirs)))]
async fn suggest(
    State(s): State<AppState>,
    o: Owner,
    ApiPath(id): ApiPath<Uuid>,
    ApiQuery(p): ApiQuery<SuggestParams>,
) -> Result<Json<Workdirs>, ApiError> {
    let mut conn = s.pool.acquire().await?;
    require_owned(&mut conn, o.owner_id, id).await?;
    drop(conn);
    if p.path.len() > conversations::MAX_WORKDIR_BYTES {
        return Ok(Json(Workdirs { workdirs: vec![] }));
    }
    Ok(Json(Workdirs {
        workdirs: s.registry.suggest_workdirs(id, &p.path, SUGGEST_WAIT).await,
    }))
}
fn mcp_harness(value: &str) -> Option<&'static str> {
    match value {
        "claude_code" => Some("claude_code"),
        "codex" => Some("codex"),
        "opencode" => Some("opencode"),
        "pi" => Some("pi"),
        _ => None,
    }
}

fn mcp_scope(value: &str) -> Option<&'static str> {
    match value {
        "user" => Some("user"),
        "project" => Some("project"),
        "local" => Some("local"),
        "plugin" => Some("plugin"),
        "managed" => Some("managed"),
        _ => None,
    }
}

fn mcp_transport(value: &str) -> Option<&'static str> {
    match value {
        "stdio" => Some("stdio"),
        "http" => Some("http"),
        "sse" => Some("sse"),
        _ => None,
    }
}

fn bounded(value: &str, max: usize) -> String {
    value
        .chars()
        .filter(|ch| !ch.is_control())
        .take(max)
        .collect()
}

/// Снимок воркера проходит через тот же список полей ещё раз: наружу не уходит ничего
/// сверх имени, области, транспорта, файла команды, хоста и выключателя.
fn mcp_servers_view(reply: &canterlot_proto::worker::v1::McpServersOverview) -> Vec<McpCliView> {
    let mut clis = Vec::new();
    for cli in &reply.clis {
        let Some(harness) = mcp_harness(&cli.harness) else {
            continue;
        };
        let mut servers = Vec::new();
        for server in cli.servers.iter().take(500) {
            let name = bounded(&server.name, 128);
            if name.is_empty() {
                continue;
            }
            let Some(scope) = mcp_scope(&server.scope) else {
                continue;
            };
            let Some(transport) = mcp_transport(&server.transport) else {
                continue;
            };
            servers.push(McpServerView {
                name,
                scope: scope.into(),
                transport: transport.into(),
                command: bounded(&server.command, 255),
                host: bounded(&server.host, 255),
                enabled: server.enabled,
                needs_auth: server.needs_auth,
                env_keys: server.env_keys.clone(),
                header_keys: server.header_keys.clone(),
            });
        }
        clis.push(McpCliView {
            harness: harness.into(),
            installed: cli.installed,
            source: if cli.source == "config" {
                "config".into()
            } else {
                String::new()
            },
            error: bounded(&cli.error, 64),
            servers,
            digest: cli.digest.clone(),
        });
    }
    clis
}

#[utoipa::path(get,path="/api/v1/machines/{id}/mcp-servers",tag="machines",params(("id"=Uuid,Path)),responses((status=200,description="Настроенные MCP-серверы по CLI и выбор «Давать делегатам»",body=MachineMcpServersView),(status=409,description="Воркер без возможности или машина недоступна")))]
async fn mcp_servers(
    State(s): State<AppState>,
    o: Owner,
    ApiPath(id): ApiPath<Uuid>,
) -> Result<Json<MachineMcpServersView>, ApiError> {
    let mut conn = s.pool.acquire().await?;
    require_owned(&mut conn, o.owner_id, id).await?;
    let delegate: Option<Vec<String>> =
        sqlx::query_scalar("select delegate_mcp_servers from machines where id=$1")
            .bind(id)
            .fetch_one(&mut *conn)
            .await?;
    drop(conn);
    let reply = s
        .registry
        .machine_mcp_servers(id, OWNER_WAIT)
        .await
        .map_err(map_owner_error)?;
    Ok(Json(MachineMcpServersView {
        delegate_mcp_servers: delegate,
        delegate_defaults: reply.delegate_defaults.clone(),
        clis: mcp_servers_view(&reply),
    }))
}

#[utoipa::path(put,path="/api/v1/machines/{id}/mcp-servers/delegation",tag="machines",params(("id"=Uuid,Path),("Idempotency-Key"=String,Header)),request_body=McpDelegationBody,responses((status=200,description="Выбор «Давать делегатам» сохранён",body=MachineMcpServersView),(status=409,description="Воркер без возможности, машина недоступна или имя не из списка")))]
async fn set_mcp_delegation(
    State(s): State<AppState>,
    o: Owner,
    IdempotencyKey(key): IdempotencyKey,
    ApiPath(id): ApiPath<Uuid>,
    ApiJson(body): ApiJson<McpDelegationBody>,
) -> Result<Json<MachineMcpServersView>, ApiError> {
    let mut conn = s.pool.acquire().await?;
    require_owned(&mut conn, o.owner_id, id).await?;
    drop(conn);
    // Имена принимаются только из текущего списка машины: старые и чужие не сохраняются.
    let reply = s
        .registry
        .machine_mcp_servers(id, OWNER_WAIT)
        .await
        .map_err(map_owner_error)?;
    let clis = mcp_servers_view(&reply);
    let mut allowed = Vec::new();
    for cli in &clis {
        for server in &cli.servers {
            if !allowed.contains(&server.name) {
                allowed.push(server.name.clone());
            }
        }
    }
    let mut servers: Vec<String> = Vec::new();
    for name in body.servers {
        // Имя, которого больше нет на машине, не блокирует переключатель: просто не храним.
        if allowed.iter().any(|allowed| allowed == &name) && !servers.contains(&name) {
            servers.push(name);
        }
    }
    let saved = servers.clone();
    let outcome = idempotency::run_in_tx(
        &s.pool,
        o.owner_id,
        &key,
        "put_machine_mcp_delegation",
        &(id, &servers),
        None,
        move |conn| {
            Box::pin(async move {
                sqlx::query(
                    "update machines set delegate_mcp_servers=$2 where id=$1 and owner_id=$3",
                )
                .bind(id)
                .bind(&saved)
                .bind(o.owner_id)
                .execute(&mut *conn)
                .await?;
                Ok::<_, ApiError>(saved)
            })
        },
    )
    .await?;
    Ok(Json(MachineMcpServersView {
        delegate_mcp_servers: Some(outcome.value),
        delegate_defaults: reply.delegate_defaults.clone(),
        clis,
    }))
}

#[derive(Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct McpSecretPairBody {
    pub key: String,
    #[serde(default)]
    pub value: String,
    #[serde(default)]
    pub keep: bool,
}

#[derive(Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct McpDigestBody {
    pub harness: String,
    pub digest: String,
}

#[derive(Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct McpConfigBody {
    #[serde(default)]
    pub name: String,
    pub harnesses: Vec<String>,
    pub transport: String,
    #[serde(default)]
    pub command: Vec<String>,
    #[serde(default)]
    pub url: String,
    #[serde(default)]
    pub env: Vec<McpSecretPairBody>,
    #[serde(default)]
    pub headers: Vec<McpSecretPairBody>,
    #[serde(default)]
    pub keep_command: bool,
    #[serde(default)]
    pub keep_url: bool,
    #[serde(default)]
    pub digests: Vec<McpDigestBody>,
}

#[derive(Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct McpEnabledBody {
    pub harness: String,
    pub enabled: bool,
}

#[derive(Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
pub struct McpRemoveParams {
    pub harnesses: String,
}

fn valid_mcp_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 128
        && name != "canterlot"
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
}

fn valid_mcp_harness(harness: &str) -> bool {
    matches!(harness, "claude_code" | "codex" | "opencode" | "pi")
}

#[derive(Serialize, ToSchema)]
pub struct McpConfigOutcome {
    pub harness: String,
    pub code: String,
}

#[derive(Serialize, ToSchema)]
pub struct McpConfigResponse {
    pub results: Vec<McpConfigOutcome>,
}

/// Проверки до отправки: имя, транспорт и аргументы. Значения секретов не проверяются
/// и никуда не пишутся, кроме запроса воркеру.
fn validate_config_body(body: &McpConfigBody) -> Result<(), ApiError> {
    let invalid = || ApiError::new(ErrorCode::InvalidRequest);
    if !valid_mcp_name(&body.name) {
        return Err(invalid());
    }
    if !matches!(body.transport.as_str(), "stdio" | "http" | "sse") {
        return Err(invalid());
    }
    if body.transport == "stdio" && !body.keep_command {
        if body.command.is_empty() || body.command.len() > 128 {
            return Err(invalid());
        }
        let total: usize = body.command.iter().map(String::len).sum();
        if body.command.iter().any(|arg| arg.len() > 4096) || total > 64 * 1024 {
            return Err(invalid());
        }
    }
    if body.transport != "stdio" && !body.keep_url {
        let uri = body.url.parse::<axum::http::Uri>().map_err(|_| invalid())?;
        if !matches!(uri.scheme_str(), Some("http" | "https")) || body.url.len() > 4096 {
            return Err(invalid());
        }
    }
    for pair in body.env.iter().chain(&body.headers) {
        if !valid_mcp_key(&pair.key) || pair.value.len() > 16 * 1024 {
            return Err(invalid());
        }
        if pair.keep && !pair.value.is_empty() {
            return Err(invalid());
        }
    }
    Ok(())
}

fn valid_mcp_key(key: &str) -> bool {
    !key.is_empty()
        && key.len() <= 128
        && key
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
}

fn proto_pairs(pairs: &[McpSecretPairBody]) -> Vec<canterlot_proto::worker::v1::McpSecretPair> {
    pairs
        .iter()
        .map(|pair| canterlot_proto::worker::v1::McpSecretPair {
            key: pair.key.clone(),
            value: pair.value.clone(),
            keep: pair.keep,
        })
        .collect()
}

async fn apply_mcp(
    s: &AppState,
    owner: Uuid,
    machine: Uuid,
    action: &str,
    name: String,
    body: &McpConfigBody,
) -> Result<Json<McpConfigResponse>, ApiError> {
    let mut conn = s.pool.acquire().await?;
    require_owned(&mut conn, owner, machine).await?;
    drop(conn);
    validate_config_body(body)?;
    let listing = s
        .registry
        .machine_mcp_servers(machine, OWNER_WAIT)
        .await
        .map_err(map_owner_error)?;
    let mut results = Vec::new();
    for harness in &body.harnesses {
        if !valid_mcp_harness(harness) {
            results.push(McpConfigOutcome {
                harness: harness.clone(),
                code: "unsupported".into(),
            });
            continue;
        }
        let cli = listing.clis.iter().find(|cli| &cli.harness == harness);
        let Some(cli) = cli else {
            results.push(McpConfigOutcome {
                harness: harness.clone(),
                code: "unsupported".into(),
            });
            continue;
        };
        if !cli.installed {
            results.push(McpConfigOutcome {
                harness: harness.clone(),
                code: "not_installed".into(),
            });
            continue;
        }
        let existing = cli.servers.iter().find(|server| server.name == name);
        if action != "add" && existing.is_some_and(|server| server.needs_auth) {
            results.push(McpConfigOutcome {
                harness: harness.clone(),
                code: "needs_auth".into(),
            });
            continue;
        }
        let exists = existing.is_some();
        if action == "add" && exists {
            results.push(McpConfigOutcome {
                harness: harness.clone(),
                code: "exists".into(),
            });
            continue;
        }
        if action != "add" && !exists {
            results.push(McpConfigOutcome {
                harness: harness.clone(),
                code: "not_found".into(),
            });
            continue;
        }
        let request = canterlot_proto::worker::v1::McpConfigRequest {
            request_id: Uuid::now_v7().to_string(),
            harness: harness.clone(),
            action: action.into(),
            name: name.clone(),
            digest: body
                .digests
                .iter()
                .find(|digest| &digest.harness == harness)
                .map(|digest| digest.digest.clone())
                .unwrap_or_else(|| cli.digest.clone()),
            transport: body.transport.clone(),
            command: body.command.clone(),
            url: body.url.clone(),
            env: proto_pairs(&body.env),
            headers: proto_pairs(&body.headers),
            enabled: true,
            keep_command: body.keep_command,
            keep_url: body.keep_url,
            deadline_ms: (chrono::Utc::now().timestamp_millis() as u64).saturating_add(25_000),
        };
        let outcome = s
            .registry
            .apply_mcp_config(machine, request, MCP_CONFIG_WAIT)
            .await
            .map_err(map_owner_error)?;
        results.push(McpConfigOutcome {
            harness: harness.clone(),
            code: outcome.code,
        });
    }
    Ok(Json(McpConfigResponse { results }))
}

#[utoipa::path(post,path="/api/v1/machines/{id}/mcp-servers",tag="machines",params(("id"=Uuid,Path)),request_body=McpConfigBody,responses((status=200,description="Сервер добавлен в выбранные CLI",body=McpConfigResponse),(status=409,description="Воркер без возможности или машина недоступна")))]
async fn add_mcp_server(
    State(s): State<AppState>,
    o: Owner,
    ApiPath(id): ApiPath<Uuid>,
    ApiJson(body): ApiJson<McpConfigBody>,
) -> Result<Json<McpConfigResponse>, ApiError> {
    let name = body.name.clone();
    apply_mcp(&s, o.owner_id, id, "add", name, &body).await
}

#[utoipa::path(put,path="/api/v1/machines/{id}/mcp-servers/{name}",tag="machines",params(("id"=Uuid,Path),("name"=String,Path)),request_body=McpConfigBody,responses((status=200,description="Сервер изменён в выбранных CLI",body=McpConfigResponse),(status=409,description="Конфиг изменился, воркер без возможности или машина недоступна")))]
async fn edit_mcp_server(
    State(s): State<AppState>,
    o: Owner,
    ApiPath((id, name)): ApiPath<(Uuid, String)>,
    ApiJson(mut body): ApiJson<McpConfigBody>,
) -> Result<Json<McpConfigResponse>, ApiError> {
    body.name = name.clone();
    apply_mcp(&s, o.owner_id, id, "edit", name, &body).await
}

#[utoipa::path(delete,path="/api/v1/machines/{id}/mcp-servers/{name}",tag="machines",params(("id"=Uuid,Path),("name"=String,Path),McpRemoveParams),responses((status=200,description="Сервер удалён из выбранных CLI",body=McpConfigResponse),(status=409,description="Воркер без возможности или машина недоступна")))]
async fn remove_mcp_server(
    State(s): State<AppState>,
    o: Owner,
    ApiPath((id, name)): ApiPath<(Uuid, String)>,
    ApiQuery(p): ApiQuery<McpRemoveParams>,
) -> Result<Json<McpConfigResponse>, ApiError> {
    let body = McpConfigBody {
        name: name.clone(),
        harnesses: p.harnesses.split(',').map(str::to_owned).collect(),
        transport: "stdio".into(),
        command: Vec::new(),
        url: String::new(),
        env: Vec::new(),
        headers: Vec::new(),
        keep_command: false,
        keep_url: false,
        digests: Vec::new(),
    };
    // validate_config_body не нужен: удалению не нужны транспорт и команда.
    let mut conn = s.pool.acquire().await?;
    require_owned(&mut conn, o.owner_id, id).await?;
    drop(conn);
    let listing = s
        .registry
        .machine_mcp_servers(id, OWNER_WAIT)
        .await
        .map_err(map_owner_error)?;
    let mut results = Vec::new();
    for harness in &body.harnesses {
        let cli = listing.clis.iter().find(|cli| &cli.harness == harness);
        let Some(cli) = cli else {
            results.push(McpConfigOutcome {
                harness: harness.clone(),
                code: "unsupported".into(),
            });
            continue;
        };
        if !cli.servers.iter().any(|server| server.name == name) {
            results.push(McpConfigOutcome {
                harness: harness.clone(),
                code: "not_found".into(),
            });
            continue;
        }
        let request = canterlot_proto::worker::v1::McpConfigRequest {
            request_id: Uuid::now_v7().to_string(),
            harness: harness.clone(),
            action: "remove".into(),
            name: name.clone(),
            digest: cli.digest.clone(),
            ..Default::default()
        };
        let outcome = s
            .registry
            .apply_mcp_config(id, request, MCP_CONFIG_WAIT)
            .await
            .map_err(map_owner_error)?;
        if outcome.code == "ok" {
            sqlx::query(
                "update machines set delegate_mcp_servers=array_remove(delegate_mcp_servers, $2)
                 where id=$1 and delegate_mcp_servers is not null",
            )
            .bind(id)
            .bind(&name)
            .execute(&mut *s.pool.acquire().await?)
            .await?;
        }
        results.push(McpConfigOutcome {
            harness: harness.clone(),
            code: outcome.code,
        });
    }
    Ok(Json(McpConfigResponse { results }))
}

#[utoipa::path(put,path="/api/v1/machines/{id}/mcp-servers/{name}/enabled",tag="machines",params(("id"=Uuid,Path),("name"=String,Path)),request_body=McpEnabledBody,responses((status=200,description="Выключатель сервера сохранён",body=McpConfigResponse),(status=409,description="Воркер без возможности или машина недоступна")))]
async fn set_mcp_server_enabled(
    State(s): State<AppState>,
    o: Owner,
    ApiPath((id, name)): ApiPath<(Uuid, String)>,
    ApiJson(body): ApiJson<McpEnabledBody>,
) -> Result<Json<McpConfigResponse>, ApiError> {
    let mut conn = s.pool.acquire().await?;
    require_owned(&mut conn, o.owner_id, id).await?;
    drop(conn);
    if !valid_mcp_harness(&body.harness) {
        return Err(ApiError::new(ErrorCode::InvalidRequest));
    }
    let listing = s
        .registry
        .machine_mcp_servers(id, OWNER_WAIT)
        .await
        .map_err(map_owner_error)?;
    let Some(cli) = listing.clis.iter().find(|cli| cli.harness == body.harness) else {
        return Err(ApiError::new(ErrorCode::InvalidRequest));
    };
    let Some(server) = cli.servers.iter().find(|server| server.name == name) else {
        return Err(ApiError::new(ErrorCode::InvalidRequest));
    };
    if server.needs_auth {
        return Ok(Json(McpConfigResponse {
            results: vec![McpConfigOutcome {
                harness: body.harness,
                code: "needs_auth".into(),
            }],
        }));
    }
    let request = canterlot_proto::worker::v1::McpConfigRequest {
        request_id: Uuid::now_v7().to_string(),
        harness: body.harness.clone(),
        action: "enable".into(),
        name,
        digest: cli.digest.clone(),
        enabled: body.enabled,
        deadline_ms: (chrono::Utc::now().timestamp_millis() as u64).saturating_add(25_000),
        ..Default::default()
    };
    let outcome = s
        .registry
        .apply_mcp_config(id, request, MCP_CONFIG_WAIT)
        .await
        .map_err(map_owner_error)?;
    Ok(Json(McpConfigResponse {
        results: vec![McpConfigOutcome {
            harness: body.harness,
            code: outcome.code,
        }],
    }))
}

async fn require_owned(conn: &mut PgConnection, owner: Uuid, id: Uuid) -> Result<(), ApiError> {
    let owned: bool =
        sqlx::query_scalar("select exists(select 1 from machines where id=$1 and owner_id=$2)")
            .bind(id)
            .bind(owner)
            .fetch_one(conn)
            .await?;
    if owned {
        Ok(())
    } else {
        Err(ApiError::new(ErrorCode::NotFound))
    }
}

/// Вид файла инструкций владельца: только из списка, путь строит воркер.
fn valid_owner_kind(kind: &str) -> bool {
    matches!(
        kind,
        "claude_user"
            | "claude_home"
            | "codex_global"
            | "codex_override"
            | "opencode_global"
            | "memory_index"
            | "memory_file"
    )
}

fn valid_owner_id(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 128
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'_' || b == b'-' || b == b'=')
}

fn valid_owner_name(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 128
        && value.ends_with(".md")
        && !value.contains('/')
        && !value.contains('\\')
        && !value.contains('\0')
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'_' || b == b'-')
}

fn owner_mtime(mtime_ms: u64) -> Option<String> {
    if mtime_ms == 0 {
        return None;
    }
    chrono::DateTime::from_timestamp_millis(i64::try_from(mtime_ms).ok()?)
        .map(|time| conversations::time(time.with_timezone(&chrono::Utc)))
}

#[derive(Serialize, ToSchema)]
pub struct OwnerFileView {
    pub kind: String,
    pub harness: String,
    pub path: String,
    pub present: bool,
    pub size: u64,
    pub mtime: Option<String>,
    /// Почему файл не показан при `present = false`: пусто или `symlink`.
    pub reason: String,
}

#[derive(Serialize, ToSchema)]
pub struct OwnerMemoryProjectView {
    pub id: String,
    pub files: u64,
    pub has_index: bool,
}

#[derive(Serialize, ToSchema)]
pub struct McpServerView {
    pub name: String,
    pub scope: String,
    pub transport: String,
    pub command: String,
    pub host: String,
    pub enabled: bool,
    pub needs_auth: bool,
    pub env_keys: Vec<String>,
    pub header_keys: Vec<String>,
}

#[derive(Serialize, ToSchema)]
pub struct McpCliView {
    pub harness: String,
    pub installed: bool,
    pub source: String,
    pub error: String,
    pub servers: Vec<McpServerView>,
    pub digest: String,
}

#[derive(Serialize, ToSchema)]
pub struct MachineMcpServersView {
    /// `null` — владелец ещё не трогал переключатели, воркер берёт worker.toml.
    pub delegate_mcp_servers: Option<Vec<String>>,
    /// Действующие значения worker.toml, пока список не задан.
    pub delegate_defaults: Vec<String>,
    pub clis: Vec<McpCliView>,
}

#[derive(Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct McpDelegationBody {
    pub servers: Vec<String>,
}

#[derive(Serialize, ToSchema)]
pub struct OwnerOverviewView {
    pub files: Vec<OwnerFileView>,
    pub memory_projects: Vec<OwnerMemoryProjectView>,
    /// Живой воркер умеет записывать инструкции (instructions_write_v1).
    pub can_write: bool,
}

#[derive(Serialize, ToSchema)]
pub struct OwnerMemoryFileView {
    pub name: String,
    pub size: u64,
    pub mtime: Option<String>,
}

#[derive(Serialize, ToSchema)]
pub struct OwnerFileContent {
    pub kind: String,
    pub harness: String,
    pub path: String,
    pub present: bool,
    pub size: u64,
    pub mtime: Option<String>,
    pub truncated: bool,
    pub content: String,
    /// SHA-256 показанного содержимого или `absent`.
    pub digest: String,
    pub files: Vec<OwnerMemoryFileView>,
    /// Почему файл не показан при `present = false`: пусто или `symlink`.
    pub reason: String,
}

#[derive(Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
pub struct OwnerFileParams {
    pub kind: String,
    #[serde(default)]
    pub project: String,
    #[serde(default)]
    pub name: String,
}

fn owner_harness(kind: &str) -> &'static str {
    if kind.starts_with("claude_") || kind.starts_with("memory_") {
        "claude"
    } else if kind.starts_with("codex_") {
        "codex"
    } else {
        "opencode"
    }
}

fn map_owner_error(error: crate::session::OwnerReadError) -> ApiError {
    match error {
        crate::session::OwnerReadError::CapabilityMissing => {
            ApiError::new(ErrorCode::CapabilityMissing)
        }
        crate::session::OwnerReadError::Unavailable => ApiError::new(ErrorCode::MachineUnavailable),
    }
}

#[utoipa::path(get,path="/api/v1/machines/{id}/owner-instructions",tag="machines",params(("id"=Uuid,Path)),responses((status=200,description="Метаданные инструкций владельца и проекты памяти",body=OwnerOverviewView),(status=409,description="Воркер без возможности или машина недоступна")))]
async fn owner_overview(
    State(s): State<AppState>,
    o: Owner,
    ApiPath(id): ApiPath<Uuid>,
) -> Result<Json<OwnerOverviewView>, ApiError> {
    let mut conn = s.pool.acquire().await?;
    require_owned(&mut conn, o.owner_id, id).await?;
    drop(conn);
    let can_write = s
        .registry
        .has_capability(id, crate::session::CAPABILITY_INSTRUCTIONS_WRITE_V1);
    let reply = s
        .registry
        .owner_overview(id, OWNER_WAIT)
        .await
        .map_err(map_owner_error)?;
    // Ответ воркера доверен частично: виды только из списка, остальное — данные.
    let mut files = Vec::new();
    for file in reply.files {
        if !valid_owner_kind(&file.kind) {
            continue;
        }
        files.push(OwnerFileView {
            harness: owner_harness(&file.kind).into(),
            kind: file.kind,
            path: file.path,
            present: file.present,
            size: file.size,
            mtime: owner_mtime(file.mtime_ms),
            reason: owner_reason(&file.reason),
        });
    }
    let mut memory_projects = Vec::new();
    for project in reply.projects.into_iter().take(200) {
        if !valid_owner_id(&project.id) {
            continue;
        }
        memory_projects.push(OwnerMemoryProjectView {
            id: project.id,
            files: project.files,
            has_index: project.has_index,
        });
    }
    Ok(Json(OwnerOverviewView {
        files,
        memory_projects,
        can_write,
    }))
}

#[utoipa::path(get,path="/api/v1/machines/{id}/owner-instructions/file",tag="machines",params(("id"=Uuid,Path),OwnerFileParams),responses((status=200,description="Содержимое одного файла инструкций владельца",body=OwnerFileContent),(status=409,description="Воркер без возможности или машина недоступна")))]
async fn owner_file(
    State(s): State<AppState>,
    o: Owner,
    ApiPath(id): ApiPath<Uuid>,
    ApiQuery(p): ApiQuery<OwnerFileParams>,
) -> Result<Json<OwnerFileContent>, ApiError> {
    let mut conn = s.pool.acquire().await?;
    require_owned(&mut conn, o.owner_id, id).await?;
    drop(conn);
    if !valid_owner_kind(&p.kind) {
        return Err(ApiError::new(ErrorCode::InvalidRequest));
    }
    let needs_project = p.kind == "memory_index" || p.kind == "memory_file";
    if needs_project {
        if !valid_owner_id(&p.project) {
            return Err(ApiError::new(ErrorCode::InvalidRequest));
        }
        if p.kind == "memory_file" && !valid_owner_name(&p.name) {
            return Err(ApiError::new(ErrorCode::InvalidRequest));
        }
        if p.kind == "memory_index" && !p.name.is_empty() {
            return Err(ApiError::new(ErrorCode::InvalidRequest));
        }
    } else if !p.project.is_empty() || !p.name.is_empty() {
        return Err(ApiError::new(ErrorCode::InvalidRequest));
    }
    // Содержимое не кэшируется в базе: только ответ живого воркера.
    let reply = s
        .registry
        .owner_file(id, &p.kind, &p.project, &p.name, OWNER_WAIT)
        .await
        .map_err(map_owner_error)?;
    if reply.kind != p.kind {
        return Err(ApiError::new(ErrorCode::InvalidRequest));
    }
    let mut files = Vec::new();
    for file in reply.files.into_iter().take(50) {
        if !valid_owner_name(&file.name) {
            continue;
        }
        files.push(OwnerMemoryFileView {
            name: file.name,
            size: file.size,
            mtime: owner_mtime(file.mtime_ms),
        });
    }
    Ok(Json(OwnerFileContent {
        harness: owner_harness(&reply.kind).into(),
        kind: reply.kind,
        path: reply.path,
        present: reply.present,
        size: reply.size,
        mtime: owner_mtime(reply.mtime_ms),
        truncated: reply.truncated,
        content: reply.content,
        digest: if reply.digest.is_empty() {
            "absent".into()
        } else {
            reply.digest
        },
        files,
        reason: owner_reason(&reply.reason),
    }))
}

fn valid_write_kind(kind: &str) -> bool {
    matches!(
        kind,
        "claude_user" | "claude_home" | "codex_global" | "codex_override" | "opencode_global"
    )
}

#[derive(Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct OwnerWriteBody {
    pub kind: String,
    pub base_digest: String,
    pub content: String,
}

#[derive(Serialize, ToSchema)]
pub struct OwnerWriteView {
    pub kind: String,
    pub path: String,
    pub present: bool,
    pub size: u64,
    pub mtime: Option<String>,
    pub digest: String,
}

/// Отказ записи из кода воркера; неизвестный код — внутренняя ошибка.
fn owner_write_error(code: &str, current_digest: &str) -> ApiError {
    match code {
        "changed_on_disk" => ApiError::new(ErrorCode::ChangedOnDisk).with_details(ErrorDetails {
            current_digest: Some(current_digest.to_owned()),
            ..Default::default()
        }),
        "too_large" => ApiError::new(ErrorCode::TooLarge),
        "invalid_encoding" => ApiError::new(ErrorCode::InvalidEncoding),
        "symlink" => ApiError::new(ErrorCode::Symlink),
        "not_regular" => ApiError::new(ErrorCode::NotRegular),
        "outside_root" => ApiError::new(ErrorCode::OutsideRoot),
        "parent_missing" => ApiError::new(ErrorCode::ParentMissing),
        "create_not_allowed" => ApiError::new(ErrorCode::CreateNotAllowed),
        "busy" => ApiError::new(ErrorCode::TooManyRequests),
        "invalid" => ApiError::new(ErrorCode::InvalidRequest),
        _ => ApiError::new(ErrorCode::Internal),
    }
}

fn map_owner_write_error(error: crate::session::OwnerReadError) -> ApiError {
    match error {
        crate::session::OwnerReadError::CapabilityMissing => {
            ApiError::new(ErrorCode::CapabilityMissing)
        }
        crate::session::OwnerReadError::Unavailable => ApiError::new(ErrorCode::MachineOffline),
    }
}

#[utoipa::path(put,path="/api/v1/machines/{id}/owner-instructions/file",tag="machines",params(("id"=Uuid,Path)),request_body=OwnerWriteBody,responses((status=200,description="Файл инструкций владельца записан",body=OwnerWriteView),(status=409,description="Файл изменился на машине, воркер без возможности или машина недоступна",body=crate::http::error::ErrorEnvelope)))]
async fn write_owner_file(
    State(s): State<AppState>,
    o: Owner,
    ApiPath(id): ApiPath<Uuid>,
    ApiJson(body): ApiJson<OwnerWriteBody>,
) -> Result<Json<OwnerWriteView>, ApiError> {
    let mut conn = s.pool.acquire().await?;
    require_owned(&mut conn, o.owner_id, id).await?;
    drop(conn);
    if !valid_write_kind(&body.kind) {
        return Err(ApiError::new(ErrorCode::InvalidRequest));
    }
    if body.content.len() > MAX_OWNER_WRITE_BYTES {
        return Err(ApiError::new(ErrorCode::TooLarge));
    }
    let reply = s
        .registry
        .owner_write(id, &body.kind, &body.base_digest, &body.content, OWNER_WAIT)
        .await
        .map_err(map_owner_write_error)?;
    if !reply.ok {
        return Err(owner_write_error(&reply.code, &reply.current_digest));
    }
    Ok(Json(OwnerWriteView {
        kind: reply.kind,
        path: reply.path,
        present: true,
        size: reply.size,
        mtime: owner_mtime(reply.mtime_ms),
        digest: reply.digest,
    }))
}

/// Причина отказа из ответа воркера: только из фиксированного списка,
/// остальное отбрасывается, чтобы наружу не ушёл произвольный текст.
fn owner_reason(reason: &str) -> String {
    if reason == "symlink" {
        "symlink".into()
    } else {
        String::new()
    }
}

#[derive(ToSchema)]
pub struct CatalogView {
    /// Имя без ведущего слеша: вставляется как `/<name> `.
    pub name: String,
    /// Короткое описание для подсказки в меню.
    pub description: String,
    /// `command` или `skill`.
    pub kind: String,
    /// Подсказка аргумента, если CLI её сообщает.
    pub argument_hint: String,
}

#[derive(ToSchema)]
pub struct ModelView {
    pub id: String,
    pub title: String,
    pub efforts: Vec<String>,
    /// Модель принимает картинки; `null`: у харнесса это не свойство модели.
    pub images: Option<bool>,
    /// Окно контекста модели в токенах, если харнесс его знает.
    pub context_window: Option<u64>,
    /// Цены модели нулевые (сейчас только OpenCode); `null`: харнесс или воркер этого не знает.
    pub free: Option<bool>,
    /// Во что псевдоним разрешился на этой машине в последний раз; нет — не наблюдали.
    pub resolved: Option<crate::model_resolution::ResolutionView>,
    /// Справочные данные Artificial Analysis; нет ключа, снимка или совпадения — поля нет.
    pub benchmarks: Option<crate::model_benchmarks::BenchmarkView>,
}
#[derive(ToSchema)]
pub struct MetricsView {
    pub observed_at: Option<DateTime<Utc>>,
    pub received_at: Option<DateTime<Utc>>,
    pub machine_time_ms: i64,
    pub cpu_cores: i32,
    pub cpu_permille: i32,
    pub mem_total_bytes: i64,
    pub mem_available_bytes: i64,
    pub load1_centi: i32,
    pub load5_centi: i32,
    pub load15_centi: i32,
    pub disks: Vec<DiskView>,
    pub executions: Vec<ProcessView>,
}
#[derive(ToSchema)]
pub struct DiskView {
    pub label: String,
    pub total_bytes: u64,
    pub free_bytes: u64,
}
#[derive(ToSchema)]
pub struct ProcessView {
    pub execution_id: Uuid,
    pub alive: bool,
    pub cpu_permille: u32,
    pub rss_bytes: u64,
}

#[cfg(test)]
mod tests {
    use super::MachineWarning;

    #[test]
    fn opencode_go_missing_warning_uses_the_exact_wire_name() {
        assert_eq!(
            serde_json::to_value(MachineWarning::OpencodeGoMissing).unwrap(),
            serde_json::json!("opencode_go_missing")
        );
        let schema =
            serde_json::to_value(<MachineWarning as utoipa::PartialSchema>::schema()).unwrap();
        assert!(
            schema["enum"]
                .as_array()
                .is_some_and(|values| values.iter().any(|v| v == "opencode_go_missing")),
            "{schema}"
        );
    }
}
