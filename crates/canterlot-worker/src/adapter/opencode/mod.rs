//! Адаптер OpenCode 2: сервер `opencode serve --stdio` на исполнение, HTTP и SSE по loopback.
//! Харнесс спрятан за таблицей `[opencode]`: без неё не показывается и не запускается.

pub mod auth;
pub mod auth_cli;
pub mod catalog;
mod database;
pub mod events;
pub mod failure;
pub mod go_catalog;
pub mod go_profile;
pub mod go_warmup;
pub mod http;
pub mod input;
pub mod instructions;
pub mod live_catalog;
pub mod login;
pub mod mcp;
mod native_go;
pub mod orphans;
pub mod permissions;
pub mod process;
pub mod reconcile;
#[cfg(feature = "synthetic-adapter")]
pub mod replay;
pub mod requests;
mod settled;
pub mod shells;
pub mod sse;
pub mod version;

use self::{
    events::{PendingRequest, RunFailure, RunOutcome, Translated, Translator},
    http::{Http, HttpError},
    mcp::{McpState, RequiredState},
    permissions::PermissionMode,
    process::{DataLayout, LayoutError, ReadyError, ServerProcess},
    reconcile::Snapshot,
    requests::{Intake, Reply, Requests, Settled},
    sse::StreamItem,
};
use crate::{adapter::RunEnd, attachments::NativeAttachments};
use crate::{
    adapter::{
        Adapter, AdapterError, AdapterEvent, AgentCallResult, BlockKind, Capabilities, CloseMode,
        CompactOutcome, DecisionOutcome, HarnessCatalog, InstructionMode, InstructionSpec,
        InterruptOutcome, ModelCatalog, Phase, Proof, SessionCatalogHandle, SettingsChange,
        StartSpec, Started, SteerOutcome, Support, Transmission, TransmitOutcome,
        canterlot_mcp::{Broker, BrokerEvent, ToolSet},
        cli_version::{CliVersion, Triple, VersionError},
        session_catalog_refusal,
    },
    config::OpenCodeConfig,
    containment::Containment,
    go_profiles::{GuardHarness, GuardRole, GuardSpec, ProfileProcessGuard},
    jobs::state::{read_json, write_json},
};
use canterlot_proto::requests::{DecisionPayload, PermissionBehavior};
use canterlot_proto::worker::v1::{RequestSessionCatalog, SessionCatalogStatus};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeSet, HashMap, HashSet, VecDeque},
    ffi::OsString,
    path::{Path, PathBuf},
    process::ExitStatus,
    time::Duration,
};
use tokio::{sync::mpsc, task::JoinSet, time::Instant};
use uuid::Uuid;

/// Строка готовности и ожидание MCP: на проверенной версии доли секунды.
const READY_WAIT: Duration = Duration::from_secs(20);
/// Срок, за который MCP-сервер canterlot должен подтвердиться и установить связь.
/// Под нагрузкой сервер и его relay поднимаются дольше, чем строка готовности CLI.
const MCP_READY_WAIT: Duration = Duration::from_secs(90);
const REQUEST_WAIT: Duration = Duration::from_secs(10);
/// Запуск сервера, версия и каталог, а также ожидание одного ответа через 503.
const DISCOVER_WAIT: Duration = Duration::from_secs(20);
/// 2.4.1 наполняет `/api/model` после первой сессии волнами; ждём не дольше этого,
/// чтобы пустой каталог остался пустым, а не стал отказом по общему сроку.
const MODEL_SETTLE: Duration = Duration::from_secs(5);
/// То же, когда Go был в последнем принятом каталоге. Запас большой: на загруженной машине
/// его волна приходит через много секунд после первой.
const GO_SETTLE: Duration = Duration::from_secs(30);
/// Весь `discover`. Ожидание волн идёт сверх обычного срока: иначе проба, прождавшая Go
/// все `GO_SETTLE`, осталась бы без каталога по общему сроку.
const DISCOVER_LIMIT: Duration = DISCOVER_WAIT.saturating_add(GO_SETTLE);
/// Список без всех нужных провайдеров принимается, когда он столько не менялся: так
/// кончается проба на машине без входа в Go. Замер со входом аккаунтом: волна одних
/// `opencode` держалась около 0,5 с до прихода Go, поэтому затишье втрое длиннее. Когда Go
/// ждут, затишье без него ничего не значит: под нагрузкой оно после первой волны длиннее
/// любого разумного порога.
const MODEL_QUIET: Duration = Duration::from_millis(1500);
const INTERRUPT_WAIT: Duration = Duration::from_secs(5);
const POLL_EVERY: Duration = Duration::from_millis(100);
/// Эвристика: `connected` публикуется раньше инструментов, дебаунс `mcp.tools.changed`
/// около 100 мс. Публичного сигнала нет, запас проверяет L2 на повторных холодных стартах.
const MCP_SETTLE: Duration = Duration::from_millis(250);
/// Эвристика: сервер читает `AGENTS.md` по наблюдателю файла с дебаунсом 100 мс, сигнала нет.
/// Замер: 100 мс после записи мало, 200 мс хватает. Промах виден только на первом шаге.
const INSTRUCTIONS_SETTLE: Duration = Duration::from_millis(400);
const INSTRUCTIONS_FAILED: &str = "instructions_change_failed";
/// Паузы перед повтором хода, упавшего на замке общей базы SQLite. Замок живёт секунды:
/// первый повтор снимает почти все случаи, второй оставлен на тяжёлую загрузку.
const DB_LOCK_DELAYS: [Duration; 2] = [Duration::from_secs(5), Duration::from_secs(20)];
const DB_LOCK_NOTICE: &str = "OpenCode: общая база занята другим процессом, продолжаю ход";
const ABORTED: &str = "aborted";
const TERM_GRACE: Duration = Duration::from_secs(2);
const KILL_WAIT: Duration = Duration::from_secs(2);
const STREAM_BUFFER: usize = 4096;
const PATCH_BATCH: usize = 16;
/// Паузы перед подпиской заново. Сервер живёт отдельно от потока: обычно хватает первой.
const RECONNECT_DELAYS: [Duration; 4] = [
    Duration::from_millis(0),
    Duration::from_millis(200),
    Duration::from_secs(1),
    Duration::from_secs(3),
];
/// После первых пауз проекция может всё ещё отставать от потока.
const COMPACT_LOOKUP_INTERVAL: Duration = Duration::from_secs(5);
/// Хвост событий после выхода сервера.
const EXIT_DRAIN: Duration = Duration::from_millis(500);
const SESSION_TITLE: &str = "canterlot";
const STALE_INPUT_NOTICE: &str = "Ввод остался в очереди после падения и не выполнен: он снят, чтобы не исполниться вместе со следующим.";
const ERROR_TEXT_BYTES: usize = 4096;
/// Отказ доступа к подписке OpenCode Go: вход в порядке, не активна сама подписка. Сообщение
/// сервера английское и общее, а шаг владельцу нужен по-русски и без «войдите заново».
const GO_ACCESS_TEXT: &str = "Подписка OpenCode Go не активна: приостановлена, истекла или закончилась. Продлите её в OpenCode Console.";
/// Схемы `GET /openapi.json` проверенных версий (`evidence/opencode/openapi-<версия>.sha256`).
/// Порядок и набор версий те же, что в `version::VERIFIED_VERSIONS`.
pub const VERIFIED_OPENAPI_SHA256: &[(Triple, &str)] = &[
    (
        (2, 1, 4),
        "23a25e5604b1274987ab7093be1eea517bd93d588e849ea53ad93a977878db3a",
    ),
    (
        (2, 2, 5),
        "f5c4571bf7e9afc22a440875a746f593f988c4c31bf824f602601c04b20e6c8e",
    ),
    (
        (2, 2, 6),
        "4172c8b5a105c666235144d87ed9bef3baad837b7249a89fdc4af1bbf6be2b46",
    ),
    (
        (2, 4, 1),
        "6e23e77072e41a75ec55b8da91d3abb32e5c66fc4e234763ed5a02f8f28ecbbb",
    ),
    (
        (2, 4, 6),
        "3a77feefcf158f87fd43973e29622a060057bb5052c133e10e4f2561fd0a6490",
    ),
    (
        (2, 6, 0),
        "35340ff2bcd10b5f01e922cba2e62001db64ce0dac5fd80d5fa3e719650bea38",
    ),
    (
        (2, 6, 1),
        "35340ff2bcd10b5f01e922cba2e62001db64ce0dac5fd80d5fa3e719650bea38",
    ),
    (
        (2, 6, 3),
        "35340ff2bcd10b5f01e922cba2e62001db64ce0dac5fd80d5fa3e719650bea38",
    ),
    (
        (2, 6, 7),
        "6f4a211902ad6052bce828628f64eecb83a62d0fac33cc13953aea5059ea0127",
    ),
];

/// Итог проверки при старте воркера: версия CLI и каталог моделей.
#[derive(Clone, PartialEq, Eq)]
pub struct OpenCodeCatalog {
    pub version: CliVersion,
    /// Модели каталога машины по фильтру, с которым шла проба.
    pub models: Vec<catalog::ModelEntry>,
    /// Всё, что отдал OpenCode: из него каталог пересобирается при смене фильтра.
    pub available: Vec<catalog::ModelEntry>,
    /// Провайдеры с потерянным входом: их модели держатся прошлым списком.
    pub auth_required: Vec<auth::AuthMark>,
}

impl OpenCodeCatalog {
    pub fn harness(&self) -> HarnessCatalog {
        HarnessCatalog {
            harness: "opencode",
            provider: "opencode",
            title: "OpenCode",
            // Картинку примет любая сессия: модель без такого ввода получит путь к файлу.
            images: true,
            settings_midsession: true,
            settings_midsession_effort: true,
            goals: false,
            sandbox_unavailable: "",
            permission_modes: vec!["owner", "ask", "bypass", "read_only"],
            auth_required: self
                .auth_required
                .iter()
                .map(|mark| crate::adapter::AuthRequired {
                    provider: mark.provider.clone(),
                    reason: mark.reason.clone(),
                })
                .collect(),
            models: self
                .models
                .iter()
                .map(|entry| ModelCatalog {
                    id: entry.id.clone(),
                    title: entry.title.clone(),
                    efforts: entry.efforts.clone(),
                    images: entry.images,
                    context_window: entry.context_window,
                    free: entry.free,
                })
                .collect(),
        }
    }
}

#[derive(Debug)]
pub enum DiscoverError {
    Version(VersionError),
    DataRoot(LayoutError),
    /// Сервер не поднялся или не отдал список моделей.
    Catalog,
    /// Проверка не уложилась в срок: дальше ждут сопровождения других харнессов.
    Timeout,
}

// Каталоги и окружение своих данных: без них проверка версии пишет к владельцу.
async fn prepared_env(
    cfg: &OpenCodeConfig,
    layout: &DataLayout,
    tmp: PathBuf,
) -> Result<Vec<(OsString, OsString)>, LayoutError> {
    let cfg = cfg.clone();
    let layout = layout.clone();
    tokio::task::spawn_blocking(move || {
        let parent: Vec<_> = std::env::vars_os().collect();
        process::prepare_layout(&cfg, &layout, &tmp, parent)
    })
    .await
    .map_err(|error| LayoutError::Io(error.into()))?
}

/// Проверка при старте воркера; без неё харнесс не попадает в каталог.
pub async fn discover(
    cfg: &OpenCodeConfig,
    data_dir: &Path,
) -> Result<OpenCodeCatalog, DiscoverError> {
    discover_with_cache(cfg, data_dir, None, false).await
}

/// Файл в каталоге данных воркера: был ли Go в последнем принятом каталоге.
const GO_MARKER: &str = ".opencode-catalog.json";

#[derive(Serialize, Deserialize)]
struct GoMarker {
    go: bool,
}

/// Есть ли в каталоге модели подписки Go.
pub fn has_go(models: &[catalog::ModelEntry]) -> bool {
    models.iter().any(|model| {
        model
            .id
            .split_once('/')
            .is_some_and(|(provider, _)| provider == catalog::GO_PROVIDER)
    })
}

/// Был ли Go в последнем принятом каталоге; без пометки — нет.
pub fn go_remembered(data_dir: &Path) -> bool {
    read_json::<GoMarker>(&data_dir.join(GO_MARKER)).is_some_and(|marker| marker.go)
}

/// Записать пометку по принятому каталогу: по ней проба, и после перезапуска воркера тоже,
/// решает, ждать ли волну Go.
pub fn remember_go(data_dir: &Path, models: &[catalog::ModelEntry]) -> std::io::Result<()> {
    write_json(&data_dir.join(GO_MARKER), &GoMarker { go: has_go(models) })
}

/// То же с общим на процессы файлом кэша версии. `go_in_memory` — в нынешнем каталоге
/// воркера есть Go: тогда проба ждёт его волну, даже если пометка на диске не записалась.
pub async fn discover_with_cache(
    cfg: &OpenCodeConfig,
    data_dir: &Path,
    cache: Option<&Path>,
    go_in_memory: bool,
) -> Result<OpenCodeCatalog, DiscoverError> {
    discover_within_with_cache(cfg, data_dir, cache, go_in_memory, DISCOVER_LIMIT).await
}

/// При отмене сервер получает EOF и SIGTERM. Запись об использовании базы
/// сохраняется, пока не подтверждён выход ребёнка.
pub async fn discover_within(
    cfg: &OpenCodeConfig,
    data_dir: &Path,
    limit: Duration,
) -> Result<OpenCodeCatalog, DiscoverError> {
    discover_within_with_cache(cfg, data_dir, None, false, limit).await
}

async fn discover_within_with_cache(
    cfg: &OpenCodeConfig,
    data_dir: &Path,
    cache: Option<&Path>,
    go_in_memory: bool,
    limit: Duration,
) -> Result<OpenCodeCatalog, DiscoverError> {
    tokio::time::timeout(limit, discover_inner(cfg, data_dir, cache, go_in_memory))
        .await
        .map_err(|_| DiscoverError::Timeout)?
}

async fn discover_inner(
    cfg: &OpenCodeConfig,
    data_dir: &Path,
    cache: Option<&Path>,
    go_in_memory: bool,
) -> Result<OpenCodeCatalog, DiscoverError> {
    let expect_go = go_in_memory || go_remembered(data_dir);
    let layout = DataLayout::for_worker(cfg, data_dir);
    let env = prepared_env(cfg, &layout, layout.tmp())
        .await
        .map_err(DiscoverError::DataRoot)?;
    let _admission = database::Startup::new(&layout.data_home(), database::Access::Ordinary)
        .map_err(|_| {
            tracing::debug!(kind = database::BUSY, "OpenCode database busy");
            DiscoverError::Catalog
        })?;
    let version = version::check_with_cache(
        &cfg.executable,
        &env,
        crate::adapter::cli_version::DEFAULT_PROBE_DEADLINE,
        cache,
    )
    .await
    .map_err(DiscoverError::Version)?;
    let policy = version::LayerPolicy::for_version(&version);
    let available = probe_models(cfg, env, &layout.tmp(), policy, expect_go)
        .await
        .map_err(|_| DiscoverError::Catalog)?;
    let (available, auth_required) = available;
    let models = catalog::select(&available, &catalog::Filter::from_config(cfg));
    Ok(OpenCodeCatalog {
        version,
        models,
        available,
        auth_required,
    })
}

// Сервер ждёт активации плагинов 5 с и отвечает 503: это «ещё нет», а не отказ. Плагины
// владельца на холодном старте дольше этого срока.
async fn models_reply(http: &Http, path: &str, limit: Duration) -> Result<Value, HttpError> {
    let deadline = Instant::now() + limit;
    loop {
        match http.get(path, REQUEST_WAIT).await {
            Err(HttpError::Status { status: 503, .. }) if Instant::now() < deadline => {
                tokio::time::sleep(POLL_EVERY).await;
            }
            reply => return reply,
        }
    }
}

fn go_models_ready(models: &Value, requested: &str) -> bool {
    models["data"]
        .as_array()
        .into_iter()
        .flatten()
        .any(|model| {
            let Some(provider) = model["providerID"].as_str() else {
                return false;
            };
            let Some(id) = model["id"].as_str() else {
                return false;
            };
            format!("{provider}/{id}") == requested
        })
}

fn named_dispatch_ready(
    registry: bool,
    ready: bool,
    ready_model: Option<&str>,
    requested: &str,
) -> bool {
    !registry || (ready && ready_model == Some(requested))
}

async fn go_model_list(http: &Http, requested: &str, limit: Duration) -> Value {
    let deadline = Instant::now() + limit;
    let mut last = Value::Null;
    loop {
        let now = Instant::now();
        if now >= deadline {
            return last;
        }
        let reply = match models_reply(http, "/api/model", deadline - now).await {
            Ok(reply) => reply,
            Err(_) => return last,
        };
        last = reply;
        if go_models_ready(&last, requested) || Instant::now() >= deadline {
            return last;
        }
        tokio::time::sleep(POLL_EVERY).await;
    }
}

/// Модели провайдеров, которые попадут в каталог: Go и перечисленные в `providers`.
/// Прочие провайдеры владельца появляются и пропадают сами и затишью не мешают.
fn kept_models(models: &Value, providers: &[String]) -> BTreeSet<(String, String)> {
    models["data"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|model| {
            let provider = model["providerID"].as_str()?;
            let id = model["id"].as_str()?;
            (provider == catalog::GO_PROVIDER || providers.iter().any(|name| name == provider))
                .then(|| (provider.to_owned(), id.to_owned()))
        })
        .collect()
}

fn all_providers_present(seen: &BTreeSet<(String, String)>, providers: &[String]) -> bool {
    std::iter::once(catalog::GO_PROVIDER)
        .chain(providers.iter().map(String::as_str))
        .all(|wanted| seen.iter().any(|(provider, _)| provider == wanted))
}

/// Пора ли перестать ждать волны. Когда Go ждут, без него проба идёт до `GO_SETTLE`.
fn models_settled(
    seen: &BTreeSet<(String, String)>,
    providers: &[String],
    quiet_for: Duration,
    expect_go: bool,
) -> bool {
    all_providers_present(seen, providers)
        || (quiet_for >= MODEL_QUIET
            && if expect_go {
                seen.iter()
                    .any(|(provider, _)| provider == catalog::GO_PROVIDER)
            } else {
                !seen.is_empty()
            })
}

// Список моделей зависит от учётных данных и конфигурации, поэтому его отдаёт сам сервер.
// Запуск короткий и без сессий, на общей базе canterlot это безопасно.
async fn probe_models(
    cfg: &OpenCodeConfig,
    mut env: Vec<(OsString, OsString)>,
    workdir: &Path,
    policy: version::LayerPolicy,
    expect_go: bool,
) -> Result<(Vec<catalog::ModelEntry>, Vec<auth::AuthMark>), ()> {
    let lazy_models = policy.lazy_models();
    let password = random_password();
    env.push(("OPENCODE_PASSWORD".into(), password.clone().into()));
    if let Some(content) = mcp::probe_config_content(policy) {
        // Проба заводит временную сессию и активирует плагины на общей базе: без слоя
        // `opencode.goal` поставил бы на паузу цель живого сервера владельца.
        env.push(("OPENCODE_CONFIG_CONTENT".into(), content.into()));
    }
    let mut proc = ServerProcess::spawn_probe(&cfg.executable, workdir, &env)
        .await
        .map_err(drop)?;
    let models = async {
        let base = proc.ready_url(READY_WAIT).await.map_err(drop)?;
        let http = Http::new(base, password).await.map_err(drop)?;
        let models = models_reply(&http, "/api/model", DISCOVER_WAIT)
            .await
            .map_err(drop)?;
        let empty = models["data"].as_array().is_none_or(Vec::is_empty);
        // Непустой первый ответ без ожидаемого Go — та же первая волна, только список уже
        // поднят: волну Go ждём опросом, временная сессия для этого не нужна.
        let go_missing = expect_go
            && !kept_models(&models, &cfg.providers)
                .iter()
                .any(|(provider, _)| provider == catalog::GO_PROVIDER);
        let models = if lazy_models && (empty || go_missing) {
            // 2.4.1 поднимает локацию, модели и поставщиков лениво: до первой сессии
            // `/api/model` пуст, а после неё список наполняется волнами — сперва
            // встроенные провайдеры, затем настроенные. При входе аккаунтом первая волна —
            // одни `opencode`, даже модели Go в ней под этим провайдером, а Go приходит
            // следующей. Заводим временную сессию и ждём модели Go и всех перечисленных
            // провайдеров либо затишья списка (`models_settled`), затем убираем её за собой.
            let id = if empty {
                let session = http
                    .post("/api/session", &json!({}), DISCOVER_WAIT)
                    .await
                    .ok();
                session
                    .as_ref()
                    .and_then(|reply| reply.pointer("/data/id"))
                    .and_then(Value::as_str)
                    .map(str::to_owned)
            } else {
                None
            };
            let mut models = models;
            if !empty || id.is_some() {
                let settle = if expect_go { GO_SETTLE } else { MODEL_SETTLE };
                let deadline = Instant::now() + settle;
                let mut seen = kept_models(&models, &cfg.providers);
                let mut changed = Instant::now();
                while !models_settled(&seen, &cfg.providers, changed.elapsed(), expect_go)
                    && Instant::now() < deadline
                {
                    tokio::time::sleep(POLL_EVERY).await;
                    models = models_reply(&http, "/api/model", DISCOVER_WAIT)
                        .await
                        .map_err(drop)?;
                    let now = kept_models(&models, &cfg.providers);
                    if now != seen {
                        seen = now;
                        changed = Instant::now();
                    }
                }
                if let Some(id) = &id {
                    let _ = http
                        .delete(&format!("/api/session/{id}"), &[], REQUEST_WAIT)
                        .await;
                }
            }
            models
        } else {
            models
        };
        let default = http.get("/api/model/default", REQUEST_WAIT).await.ok();
        // Потерянный вход Console виден только здесь (`status.status == "needs_auth"`):
        // каталог моделей о нём молчит, а список провайдеров уже мог опустеть.
        let auth_required = if lazy_models {
            http.get("/api/integration/opencode", REQUEST_WAIT)
                .await
                .ok()
                .map(|reply| auth::marks(&reply))
                .unwrap_or_default()
        } else {
            Vec::new()
        };
        Ok((catalog::available(&models, default.as_ref()), auth_required))
    }
    .await;
    proc.close_stdin();
    if tokio::time::timeout(TERM_GRACE, proc.wait()).await.is_err() {
        proc.signal(rustix::process::Signal::KILL);
        let _ = tokio::time::timeout(KILL_WAIT, proc.wait()).await;
    }
    models
}

/// Каталог команд и навыков: короткий сервер, `GET /api/command` и `GET /api/skill`.
/// Ответы не journalются: наружу уходят только имя, описание и вид записи.
pub async fn catalog_probe(
    cfg: &OpenCodeConfig,
    data_dir: &Path,
    version: &str,
) -> Option<Vec<crate::machine::slash_catalog::CatalogEntry>> {
    let layout = DataLayout::for_worker(cfg, data_dir);
    let mut env = prepared_env(cfg, &layout, layout.tmp()).await.ok()?;
    let password = format!("opencode-catalog-{}", uuid::Uuid::now_v7());
    env.push(("OPENCODE_PASSWORD".into(), password.clone().into()));
    let policy = version::LayerPolicy::for_label(version);
    if let Some(content) = mcp::probe_config_content(policy) {
        // Проба поднимает сервер на общей базе и активирует плагины: без слоя цель
        // владельца в живом процессе была бы поставлена на паузу.
        env.push(("OPENCODE_CONFIG_CONTENT".into(), content.into()));
    }
    let mut proc = ServerProcess::spawn_probe(&cfg.executable, &layout.tmp(), &env)
        .await
        .ok()?;
    let result = async {
        let base = proc.ready_url(READY_WAIT).await.ok()?;
        let http = Http::new(base, password).await.ok()?;
        let commands = models_reply(&http, "/api/command", DISCOVER_WAIT)
            .await
            .ok()?;
        let skills = models_reply(&http, "/api/skill", DISCOVER_WAIT)
            .await
            .ok()?;
        let mut entries = crate::machine::slash_catalog::parse_opencode_commands(&commands);
        entries.extend(crate::machine::slash_catalog::parse_opencode_skills(
            &skills,
        ));
        Some(entries)
    }
    .await;
    proc.close_stdin();
    if tokio::time::timeout(TERM_GRACE, proc.wait()).await.is_err() {
        proc.signal(rustix::process::Signal::KILL);
        let _ = tokio::time::timeout(KILL_WAIT, proc.wait()).await;
    }
    result
}

fn version_failure(error: VersionError) -> AdapterError {
    AdapterError::StartFailed(match error {
        VersionError::NotFound => "cli_not_found",
        VersionError::BelowMinimum(_) => "cli_too_old",
        VersionError::Timeout => "cli_version_timeout",
        _ => "cli_version_failed",
    })
}

fn version_label(version: &CliVersion) -> &str {
    match version {
        CliVersion::Verified(label) | CliVersion::UntestedNewer(label) => label,
    }
}

/// Нативный id сессии: только он попадает в путь HTTP без экранирования.
fn valid_session_id(id: &str) -> bool {
    id.strip_prefix("ses_").is_some_and(|rest| {
        !rest.is_empty()
            && rest.len() <= 200
            && rest
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-')
    })
}

/// Нативные id проверяются до первого действия с ними: уборка журнали сирот и запрос
/// форка идут по id, поэтому битый или родительский id нельзя даже трогать.
fn validate_start_ids(spec: &StartSpec) -> Result<(), AdapterError> {
    // Пока адаптер не проверяет границу ветки, нельзя подменять её полной копией истории.
    if spec.fork.as_ref().is_some_and(|fork| fork.is_branch()) {
        return Err(AdapterError::ForkFailed);
    }
    if let Some(native) = spec.native_conversation_id.as_deref() {
        if !valid_session_id(native) {
            return Err(AdapterError::StartFailed("resume_failed"));
        }
        if let Some(fork) = spec.fork.as_ref()
            && (!valid_session_id(&fork.parent_native_id) || native == fork.parent_native_id)
        {
            // Управляемая копия не может быть родителем: иначе журнал и PATCH задели бы его.
            return Err(AdapterError::StartFailed("resume_failed"));
        }
    } else if let Some(fork) = spec.fork.as_ref()
        && !valid_session_id(&fork.parent_native_id)
    {
        return Err(AdapterError::ForkFailed);
    }
    Ok(())
}

/// Подтверждается только ревизия, которую этот запуск сам установил в новой
/// сессии. Возобновление и форк наследуют прежнюю системную инструкцию и могут
/// добавить к ней новую, но убрать старую не умеют; доказать, что модель видит
/// именно текущую, по ним нельзя. Ноль — обычный ход без подтверждения.
fn inline_installed_on_launch(fresh_session: bool, revision: u64) -> u64 {
    if fresh_session && revision > 0 {
        revision
    } else {
        0
    }
}

/// `provider/model` каталога в `Model.Ref`; усилие OpenCode называет вариантом.
fn model_ref(model: &str, effort: &str) -> Option<Value> {
    let (provider, id) = model.split_once('/')?;
    let mut reference = json!({"id": id, "providerID": provider});
    if !effort.is_empty() && effort != catalog::NO_VARIANT {
        reference["variant"] = effort.into();
    }
    Some(reference)
}

fn permission_mode_label(mode: PermissionMode) -> &'static str {
    match mode {
        PermissionMode::Owner => "owner",
        PermissionMode::Ask => "ask",
        PermissionMode::Bypass => "bypass",
        PermissionMode::ReadOnly => "read_only",
    }
}

fn owner_instructions() -> InstructionSpec {
    InstructionSpec {
        mode: InstructionMode::Owner,
        text: String::new(),
        preset_id: None,
        revision: 0,
        title: String::new(),
    }
}

fn random_password() -> String {
    let bytes: [u8; 32] = rand::random();
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .ok()
        .and_then(|elapsed| u64::try_from(elapsed.as_millis()).ok())
        .unwrap_or(0)
}

fn session_id() -> String {
    format!("ses_{}", Uuid::now_v7().simple())
}

// Ход сервера закрывает одно терминальное событие: поддерживается строго один ввод.
#[derive(Default)]
struct Delivery {
    /// Ввод, чей конец хода ждём; ставится до запроса, события могут обогнать ответ.
    active: Option<Uuid>,
    /// Доказательства нет, супервизору сказано `Undetermined`.
    unconfirmed: Option<Uuid>,
    /// Последний принятый ввод: ему приписываются запуски без ввода.
    last: Option<Uuid>,
    /// Идёт запуск без ввода, приписанный этой команде.
    adopted: Option<Uuid>,
    /// `active` записан в очередь сервера.
    enqueued: bool,
    /// `active` стал сообщением: терминал периода закрывает и его.
    delivered: bool,
    /// Идёт период, начатый не вводом `active`: его конец может оказаться чужим.
    foreign: bool,
    /// Ход закрыт по проекции: терминал этого периода мог ещё идти по новому потоку.
    stale_terminal: bool,
    /// Отправленные вливания именно текущего active. Даже при потере ответа их
    /// доставку ещё должна подтвердить пользовательская запись в истории.
    native_steers: HashSet<String>,
}

impl Delivery {
    fn set_active(&mut self, command: Option<Uuid>) {
        self.active = command;
        self.native_steers.clear();
    }
}

/// Чтение проекций после `Undetermined`. Отдельная задача: итог ждёт в `self`, а не на
/// стеке `next_event`, который супервизор бросает.
struct Lookup {
    command: Uuid,
    task: tokio::task::JoinHandle<bool>,
}

impl Drop for Lookup {
    fn drop(&mut self) {
        self.task.abort();
    }
}

struct PendingCompaction {
    session: String,
    id: String,
    command_anchor: Option<Uuid>,
    /// Проекция дополняет живой поток только пока его состояние не ушло вперёд.
    projection_effects_current: bool,
}

/// Чтение строки сжатия не должно задерживать поток и учёт токенов.
struct CompactLookup {
    task: tokio::task::JoinHandle<Result<(), RunFailure>>,
}

impl Drop for CompactLookup {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn compact_lookup_done(lookup: &mut Option<CompactLookup>) -> Option<Result<(), RunFailure>> {
    match lookup {
        Some(pending) => (&mut pending.task).await.ok(),
        None => std::future::pending().await,
    }
}

fn compact_result(message: &Value, id: &str) -> Option<Result<(), RunFailure>> {
    if message["id"].as_str() != Some(id)
        || message["type"] != "compaction"
        || message["reason"] != "manual"
    {
        return None;
    }
    match message["status"].as_str() {
        Some("completed") => Some(Ok(())),
        Some("failed") => Some(Err(RunFailure::from_error(message.get("error")))),
        _ => None,
    }
}

/// Повторное чтение списка MCP после `mcp.status.changed`. Задача отдельная, чтобы
/// ожидание HTTP не держало ход и подтверждения; пачка событий даёт одно чтение.
struct McpRefresh {
    seq: u64,
    task: tokio::task::JoinHandle<Result<Value, HttpError>>,
}

impl Drop for McpRefresh {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// Список фоновых команд после прерывания; отдельная задача по той же причине.
struct ShellList {
    command: Uuid,
    task: tokio::task::JoinHandle<Option<Value>>,
}

impl Drop for ShellList {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn shells_done(list: &mut Option<ShellList>) -> Option<Value> {
    match list {
        Some(pending) => (&mut pending.task).await.ok().flatten(),
        None => std::future::pending().await,
    }
}

async fn lookup_done(lookup: &mut Option<Lookup>) -> bool {
    match lookup {
        Some(pending) => (&mut pending.task).await.unwrap_or(false),
        None => std::future::pending().await,
    }
}

async fn mcp_refresh_done(
    refresh: &mut Option<McpRefresh>,
) -> Option<(u64, Result<Value, HttpError>)> {
    match refresh {
        Some(pending) => {
            let seq = pending.seq;
            let result = (&mut pending.task).await.unwrap_or(Err(HttpError::Lost));
            Some((seq, result))
        }
        None => std::future::pending().await,
    }
}

/// Продолжение хода после замка базы: пауза и `prompt` отдельной задачей, чтобы
/// `next_event` не стоял и не терял события.
struct DbRetry {
    command: Uuid,
    failure: RunFailure,
    id: String,
    task: tokio::task::JoinHandle<Result<Value, HttpError>>,
}

impl Drop for DbRetry {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn retry_done(retry: &mut Option<DbRetry>) -> (String, Result<Value, HttpError>) {
    match retry {
        Some(pending) => {
            let id = pending.id.clone();
            let result = (&mut pending.task).await.unwrap_or(Err(HttpError::Lost));
            (id, result)
        }
        None => std::future::pending().await,
    }
}

async fn steers_done(lookups: &mut JoinSet<(Uuid, bool)>) -> Option<(Uuid, bool)> {
    if lookups.is_empty() {
        return std::future::pending().await;
    }
    lookups.join_next().await.and_then(Result::ok)
}

/// Подписка и чтение проекций в отдельной задаче: `next_event` могут бросить в любой момент.
struct Resync {
    reason: ResyncReason,
    task: tokio::task::JoinHandle<Option<Resynced>>,
}

#[derive(Clone, Copy)]
enum ResyncReason {
    Reconnect,
    LostEvent,
    AmbiguousNativeTerminal { command: Uuid, steer_count: usize },
}

struct Resynced {
    /// `None`: поток жив, потерян один кадр, подписываться заново незачем.
    stream: Option<EventStream>,
    snapshot: Snapshot,
}

impl Drop for Resync {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn resync_done(resync: &mut Option<Resync>) -> Option<Resynced> {
    match resync {
        Some(pending) => (&mut pending.task).await.ok().flatten(),
        None => std::future::pending().await,
    }
}

async fn subscribe(http: &Http, wait: Duration) -> Option<EventStream> {
    let response = http.events(wait).await.ok()?;
    let (sender, mut items) = mpsc::channel(STREAM_BUFFER);
    let task = tokio::spawn(sse::pump(response, sender));
    let stream = async {
        while let Some(item) = items.recv().await {
            match item {
                StreamItem::Event(event) if event["type"] == "server.connected" => return true,
                StreamItem::Ended => return false,
                _ => {}
            }
        }
        false
    };
    let connected = tokio::time::timeout(wait, stream).await;
    let stream = EventStream { items, task };
    matches!(connected, Ok(true)).then_some(stream)
}

// Правила потомку ставятся отдельно: завершённого уже нет, остальной сохранил бы прежние.
// Пачками, а не по одному: это ждёт цикл супервизора, а с ним решения и остановка.
async fn patch_children(http: &Http, children: &[String], body: &Value) -> Result<(), HttpError> {
    for batch in children.chunks(PATCH_BATCH) {
        let mut patches = JoinSet::new();
        for child in batch {
            let (http, body) = (http.clone(), body.clone());
            let path = format!("/api/session/{child}");
            patches.spawn(async move { http.patch(&path, &body, REQUEST_WAIT).await });
        }
        while let Some(done) = patches.join_next().await {
            match done.map_err(|_| HttpError::Lost)? {
                Ok(_) | Err(HttpError::Status { status: 404, .. }) => {}
                Err(error) => return Err(error),
            }
        }
    }
    Ok(())
}

// Подписка раньше чтения: иначе событие между ними потеряно навсегда.
async fn resubscribe(http: Http, session: String, children: Vec<String>) -> Option<Resynced> {
    for delay in RECONNECT_DELAYS {
        tokio::time::sleep(delay).await;
        let Some(stream) = subscribe(&http, REQUEST_WAIT).await else {
            continue;
        };
        if let Ok(snapshot) = reconcile::read(&http, &session, children.clone()).await {
            return Some(Resynced {
                stream: Some(stream),
                snapshot,
            });
        }
    }
    None
}

// Поток жив, поэтому сбой чтения (500, срок, замок базы) повторяется с теми же паузами,
// что и подписка: потерянный кадр мог быть концом хода, и без проекции его не узнать.
async fn reread(
    http: Http,
    session: String,
    children: Vec<String>,
    terminal: Option<(String, HashSet<String>)>,
) -> Option<Resynced> {
    let read = async {
        for delay in RECONNECT_DELAYS {
            tokio::time::sleep(delay).await;
            if let Ok(snapshot) = reconcile::read(&http, &session, children.clone()).await
                && terminal
                    .as_ref()
                    .is_none_or(|(id, steers)| snapshot.input_terminal(id, steers).is_some())
            {
                return Some(Resynced {
                    stream: None,
                    snapshot,
                });
            }
        }
        None
    };
    if terminal.is_some() {
        // Поток жив. Для неоднозначного терминала не ждём проекцию бесконечно.
        tokio::time::timeout(REQUEST_WAIT, read)
            .await
            .ok()
            .flatten()
    } else {
        read.await
    }
}

/// Настройки сессии на случай отказа во вводе.
struct Settings {
    mode: PermissionMode,
    model: String,
    effort: String,
    instructions: InstructionSpec,
}

struct EventStream {
    items: mpsc::Receiver<StreamItem>,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for EventStream {
    fn drop(&mut self) {
        self.task.abort();
    }
}

pub struct OpenCodeAdapter {
    cfg: OpenCodeConfig,
    exec_dir: PathBuf,
    deadline: Duration,
    /// Первый срок пробы `--version`; повтор идёт с удвоенным сроком.
    cli_version_probe: Duration,
    /// Общий на процессы файл успешных проб: переживает смену сопровождения.
    cli_version_cache: Option<PathBuf>,
    stop_grace: Duration,
    ready_wait: Duration,
    /// Срок ленивых частей сервера после строки готовности: MCP без изоляции, агенты, модели.
    warmup_wait: Duration,
    /// Срок доказательства изоляции MCP: не зависит от готовности строки CLI.
    mcp_wait: Duration,
    relay_executable: Option<PathBuf>,
    start_attempted: bool,
    /// Делегированная сессия: ни серверов владельца, ни репозиторной конфигурации.
    isolate_mcp: bool,
    /// `[execution].delegate_mcp_servers`: серверы владельца, разрешённые делегату.
    delegate_mcp: Vec<String>,
    /// Разрешённые серверы, оставленные в копиях конфигурации последнего запуска.
    delegate_mcp_kept: Vec<String>,
    /// Пропущенные разрешённые серверы, о которых уже сообщено.
    delegate_mcp_reported: Vec<String>,
    /// Последний опубликованный снимок MCP: одинаковый повтор не шлём.
    mcp_snapshot: Vec<canterlot_proto::worker::v1::McpServerStatus>,
    /// Номер наблюдённой смены и номер, уже учтённый чтением списка.
    mcp_change_seq: u64,
    mcp_refreshed_seq: u64,
    /// Перечитывание `GET /api/mcp` после `mcp.status.changed`: одна задача на пачку.
    mcp_refresh: Option<McpRefresh>,
    proc: Option<ServerProcess>,
    http: Option<Http>,
    stream: Option<EventStream>,
    broker: Option<Broker>,
    events: VecDeque<AdapterEvent>,
    translator: Option<Translator>,
    delivery: Delivery,
    lookup: Option<Lookup>,
    /// Продолжение хода после временного отказа общей базы.
    db_retry: Option<DbRetry>,
    /// Сколько продолжений уже истрачено в этом ходе.
    db_resumes: usize,
    /// Паузы повтора на замке базы: сроки меняются только тестом.
    db_lock_delays: Vec<Duration>,
    /// Сверки влитых вводов после `Undetermined`: у каждой команды своя задача,
    /// чужой ход они не трогают.
    steer_lookups: JoinSet<(Uuid, bool)>,
    /// Вливания без доказательства: их может подтвердить очередь сервера.
    steer_pending: HashSet<Uuid>,
    shells: Option<ShellList>,
    resync: Option<Resync>,
    native_input_epoch: u64,
    /// Сервер может выполнять ход, ещё не приписанный команде супервизора.
    native_observed_running: bool,
    /// Оборванный хвост, потерянный ввод или незакрытые запросы требуют новой сверки.
    native_unsettled_projection: bool,
    /// Вызовы, чей результат ещё не пришёл: пометка «Разрешено правилами CLI» ставится
    /// на результат, а начало уходит сразу по готовности входа — иначе скорость врёт.
    /// Ключ — блок вызова, значение — пара для `cli_mark`.
    pending_marks: HashMap<Uuid, String>,
    /// Вызовы, по которым был запрос: пометки CLI у них нет.
    asked: HashSet<String>,
    requests: Requests,
    limits_calls: HashMap<Uuid, String>,
    refusals: JoinSet<()>,
    /// Снимки фоновых команд для журнала сирот.
    shell_journal: JoinSet<()>,
    /// Журнал сирот живой сессии: снимки идут строго по очереди.
    orphan_journal: Option<orphans::Journal>,
    session: String,
    mode: PermissionMode,
    /// Боковой чат (`canterlot_mcp: "side"`): в `read_only` запрещены и подагенты.
    side: bool,
    /// На сервере могли остаться другие правила: перед вводом они ставятся заново.
    rules_dirty: bool,
    /// Режим только что вышел из `read_only`: первому вводу после этого нужно напоминание.
    exit_note: bool,
    model: String,
    effort: String,
    /// То же для модели.
    model_dirty: bool,
    /// Варианты доступных моделей: сервер принимает неизвестный и падает только на ходе.
    variants: HashMap<String, Vec<String>>,
    /// Какие модели принимают картинки.
    image_models: HashMap<String, bool>,
    /// Инструкции, которые считает действующими хаб.
    instructions: InstructionSpec,
    /// Инструкции на сервере: после отказа во вводе расходятся с `instructions`.
    applied: InstructionSpec,
    /// Ревизия согласия на подсказку следующего сообщения; ноль — инструкции нет.
    inline_revision: u64,
    /// Ревизия, с которой текущий сервер действительно получил инструкцию.
    inline_installed: u64,
    /// Спека запуска: перезапуск повторяет её с той же сессией.
    spec: Option<StartSpec>,
    /// Сжатие в этом периоде отказало из-за переполнения: сервер больше ничего не сделает.
    overflowed: bool,
    /// Отказы подряд: повтор предлагает сжатие.
    stuck: failure::StuckWatch,
    /// Сообщение ручного сжатия, чей итог ждёт супервизор.
    compaction: Option<PendingCompaction>,
    compact_lookup: Option<CompactLookup>,
    version: Option<CliVersion>,
    /// Момент, после которого хвост потока больше не ждём.
    exit: Option<(Option<ExitStatus>, Instant)>,
    /// Поток потерян, сервер получил SIGTERM: срок до SIGKILL.
    kill_at: Option<Instant>,
    exited: bool,
    /// Метка входа в данных воркера: её содержимое на запуске процесса.
    login_stamp: Option<PathBuf>,
    /// Файл просьбы о повторной пробе каталога после отказа хода.
    login_reprobe: Option<PathBuf>,
    /// Содержимое метки на запуске процесса: смена значит вход после запуска.
    login_identity: Option<String>,
    /// Ход упал на входе: следующий ввод перезапустит процесс, если метка сменилась.
    login_relaunch: bool,
    /// Проверить `needs_auth` живого сервера после отказа хода.
    needs_auth_check: bool,
    /// Приватный opt-in вертикального захвата: выключен у всех обычных сессий,
    /// включается только тестом или будущей активацией. Выключенный путь не
    /// делает ни одного лишнего запроса.
    settled_enabled: bool,
    /// Ход, чьё доказательство готовится после `RunFinished`.
    settled_pending: Option<settled::SettledPending>,
    /// Фоновый захват завершённого хода; снятие по `Drop` прерывает задачу.
    settled_task: Option<settled::SettledCaptureTask>,
    /// Готовое доказательство последнего завершённого хода: один `take`.
    settled_ready: Option<reconcile::capture::SettledEvidence>,
    /// Привязки готового доказательства: `take` сверяет их с текущим адаптером.
    settled_ready_bindings: Option<settled::SettledBindings>,
    /// События конца хода, удержанные завершающей фазой до разрешения захвата:
    /// `RunFinished` первым, дальше фон, `AwaitingInput` и последующие.
    settled_finish: Option<Vec<AdapterEvent>>,
    /// Сколько событий в начале очереди старше удержанных: они выходят наружу
    /// обычным путём во время фазы, удержанные встанут ровно после них.
    settled_older: usize,
    /// Жёсткий срок завершающей фазы; тест ужимает, продакшн — короткий срок выше.
    settled_finish_wait: Duration,
    /// Только тесты: явный двойник доверенного процесса владельца, когда живого
    /// `ServerProcess` у стенда нет. В продакшне поля нет.
    #[cfg(test)]
    settled_proc_double: Option<(u32, u64)>,
    /// Живой каталог проектных навыков этого процесса: только память.
    live_catalog: live_catalog::LiveCatalog,
    /// Срок одного запроса каталога: тесты ужимают, в бою десять секунд.
    catalog_timeout: Duration,
    /// Явная привязка именованного профиля Go; `None` — прежний путь адаптера.
    go_profile: Option<go_profile::GoProfileBinding>,
    /// Точная нативная привязка Go для подготовленного профиля OpenCode.
    native_go: Option<native_go::NativeGoProfile>,
    /// Точная аренда реестра и удерживаемый допуск прогрева для реестрового пути.
    go_registry: Option<go_warmup::GoRegistryRuntime>,
    /// Durable guard текущего сервера реестрового пути: снимается только по
    /// доказанному выходу процесса, publish переживает потерю сопровождения.
    go_process_guard: Option<ProfileProcessGuard>,
    /// Готовность каталога текущего процесса для выбранной модели, отдельная от маркера.
    go_catalog_ready: bool,
    go_catalog_model: Option<String>,
    /// Оба конструктора профиля вызваны в одном адаптере: запуск отвергается.
    go_builder_conflict: bool,
    /// Активный приватный каталог конфигурации текущего процесса профиля Go.
    go_profile_config_dir: Option<PathBuf>,
    /// Предупреждение о выключенном проектном конфиге уже отдано этому исполнению.
    go_project_warned: bool,
    /// Только тестовый шов L2: заменяет лишь endpoint уже собранной конфигурации
    /// именованного профиля на проверенный loopback. В продуктовой сборке отсутствует.
    #[cfg(feature = "opencode-live")]
    go_profile_loopback: Option<String>,
}

impl OpenCodeAdapter {
    pub fn new(cfg: OpenCodeConfig, exec_dir: PathBuf, deadline: Duration) -> Self {
        let layout = DataLayout::for_execution(&cfg, &exec_dir);
        let login_stamp = layout
            .root()
            .join(crate::adapter::opencode::auth_cli::STAMP);
        let login_reprobe = auth::reprobe_at(layout.root());
        Self {
            cfg,
            exec_dir,
            deadline,
            cli_version_probe: crate::adapter::cli_version::DEFAULT_PROBE_DEADLINE,
            cli_version_cache: None,
            stop_grace: Duration::from_secs(5),
            ready_wait: READY_WAIT,
            warmup_wait: READY_WAIT,
            mcp_wait: MCP_READY_WAIT,
            relay_executable: None,
            start_attempted: false,
            proc: None,
            http: None,
            stream: None,
            broker: None,
            events: VecDeque::new(),
            translator: None,
            delivery: Delivery::default(),
            lookup: None,
            db_retry: None,
            db_resumes: 0,
            db_lock_delays: DB_LOCK_DELAYS.to_vec(),
            steer_lookups: JoinSet::new(),
            steer_pending: HashSet::new(),
            shells: None,
            resync: None,
            native_input_epoch: 0,
            native_observed_running: false,
            native_unsettled_projection: false,
            pending_marks: HashMap::new(),
            asked: HashSet::new(),
            requests: Requests::default(),
            limits_calls: HashMap::new(),
            refusals: JoinSet::new(),
            shell_journal: JoinSet::new(),
            orphan_journal: None,
            session: String::new(),
            mode: PermissionMode::Owner,
            side: false,
            rules_dirty: false,
            exit_note: false,
            model: String::new(),
            effort: String::new(),
            model_dirty: false,
            variants: HashMap::new(),
            image_models: HashMap::new(),
            instructions: owner_instructions(),
            applied: owner_instructions(),
            inline_revision: 0,
            inline_installed: 0,
            isolate_mcp: false,
            delegate_mcp: Vec::new(),
            delegate_mcp_kept: Vec::new(),
            delegate_mcp_reported: Vec::new(),
            mcp_snapshot: Vec::new(),
            mcp_change_seq: 0,
            mcp_refreshed_seq: 0,
            mcp_refresh: None,
            spec: None,
            overflowed: false,
            stuck: failure::StuckWatch::default(),
            compaction: None,
            compact_lookup: None,
            version: None,
            exit: None,
            kill_at: None,
            exited: false,
            login_stamp: Some(login_stamp),
            login_reprobe: Some(login_reprobe),
            login_identity: None,
            login_relaunch: false,
            needs_auth_check: false,
            settled_enabled: false,
            settled_pending: None,
            settled_task: None,
            settled_ready: None,
            settled_ready_bindings: None,
            settled_finish: None,
            settled_older: 0,
            settled_finish_wait: settled::SETTLED_FINISH_WAIT,
            #[cfg(test)]
            settled_proc_double: None,
            live_catalog: live_catalog::LiveCatalog::new(),
            catalog_timeout: Duration::from_secs(10),
            go_profile: None,
            native_go: None,
            go_registry: None,
            go_process_guard: None,
            go_catalog_ready: false,
            go_catalog_model: None,
            go_builder_conflict: false,
            go_profile_config_dir: None,
            go_project_warned: false,
            #[cfg(feature = "opencode-live")]
            go_profile_loopback: None,
        }
    }

    pub fn with_catalog_timeout(mut self, timeout: Duration) -> Self {
        self.catalog_timeout = timeout;
        self
    }

    /// Явно включает именованный профиль OpenCode Go. Привязка не хранится в
    /// `StartSpec.profile` и не меняет поведение адаптера без вызова.
    pub fn with_go_profile(mut self, binding: go_profile::GoProfileBinding) -> Self {
        if self.go_registry.is_some() || self.native_go.is_some() {
            self.go_builder_conflict = true;
            return self;
        }
        self.go_profile = Some(binding);
        self.go_profile_config_dir = None;
        self.login_stamp = None;
        self.login_reprobe = None;
        self.login_identity = None;
        self.login_relaunch = false;
        self.needs_auth_check = false;
        self
    }

    /// Будущий нативный запуск подготовленного профиля OpenCode по точной привязке.
    /// До реализации режим закрыт и отказывает до запуска процесса.
    #[allow(dead_code)]
    pub(crate) fn with_native_go_profile(
        self,
        config: std::sync::Arc<crate::config::WorkerConfig>,
        binding: canterlot_proto::worker::v1::GoNativeExecutionBinding,
    ) -> Self {
        self.with_native_go_profile_env(config, binding, None)
    }

    #[cfg(feature = "test-seams")]
    pub fn with_native_go_profile_for_test(
        self,
        config: std::sync::Arc<crate::config::WorkerConfig>,
        binding: canterlot_proto::worker::v1::GoNativeExecutionBinding,
        inherited_env: Vec<(std::ffi::OsString, std::ffi::OsString)>,
    ) -> Self {
        self.with_native_go_profile_env(config, binding, Some(inherited_env))
    }

    fn with_native_go_profile_env(
        mut self,
        config: std::sync::Arc<crate::config::WorkerConfig>,
        binding: canterlot_proto::worker::v1::GoNativeExecutionBinding,
        inherited_env: Option<Vec<(std::ffi::OsString, std::ffi::OsString)>>,
    ) -> Self {
        if self.go_profile.is_some() || self.go_registry.is_some() || self.native_go.is_some() {
            self.go_builder_conflict = true;
            return self;
        }
        self.native_go = Some(native_go::NativeGoProfile::new(
            config,
            binding,
            inherited_env,
        ));
        self.login_stamp = None;
        self.login_reprobe = None;
        self.login_identity = None;
        self.login_relaunch = false;
        self.needs_auth_check = false;
        self
    }

    /// Тестовый L2-шов: только проверенный loopback-адрес `/go/v1` для уже
    /// собранной синтетической конфигурации именованного профиля.
    #[cfg(feature = "opencode-live")]
    pub fn with_go_profile_loopback(mut self, url: &str) -> Result<Self, &'static str> {
        go_profile::validate_loopback_url(url)?;
        self.go_profile_loopback = Some(url.to_owned());
        Ok(self)
    }

    pub(crate) fn layout(&self) -> DataLayout {
        if let Some(root) = self.native_go.as_ref().and_then(|native| native.root()) {
            return DataLayout::for_profile(root.to_path_buf());
        }
        if let Some(binding) = &self.go_profile {
            binding.layout()
        } else {
            DataLayout::for_execution(&self.cfg, &self.exec_dir)
        }
    }

    fn named_go(&self) -> bool {
        self.go_profile.is_some() || self.native_go.is_some()
    }

    async fn native_acquire(
        &self,
    ) -> Result<crate::go_execution::LocalNativeExecutionProfile, &'static str> {
        let native = self.native_go.as_ref().ok_or(native_go::UNAVAILABLE)?;
        native_go::acquire_binding(native.config(), native.binding_clone()).await
    }

    async fn native_environment(&self) -> Result<Vec<(OsString, OsString)>, &'static str> {
        let native = self.native_go.as_ref().ok_or(native_go::UNAVAILABLE)?;
        let root = native.root_path()?.to_path_buf();
        native_go::prepare_env(
            native.layout.clone(),
            self.cfg.clone(),
            root,
            native.parent_env(),
            self.exec_dir.clone(),
        )
        .await
    }

    fn native_invalidated(&self) -> Option<&'static str> {
        self.native_go
            .as_ref()
            .and_then(|native| native.invalidation())
    }

    fn apply_native_refusal(&mut self, refusal: native_go::NativeRefusal) -> &'static str {
        if refusal.sticky
            && let Some(native) = self.native_go.as_mut()
        {
            native.invalidate(refusal.reason);
        }
        refusal.reason
    }

    fn native_check_context(
        &self,
        resume_session: Option<&str>,
    ) -> Result<native_go::MutationCheckContext, native_go::NativeRefusal> {
        let native = self
            .native_go
            .as_ref()
            .ok_or_else(|| native_go::NativeRefusal::sticky(native_go::UNAVAILABLE))?;
        if let Some(reason) = native.invalidation() {
            return Err(native_go::NativeRefusal::sticky(reason));
        }
        let root = native
            .root_path()
            .map_err(native_go::NativeRefusal::sticky)?
            .to_path_buf();
        let baseline = native
            .baseline()
            .ok_or_else(|| native_go::NativeRefusal::sticky(native_go::LOGIN_MISSING))?
            .clone();
        Ok(native_go::MutationCheckContext {
            config: native.config(),
            binding: native.binding_clone(),
            root,
            baseline,
            model: native.model().to_owned(),
            resume_session: resume_session.map(str::to_owned),
        })
    }

    fn database_access(&self) -> Result<Option<database::Access>, &'static str> {
        if let Some(native) = &self.native_go {
            if !native.layout.worker() {
                return Ok(None);
            }
            let pin = native.binding();
            return database::Access::native(&pin.native_profile_id, &pin.native_revision)
                .map(Some)
                .map_err(|_| database::BUSY);
        }
        Ok(self
            .go_profile
            .is_none()
            .then_some(database::Access::Ordinary))
    }

    async fn native_start_preflight(
        &mut self,
        spec: &StartSpec,
    ) -> Result<Option<database::Startup>, AdapterError> {
        let lease = self
            .native_acquire()
            .await
            .map_err(AdapterError::StartFailed)?;
        let root = lease.profile().root.clone();
        let layout = lease.profile().layout.clone();
        let startup = if layout.worker() {
            let profile = lease.profile();
            let access = database::Access::native(&profile.native_profile_id, &profile.revision)
                .map_err(|_| AdapterError::StartFailed(database::BUSY))?;
            Some(
                database::Startup::new(&root.join("data"), access)
                    .map_err(|_| AdapterError::StartFailed(database::BUSY))?,
            )
        } else {
            None
        };
        // Разделяемый замок не держится через длинный запуск (`--version`, `wait_mcp`):
        // каждая последующая мутация берёт свой короткий допуск непосредственно перед HTTP.
        drop(lease);
        let (config, binding, expected_root, existing_baseline) = {
            let native = self
                .native_go
                .as_ref()
                .ok_or(AdapterError::StartFailed(native_go::UNAVAILABLE))?;
            (
                native.config(),
                native.binding_clone(),
                native.root().map(Path::to_path_buf),
                native.baseline().cloned(),
            )
        };
        if let Some(expected_root) = &expected_root
            && expected_root != &root
        {
            return Err(AdapterError::StartFailed("local_native_identity_mismatch"));
        }
        if let Some(session) = spec.native_conversation_id.as_deref() {
            let owned =
                native_go::owns_session(config.clone(), binding.clone(), session.to_owned())
                    .await
                    .map_err(AdapterError::StartFailed)?;
            if !owned {
                return Err(AdapterError::StartFailed(native_go::RESUME_OWNER_MISMATCH));
            }
        }
        match existing_baseline {
            None => {
                let snapshot = native_go::snapshot_login(root.clone(), layout.clone())
                    .await
                    .map_err(AdapterError::StartFailed)?;
                if let Some(native) = self.native_go.as_mut() {
                    native.layout = layout;
                    native.set_start_context(root, snapshot);
                }
            }
            Some(baseline) if baseline.connection_witness().is_some() => {
                native_go::verify_login(root, layout, baseline)
                    .await
                    .map_err(AdapterError::StartFailed)?;
            }
            Some(_) => {
                return Err(AdapterError::StartFailed(native_go::LOGIN_INVALID));
            }
        }
        Ok(startup)
    }

    /// Единая двухфазная граница нативной мутации: быстрая локальная проверка ->
    /// асинхронные проверки сервера без удержания замка -> финальная синхронная
    /// локальная перепроверка под свежевзятым разделяемым замком -> одноразовый
    /// допуск `NativeMutationPermit` непосредственно перед одиночным HTTP-вызовом.
    async fn native_authorize_mutation(
        &mut self,
        resume_session: Option<&str>,
    ) -> Result<native_go::NativeMutationPermit, &'static str> {
        self.native_authorize_mutation_checked(resume_session, None)
            .await
    }

    async fn native_authorize_mutation_checked(
        &mut self,
        resume_session: Option<&str>,
        attachments: Option<(&NativeAttachments, &[crate::adapter::LocalFile])>,
    ) -> Result<native_go::NativeMutationPermit, &'static str> {
        let ctx = match self.native_check_context(resume_session) {
            Ok(ctx) => ctx,
            Err(refusal) => return Err(self.apply_native_refusal(refusal)),
        };
        let http = match self.http.clone() {
            Some(http) => http,
            None => {
                return Err(self.apply_native_refusal(native_go::NativeRefusal::sticky(
                    native_go::CONNECTIONS_UNAVAILABLE,
                )));
            }
        };
        let precheck = match native_go::precheck_local(ctx.clone()).await {
            Ok(observed) => observed,
            Err(refusal) => return Err(self.apply_native_refusal(refusal)),
        };
        let verified = match native_go::verify_server_state(
            &http,
            &ctx.model,
            ctx.baseline.connection_witness(),
            REQUEST_WAIT,
        )
        .await
        {
            Ok(verified) => verified,
            Err(refusal) => return Err(self.apply_native_refusal(refusal)),
        };
        // Проверяем пути после запросов к серверу и до финальной выдачи
        // допуска, чтобы не удерживать замок профиля при чтении файлов.
        if let Some((attachments, files)) = attachments {
            attachments.verify(files).await?;
        }
        let (permit, confirmed) =
            match native_go::finalize_mutation_permit(ctx, precheck, verified).await {
                Ok(pair) => pair,
                Err(refusal) => return Err(self.apply_native_refusal(refusal)),
            };
        if let Some(native) = self.native_go.as_mut() {
            native.commit_confirmed_baseline(confirmed);
        }
        Ok(permit)
    }

    async fn native_precheck_only(
        &mut self,
        resume_session: Option<&str>,
    ) -> Result<(), &'static str> {
        let ctx = match self.native_check_context(resume_session) {
            Ok(ctx) => ctx,
            Err(refusal) => return Err(self.apply_native_refusal(refusal)),
        };
        match native_go::verify_local_only(ctx).await {
            Ok(()) => Ok(()),
            Err(refusal) => Err(self.apply_native_refusal(refusal)),
        }
    }

    fn go_switch_idle(&self) -> bool {
        self.input_session_idle() && !self.side
    }

    fn input_session_idle(&self) -> bool {
        !self.exited
            && self.exit.is_none()
            && self.stream.is_some()
            && !self.turn_running()
            && self.delivery.unconfirmed.is_none()
            && self.lookup.is_none()
            && !self.requests.has_open()
            && self.compaction.is_none()
            && self.resync.is_none()
    }

    fn go_settings_target(
        &self,
        change: Option<&SettingsChange>,
    ) -> Result<(String, String, PermissionMode), &'static str> {
        let model = change
            .and_then(|change| change.model.clone())
            .unwrap_or_else(|| self.model.clone());
        let requested_effort = change
            .and_then(|change| change.effort.clone())
            .unwrap_or_else(|| self.effort.clone());
        let effort = if let Some(binding) = &self.go_profile {
            binding.validated_effort(&model, &requested_effort)?
        } else if let Some(native) = &self.native_go {
            if model != native.model() {
                return Err(go_profile::MODEL_DISALLOWED);
            }
            go_profile::normalized_effort(&requested_effort)
                .ok_or(go_profile::EFFORT_UNSUPPORTED)?
                .to_owned()
        } else {
            return Err(go_profile::MODEL_SWITCH_UNSUPPORTED);
        };
        let mode = match change.and_then(|change| change.permission_mode.as_deref()) {
            Some(raw) => PermissionMode::parse(raw).ok_or("settings_unavailable")?,
            None => self.mode,
        };
        Ok((model, effort, mode))
    }

    fn validate_go_start(&self, spec: &StartSpec) -> Result<(), AdapterError> {
        if self.go_builder_conflict {
            return Err(AdapterError::StartFailed(
                go_warmup::REGISTRY_ADAPTER_CONFLICT,
            ));
        }
        #[cfg(feature = "opencode-live")]
        if self.go_profile.is_none() && self.go_profile_loopback.is_some() {
            return Err(AdapterError::StartFailed(go_profile::LOOPBACK_INVALID));
        }
        if let Some(native) = &self.native_go {
            if !canterlot_proto::go_native_execution::valid_binding(native.binding())
                || native.binding().harness != "opencode"
            {
                return Err(AdapterError::StartFailed("local_native_binding_invalid"));
            }
            if spec.fork.is_some() {
                return Err(AdapterError::StartFailed(go_profile::FORK_UNSUPPORTED));
            }
            if spec.model != native.model() {
                return Err(AdapterError::StartFailed(go_profile::MODEL_DISALLOWED));
            }
            go_profile::normalized_effort(&spec.effort)
                .ok_or(AdapterError::StartFailed(go_profile::EFFORT_UNSUPPORTED))?;
            return Ok(());
        }
        let Some(binding) = &self.go_profile else {
            return Ok(());
        };
        if spec.fork.is_some() {
            return Err(AdapterError::StartFailed(go_profile::FORK_UNSUPPORTED));
        }
        binding
            .validate_target(&spec.model, &spec.effort)
            .map_err(AdapterError::StartFailed)
    }

    fn build_go_config(
        &self,
        binding: &go_profile::GoProfileBinding,
        model: &str,
    ) -> Result<(Value, Vec<String>), &'static str> {
        #[cfg(feature = "opencode-live")]
        let loopback = self.go_profile_loopback.as_deref();
        #[cfg(not(feature = "opencode-live"))]
        let loopback: Option<&str> = None;
        binding.build_config(model, self.isolate_mcp, &self.delegate_mcp, loopback)
    }

    /// Только L2-шов: при проверенном loopback запрещает загрузку моделей наружу
    /// для прямого запуска. В продуктовой сборке ветки нет.
    fn apply_go_test_env(&self, env: &mut Vec<(OsString, OsString)>) {
        #[cfg(feature = "opencode-live")]
        if self.go_profile_loopback.is_some() {
            env.push(("OPENCODE_DISABLE_MODELS_FETCH".into(), "1".into()));
        }
        #[cfg(not(feature = "opencode-live"))]
        let _ = env;
    }

    async fn ensure_registry_admission(
        &mut self,
        model: &str,
        version: &CliVersion,
    ) -> Result<(), AdapterError> {
        let Some(runtime) = self.go_registry.as_ref() else {
            return Ok(());
        };
        if runtime.is_admitted() {
            return Ok(());
        }
        let lease = runtime.lease_clone().ok_or(AdapterError::StartFailed(
            go_warmup::GoOpenCodeError::StateInvalid.code(),
        ))?;
        go_warmup::revalidate_go_source(&lease)
            .await
            .map_err(|error| AdapterError::StartFailed(error.code()))?;
        let binding = self
            .go_profile
            .clone()
            .ok_or(AdapterError::StartFailed(go_profile::CONFIG_FAILED))?;
        let identity = go_warmup::OpenCodeIdentity::new(
            self.cfg.executable.clone(),
            version.label().to_owned(),
            binding
                .layout()
                .data_home()
                .join("opencode")
                .join("opencode.db"),
        );
        let prepared = go_profile::prepare_profile_env(&self.cfg, &binding, &self.exec_dir)
            .await
            .map_err(AdapterError::StartFailed)?;
        let (config, _) = self
            .build_go_config(&binding, model)
            .map_err(AdapterError::StartFailed)?;
        go_profile::write_config(&prepared.config_dir, &config)
            .await
            .map_err(AdapterError::StartFailed)?;
        let mut env = prepared.env;
        env.push((
            "OPENCODE_CONFIG_DIR".into(),
            prepared.config_dir.into_os_string(),
        ));
        env.push((
            "OPENCODE_PASSWORD".into(),
            Uuid::now_v7().to_string().into(),
        ));
        let policy = version::LayerPolicy::for_version(version);
        if let Some(content) = mcp::probe_config_content(policy) {
            env.push(("OPENCODE_CONFIG_CONTENT".into(), content.into()));
        }
        self.apply_go_test_env(&mut env);
        let workdir = binding.layout().tmp();
        let runtime = self
            .go_registry
            .as_mut()
            .ok_or(AdapterError::StartFailed(go_profile::CONFIG_FAILED))?;
        runtime
            .admit(identity, env, workdir)
            .await
            .map_err(AdapterError::StartFailed)
    }

    fn report_delegate_mcp_missing(&mut self, missing: Vec<String>) {
        for name in missing {
            // Одно сообщение на имя за исполнение: перезапуск снова готовит каталог.
            if self.delegate_mcp_reported.contains(&name) {
                continue;
            }
            tracing::info!(
                kind = "delegate_mcp_missing",
                server = %name,
                "allowed MCP server is absent from the owner's OpenCode config"
            );
            self.delegate_mcp_reported.push(name.clone());
            self.events.push_back(AdapterEvent::Diagnostic {
                kind: "delegate_mcp_missing",
                event_type: "delegate_mcp_missing".into(),
                required: false,
                field_names: vec![name],
            });
        }
    }

    fn report_go_project_config(&mut self, workdir: &Path) {
        let permitted = self
            .go_profile
            .as_ref()
            .and_then(go_profile::GoProfileBinding::permitted_workdir_root);
        if self.go_profile.is_none()
            || self.go_project_warned
            || !go_profile::project_config_present(workdir, permitted)
        {
            return;
        }
        self.go_project_warned = true;
        self.events.push_back(AdapterEvent::Diagnostic {
            kind: go_profile::PROJECT_CONFIG_DISABLED_DIAGNOSTIC,
            event_type: go_profile::PROJECT_CONFIG_DISABLED_DIAGNOSTIC.into(),
            required: false,
            field_names: Vec::new(),
        });
    }

    pub fn with_delegate_mcp_servers(mut self, names: &[String]) -> Self {
        self.delegate_mcp = crate::adapter::delegate_mcp_names(names);
        self
    }

    pub fn with_relay_executable(mut self, executable: PathBuf) -> Self {
        self.relay_executable = Some(executable);
        self
    }

    /// Срок строки готовности.
    pub fn set_ready_wait(&mut self, wait: Duration) {
        self.ready_wait = wait;
    }

    /// Срок ожиданий после строки готовности. Отделён от неё: тест, ужавший опрос агентов
    /// до сотен миллисекунд, под нагрузкой не дожидался самой строки и падал с server_not_ready.
    pub fn set_warmup_wait(&mut self, wait: Duration) {
        self.warmup_wait = wait;
    }

    /// Срок ожидания доказательства изоляции MCP; в тестах короче, чтобы не ждать 90 с.
    pub fn set_mcp_wait(&mut self, wait: Duration) {
        self.mcp_wait = wait;
    }

    /// Паузы повтора на замке базы: тест не должен ждать настоящие секунды.
    #[cfg(feature = "synthetic-adapter")]
    pub fn set_db_lock_delays(&mut self, delays: Vec<Duration>) {
        self.db_lock_delays = delays;
    }

    /// Включить вертикальный захват устоявшегося хода: только тест или будущая
    /// активация сопровождения. Продакшн-вызывающие его не зовут.
    #[cfg(feature = "synthetic-adapter")]
    pub fn enable_settled_capture(&mut self) {
        self.settled_enabled = true;
    }

    fn diagnostic(&mut self, kind: &'static str, required: bool) {
        self.events.push_back(AdapterEvent::Diagnostic {
            kind,
            event_type: kind.into(),
            required,
            field_names: Vec::new(),
        });
    }

    /// Полный снимок MCP из списка CLI. Одинаковый повтор не шлём: смена статуса,
    /// ничего не изменившая, не должна давать новую запись в журнал.
    fn publish_mcp_snapshot(&mut self, servers: Vec<canterlot_proto::worker::v1::McpServerStatus>) {
        if servers == self.mcp_snapshot {
            return;
        }
        self.mcp_snapshot = servers;
        self.events.push_back(AdapterEvent::McpServers {
            servers: self.mcp_snapshot.clone(),
        });
    }

    /// Прежний процесс заменяется или уходит: его строки больше не текущие.
    fn reset_mcp_snapshot(&mut self) {
        self.mcp_refresh = None;
        self.mcp_change_seq = 0;
        self.mcp_refreshed_seq = 0;
        if !self.mcp_snapshot.is_empty() {
            self.mcp_snapshot.clear();
            self.events.push_back(AdapterEvent::McpServers {
                servers: Vec::new(),
            });
        }
    }

    /// `mcp.status.changed` несёт только имя сервера, поэтому смена статуса — повод
    /// перечитать полный список. Событие другого каталога не наше.
    fn note_mcp_status_change(&mut self, event: &Value) {
        let Some(workdir) = self.spec.as_ref().map(|spec| spec.workdir.as_path()) else {
            return;
        };
        if mcp::is_our_status_change(event, workdir) {
            self.mcp_change_seq = self.mcp_change_seq.wrapping_add(1);
        }
    }

    /// Одно чтение на пачку смен: пока оно идёт, новые события только помечают хвост.
    fn start_mcp_refresh(&mut self) {
        if self.mcp_refresh.is_some() || self.mcp_change_seq == self.mcp_refreshed_seq {
            return;
        }
        let Some(http) = self.http.clone() else {
            return;
        };
        let seq = self.mcp_change_seq;
        let task = tokio::spawn(async move { http.get("/api/mcp", REQUEST_WAIT).await });
        self.mcp_refresh = Some(McpRefresh { seq, task });
    }

    fn on_mcp_refreshed(&mut self, done: Option<(u64, Result<Value, HttpError>)>) {
        self.mcp_refresh = None;
        let Some((seq, result)) = done else {
            return;
        };
        // Неудача учтена: следующая смена снова попробует, а цикл без смен не крутится.
        self.mcp_refreshed_seq = self.mcp_refreshed_seq.max(seq);
        let Ok(list) = result else {
            return;
        };
        if let Some(servers) = mcp::snapshot(&list, self.isolate_mcp, &self.delegate_mcp_kept) {
            self.publish_mcp_snapshot(servers);
        }
    }

    fn http(&self) -> Result<&Http, AdapterError> {
        self.http
            .as_ref()
            .ok_or(AdapterError::StartFailed("server_unreachable"))
    }

    /// Занятость для живого каталога: ход, открытые запросы, разрыв потока
    /// или сверка, сжатие и завершение. Каталог не читается в занятом чате.
    fn catalog_busy_now(&self) -> bool {
        self.turn_running()
            || self.delivery.unconfirmed.is_some()
            || self.requests.has_open()
            || self.compaction.is_some()
            || self.resync.is_some()
            || self.stream.is_none()
            || self.exit.is_some()
            || self.exited
    }

    fn catalog_live_identity(&self) -> Option<(u32, u64)> {
        if self.exited || self.exit.is_some() {
            return None;
        }
        self.proc
            .as_ref()
            .filter(|proc| !proc.finished())
            .and_then(|proc| live_catalog::live_process_identity(proc.pid, proc.start_ticks))
    }

    fn settle_live_catalog(&mut self) {
        if !self.live_catalog.is_active() {
            return;
        }
        let token = self.live_catalog.current_token();
        let live = self.catalog_live_identity();
        let session = (!self.session.is_empty()).then_some(self.session.as_str());
        let busy = self.catalog_busy_now();
        self.live_catalog
            .settle(token.as_ref(), live, session, busy);
    }

    fn invalidate_live_catalog(&mut self) {
        self.live_catalog.invalidate(SessionCatalogStatus::Busy);
    }

    fn registry_lease(&self) -> Option<go_warmup::GoOpenCodeLease> {
        self.go_registry
            .as_ref()
            .and_then(go_warmup::GoRegistryRuntime::lease_clone)
    }

    fn settle_go_process_guard(&mut self, proven_exit: bool) {
        if !proven_exit {
            return;
        }
        let Some(guard) = self.go_process_guard.take() else {
            return;
        };
        let Some(lease) = self.registry_lease() else {
            return;
        };
        let _ = guard.remove_after_proven_exit(lease.verified());
    }

    async fn spawn_server(
        &mut self,
        spec: &StartSpec,
        env: &[(OsString, OsString)],
        group: &dyn Containment,
    ) -> Result<String, AdapterError> {
        let pending_guard = if self.go_registry.is_some() {
            if self.go_process_guard.is_some() {
                return Err(AdapterError::StartFailed("server_not_ready"));
            }
            let lease = self
                .registry_lease()
                .ok_or(AdapterError::StartFailed("server_not_ready"))?;
            match lease
                .verified()
                .inspect_opencode_guards()
                .map_err(|error| AdapterError::StartFailed(error.code()))?
            {
                crate::go_profiles::OpenCodeGuardState::Clear
                | crate::go_profiles::OpenCodeGuardState::SharedServersLive => {}
                crate::go_profiles::OpenCodeGuardState::LiveWarmup
                | crate::go_profiles::OpenCodeGuardState::Ambiguous => {
                    return Err(AdapterError::StartFailed(
                        crate::go_profiles::GoProfileError::RotationBusy.code(),
                    ));
                }
            }
            let guard_spec = GuardSpec::new(
                GuardHarness::Opencode,
                spec.execution_id,
                spec.generation.max(1),
                format!("server-{}", Uuid::now_v7()),
            )
            .map_err(|error| AdapterError::StartFailed(error.code()))?
            .with_role(GuardRole::Server);
            let guard = lease
                .verified()
                .reserve_process_guard(guard_spec)
                .map_err(|error| AdapterError::StartFailed(error.code()))?;
            Some((lease, guard))
        } else {
            None
        };
        let access = self.database_access().map_err(AdapterError::StartFailed)?;
        if matches!(access, Some(database::Access::Native(..))) {
            self.native_acquire()
                .await
                .map_err(AdapterError::StartFailed)?;
        }
        let mut proc =
            match ServerProcess::spawn_as(&self.cfg.executable, &spec.workdir, env, group, access)
                .await
            {
                Ok(proc) => proc,
                Err(error) => {
                    // Ошибка Tokio после создания ребёнка оставляет prepared guard:
                    // снимать его без доказанного отсутствия процесса нельзя.
                    drop(pending_guard);
                    return Err(AdapterError::StartFailed(match error {
                        process::LaunchError::Spawn(error)
                            if error.kind() == std::io::ErrorKind::WouldBlock =>
                        {
                            database::BUSY
                        }
                        process::LaunchError::Spawn(_) => "cli_launch_failed",
                        _ => "server_not_ready",
                    }));
                }
            };
        if let Some((lease, mut guard)) = pending_guard {
            let member = crate::containment::Member {
                pid: proc.pid,
                start_ticks: proc.start_ticks,
            };
            if guard.pin_process(lease.verified(), member).is_err() {
                drop(guard);
                proc.close_stdin();
                proc.signal(rustix::process::Signal::KILL);
                let _ = tokio::time::timeout(KILL_WAIT, proc.wait()).await;
                return Err(AdapterError::StartFailed("cli_launch_failed"));
            }
            self.go_process_guard = Some(guard);
        }
        let ready = proc.ready_url(self.ready_wait).await;
        self.proc = Some(proc);
        ready.map_err(|error| {
            AdapterError::StartFailed(match error {
                ReadyError::NotLoopback => "server_not_loopback",
                ReadyError::NoLine | ReadyError::Malformed => "server_not_ready",
            })
        })
    }

    // Поток открывается раньше всех запросов: событие до подписки потеряно навсегда.
    // Срок — как у любого запроса, а не срок готовности: тесты укорачивают последний до
    // сотен миллисекунд ради своих проверок, и под нагрузкой подписка не успевала.
    async fn open_stream(&mut self) -> Result<(), AdapterError> {
        let stream = subscribe(self.http()?, REQUEST_WAIT)
            .await
            .ok_or(AdapterError::StartFailed("server_unreachable"))?;
        self.stream = Some(stream);
        Ok(())
    }

    async fn check_identity(&mut self) -> Result<(), AdapterError> {
        let version = self
            .version
            .clone()
            .ok_or(AdapterError::StartFailed("cli_version_failed"))?;
        let pid = self.proc.as_ref().map(|proc| proc.pid);
        let info = self
            .http()?
            .get("/api/info", REQUEST_WAIT)
            .await
            .map_err(|_| AdapterError::StartFailed("server_unreachable"))?;
        if info["version"].as_str() != Some(version_label(&version))
            || info["pid"].as_u64() != pid.map(u64::from)
        {
            return Err(AdapterError::StartFailed("server_identity_mismatch"));
        }
        Ok(())
    }

    // Весь API подписан как экспериментальный: у непроверенной версии сверяется схема.
    // Совпадение со схемой любой проверенной версии считается неизменным контрактом.
    async fn check_schema(&mut self) -> Result<(), AdapterError> {
        let same = match self.http()?.bytes("/openapi.json", REQUEST_WAIT).await {
            Ok(bytes) => {
                let digest: String = Sha256::digest(&bytes)
                    .iter()
                    .map(|byte| format!("{byte:02x}"))
                    .collect();
                VERIFIED_OPENAPI_SHA256
                    .iter()
                    .any(|(_, verified)| digest == *verified)
            }
            Err(_) => false,
        };
        if !same {
            self.diagnostic("openapi_changed", false);
        }
        Ok(())
    }

    async fn create_session(&mut self, spec: &StartSpec) -> Result<String, AdapterError> {
        let id = session_id();
        let mut body = json!({
            "id": id,
            "title": SESSION_TITLE,
            "location": {"directory": spec.workdir.to_string_lossy()},
        });
        if let Some(model) = model_ref(&spec.model, &spec.effort) {
            body["model"] = model;
        }
        if let Some(rules) = self.mode.ruleset() {
            body["permissions"] = rules;
        }
        let created = if self.native_go.is_some() {
            let permit = self
                .native_authorize_mutation(None)
                .await
                .map_err(AdapterError::StartFailed)?;
            let http = self.http()?.clone();
            permit
                .post_once(&http, "/api/session", &body, REQUEST_WAIT)
                .await
                .map_err(|_| AdapterError::StartFailed("session_create_failed"))?
        } else {
            input::post_with_lock_retry(
                self.http()?,
                "/api/session",
                &body,
                REQUEST_WAIT,
                &self.db_lock_delays,
            )
            .await
            .map_err(|_| AdapterError::StartFailed("session_create_failed"))?
        };
        if created.pointer("/data/id").and_then(Value::as_str) != Some(id.as_str()) {
            return Err(AdapterError::StartFailed("session_create_failed"));
        }
        Ok(id)
    }

    /// Правила этого запуска для сервера: боковому чату — без подагентов.
    fn session_rules(&self) -> Value {
        if self.side {
            self.mode.session_rules_side()
        } else {
            self.mode.session_rules()
        }
    }

    // Повторное создание не меняет сессию, поэтому правила и модель ставятся отдельно.
    // `None` — сессии нет (только 404): лишь тогда управляемая копия перефоркается.
    async fn resume_session(
        &mut self,
        spec: &StartSpec,
        native: &str,
    ) -> Result<Option<String>, AdapterError> {
        let failed = || AdapterError::StartFailed("resume_failed");
        // Чужой или родительский id нельзя ни читать, ни править: это не возобновление.
        if !valid_session_id(native)
            || spec
                .fork
                .as_ref()
                .is_some_and(|fork| fork.parent_native_id == native)
        {
            return Err(failed());
        }
        let path = format!("/api/session/{native}");
        let stored = match self.http()?.get(&path, REQUEST_WAIT).await {
            Ok(stored) => stored,
            Err(HttpError::Status { status: 404, .. }) => return Ok(None),
            Err(_) => return Err(failed()),
        };
        if stored.pointer("/data/id").and_then(Value::as_str) != Some(native) {
            return Err(failed());
        }
        // Режим мог смениться, пока исполнение стояло: модель увидит тот же `<system-update>`.
        if self.mode != PermissionMode::ReadOnly
            && stored.pointer("/data/permissions")
                == Some(&PermissionMode::ReadOnly.session_rules())
        {
            self.exit_note = true;
        }
        let rules = self.session_rules();
        let body = json!({"permissions": rules});
        if self.native_go.is_some() {
            let permit = self
                .native_authorize_mutation(Some(native))
                .await
                .map_err(AdapterError::StartFailed)?;
            let http = self.http()?.clone();
            permit
                .patch_once(&http, &path, &body, REQUEST_WAIT)
                .await
                .map_err(|_| failed())?;
        } else {
            self.http()?
                .patch(&path, &body, REQUEST_WAIT)
                .await
                .map_err(|_| failed())?;
        }
        if let Some(model) = model_ref(&spec.model, &spec.effort) {
            let body = json!({"model": model});
            if self.native_go.is_some() {
                let permit = self
                    .native_authorize_mutation(Some(native))
                    .await
                    .map_err(AdapterError::StartFailed)?;
                let http = self.http()?.clone();
                permit
                    .post_once(&http, &format!("{path}/model"), &body, REQUEST_WAIT)
                    .await
                    .map_err(|_| failed())?;
            } else {
                self.http()?
                    .post(&format!("{path}/model"), &body, REQUEST_WAIT)
                    .await
                    .map_err(|_| failed())?;
            }
        }
        // Управляемая копия форка наследует права родителя: до первого ввода проверяем,
        // что сервер действительно применил правила, а не только ответил 204.
        if spec.fork.is_some() && !self.session_has_policy(native, &rules).await {
            return Err(failed());
        }
        Ok(Some(native.to_owned()))
    }

    // Форк родительской сессии своим сервером: проверено вживую на 2.2.6, запись
    // родителя при простое не меняется. Форк наследует права родителя, поэтому
    // сразу ставятся правила и модель этого запуска — той же политикой, что resume.
    async fn fork_session(
        &mut self,
        spec: &StartSpec,
        parent: &str,
    ) -> Result<String, AdapterError> {
        if self.native_go.is_some() {
            return Err(AdapterError::StartFailed(go_profile::FORK_UNSUPPORTED));
        }
        let failed = || AdapterError::ForkFailed;
        if !valid_session_id(parent) {
            return Err(failed());
        }
        let created = self
            .http()?
            .post(
                &format!("/api/session/{parent}/fork"),
                &json!({}),
                REQUEST_WAIT,
            )
            .await
            .map_err(|_| failed())?;
        let id = created
            .pointer("/data/id")
            .and_then(Value::as_str)
            .filter(|id| valid_session_id(id) && *id != parent)
            .ok_or(AdapterError::ForkFailed)?
            .to_owned();
        let path = format!("/api/session/{id}");
        let rules = self.session_rules();
        let body = json!({"permissions": rules});
        self.http()?
            .patch(&path, &body, REQUEST_WAIT)
            .await
            .map_err(|_| failed())?;
        if let Some(model) = model_ref(&spec.model, &spec.effort) {
            let body = json!({"model": model});
            self.http()?
                .post(&format!("{path}/model"), &body, REQUEST_WAIT)
                .await
                .map_err(|_| failed())?;
        }
        if !self.session_has_policy(&id, &rules).await {
            return Err(AdapterError::ForkFailed);
        }
        Ok(id)
    }

    // Правила считаются применёнными, только когда их видно в самой сессии: 204 на PATCH
    // ничего не доказывает, а первый ввод не должен уйти при старом режиме.
    async fn session_has_policy(&mut self, id: &str, rules: &Value) -> bool {
        let Ok(http) = self.http() else {
            return false;
        };
        let Ok(stored) = http.get(&format!("/api/session/{id}"), REQUEST_WAIT).await else {
            return false;
        };
        stored.pointer("/data/id").and_then(Value::as_str) == Some(id)
            && stored.pointer("/data/permissions") == Some(rules)
    }

    /// Ждём список MCP: он должен доказать изоляцию и показать наш сервер.
    /// Чужой сервер — нарушение гарантии и отказ на первом же ответе. Отсутствие
    /// доказательства под нагрузкой — медленный старт relay, а не нарушение: ждём
    /// отдельным, более длинным сроком и называем причину иначе.
    async fn wait_mcp(&mut self) -> Result<(), AdapterError> {
        let limit = Instant::now()
            + if self.isolate_mcp {
                self.mcp_wait
            } else {
                self.warmup_wait
            };
        let required: Vec<String> = self
            .go_profile
            .as_ref()
            .map(|binding| binding.required_mcp().to_vec())
            .unwrap_or_default();
        let mut required_ready = required.is_empty();
        let (state, proven, list) = loop {
            let (state, proven, foreign_pending, list) =
                match self.http()?.get("/api/mcp", REQUEST_WAIT).await {
                    Ok(list)
                        if (self.isolate_mcp || self.go_profile.is_some())
                            && mcp::has_foreign_server(&list, &self.delegate_mcp_kept) =>
                    {
                        return Err(AdapterError::StartFailed("mcp_isolation_failed"));
                    }
                    Ok(list) => {
                        let required_state = mcp::required_state(&list, &required);
                        if required_state == RequiredState::Failed {
                            return Err(AdapterError::StartFailed(go_profile::MCP_REQUIRED));
                        }
                        required_ready = required_state == RequiredState::Connected;
                        let foreign = !self.isolate_mcp
                            && mcp::has_pending_foreign(&list, &self.delegate_mcp_kept);
                        let state = if !required.is_empty() && !required_ready {
                            McpState::Pending
                        } else {
                            mcp::state_of(&list)
                        };
                        (state, mcp::lists_own_server(&list), foreign, Some(list))
                    }
                    Err(HttpError::Lost) => {
                        return Err(AdapterError::StartFailed("server_unreachable"));
                    }
                    Err(_) => (McpState::Pending, false, false, None),
                };
            // Наш сервер сообщил об отказе: дальнейшее ожидание ничего не изменит.
            if self.isolate_mcp && state == McpState::Failed {
                return Err(AdapterError::StartFailed("mcp_not_ready"));
            }
            // Чужой сервер ещё запускается (с 2.4.1 секундами): первый ход без
            // ожидания не увидел бы его инструменты. Срок общий, отказ не держит.
            if (state != McpState::Pending && !foreign_pending) || Instant::now() >= limit {
                break (state, proven, list);
            }
            tokio::time::sleep(POLL_EVERY).await;
        };
        if !required.is_empty() && !required_ready {
            return Err(AdapterError::StartFailed(go_profile::MCP_REQUIRED));
        }
        // Как у Codex: для делегированной сессии отсутствие проверки значит отказ, а не успех.
        // Причина отделена от нарушения изоляции: список не успел собраться, а не чужой.
        if self.isolate_mcp && !proven {
            return Err(AdapterError::StartFailed("mcp_not_ready"));
        }
        // Список уже после рукопожатия и проверки изоляции: это первый trustworthy снимок,
        // а не догадка по конфигурации машины.
        if proven
            && let Some(list) = list
            && let Some(servers) = mcp::snapshot(&list, self.isolate_mcp, &self.delegate_mcp_kept)
        {
            self.publish_mcp_snapshot(servers);
        }
        if state == McpState::Connected {
            tokio::time::sleep(MCP_SETTLE).await;
        } else {
            self.diagnostic("mcp_unavailable", false);
        }
        Ok(())
    }

    // Локация поднимается лениво: сразу после старта список пуст.
    async fn wait_agents(&mut self) -> Result<(), AdapterError> {
        let limit = Instant::now() + self.warmup_wait;
        loop {
            let agents = self
                .http()?
                .get("/api/agent", REQUEST_WAIT)
                .await
                .map_err(|_| AdapterError::StartFailed("agents_unavailable"))?;
            if agents["data"]
                .as_array()
                .is_some_and(|list| !list.is_empty())
            {
                return Ok(());
            }
            if Instant::now() >= limit {
                return Err(AdapterError::StartFailed("agents_unavailable"));
            }
            tokio::time::sleep(POLL_EVERY).await;
        }
    }

    // Окно контекста не приходит в событиях. Без каталога ход всё равно работает.
    async fn model_list(&mut self, requested: &str) -> Value {
        let Some(http) = self.http.clone() else {
            return Value::Null;
        };
        if self.go_registry.is_some() || self.native_go.is_some() {
            return go_model_list(&http, requested, self.warmup_wait).await;
        }
        models_reply(&http, "/api/model", self.warmup_wait)
            .await
            .unwrap_or(Value::Null)
    }

    async fn refresh_model_catalog(&mut self, requested: &str) -> Value {
        let models = self.model_list(requested).await;
        self.variants = catalog::variants(&models);
        self.image_models = catalog::image_support(&models);
        if self.go_registry.is_some() || self.native_go.is_some() {
            let ready = go_models_ready(&models, requested);
            self.go_catalog_ready = ready;
            self.go_catalog_model = ready.then(|| requested.to_owned());
        }
        models
    }

    fn go_dispatch_ready(&self, model: &str) -> bool {
        named_dispatch_ready(
            self.go_registry.is_some() || self.native_go.is_some(),
            self.go_catalog_ready,
            self.go_catalog_model.as_deref(),
            model,
        )
    }

    // Окружение зависит от инструкций: своё у каждого запуска, пароль тоже.
    // `inject_inline` — этот процесс создаёт новую сессию и вправе впервые
    // установить подсказку; возобновление и форк её не добавляют.
    async fn launch_env(
        &mut self,
        instructions: &InstructionSpec,
        inject_inline: bool,
        model: &str,
    ) -> Result<(Vec<(OsString, OsString)>, String), AdapterError> {
        let mut env = if self.native_go.is_some() {
            let mut env = self
                .native_environment()
                .await
                .map_err(AdapterError::StartFailed)?;
            self.delegate_mcp_kept = Vec::new();
            if instructions.mode != InstructionMode::Owner {
                env.push(("OPENCODE_DISABLE_CLAUDE_CODE".into(), "1".into()));
            }
            env
        } else if let Some(binding) = self.go_profile.clone() {
            let prepared = go_profile::prepare_profile_env(&self.cfg, &binding, &self.exec_dir)
                .await
                .map_err(AdapterError::StartFailed)?;
            let parent: Vec<(OsString, OsString)> = std::env::vars_os().collect();
            let owner = instructions::owner_dir(self.cfg.owner_config.as_deref(), &parent);
            let (config, kept) = self
                .build_go_config(&binding, model)
                .map_err(AdapterError::StartFailed)?;
            go_profile::write_config(&prepared.config_dir, &config)
                .await
                .map_err(AdapterError::StartFailed)?;
            instructions::prepare_go_profile_agents(
                &prepared.config_dir,
                owner.as_deref(),
                instructions,
            )
            .await
            .map_err(|_| AdapterError::StartFailed("instructions_failed"))?;
            let mut env = prepared.env;
            env.push((
                "OPENCODE_CONFIG_DIR".into(),
                prepared.config_dir.into_os_string(),
            ));
            if instructions.mode != InstructionMode::Owner {
                env.push(("OPENCODE_DISABLE_CLAUDE_CODE".into(), "1".into()));
            }
            self.delegate_mcp_kept = kept;
            let missing = if self.isolate_mcp {
                self.delegate_mcp
                    .iter()
                    .filter(|name| !self.delegate_mcp_kept.contains(*name))
                    .cloned()
                    .collect()
            } else {
                Vec::new()
            };
            self.report_delegate_mcp_missing(missing);
            env
        } else {
            let layout = self.layout();
            let mut env = prepared_env(&self.cfg, &layout, self.exec_dir.join("tmp"))
                .await
                .map_err(|error| {
                    AdapterError::StartFailed(match error {
                        LayoutError::Refused => "data_root_refused",
                        LayoutError::Io(_) => "data_root_failed",
                    })
                })?;
            let owner = instructions::owner_dir(self.cfg.owner_config.as_deref(), &env);
            let prepared = instructions::prepare_with(
                &self.exec_dir,
                owner,
                instructions,
                self.isolate_mcp,
                &self.delegate_mcp,
            )
            .await
            .map_err(|_| AdapterError::StartFailed("instructions_failed"))?;
            env.extend(prepared.env);
            self.delegate_mcp_kept = prepared.mcp_kept;
            self.report_delegate_mcp_missing(prepared.mcp_missing);
            env
        };
        self.apply_go_test_env(&mut env);
        let relay = match &self.relay_executable {
            Some(relay) => relay.clone(),
            None => std::env::current_exe()?,
        };
        let password = random_password();
        env.push(("OPENCODE_PASSWORD".into(), password.clone().into()));
        let policy = self
            .version
            .as_ref()
            .map(version::LayerPolicy::for_version)
            .unwrap_or(version::LayerPolicy::Pre241);
        // Подсказки DIL и следующего сообщения — только обычный разговор владельца;
        // слой конфигурации тот же, что несёт MCP relay, каталоги владельца не подменяются.
        let dil_hint = !self.isolate_mcp && !self.side;
        let inline_hint =
            inject_inline && self.inline_revision > 0 && !self.isolate_mcp && !self.side;
        if dil_hint {
            crate::adapter::dil_guidance::write_hint_file(&self.exec_dir)
                .map_err(|_| AdapterError::StartFailed("instructions_failed"))?;
        }
        if inline_hint {
            crate::adapter::inline_next_guidance::write_hint_file(&self.exec_dir)
                .map_err(|_| AdapterError::StartFailed("instructions_failed"))?;
        }
        let mut content = mcp::config_content(
            &relay,
            &self.exec_dir,
            self.broker.as_ref().map(Broker::relay_secret),
            policy,
            dil_hint,
            inline_hint,
        );
        if self.native_go.is_some() {
            let instruction_file =
                native_go::prepare_instruction_file(self.exec_dir.clone(), instructions.clone())
                    .await
                    .map_err(AdapterError::StartFailed)?;
            let mut value: Value = serde_json::from_str(&content)
                .map_err(|_| AdapterError::StartFailed("instructions_failed"))?;
            let object = value
                .as_object_mut()
                .ok_or(AdapterError::StartFailed("instructions_failed"))?;
            // Автосжатие может вызвать модель без разрешения воркера на мутацию.
            object.insert("compaction".into(), json!({"auto": false}));
            if let Some(path) = instruction_file {
                let mut list = object
                    .get("instructions")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                list.push(Value::String(path.to_string_lossy().into_owned()));
                object.insert("instructions".into(), Value::Array(list));
            }
            content = value.to_string();
        }
        env.push(("OPENCODE_CONFIG_CONTENT".into(), content.into()));
        Ok((env, password))
    }

    // Запуск сервера до готовой сессии: первый старт и перезапуск со сменой инструкций.
    async fn launch(
        &mut self,
        spec: &StartSpec,
        env: &[(OsString, OsString)],
        password: String,
        group: &dyn Containment,
    ) -> Result<bool, AdapterError> {
        // Новый процесс — новая эпоха: прежний захват и его доказательство мертвы.
        self.clear_settled();
        self.live_catalog.reset_process();
        self.go_catalog_ready = false;
        self.go_catalog_model = None;
        validate_start_ids(spec)?;
        if let Some(runtime) = &self.go_registry {
            let lease = runtime.lease_clone().ok_or(AdapterError::StartFailed(
                go_warmup::GoOpenCodeError::StateInvalid.code(),
            ))?;
            go_warmup::revalidate_go_source(&lease)
                .await
                .map_err(|error| AdapterError::StartFailed(error.code()))?;
        }
        self.report_go_project_config(&spec.workdir);
        let base = self.spawn_server(spec, env, group).await?;
        let http = Http::new(base, password)
            .await
            .map_err(|_| AdapterError::StartFailed("server_unreachable"))?;
        self.http = Some(http);
        self.open_stream().await?;
        self.check_identity().await?;
        if matches!(self.version, Some(CliVersion::UntestedNewer(_))) {
            self.check_schema().await?;
        }
        let (session, fresh_fork) = match (&spec.native_conversation_id, spec.fork.as_ref()) {
            // Своя запись пропала, а родитель известен: перефорк вместо отказа. Любой
            // другой отказ (связь, вход, тело, правила) перефорк не разрешает.
            (Some(native), Some(fork)) => match self.resume_session(spec, native).await? {
                Some(id) => (id, false),
                // У принятого сжатия своя сессия; в форке его итог искать нельзя.
                None if self.compaction.is_some() => {
                    return Err(AdapterError::StartFailed("resume_failed"));
                }
                None => (self.fork_session(spec, &fork.parent_native_id).await?, true),
            },
            (Some(native), None) => match self.resume_session(spec, native).await? {
                Some(id) => (id, false),
                None => return Err(AdapterError::StartFailed("resume_failed")),
            },
            (None, Some(fork)) => (self.fork_session(spec, &fork.parent_native_id).await?, true),
            (None, None) => (self.create_session(spec).await?, false),
        };
        self.session = session;
        if self.native_go.is_some() && spec.native_conversation_id.is_none() && spec.fork.is_none()
        {
            let (config, binding) = {
                let native = self
                    .native_go
                    .as_ref()
                    .ok_or(AdapterError::StartFailed(native_go::UNAVAILABLE))?;
                (native.config(), native.binding_clone())
            };
            native_go::record_session(config, binding, self.session.clone())
                .await
                .map_err(AdapterError::StartFailed)?;
        }
        if self.go_profile.is_some() || self.native_go.is_some() {
            self.pin_go_session(&spec.model, &spec.effort)
                .await
                .map_err(AdapterError::StartFailed)?;
        }
        self.wait_mcp().await?;
        self.wait_agents().await?;
        self.record_login_identity();
        let catalog_version = match &self.version {
            Some(CliVersion::Verified(label))
                if label == live_catalog::CATALOG_VERSION_LABEL
                    && version::parse_version(&format!("opencode v{label}"))
                        == Ok(live_catalog::CATALOG_VERSION_TRIPLE) =>
            {
                Some(live_catalog::CATALOG_VERSION_LABEL.to_owned())
            }
            _ => None,
        };
        let proc = self.proc.as_ref();
        let primary = spec.fork.is_none()
            && !self.side
            && !self.isolate_mcp
            && self.mode != PermissionMode::ReadOnly;
        self.live_catalog.note_started(live_catalog::CatalogStart {
            execution_id: spec.execution_id,
            generation: spec.generation,
            session: self.session.clone(),
            workdir: spec.workdir.clone(),
            pid: proc.map(|proc| proc.pid).unwrap_or(0),
            start_ticks: proc.map(|proc| proc.start_ticks).unwrap_or(0),
            version: catalog_version,
            primary,
        });
        if self.go_profile.is_some() {
            self.go_profile_config_dir = env
                .iter()
                .find(|(name, _)| name.as_os_str().to_str() == Some("OPENCODE_CONFIG_DIR"))
                .map(|(_, value)| PathBuf::from(value.as_os_str()));
        } else if self.native_go.is_some() {
            self.go_profile_config_dir = Some(self.exec_dir.join("opencode-native-instructions"));
        }
        // Перезапуск отменил чтение через прежний клиент; очередь сервера не менялась.
        self.start_compact_lookup();
        Ok(fresh_fork)
    }

    async fn pin_go_session(&mut self, model: &str, effort: &str) -> Result<(), &'static str> {
        let variant = if let Some(binding) = &self.go_profile {
            binding.validated_effort(model, effort)?
        } else if let Some(native) = &self.native_go {
            if model != native.model() {
                return Err(go_profile::MODEL_DISALLOWED);
            }
            go_profile::normalized_effort(effort)
                .ok_or(go_profile::EFFORT_UNSUPPORTED)?
                .to_owned()
        } else {
            return Err(go_profile::CONFIG_FAILED);
        };
        let reference = model_ref(model, &variant).ok_or(go_profile::MODEL_DISALLOWED)?;
        let path = format!("/api/session/{}/model", self.session);
        let body = json!({"model": reference});
        if self.native_go.is_some() {
            let session = self.session.clone();
            let permit = self.native_authorize_mutation(Some(&session)).await?;
            let http = self.http().map_err(|_| go_profile::CONFIG_FAILED)?.clone();
            permit
                .post_once(&http, &path, &body, REQUEST_WAIT)
                .await
                .map_err(|_| go_profile::CONFIG_FAILED)?;
        } else {
            let http = self.http().map_err(|_| go_profile::CONFIG_FAILED)?;
            http.post(&path, &body, REQUEST_WAIT)
                .await
                .map_err(|_| go_profile::CONFIG_FAILED)?;
        }
        let http = self.http().map_err(|_| go_profile::CONFIG_FAILED)?;
        let stored = http
            .get(&format!("/api/session/{}", self.session), REQUEST_WAIT)
            .await
            .map_err(|_| go_profile::CONFIG_FAILED)?;
        if stored.pointer("/data/id").and_then(Value::as_str) != Some(self.session.as_str()) {
            return Err(go_profile::CONFIG_FAILED);
        }
        if let Some(stored_model) = stored.pointer("/data/model") {
            let (provider, id) = model.split_once('/').ok_or(go_profile::MODEL_DISALLOWED)?;
            if stored_model.get("providerID").and_then(Value::as_str) != Some(provider)
                || stored_model.get("id").and_then(Value::as_str) != Some(id)
            {
                return Err(go_profile::CONFIG_FAILED);
            }
            let raw_variant = stored_model
                .get("variant")
                .and_then(Value::as_str)
                .unwrap_or("");
            let stored_variant = if raw_variant.is_empty() || raw_variant == catalog::NO_VARIANT {
                ""
            } else {
                raw_variant
            };
            if stored_variant != variant {
                return Err(go_profile::EFFORT_UNSUPPORTED);
            }
        }
        if self.mode != PermissionMode::Owner {
            let rules = self.session_rules();
            if stored.pointer("/data/permissions") != Some(&rules) {
                return Err(go_profile::CONFIG_FAILED);
            }
        }
        Ok(())
    }

    async fn start_inner(
        &mut self,
        spec: &StartSpec,
        group: &dyn Containment,
    ) -> Result<Started, AdapterError> {
        validate_start_ids(spec)?;
        self.validate_go_start(spec)?;
        self.mode = PermissionMode::parse(&spec.permission_mode)
            .ok_or(AdapterError::StartFailed("unknown_permission_mode"))?;
        self.isolate_mcp = spec.isolate_mcp;
        self.side = spec.fork.as_ref().is_some_and(|fork| fork.side_mcp);
        if let Some(binding) = &self.go_profile {
            self.build_go_config(binding, &spec.model)
                .map_err(AdapterError::StartFailed)?;
        }
        let _native_start = if self.native_go.is_some() {
            self.native_start_preflight(spec).await?
        } else {
            None
        };
        let mut env = if self.native_go.is_some() {
            self.native_environment()
                .await
                .map_err(AdapterError::StartFailed)?
        } else if let Some(binding) = &self.go_profile {
            go_profile::prepare_profile_env(&self.cfg, binding, &self.exec_dir)
                .await
                .map_err(AdapterError::StartFailed)?
                .env
        } else {
            let layout = self.layout();
            prepared_env(&self.cfg, &layout, self.exec_dir.join("tmp"))
                .await
                .map_err(|error| {
                    AdapterError::StartFailed(match error {
                        LayoutError::Refused => "data_root_refused",
                        LayoutError::Io(_) => "data_root_failed",
                    })
                })?
        };
        self.apply_go_test_env(&mut env);
        let version_cache = if self.go_profile.is_some() || self.native_go.is_some() {
            None
        } else {
            self.cli_version_cache.as_deref()
        };
        let access = self.database_access().map_err(AdapterError::StartFailed)?;
        let _ordinary_start = if access == Some(database::Access::Ordinary) {
            Some(
                database::Startup::new(&self.layout().data_home(), database::Access::Ordinary)
                    .map_err(|_| AdapterError::StartFailed(database::BUSY))?,
            )
        } else {
            None
        };
        let version = version::check_as(
            &self.cfg.executable,
            &env,
            self.cli_version_probe,
            version_cache,
            access,
        )
        .await
        .map_err(version_failure)?;
        if matches!(version, CliVersion::UntestedNewer(_)) {
            self.diagnostic("untested_cli_version", false);
        }
        self.ensure_registry_admission(&spec.model, &version)
            .await?;
        self.version = Some(version);
        self.broker = Some(
            Broker::bind_with(
                &self.exec_dir,
                ToolSet::for_side(spec.fork.as_ref(), ToolSet::LimitsOnly),
                "opencode",
            )
            .await?,
        );
        if let Some(native) = &spec.native_conversation_id {
            self.sweep_orphans(native).await;
        }
        self.inline_revision = crate::adapter::inline_next_guidance::revision(spec);
        let fresh_session = spec.native_conversation_id.is_none() && spec.fork.is_none();
        let (env, password) = self
            .launch_env(&spec.instructions, fresh_session, &spec.model)
            .await?;
        let fresh_fork = self.launch(spec, &env, password, group).await?;
        self.inline_installed = inline_installed_on_launch(fresh_session, self.inline_revision);
        self.model = spec.model.clone();
        self.effort = if let Some(binding) = &self.go_profile {
            binding
                .validated_effort(&spec.model, &spec.effort)
                .map_err(AdapterError::StartFailed)?
        } else if self.native_go.is_some() {
            go_profile::normalized_effort(&spec.effort)
                .ok_or(AdapterError::StartFailed(go_profile::EFFORT_UNSUPPORTED))?
                .to_owned()
        } else {
            spec.effort.clone()
        };
        self.instructions = spec.instructions.clone();
        self.applied = spec.instructions.clone();
        self.spec = Some(spec.clone());
        let models = self.refresh_model_catalog(&spec.model).await;
        self.translator = Some(Translator::new(
            &self.session,
            catalog::context_windows(&models),
        ));
        // Свежий форк важнее: у перефорка свой id задан, но сессия новая, и сверка
        // возобновления отдала бы унаследованный хвост блоками как свежий ход.
        if fresh_fork {
            self.seed_fork().await?;
        } else if spec.native_conversation_id.is_some() {
            self.reconcile_resume().await?;
        }
        let proc = self
            .proc
            .as_ref()
            .ok_or(AdapterError::StartFailed("server_not_ready"))?;
        Ok(Started {
            native_conversation_id: self.session.clone(),
            cli_pid: proc.pid,
            cli_start_ticks: proc.start_ticks,
            fresh_fork,
        })
    }

    fn report_restart(&mut self) {
        if let Some(proc) = self.proc.as_ref() {
            self.events.push_back(AdapterEvent::CliRestarted {
                cli_pid: proc.pid,
                cli_start_ticks: proc.start_ticks,
            });
        }
    }

    /// Содержимое метки входа на запуске процесса. Время изменения не годится: проба
    /// каталога и вход пишут метку, а сравнивать надо сам вход.
    fn record_login_identity(&mut self) {
        if self.named_go() {
            return;
        }
        self.login_identity = self
            .login_stamp
            .as_ref()
            .and_then(|stamp| std::fs::read_to_string(stamp).ok());
    }

    /// Ход упал на входе или на пропаже моделей: следующий ввод сверит метку и при
    /// сменившейся перезапустит процесс один раз. Проба каталога пойдёт сразу же, не
    /// дожидаясь периода, — по ней хаб ставит пометку.
    fn request_login_recheck(&mut self) {
        if self.named_go() {
            return;
        }
        self.login_relaunch = true;
        self.needs_auth_check = true;
        if let Some(path) = self.login_reprobe.as_ref()
            && let Err(error) = auth::request_reprobe_at(path)
        {
            tracing::warn!(
                kind = "opencode_reprobe_failed",
                reason = %error,
                "cannot ask for an OpenCode catalog re-probe"
            );
        }
    }

    async fn relaunch_with(
        &mut self,
        spec: &StartSpec,
        instructions: &InstructionSpec,
        group: &dyn Containment,
    ) -> Result<(), AdapterError> {
        let (env, password) = self.launch_env(instructions, false, &spec.model).await?;
        self.launch(spec, &env, password, group).await.map(|_| ())
    }

    // «Как у владельца» отличается окружением запуска: такая смена требует нового процесса,
    // фоновые команды сессии уходят вместе со старым. Сессия та же.
    async fn relaunch(
        &mut self,
        next: &InstructionSpec,
        group: &dyn Containment,
    ) -> Result<(), &'static str> {
        let Some(mut spec) = self.spec.clone() else {
            return Err(INSTRUCTIONS_FAILED);
        };
        spec.native_conversation_id = Some(self.session.clone());
        spec.model = self.model.clone();
        spec.effort = self.effort.clone();
        if validate_start_ids(&spec).is_err() {
            return Err(INSTRUCTIONS_FAILED);
        }
        // Каталог готовится раньше остановки: отказ здесь не трогает работающий сервер.
        let (env, password) = self
            .launch_env(next, false, &spec.model)
            .await
            .map_err(|_| INSTRUCTIONS_FAILED)?;
        // Сверка старого сервера новому не поможет: у него свой поток и своё чтение на старте.
        self.resync = None;
        self.reset_mcp_snapshot();
        let _ = self.stop_server(true).await;
        if self.launch(&spec, &env, password, group).await.is_ok() {
            self.refresh_model_catalog(&spec.model).await;
            self.report_restart();
            return Ok(());
        }
        let _ = self.stop_server(false).await;
        let previous = self.applied.clone();
        if self.relaunch_with(&spec, &previous, group).await.is_ok() {
            self.refresh_model_catalog(&spec.model).await;
            self.report_restart();
        } else {
            let _ = self.stop_server(false).await;
            self.finish_exit(None);
        }
        Err(INSTRUCTIONS_FAILED)
    }

    /// Неопределённые или частично применённые права именованного Go: остановить
    /// собственный управляемый CLI, сбросить каналы и один раз выдать терминальный выход.
    async fn fail_closed_go_rules(&mut self) {
        self.resync = None;
        self.kill_at = None;
        self.exit = None;
        self.lookup = None;
        self.live_catalog.reset_process();
        self.invalidate_live_catalog();
        let _ = self.stop_server(false).await;
        self.http = None;
        self.stream = None;
        self.rules_dirty = true;
        if !self.exited {
            self.finish_exit(None);
        }
    }

    async fn launch_go_process(
        &mut self,
        target_model: &str,
        target_effort: &str,
        target_instructions: &InstructionSpec,
        target_mode: PermissionMode,
        group: &dyn Containment,
    ) -> Result<(), &'static str> {
        let Some(mut next_spec) = self.spec.clone() else {
            return Err(go_profile::CONFIG_FAILED);
        };
        next_spec.native_conversation_id = Some(self.session.clone());
        next_spec.model = target_model.to_owned();
        next_spec.effort = target_effort.to_owned();
        next_spec.permission_mode = permission_mode_label(target_mode).to_owned();
        if validate_start_ids(&next_spec).is_err() {
            return Err(go_profile::CONFIG_FAILED);
        }
        if self.native_go.is_some() {
            let session = self.session.clone();
            self.native_precheck_only(Some(&session)).await?;
        }
        let _restart =
            if let Some(access @ database::Access::Native(..)) = self.database_access()? {
                Some(
                    database::Startup::new(&self.layout().data_home(), access)
                        .map_err(|_| database::BUSY)?,
                )
            } else {
                None
            };
        // Новый каталог и конфигурация готовятся до остановки старого процесса.
        let (env, password) = self
            .launch_env(target_instructions, false, target_model)
            .await
            .map_err(|_| go_profile::CONFIG_FAILED)?;
        let old_mode = self.mode;
        self.resync = None;
        self.reset_mcp_snapshot();
        if self.stop_server(true).await.is_err() {
            self.mode = old_mode;
            self.fail_closed_go_rules().await;
            return Err(go_profile::CONFIG_FAILED);
        }
        self.http = None;
        self.mode = target_mode;
        if let Err(error) = self.launch(&next_spec, &env, password, group).await {
            let _ = self.stop_server(false).await;
            self.http = None;
            self.stream = None;
            self.mode = old_mode;
            if let Some(reason) = self.native_invalidated() {
                return Err(reason);
            }
            return Err(match error {
                AdapterError::StartFailed(reason) if self.native_go.is_some() => reason,
                _ => go_profile::CONFIG_FAILED,
            });
        }
        self.refresh_model_catalog(target_model).await;
        if target_mode != old_mode {
            self.rules_dirty = true;
            let http = match self.http.clone() {
                Some(http) => http,
                None => {
                    let _ = self.stop_server(false).await;
                    self.http = None;
                    self.stream = None;
                    self.mode = old_mode;
                    return Err(go_profile::CONFIG_FAILED);
                }
            };
            if let Err(err) = self.apply_mode(&http, target_mode).await {
                self.fail_closed_go_rules().await;
                self.mode = old_mode;
                return Err(if self.native_go.is_some() {
                    err
                } else {
                    go_profile::CONFIG_FAILED
                });
            }
        }
        self.model = target_model.to_owned();
        self.effort = target_effort.to_owned();
        self.mode = target_mode;
        self.applied = target_instructions.clone();
        self.instructions = target_instructions.clone();
        self.spec = Some(next_spec);
        self.rules_dirty = false;
        self.model_dirty = false;
        self.exited = false;
        self.exit = None;
        self.kill_at = None;
        self.report_restart();
        Ok(())
    }

    async fn apply_go_changes(
        &mut self,
        wanted: &InstructionSpec,
        change: Option<&SettingsChange>,
        group: &dyn Containment,
    ) -> Result<(), &'static str> {
        let (target_model, target_effort, target_mode) = self.go_settings_target(change)?;
        let model_changed = target_model != self.model || target_effort != self.effort;
        let instructions_changed = !wanted.same_effect(&self.applied);
        let owner_boundary_changed = instructions_changed
            && ((wanted.mode == InstructionMode::Owner)
                != (self.applied.mode == InstructionMode::Owner));
        let mode_changed = target_mode != self.mode || self.rules_dirty;
        let previous_model = self.model.clone();
        let previous_effort = self.effort.clone();
        let previous_mode = self.mode;
        let previous_instructions = self.instructions.clone();
        let previous_applied = self.applied.clone();
        let previous_rules_dirty = self.rules_dirty;
        let previous_model_dirty = self.model_dirty;
        if model_changed || owner_boundary_changed {
            if !self.go_switch_idle() {
                return Err(go_profile::MODEL_SWITCH_UNSUPPORTED);
            }
            let reason = if model_changed {
                go_profile::MODEL_SWITCH_UNSUPPORTED
            } else {
                INSTRUCTIONS_FAILED
            };
            if let Err(launch_err) = self
                .launch_go_process(&target_model, &target_effort, wanted, target_mode, group)
                .await
            {
                let effective_reason = if self.native_go.is_some() {
                    launch_err
                } else {
                    reason
                };
                if self.exited {
                    self.model = previous_model;
                    self.effort = previous_effort;
                    self.mode = previous_mode;
                    self.applied = previous_applied;
                    self.instructions = previous_instructions;
                    return Err(effective_reason);
                }
                if self.http.is_some() {
                    // Подготовка не тронула работающий процесс.
                    self.model = previous_model;
                    self.effort = previous_effort;
                    self.mode = previous_mode;
                    self.applied = previous_applied;
                    self.instructions = previous_instructions;
                    self.rules_dirty = previous_rules_dirty;
                    self.model_dirty = previous_model_dirty;
                    return Err(effective_reason);
                }
                if self.native_invalidated().is_some() {
                    // После инвалидации нативного профиля откат перезапуском запрещён.
                    self.fail_closed_go_rules().await;
                    self.model = previous_model;
                    self.effort = previous_effort;
                    self.mode = previous_mode;
                    self.applied = previous_applied;
                    self.instructions = previous_instructions;
                    return Err(effective_reason);
                }
                if self
                    .launch_go_process(
                        &previous_model,
                        &previous_effort,
                        &previous_applied,
                        previous_mode,
                        group,
                    )
                    .await
                    .is_ok()
                {
                    self.model = previous_model;
                    self.effort = previous_effort;
                    self.mode = previous_mode;
                    self.applied = previous_applied;
                    self.instructions = previous_instructions;
                    self.rules_dirty = previous_rules_dirty;
                    self.model_dirty = previous_model_dirty;
                } else {
                    self.fail_closed_go_rules().await;
                    self.model = previous_model;
                    self.effort = previous_effort;
                    self.mode = previous_mode;
                    self.applied = previous_applied;
                    self.instructions = previous_instructions;
                }
                return Err(effective_reason);
            }
            return Ok(());
        }
        if instructions_changed {
            let dir = self
                .go_profile_config_dir
                .clone()
                .ok_or(INSTRUCTIONS_FAILED)?;
            instructions::rewrite_go_profile(&dir, wanted)
                .await
                .map_err(|_| INSTRUCTIONS_FAILED)?;
            tokio::time::sleep(INSTRUCTIONS_SETTLE).await;
            self.applied = wanted.clone();
        }
        self.instructions = wanted.clone();
        if mode_changed {
            let Some(http) = self.http.clone() else {
                self.applied = previous_applied;
                self.instructions = previous_instructions;
                return Err("settings_unavailable");
            };
            if let Err(mode_err) = self.apply_mode(&http, target_mode).await {
                if self.native_go.is_none() || self.native_invalidated().is_some() {
                    self.fail_closed_go_rules().await;
                }
                self.model = previous_model;
                self.effort = previous_effort;
                self.mode = previous_mode;
                self.applied = previous_applied;
                self.instructions = previous_instructions;
                self.model_dirty = previous_model_dirty;
                return Err(if self.native_go.is_some() {
                    mode_err
                } else {
                    "settings_unavailable"
                });
            }
        }
        Ok(())
    }

    async fn apply_instructions(
        &mut self,
        wanted: &InstructionSpec,
        group: &dyn Containment,
    ) -> Result<(), &'static str> {
        if !wanted.same_effect(&self.applied) {
            self.invalidate_live_catalog();
            let owner = InstructionMode::Owner;
            if (wanted.mode == owner) != (self.applied.mode == owner) {
                self.relaunch(wanted, group).await?;
            } else {
                if self.named_go() {
                    let dir = self
                        .go_profile_config_dir
                        .as_deref()
                        .ok_or(INSTRUCTIONS_FAILED)?;
                    instructions::rewrite_go_profile(dir, wanted)
                        .await
                        .map_err(|_| INSTRUCTIONS_FAILED)?;
                } else {
                    instructions::rewrite(&self.exec_dir, wanted)
                        .await
                        .map_err(|_| INSTRUCTIONS_FAILED)?;
                }
                tokio::time::sleep(INSTRUCTIONS_SETTLE).await;
            }
            self.applied = wanted.clone();
        }
        self.instructions = wanted.clone();
        Ok(())
    }

    // Упавший запуск не оставляет сервера: супервизор адаптера ещё не получил.
    async fn abandon_server(&mut self) -> bool {
        self.clear_settled();
        self.live_catalog.reset_process();
        self.stream = None;
        if let Some(broker) = self.broker.as_mut() {
            broker.shutdown().await;
        }
        self.broker = None;
        let mut gone = true;
        if let Some(proc) = self.proc.as_mut() {
            proc.close_stdin();
            proc.signal(rustix::process::Signal::KILL);
            gone = match tokio::time::timeout(KILL_WAIT, proc.wait()).await {
                Ok(status) => proc.exit_verified(status),
                Err(_) => false,
            };
        }
        if gone {
            self.proc = None;
        }
        self.settle_go_process_guard(gone);
        self.exited = gone;
        self.reset_mcp_snapshot();
        gone
    }

    fn on_broker(&mut self, event: BrokerEvent) {
        match event {
            BrokerEvent::AgentTool {
                call_id,
                tool,
                arguments,
                ..
            } => self.events.push_back(AdapterEvent::AgentCall {
                call_id,
                tool: tool.to_owned(),
                arguments,
            }),
            BrokerEvent::ShareFile { call_id, arguments } => {
                self.events
                    .push_back(AdapterEvent::ShareFile { call_id, arguments });
            }
            BrokerEvent::LimitsQuery { call_id } => {
                let text = "no limit data yet in this session".to_owned();
                self.limits_calls.insert(call_id, text);
                self.events.push_back(AdapterEvent::Limits { call_id });
            }
            _ => {}
        }
    }

    fn error_block(&mut self, failure: &RunFailure, command: Option<Uuid>) {
        let mut text = if failure.kind == failure::GO_ACCESS {
            GO_ACCESS_TEXT.to_owned()
        } else if failure.credit_balance_exhausted
            && !failure::has_canonical_credit_balance_prefix(&failure.message)
        {
            // Код провайдера доказал пустой баланс, хотя текст не назвал его канонически:
            // оставляем безопасный маркер и исходное пояснение, без тела ответа.
            if failure.message.is_empty() {
                format!(
                    "Ошибка OpenCode ({}): {}",
                    failure.kind,
                    failure::CREDIT_BALANCE_TEXT
                )
            } else {
                format!(
                    "Ошибка OpenCode ({}): {} {}",
                    failure.kind,
                    failure::CREDIT_BALANCE_TEXT,
                    failure.message
                )
            }
        } else {
            format!("Ошибка OpenCode ({}): {}", failure.kind, failure.message)
        };
        text.truncate(text.floor_char_boundary(ERROR_TEXT_BYTES));
        self.text_block(BlockKind::Error, command, text);
    }

    fn text_block(&mut self, kind: BlockKind, command: Option<Uuid>, text: String) {
        let block_id = Uuid::now_v7();
        self.events.push_back(AdapterEvent::BlockStarted {
            main_assistant_text: false,
            block_id,
            kind,
            input_command_id: command,
            parent: None,
            agent: "orchestrator".into(),
            model: self.model.clone(),
            tool_name: None,
            summary: None,
            approved_by: None,
        });
        self.events.push_back(AdapterEvent::BlockFinal {
            block_id,
            text,
            summary: None,
        });
    }

    fn awaiting_input(&mut self) {
        self.events.push_back(AdapterEvent::Phase {
            phase: Phase::AwaitingInput,
            tool_name: None,
            summary: None,
        });
    }

    fn on_run_started(&mut self) {
        if self.native_go.is_some() {
            self.native_input_epoch += 1;
            self.native_observed_running = true;
        }
        if self.delivery.active.is_some() {
            // Период начался раньше записи нашего ввода: начал его не ввод.
            self.delivery.foreign |= !self.delivery.enqueued;
            return;
        }
        if self.delivery.adopted.is_some() {
            return;
        }
        let Some(command) = self.delivery.last else {
            self.diagnostic("autonomous_run_unattributed", false);
            return;
        };
        self.delivery.adopted = Some(command);
        let opened = match self.translator.as_mut() {
            Some(translator) => translator.begin_run(Some(command)),
            None => Vec::new(),
        };
        for item in opened {
            self.on_translated(item);
        }
        self.events.push_back(AdapterEvent::RunAdopted {
            input_command_id: command,
        });
    }

    // Лимит пишется внутри хода: хаб привязывает его к текущему вводу. Остальное идёт за концом
    // хода, чтобы расход и блок ошибки успели попасть в журнал до остановки.
    fn judge(&mut self, outcome: &RunOutcome) -> Vec<AdapterEvent> {
        let overflowed = std::mem::take(&mut self.overflowed);
        let failure = match outcome {
            RunOutcome::Failed(failure) => failure,
            RunOutcome::Succeeded => {
                self.stuck.reset();
                return Vec::new();
            }
            RunOutcome::Interrupted => return Vec::new(),
        };
        if let Some(fact) = failure::limit_fact(failure, &self.model, now_ms()) {
            self.events.push_back(AdapterEvent::Limit(fact));
        }
        let mut follow = vec![AdapterEvent::Diagnostic {
            kind: "provider_failure",
            event_type: failure.kind.clone(),
            required: false,
            field_names: Vec::new(),
        }];
        if failure.kind == failure::AUTH_FAILURE && failure::is_region_refusal(failure) {
            // Вход в порядке: провайдер не даёт модель в регионе аккаунта, и вход заново не поможет.
            follow.push(AdapterEvent::Diagnostic {
                kind: "provider_region",
                event_type: "provider_region".into(),
                required: true,
                field_names: Vec::new(),
            });
        } else if failure.kind == failure::AUTH_FAILURE {
            follow.push(AdapterEvent::Diagnostic {
                kind: "auth_required",
                event_type: "auth_required".into(),
                required: true,
                field_names: Vec::new(),
            });
        } else if failure.kind == failure::GO_ACCESS {
            // Вход не поможет: сессию останавливает не истёкший вход, а неактивная подписка.
            follow.push(AdapterEvent::Diagnostic {
                kind: "provider_go_access",
                event_type: "provider_go_access".into(),
                required: true,
                field_names: Vec::new(),
            });
        } else if failure.credit_balance_exhausted {
            // Это не лимит подписки: без оплаты баланса API ход не пройдёт, пауза и повтор не помогут.
            follow.push(AdapterEvent::Diagnostic {
                kind: "provider_billing",
                event_type: "provider_billing".into(),
                required: true,
                field_names: Vec::new(),
            });
        } else if failure.overflow || overflowed {
            follow.push(AdapterEvent::ContextExhausted);
        } else if self.stuck.on_failure(failure) {
            follow.push(AdapterEvent::Diagnostic {
                kind: "session_stuck",
                event_type: "session_stuck".into(),
                required: false,
                field_names: Vec::new(),
            });
            follow.push(AdapterEvent::SessionStuck);
        }
        follow
    }

    fn pending_compaction(&self) -> Option<&PendingCompaction> {
        self.compaction
            .as_ref()
            .filter(|pending| pending.session == self.session)
    }

    fn invalidate_compaction_projection_effects(&mut self) {
        if let Some(pending) = self.compaction.as_mut() {
            pending.projection_effects_current = false;
        }
    }

    fn observe_compaction_end(&mut self, failed: Option<&RunFailure>) {
        if failed.is_none() {
            self.stuck.reset();
            self.invalidate_compaction_projection_effects();
        } else if failed.is_some_and(|failure| failure.overflow) {
            self.overflowed = true;
            self.invalidate_compaction_projection_effects();
        }
    }

    fn finish_compaction(&mut self, failed: Option<RunFailure>) {
        let Some(pending) = self.compaction.take() else {
            return;
        };
        self.compact_lookup = None;
        // Период сжатия кончается успешным терминалом: блока ошибки хода не будет, а отмена
        // владельцем ошибкой не считается.
        if let Some(failure) = failed
            .as_ref()
            .filter(|failure| failure.kind != ABORTED && !failure.message.is_empty())
        {
            self.error_block(failure, pending.command_anchor);
        }
        self.events.push_back(AdapterEvent::Compacted {
            ok: failed.is_none(),
        });
    }

    // Итог ручного сжатия мог выпасть в разрыв: сообщение сжатия лежит в проекции.
    fn settle_compaction(&mut self, snapshot: &Snapshot) {
        let Some(pending) = self.pending_compaction() else {
            return;
        };
        let result = snapshot
            .messages
            .iter()
            .find_map(|message| compact_result(message, &pending.id));
        self.apply_compact_result(result);
    }

    fn apply_compact_result(&mut self, result: Option<Result<(), RunFailure>>) {
        let (Some(result), Some(pending)) = (result, self.pending_compaction()) else {
            return;
        };
        let failed = result.err();
        if pending.projection_effects_current && !self.turn_running() {
            self.observe_compaction_end(failed.as_ref());
        }
        self.finish_compaction(failed);
    }

    fn start_compact_lookup(&mut self) {
        let (Some(pending), Some(http), None) =
            (self.pending_compaction(), &self.http, &self.compact_lookup)
        else {
            return;
        };
        let id = pending.id.clone();
        let path = format!("/api/session/{}/message/{id}", pending.session);
        let http = http.clone();
        let task = tokio::spawn(async move {
            let mut delays = RECONNECT_DELAYS.into_iter();
            loop {
                tokio::time::sleep(delays.next().unwrap_or(COMPACT_LOOKUP_INTERVAL)).await;
                if let Ok(reply) = http.get(&path, REQUEST_WAIT).await
                    && let Some(result) = compact_result(&reply["data"], &id)
                {
                    break result;
                }
            }
        });
        self.compact_lookup = Some(CompactLookup { task });
    }

    fn on_run_ended(&mut self, outcome: RunOutcome) {
        self.native_observed_running = false;
        self.pending_marks.clear();
        self.asked.clear();
        self.requests.drop_session(&self.session);
        if let RunOutcome::Failed(failure) = &outcome
            && (failure.kind == failure::AUTH_FAILURE || failure.kind == failure::NO_ROUTE)
        {
            self.request_login_recheck();
        }
        if matches!(outcome, RunOutcome::Succeeded) {
            self.db_resumes = 0;
            self.db_retry = None;
        }
        let command = self.delivery.active.or(self.delivery.adopted);
        // Отказ общей базы — не конец хода: история цела, тот же `continue` продолжит работу.
        if let (RunOutcome::Failed(failure), Some(command)) = (&outcome, command)
            && self.native_go.is_none()
            && self.db_resumes < self.db_lock_delays.len()
            && failure::is_transient_db_lock(failure)
        {
            self.schedule_db_resume(command, failure.clone());
            return;
        }
        // Исход периода уже меняет историю отказов и снимает признак переполнения.
        self.invalidate_compaction_projection_effects();
        let follow = self.judge(&outcome);
        let Some(command) = command else {
            // Запуск без единой команды: приписать некому, блоков хода нет.
            self.clear_settled();
            self.awaiting_input();
            self.events.extend(follow);
            return;
        };
        if let RunOutcome::Failed(failure) = &outcome {
            self.error_block(failure, Some(command));
        }
        let interrupted = matches!(outcome, RunOutcome::Interrupted);
        // Конец чужого периода, а наш ввод ещё в очереди: его ход впереди, расход пойдёт к нему.
        if self.delivery.active.is_some()
            && self.delivery.foreign
            && !self.delivery.delivered
            && !interrupted
        {
            self.delivery.foreign = false;
            // Чужой период перед нашим вводом: ход смешанный, доказательства не будет.
            self.clear_settled();
            self.events.extend(follow);
            return;
        }
        self.delivery.set_active(None);
        self.delivery.adopted = None;
        self.delivery.foreign = false;
        if self.delivery.unconfirmed == Some(command) {
            self.delivery.unconfirmed = None;
            self.lookup = None;
        }
        // Запросы корня сервер снял сам, а потомок (фоновый субагент) и форма MCP ещё ждут.
        // Супервизор закроет их карточки с концом хода, и ответить будет некому: отказ сейчас.
        for reply in self.requests.refuse_all(requests::REFUSED) {
            self.send_refusal(reply);
        }
        let (finished, background) = match self.translator.as_mut() {
            Some(translator) => {
                if let RunOutcome::Failed(failure) = &outcome {
                    translator.note_error_category(failure);
                }
                (
                    Some(translator.finish_run(
                        command,
                        match &outcome {
                            RunOutcome::Succeeded => RunEnd::Completed,
                            RunOutcome::Failed(_) => RunEnd::Failed,
                            RunOutcome::Interrupted => RunEnd::Interrupted,
                        },
                    )),
                    translator.background_events(),
                )
            }
            None => (None, Vec::new()),
        };
        // Захват стартует только от настоящего успешного `RunFinished` этого
        // хода: не от приёма ввода и не от чужого конца периода. Отметка начала
        // очереди конца хода: события от неё завершающая фаза удержит до захвата.
        let settled_mark = (matches!(outcome, RunOutcome::Succeeded) && finished.is_some())
            .then_some(self.events.len());
        if let Some(finished) = finished {
            self.events.push_back(finished);
        }
        if settled_mark.is_none() {
            self.clear_settled();
        }
        // Потомки могли работать весь ход: фон начинается сразу за итогом.
        for item in background {
            self.on_translated(item);
        }
        self.awaiting_input();
        self.events.extend(follow);
        if interrupted {
            self.list_shells(command);
        }
        if let Some(mark) = settled_mark {
            self.begin_settled_finish(command, mark);
        }
    }

    // Замок общей базы: тихая метка в ленте и `continue` тем же вводом через паузу.
    // Ход не закрывается, поэтому расход и блоки остаются за прежней командой.
    fn schedule_db_resume(&mut self, command: Uuid, failure: RunFailure) {
        if self.native_go.is_some() {
            return;
        }
        // Продолжение тем же вводом — второй ход: доказательство первого не собирается.
        self.clear_settled();
        let attempt = self.db_resumes + 1;
        let delay = self.db_lock_delays[self.db_resumes];
        self.db_resumes = attempt;
        let id = input::message_id(Uuid::now_v7());
        let body = json!({
            "id": id,
            "text": input::CONTINUE_PROMPT,
            "delivery": "queue",
        });
        let path = format!("/api/session/{}/prompt", self.session);
        let http = self.http.clone();
        let limit = self.deadline;
        let task = tokio::spawn(async move {
            tokio::time::sleep(delay).await;
            let http = http.ok_or(HttpError::Lost)?;
            input::post_with_lock_retry(&http, &path, &body, limit, &[]).await
        });
        self.text_block(
            BlockKind::Warning,
            None,
            format!(
                "{DB_LOCK_NOTICE} ({attempt}/{}).",
                self.db_lock_delays.len()
            ),
        );
        self.db_retry = Some(DbRetry {
            command,
            failure,
            id,
            task,
        });
    }

    fn on_db_retry(&mut self, done: (String, Result<Value, HttpError>)) {
        let (id, reply) = done;
        if self.db_retry.as_ref().is_none_or(|retry| retry.id != id) {
            // Пока задача спала, ход упал снова и назначил другое продолжение.
            return;
        }
        let Some(retry) = self.db_retry.take() else {
            return;
        };
        let accepted = reply
            .as_ref()
            .ok()
            .and_then(input::accepted_id)
            .is_some_and(|accepted| accepted == retry.id);
        if accepted {
            // Продолжение идёт по тому же вводу: он уже был доставлен серверу до отказа.
            self.delivery.enqueued = true;
            self.delivery.delivered = true;
            self.delivery.foreign = false;
            self.delivery.last = Some(retry.command);
            return;
        }
        // Продолжение не принято: ход кончается прежним отказом, второго шанса у него нет.
        self.finish_failed_run(retry.command, retry.failure.clone());
    }

    fn finish_failed_run(&mut self, command: Uuid, failure: RunFailure) {
        self.clear_settled();
        self.error_block(&failure, Some(command));
        self.delivery.set_active(None);
        self.delivery.adopted = None;
        self.delivery.foreign = false;
        if self.delivery.unconfirmed == Some(command) {
            self.delivery.unconfirmed = None;
            self.lookup = None;
        }
        let (finished, background) = match self.translator.as_mut() {
            Some(translator) => {
                translator.note_error_category(&failure);
                (
                    Some(translator.finish_run(command, RunEnd::Failed)),
                    translator.background_events(),
                )
            }
            None => (None, Vec::new()),
        };
        if let Some(finished) = finished {
            self.events.push_back(finished);
        }
        // Потомки могли работать весь ход: фон начинается сразу за итогом.
        for item in background {
            self.on_translated(item);
        }
        self.awaiting_input();
        let follow = self.judge(&RunOutcome::Failed(failure));
        self.events.extend(follow);
    }

    // После терминала: команды прерванного хода к этому моменту уже сняты сервером.
    fn list_shells(&mut self, command: Uuid) {
        let Some(http) = self.http.clone() else {
            return;
        };
        let task = tokio::spawn(async move { http.get("/api/shell", REQUEST_WAIT).await.ok() });
        self.shells = Some(ShellList { command, task });
    }

    fn on_shells(&mut self, list: Option<Value>) {
        let Some(pending) = self.shells.take() else {
            return;
        };
        let commands = match (&list, &self.translator) {
            (Some(list), Some(translator)) => {
                shells::running(list, |session| translator.owns(session))
            }
            _ => Vec::new(),
        };
        if !commands.is_empty() {
            self.text_block(
                BlockKind::Warning,
                Some(pending.command),
                shells::notice(&commands),
            );
        }
    }

    // Ввод закрыт без хода: конца хода от сервера не будет.
    fn finish_without_turn(&mut self, command: Uuid) {
        self.clear_settled();
        self.delivery.set_active(None);
        self.events.push_back(AdapterEvent::RunFinished {
            input_command_id: command,
            usage: Vec::new(),
            context_tokens: 0,
            context_window_tokens: 0,
            end: RunEnd::Failed,
            error_category: None,
        });
        self.awaiting_input();
    }

    fn prove_late(&mut self, command: Uuid) {
        self.delivery.unconfirmed = None;
        self.delivery.last = Some(command);
        self.lookup = None;
        self.events.push_back(AdapterEvent::InputAccepted {
            command_id: command,
        });
    }

    /// Пометка «Разрешено правилами CLI»: вызов прошёл без запроса при режиме не `bypass`.
    /// Ставится на результат, когда запрос уже не придёт: начало вызова уходит раньше,
    /// по готовности входа, чтобы время генерации оставалось честным.
    fn cli_mark(&self, item: &str) -> Option<&'static str> {
        (self.mode != PermissionMode::Bypass && !self.asked.contains(item)).then_some("cli_policy")
    }

    fn turn_running(&self) -> bool {
        self.delivery.active.is_some() || self.delivery.adopted.is_some()
    }

    // Ответ без ожидания итога: 404 значит, что сервер уже снял запрос сам. Цикл супервизора
    // не ждёт сервер.
    fn send_refusal(&mut self, reply: Reply) {
        let Some(http) = self.http.clone() else {
            return;
        };
        while self.refusals.try_join_next().is_some() {}
        self.refusals.spawn(async move {
            let _ = reply.send(&http).await;
        });
    }

    fn on_request(&mut self, request: PendingRequest) {
        if let Some(item) = &request.item {
            self.asked.insert(item.clone());
        }
        let id = request.id.clone();
        match self.requests.intake(request) {
            // Вне хода супервизор карточку не откроет: отказ сразу, иначе вызов ждал бы вечно.
            Intake::Open(..) if !self.turn_running() => {
                self.diagnostic("request_outside_turn", false);
                if let Some(reply) = self.requests.refuse(&id, requests::REFUSED) {
                    self.send_refusal(reply);
                }
            }
            Intake::Open(event, phase) => {
                self.events.push_back(event);
                self.events.push_back(AdapterEvent::Phase {
                    phase,
                    tool_name: None,
                    summary: None,
                });
            }
            Intake::Refuse(reply, kind) => {
                self.diagnostic(kind, false);
                self.send_refusal(reply);
            }
            Intake::Duplicate => {}
        }
    }

    // Запрос снял сам сервер: отказ по соседу в пачке или прерывание.
    fn close_request(&mut self, request_id: String) {
        if self.turn_running() {
            self.events.push_back(AdapterEvent::RequestClosed {
                request_id,
                reason: "cli_cancelled".into(),
            });
        }
    }

    fn on_translated(&mut self, item: Translated) {
        if matches!(item, Translated::RunStarted | Translated::RunEnded(_)) {
            self.invalidate_live_catalog();
        }
        // Новый или завершённый прогон во время удержанной фазы: доказательство
        // снято и удержанный конец хода отдан раньше этого события.
        if self.settled_finish.is_some()
            && matches!(item, Translated::RunStarted | Translated::RunEnded(_))
        {
            self.clear_settled();
        }
        let projection_may_have_settled = self.native_unsettled_projection
            && matches!(
                &item,
                Translated::RequestSettled(_)
                    | Translated::InboxSeen {
                        delivered: true,
                        ..
                    }
                    | Translated::CompactionEnded { .. }
                    | Translated::RunEnded(_)
            );
        match item {
            Translated::Event(mut event) => {
                // Пометка итога: запрос, если ему быть, приходит раньше конца вызова,
                // поэтому решение на результате окончательно.
                if let AdapterEvent::BlockStarted {
                    kind: BlockKind::ToolResult,
                    parent: Some(call),
                    approved_by,
                    ..
                } = &mut event
                    && let Some(item) = self.pending_marks.remove(call)
                {
                    *approved_by = self.cli_mark(&item).map(str::to_owned);
                }
                self.events.push_back(event);
            }
            // Начало вызова уходит сразу: скорость меряет генерацию входа, а не ожидание.
            Translated::ToolCall { item, block, event } => {
                self.pending_marks.insert(block, item);
                self.events.push_back(event);
            }
            Translated::ToolRunning(_) => {}
            Translated::ToolDone(item) => {
                for request_id in self.requests.close_item(&item) {
                    self.close_request(request_id);
                }
            }
            Translated::Request(request) => self.on_request(request),
            Translated::RequestSettled(request_id) => {
                if self.requests.on_settled(&request_id) == Some(Settled::Cleared) {
                    self.close_request(request_id);
                }
            }
            Translated::InboxSeen { id, delivered } => {
                if let Some(command) = self.delivery.active
                    && input::message_id(command) == id
                {
                    self.delivery.enqueued = true;
                    self.delivery.delivered |= delivered;
                }
                if let Some(command) = self.delivery.unconfirmed
                    && input::message_id(command) == id
                {
                    self.prove_late(command);
                }
                // Вливания живут отдельно от обычного ввода: очередь сервера
                // подтверждает любое из них по идентификатору сообщения.
                let steered = self
                    .steer_pending
                    .iter()
                    .copied()
                    .find(|command| input::message_id(*command) == id);
                if let Some(command) = steered {
                    self.steer_pending.remove(&command);
                    self.events.push_back(AdapterEvent::InputAccepted {
                        command_id: command,
                    });
                }
            }
            Translated::RunStarted => {
                self.delivery.stale_terminal = false;
                self.on_run_started();
            }
            Translated::RunEnded(_) if self.delivery.stale_terminal => {
                if self.native_go.is_some()
                    && let Some(input) = self.delivery.active
                {
                    // Терминал может быть от прошлого хода или от ввода, чей старт
                    // выпал из нового потока. Ждём итог именно этого ввода в истории.
                    self.reconcile_ambiguous_terminal(input);
                } else {
                    self.delivery.stale_terminal = false;
                }
            }
            Translated::RunEnded(outcome) => {
                // Терминал исполнения не содержит id сжатия. Он даёт повод перечитать итог.
                self.start_compact_lookup();
                self.on_run_ended(outcome);
            }
            Translated::ShellStarted => self.journal_shells(),
            Translated::CompactionEnded {
                failed,
                manual,
                input_id,
            } => {
                self.observe_compaction_end(failed.as_ref());
                if manual && let Some(pending) = self.pending_compaction() {
                    match input_id.as_deref() {
                        Some(id) if id == pending.id => self.finish_compaction(failed),
                        None => self.start_compact_lookup(),
                        Some(_) => {}
                    }
                }
            }
        }
        if projection_may_have_settled {
            self.start_resync(ResyncReason::LostEvent);
        }
    }

    fn orphan_journal(&self, session: &str) -> Option<PathBuf> {
        if let Some(native) = self.native_go.as_ref() {
            return native.orphan_journal_path(session);
        }
        let layout = self.layout();
        Some(orphans::journal_path(layout.root(), session))
    }

    fn journal_shells(&mut self) {
        let (Some(http), Some(translator)) = (self.http.clone(), self.translator.as_ref()) else {
            return;
        };
        let owners = translator
            .children()
            .map(str::to_owned)
            .chain([self.session.clone()])
            .collect();
        while self.shell_journal.try_join_next().is_some() {}
        let Some(path) = self.orphan_journal(&self.session) else {
            return;
        };
        let journal = self
            .orphan_journal
            .get_or_insert_with(|| orphans::Journal::new(path));
        self.shell_journal
            .spawn(journal.clone().record(http, owners));
    }

    // Запись осталась только после падения и сервера, и супервизора: дерево процессов уже не
    // поможет, снимать некому, кроме следующего запуска.
    async fn sweep_orphans(&mut self, session: &str) {
        let Some(path) = self.orphan_journal(session) else {
            return;
        };
        let swept = tokio::task::spawn_blocking(move || orphans::sweep(&path)).await;
        if matches!(swept, Ok(Ok(count)) if count > 0) {
            self.diagnostic("opencode_orphans_stopped", false);
        }
    }

    fn apply_items(&mut self, items: Vec<Translated>) {
        for item in items {
            self.on_translated(item);
        }
    }

    // Запрос с сервера идёт тем же путём, что событие: повтор отсекает `Requests`.
    fn reopen_requests(&mut self, snapshot: &Snapshot) {
        let Some(translator) = self.translator.as_mut() else {
            return;
        };
        let mut items = Vec::new();
        for request in &snapshot.permissions {
            items.extend(translator.pending_permission(request));
        }
        for form in &snapshot.forms {
            items.extend(translator.pending_form(form));
        }
        self.apply_items(items);
        let alive: HashSet<&str> = snapshot
            .permissions
            .iter()
            .chain(&snapshot.forms)
            .filter_map(|request| request.get("id")?.as_str())
            .collect();
        for request_id in self.requests.gone(&alive) {
            self.close_request(request_id);
        }
    }

    fn close_by_projection(&mut self, snapshot: &Snapshot) {
        let input = self.delivery.active.map(input::message_id);
        if let Some(id) = &input {
            let queued = snapshot.inbox.iter().any(|item| item == id);
            // Ввод ещё в очереди или снимок старше запроса: его ход впереди. В оборванном хвосте
            // ввода может просто не быть, а конец хода уже не придёт.
            let unseen = !reconcile::delivered(&snapshot.messages, id) && !snapshot.truncated;
            if queued || unseen {
                return;
            }
        }
        let outcome = reconcile::last_outcome(&snapshot.messages, input.as_deref());
        let outcome = match outcome.and_then(|idle| idle.get("outcome")?.as_str()) {
            Some("succeeded") => RunOutcome::Succeeded,
            Some("failed") => RunOutcome::Failed(RunFailure::from_error(
                outcome.and_then(|idle| idle.get("error")),
            )),
            // Сервер жив и не работает, а итога нет: ход не закрыть иначе.
            _ => RunOutcome::Interrupted,
        };
        self.delivery.stale_terminal = true;
        self.on_run_ended(outcome);
    }

    // Единственный путь сверки на живом сервере: потерянное приходит теми же обработчиками.
    fn apply_snapshot(&mut self, snapshot: Snapshot, confirmed_terminal: Option<RunOutcome>) {
        // Обработчики истории не должны запустить следующую сверку старого снимка.
        self.native_unsettled_projection = false;
        if snapshot.truncated {
            self.diagnostic("history_unreadable", false);
        }
        let Some(translator) = self.translator.as_mut() else {
            return;
        };
        for child in &snapshot.children {
            translator.add_child(child.clone());
        }
        let unseen = translator.has_unseen(&snapshot.messages);
        let inputs: Vec<(Uuid, bool)> = [self.delivery.active, self.delivery.unconfirmed]
            .into_iter()
            .flatten()
            .chain(self.steer_pending.iter().copied())
            .map(|command| {
                let id = input::message_id(command);
                (command, reconcile::delivered(&snapshot.messages, &id))
            })
            .collect();
        for (command, delivered) in inputs {
            let id = input::message_id(command);
            if delivered || snapshot.inbox.contains(&id) {
                self.on_translated(Translated::InboxSeen { id, delivered });
            }
        }
        // Период без ввода начался и, возможно, кончился в разрыве.
        if !self.turn_running() && (snapshot.running || unseen) {
            self.on_run_started();
        }
        if let Some(translator) = self.translator.as_mut() {
            let items = translator.replay(&snapshot.messages, false, true);
            self.apply_items(items);
        }
        self.reopen_requests(&snapshot);
        self.settle_compaction(&snapshot);
        if let Some(outcome) = confirmed_terminal {
            self.delivery.stale_terminal = true;
            self.on_run_ended(outcome);
        } else if self.turn_running() && !snapshot.running {
            self.close_by_projection(&snapshot);
        } else if self.turn_running() && !self.requests.has_open() {
            self.events.push_back(AdapterEvent::Phase {
                phase: Phase::Generating,
                tool_name: None,
                summary: None,
            });
        }
        if self.native_go.is_some() {
            self.native_observed_running = snapshot.running;
            self.native_unsettled_projection = snapshot.truncated
                || !snapshot.inbox.is_empty()
                || !snapshot.permissions.is_empty()
                || !snapshot.forms.is_empty();
        }
    }

    fn on_resynced(&mut self, done: Option<Resynced>) {
        let reason = self
            .resync
            .take()
            .map_or(ResyncReason::LostEvent, |resync| resync.reason);
        if let ResyncReason::AmbiguousNativeTerminal {
            command,
            steer_count,
        } = reason
        {
            if self.delivery.active != Some(command) {
                return;
            }
            if self.delivery.native_steers.len() != steer_count {
                // Пока снимок читался, в этот же ход ушло новое вливание.
                self.reconcile_ambiguous_terminal(command);
                return;
            }
        }
        self.invalidate_live_catalog();
        // Сверка поверх удержанной фазы: доказательство снято, её события раньше снимка.
        if self.settled_finish.is_some() {
            self.clear_settled();
        }
        let Some(mut done) = done else {
            if matches!(reason, ResyncReason::AmbiguousNativeTerminal { .. }) {
                return;
            }
            if self.stream.is_none() {
                self.give_up_stream();
            } else {
                // Перечитать не вышло при живом потоке: подписка заново с чтением, как при
                // разрыве. Не выйдет и она — поток снимается в `on_resynced` следующего круга.
                self.on_stream_end();
            }
            return;
        };
        if let Some(stream) = done.stream {
            self.stream = Some(stream);
        }
        let confirmed_terminal =
            if let ResyncReason::AmbiguousNativeTerminal { command, .. } = reason {
                let Some((period, outcome)) = done
                    .snapshot
                    .input_terminal(&input::message_id(command), &self.delivery.native_steers)
                else {
                    return;
                };
                // Расход берём только из периода доказанного ввода.
                done.snapshot.messages = done.snapshot.messages.drain(period).collect();
                Some(outcome)
            } else {
                None
            };
        self.apply_snapshot(done.snapshot, confirmed_terminal);
        if self.native_input_ready_epoch().is_some() {
            self.awaiting_input();
        }
    }

    fn reconcile_ambiguous_terminal(&mut self, command: Uuid) {
        self.start_resync(ResyncReason::AmbiguousNativeTerminal {
            command,
            steer_count: self.delivery.native_steers.len(),
        });
    }

    fn start_resync(&mut self, reason: ResyncReason) {
        let Some(http) = self.http.clone() else {
            return;
        };
        if self.resync.is_some() {
            return;
        }
        let session = self.session.clone();
        let children: Vec<String> = self
            .translator
            .iter()
            .flat_map(|translator| translator.children().map(str::to_owned))
            .collect();
        let task = match reason {
            ResyncReason::Reconnect => tokio::spawn(resubscribe(http, session, children)),
            ResyncReason::LostEvent => tokio::spawn(reread(http, session, children, None)),
            ResyncReason::AmbiguousNativeTerminal { command, .. } => {
                let proof = (
                    input::message_id(command),
                    self.delivery.native_steers.clone(),
                );
                tokio::spawn(reread(http, session, children, Some(proof)))
            }
        };
        // Чтение может закончиться в одном опросе next_event. Старое предложение
        // должно устареть и тогда, когда супервизор видел только два простоя.
        self.native_input_epoch += 1;
        self.resync = Some(Resync { reason, task });
    }

    // Сервер остался без потока и без проекций: конца хода не будет, поэтому он снимается,
    // а исполнение получает ProcessExited вместо вечного ожидания.
    fn give_up_stream(&mut self) {
        self.diagnostic("event_stream_lost", false);
        if let Some(proc) = self.proc.as_mut() {
            proc.close_stdin();
            proc.signal(rustix::process::Signal::TERM);
            self.kill_at = Some(Instant::now() + TERM_GRACE);
        }
    }

    // Свежий форк: хвост ребёнка в этот момент целиком родительский, а кода у него ещё
    // нет. Завершённые шаги отмечаются виденными молча: иначе сверка первого хода
    // (разрыв посреди хода, ввод ещё в очереди) сочтёт последний ход родителя своим
    // расходом и текстом. Чтение хвоста ограничено как у сверки; обрезка хвоста —
    // диагностика, старт продолжается по прочитанному.
    async fn seed_fork(&mut self) -> Result<(), AdapterError> {
        let (messages, truncated) =
            reconcile::tail_within(self.http()?, &self.session, reconcile::MAX_TAIL_BYTES)
                .await
                .map_err(|_| AdapterError::ForkFailed)?;
        if truncated {
            self.diagnostic("history_unreadable", false);
        }
        if let Some(translator) = self.translator.as_mut() {
            translator.seed_seen(&messages);
        }
        Ok(())
    }

    // Запуск после падения: исполнения нет, поэтому `running` значит сироту, а ввод, оставшийся
    // в очереди, снимается: хаб считает его неопределённым, а следующий ввод исполнил бы его.
    async fn reconcile_resume(&mut self) -> Result<(), AdapterError> {
        let snapshot = reconcile::read(self.http()?, &self.session, Vec::new())
            .await
            .map_err(|_| AdapterError::StartFailed("resume_failed"))?;
        // Субагент продолжает старого потомка по `sessionID`, а копию правил тот получил при
        // создании: без этого он обошёл бы режим возобновления.
        let rules = json!({"permissions": self.mode.session_rules()});
        if self.native_go.is_some() {
            let session = self.session.clone();
            if snapshot.children.is_empty() && snapshot.inbox.is_empty() {
                self.native_precheck_only(Some(&session))
                    .await
                    .map_err(AdapterError::StartFailed)?;
            } else {
                let http = self.http()?.clone();
                for child in &snapshot.children {
                    let permit = self
                        .native_authorize_mutation(Some(&session))
                        .await
                        .map_err(AdapterError::StartFailed)?;
                    match permit
                        .patch_once(
                            &http,
                            &format!("/api/session/{child}"),
                            &rules,
                            REQUEST_WAIT,
                        )
                        .await
                    {
                        Ok(_) | Err(HttpError::Status { status: 404, .. }) => {}
                        Err(_) => return Err(AdapterError::StartFailed("resume_failed")),
                    }
                }
            }
        } else {
            patch_children(self.http()?, &snapshot.children, &rules)
                .await
                .map_err(|_| AdapterError::StartFailed("resume_failed"))?;
        }
        if snapshot.truncated {
            self.diagnostic("history_unreadable", false);
        }
        if let Some(translator) = self.translator.as_mut() {
            for child in &snapshot.children {
                translator.add_child(child.clone());
            }
            let mut items = translator.replay(&snapshot.messages, !snapshot.running, false);
            // История, а не работа: сессия ждёт ввода, фаза прошлых вызовов к ней не относится.
            items.retain(|item| !matches!(item, Translated::Event(AdapterEvent::Phase { .. })));
            self.apply_items(items);
        }
        for id in &snapshot.inbox {
            let path = format!("/api/session/{}/inbox/{id}", self.session);
            if self.native_go.is_some() {
                let session = self.session.clone();
                let permit = self
                    .native_authorize_mutation(Some(&session))
                    .await
                    .map_err(AdapterError::StartFailed)?;
                let http = self.http()?.clone();
                permit
                    .delete_once(&http, &path, REQUEST_WAIT)
                    .await
                    .map_err(|_| AdapterError::StartFailed("resume_failed"))?;
            } else {
                self.http()?
                    .delete(&path, &[], REQUEST_WAIT)
                    .await
                    .map_err(|_| AdapterError::StartFailed("resume_failed"))?;
            }
        }
        if !snapshot.inbox.is_empty() {
            self.resume_notice(STALE_INPUT_NOTICE.to_owned());
        }
        if self.native_go.is_some() {
            self.native_observed_running = snapshot.running;
            self.native_unsettled_projection = snapshot.truncated
                || !snapshot.permissions.is_empty()
                || !snapshot.forms.is_empty();
        }
        Ok(())
    }

    // Команды старого исполнения хаб не примет: блок без привязки к вводу.
    fn resume_notice(&mut self, text: String) {
        self.text_block(BlockKind::Warning, None, text);
    }

    fn on_lookup(&mut self, found: bool) {
        let Some(lookup) = self.lookup.take() else {
            return;
        };
        if self.delivery.unconfirmed != Some(lookup.command) {
            return;
        }
        if found {
            self.exit_note = false;
            self.prove_late(lookup.command);
        } else {
            // Записи нет, но и доказательства отказа нет: ввод остаётся неподтверждённым.
            self.delivery.unconfirmed = None;
            self.finish_without_turn(lookup.command);
        }
    }

    fn start_lookup(&mut self, command: Uuid) {
        self.delivery.unconfirmed = Some(command);
        let Some(http) = self.http.clone() else {
            return;
        };
        let task = tokio::spawn(input::reconcile(
            http,
            self.session.clone(),
            input::message_id(command),
        ));
        self.lookup = Some(Lookup { command, task });
    }

    /// Сверка влитого ввода: ход чужой, доставку обычного ввода не трогает.
    /// Своя задача у каждой команды: новая вливка не отменяет прежнюю сверку.
    fn start_steer_lookup(&mut self, command: Uuid) {
        let Some(http) = self.http.clone() else {
            return;
        };
        self.steer_pending.insert(command);
        let session = self.session.clone();
        self.steer_lookups.spawn(async move {
            let found = input::reconcile(http, session, input::message_id(command)).await;
            (command, found)
        });
    }

    /// Позднее доказательство влитого ввода: только событие для команды вливания.
    fn on_steer_lookup(&mut self, done: Option<(Uuid, bool)>) {
        let Some((command, found)) = done else {
            return;
        };
        if found && self.steer_pending.remove(&command) {
            self.events.push_back(AdapterEvent::InputAccepted {
                command_id: command,
            });
        }
        // Иначе вливание остаётся неподтверждённым: исход уже отдан как
        // `Undetermined`, чужой ход и его конец не трогаем. Очередь сервера
        // может подтвердить его позже по идентификатору сообщения.
    }

    fn known_model(&self, model: &str, effort: &str) -> bool {
        self.variants.get(model).is_some_and(|variants| {
            effort.is_empty()
                || effort == catalog::NO_VARIANT
                || variants.iter().any(|variant| variant == effort)
        })
    }

    fn settings_error(&self, change: &SettingsChange) -> Option<&'static str> {
        if self.named_go() {
            let (model, effort, _mode) = match self.go_settings_target(Some(change)) {
                Ok(target) => target,
                Err(reason) => return Some(reason),
            };
            let moved = model != self.model || effort != self.effort;
            return (moved && !self.go_switch_idle())
                .then_some(go_profile::MODEL_SWITCH_UNSUPPORTED);
        }
        let model = change.model.as_deref().unwrap_or(&self.model);
        let effort = change.effort.as_deref().unwrap_or(&self.effort);
        let moved = model != self.model || effort != self.effort;
        let unsupported = (moved && !self.known_model(model, effort))
            || change
                .permission_mode
                .as_deref()
                .is_some_and(|mode| PermissionMode::parse(mode).is_none());
        unsupported.then_some("settings_unavailable")
    }

    // Правила действуют со следующей проверки. Потомок получает копию при создании и смены
    // родителя не видит, поэтому свой запрос каждому; завершённого потомка уже нет.
    async fn apply_mode(
        &mut self,
        http: &Http,
        wanted: PermissionMode,
    ) -> Result<(), &'static str> {
        if wanted == self.mode && !self.rules_dirty {
            return Ok(());
        }
        self.rules_dirty = true;
        let body = json!({"permissions": wanted.session_rules()});
        let children: Vec<String> = self
            .translator
            .iter()
            .flat_map(|translator| translator.children().map(str::to_owned))
            .collect();
        let path = format!("/api/session/{}", self.session);
        if self.native_go.is_some() {
            let permit = self.native_authorize_mutation(None).await?;
            permit
                .patch_once(http, &path, &body, REQUEST_WAIT)
                .await
                .map_err(|_| "settings_unavailable")?;
            for child in &children {
                let permit = self.native_authorize_mutation(None).await?;
                match permit
                    .patch_once(http, &format!("/api/session/{child}"), &body, REQUEST_WAIT)
                    .await
                {
                    Ok(_) | Err(HttpError::Status { status: 404, .. }) => {}
                    Err(_) => return Err("settings_unavailable"),
                }
            }
        } else {
            http.patch(&path, &body, REQUEST_WAIT)
                .await
                .map_err(|_| "settings_unavailable")?;
            patch_children(http, &children, &body)
                .await
                .map_err(|_| "settings_unavailable")?;
        }
        self.mode = wanted;
        self.rules_dirty = false;
        Ok(())
    }

    // Запроса на ввод с моделью нет: смена отдельным вызовом, со следующего периода работы.
    async fn apply_model(
        &mut self,
        http: &Http,
        model: String,
        effort: String,
    ) -> Result<(), &'static str> {
        if self.named_go() {
            if let Some(native) = &self.native_go
                && model != native.model()
            {
                return Err(go_profile::MODEL_DISALLOWED);
            }
            let target_effort = go_profile::normalized_effort(&effort)
                .ok_or(go_profile::MODEL_SWITCH_UNSUPPORTED)?;
            let current_effort = go_profile::normalized_effort(&self.effort)
                .ok_or(go_profile::MODEL_SWITCH_UNSUPPORTED)?;
            if model != self.model || target_effort != current_effort {
                return Err(go_profile::MODEL_SWITCH_UNSUPPORTED);
            }
            self.model = model;
            self.effort = target_effort.to_owned();
            return Ok(());
        }
        if model == self.model && effort == self.effort && !self.model_dirty {
            return Ok(());
        }
        self.model_dirty = true;
        if let Some(reference) = model_ref(&model, &effort) {
            let path = format!("/api/session/{}/model", self.session);
            http.post(&path, &json!({"model": reference}), REQUEST_WAIT)
                .await
                .map_err(|_| "settings_unavailable")?;
        }
        self.model = model;
        self.effort = effort;
        self.model_dirty = false;
        Ok(())
    }

    // Настройки вступают в силу только с принятым вводом: хаб применяет их так же. Модель
    // первой: неудачная смена правил не должна оставить открытый режим.
    async fn apply_settings(
        &mut self,
        http: &Http,
        change: Option<&SettingsChange>,
    ) -> Result<(), &'static str> {
        if change.is_some() {
            self.invalidate_live_catalog();
        }
        let model = change.and_then(|change| change.model.clone());
        let effort = change.and_then(|change| change.effort.clone());
        let mode = change
            .and_then(|change| change.permission_mode.as_deref())
            .and_then(PermissionMode::parse)
            .unwrap_or(self.mode);
        let (model, effort) = (
            model.unwrap_or_else(|| self.model.clone()),
            effort.unwrap_or_else(|| self.effort.clone()),
        );
        self.apply_model(http, model, effort).await?;
        self.apply_mode(http, mode).await
    }

    fn restore_settings(&mut self, previous: Settings) {
        self.rules_dirty |= self.mode != previous.mode;
        self.model_dirty |= self.model != previous.model || self.effort != previous.effort;
        self.mode = previous.mode;
        self.model = previous.model;
        self.effort = previous.effort;
        self.instructions = previous.instructions;
    }

    async fn native_prompt_permit(
        &mut self,
        input: &Transmission,
        attachments: Option<&NativeAttachments>,
    ) -> Result<native_go::NativeMutationPermit, &'static str> {
        self.native_authorize_mutation_checked(
            None,
            attachments.map(|attachments| (attachments, input.files.as_slice())),
        )
        .await
    }

    async fn transmit_inner(
        &mut self,
        input: &Transmission,
        attachments: Option<&NativeAttachments>,
        group: &dyn Containment,
    ) -> TransmitOutcome {
        let command = input.command_id;
        if self.delivery.active.is_some() {
            return TransmitOutcome::Rejected("turn_active".into());
        }
        self.db_resumes = 0;
        if let Some(reason) = input
            .settings
            .as_ref()
            .and_then(|change| self.settings_error(change))
        {
            return TransmitOutcome::Rejected(reason.into());
        }
        // Вложение читает модель этого ввода, а не прежняя.
        let model = input
            .settings
            .as_ref()
            .and_then(|change| change.model.clone())
            .unwrap_or_else(|| self.model.clone());
        let images = self.image_models.get(&model).copied().unwrap_or(false);
        let body = match input::prompt_body(input, images) {
            Ok(body) => body,
            Err(reason) => return TransmitOutcome::Rejected(reason.into()),
        };
        let Some(http) = self.http.clone() else {
            return TransmitOutcome::Undetermined;
        };
        let id = input::message_id(command);
        if input.attempt > 1 {
            match input::find_input(&http, &self.session, &id).await {
                Ok(true) => {
                    self.exit_note = false;
                    self.delivery.last = Some(command);
                    self.finish_without_turn(command);
                    return TransmitOutcome::Accepted(Proof {
                        command_id: command,
                        kind: input::PROOF_KIND_HISTORY,
                    });
                }
                Ok(false) => {}
                // Повтор вслепую мог бы разбудить пустой период: исход решает владелец.
                Err(_) => {
                    self.finish_without_turn(command);
                    return TransmitOutcome::Undetermined;
                }
            }
        }
        let previous_mode = self.mode;
        let previous_applied = self.applied.clone();
        let previous = Settings {
            mode: self.mode,
            model: self.model.clone(),
            effort: self.effort.clone(),
            instructions: self.instructions.clone(),
        };
        let wanted = input
            .settings
            .as_ref()
            .and_then(|change| change.instructions.clone())
            .unwrap_or_else(|| self.instructions.clone());
        if self.settled_enabled {
            // Новый ход начинается с чистого листа захвата: прошлое доказательство
            // без `take` не переезжает на чужой ход. Кандидат — только обычный
            // одиночный ввод без преобразований дальше по этой функции.
            self.clear_settled();
            if input.attempt == 1
                && input.files.is_empty()
                && input.settings.is_none()
                && !input.text.trim().is_empty()
                && !self.exit_note
                && self.delivery.adopted.is_none()
                && !self.model_dirty
                && !self.rules_dirty
                && wanted.same_effect(&self.applied)
            {
                self.prepare_settled(input, &body).await;
            }
        }
        let note_owed;
        if self.named_go() {
            note_owed = self.exit_note;
            if let Err(reason) = self
                .apply_go_changes(&wanted, input.settings.as_ref(), group)
                .await
            {
                return TransmitOutcome::Rejected(reason.into());
            }
        } else {
            if let Err(reason) = self.apply_instructions(&wanted, group).await {
                return TransmitOutcome::Rejected(reason.into());
            }
            note_owed = self.exit_note;
            // Перезапуск сменил адрес и пароль.
            let Some(http) = self.http.clone() else {
                return TransmitOutcome::Undetermined;
            };
            if let Err(reason) = self.apply_settings(&http, input.settings.as_ref()).await {
                self.restore_settings(previous);
                return TransmitOutcome::Rejected(reason.into());
            }
        }
        // Именованный профиль не отправляет ход, пока запрошенная модель не
        // подтверждена в каталоге этого процесса; успешный старт процесса не
        // равен готовности каталога.
        if !self.go_dispatch_ready(&model) {
            if self.named_go() && (self.model != previous.model || self.effort != previous.effort) {
                if self.native_invalidated().is_none()
                    && self
                        .launch_go_process(
                            &previous.model,
                            &previous.effort,
                            &previous_applied,
                            previous.mode,
                            group,
                        )
                        .await
                        .is_ok()
                {
                    self.model = previous.model.clone();
                    self.effort = previous.effort.clone();
                    self.mode = previous.mode;
                    self.applied = previous_applied.clone();
                    self.instructions = previous.instructions.clone();
                } else {
                    self.fail_closed_go_rules().await;
                }
            }
            return TransmitOutcome::Rejected(go_profile::MODEL_NOT_IN_CATALOG.into());
        }
        // Перезапуск мог сменить адрес и пароль.
        let Some(http) = self.http.clone() else {
            return TransmitOutcome::Undetermined;
        };
        // Сервер сам вернёт Code Mode как `<system-update>`; напоминание уходит только модели.
        match (previous_mode, self.mode) {
            (_, PermissionMode::ReadOnly) => self.exit_note = false,
            (PermissionMode::ReadOnly, _) => self.exit_note = true,
            _ => {}
        }
        let mut body = body;
        if self.exit_note {
            input::add_note(&mut body, input::READ_ONLY_EXIT_NOTE);
        }
        if self.settled_pending.is_some() {
            // Фактическое тело после всех преобразований обязано совпасть с обычным
            // построителем без записки: иначе это уже не тот ход, что готовился.
            let plain = input::prompt_body(input, false).ok();
            if plain.as_ref() != Some(&body) || self.exit_note {
                self.settled_pending = None;
            }
        }
        let path = format!("/api/session/{}/prompt", self.session);
        let native_permit = if self.native_go.is_some() {
            match self.native_prompt_permit(input, attachments).await {
                Ok(permit) => Some(permit),
                Err(reason) => {
                    self.settled_pending = None;
                    let changed = self.model != previous.model
                        || self.effort != previous.effort
                        || self.mode != previous.mode
                        || !self.applied.same_effect(&previous_applied);
                    if changed {
                        self.fail_closed_go_rules().await;
                        self.model = previous.model;
                        self.effort = previous.effort;
                        self.mode = previous.mode;
                        self.applied = previous_applied;
                        self.instructions = previous.instructions;
                    }
                    self.exit_note = note_owed;
                    return TransmitOutcome::Rejected(reason.into());
                }
            }
        } else {
            None
        };
        // Супервизор не узнал о запуске без ввода раньше ввода: сервер сольёт их в один период.
        let adopted = self.delivery.adopted.take();
        self.delivery.set_active(Some(command));
        self.delivery.enqueued = false;
        self.delivery.delivered = false;
        self.delivery.foreign = adopted.is_some();
        let opened = match self.translator.as_mut() {
            Some(translator) => translator.begin_run(Some(command)),
            None => Vec::new(),
        };
        for item in opened {
            self.on_translated(item);
        }
        // Нативный режим отправляет ровно один запрос по одноразовому допуску без
        // скрытых повторов; обычный и управляемый сохраняют прежний повтор на замке базы.
        let posted = if let Some(permit) = native_permit {
            permit
                .post_once(&http, &path, &body, self.deadline)
                .await
                .map(|reply| (reply, 0usize))
        } else {
            input::post_with_lock_retry_counted(
                &http,
                &path,
                &body,
                self.deadline,
                &self.db_lock_delays,
            )
            .await
        };
        match posted {
            Ok((reply, retries)) if input::accepted_id(&reply) == Some(id.as_str()) => {
                if retries > 0 {
                    self.settled_pending = None;
                }
                self.exit_note = false;
                self.delivery.last = Some(command);
                TransmitOutcome::Accepted(Proof {
                    command_id: command,
                    kind: input::PROOF_KIND,
                })
            }
            // Хаб новых настроек не применил: сервер возвращается к прежним.
            Err(HttpError::Status { status, tag, .. }) if input::is_rejection(status) => {
                self.settled_pending = None;
                self.delivery.set_active(None);
                self.delivery.adopted = adopted;
                self.delivery.foreign = false;
                let opened = match self.translator.as_mut() {
                    Some(translator) => translator.begin_run(adopted),
                    None => Vec::new(),
                };
                for item in opened {
                    self.on_translated(item);
                }
                if self.named_go() {
                    let changed = self.model != previous.model
                        || self.effort != previous.effort
                        || self.mode != previous.mode
                        || !self.applied.same_effect(&previous_applied);
                    if self.native_invalidated().is_some() {
                        if changed {
                            self.fail_closed_go_rules().await;
                        }
                        self.model = previous.model;
                        self.effort = previous.effort;
                        self.mode = previous.mode;
                        self.applied = previous_applied;
                        self.instructions = previous.instructions;
                    } else if changed {
                        if self
                            .launch_go_process(
                                &previous.model,
                                &previous.effort,
                                &previous_applied,
                                previous.mode,
                                group,
                            )
                            .await
                            .is_ok()
                        {
                            self.model = previous.model;
                            self.effort = previous.effort;
                            self.mode = previous.mode;
                            self.applied = previous_applied;
                            self.instructions = previous.instructions;
                            self.rules_dirty = false;
                            self.model_dirty = false;
                        } else {
                            self.fail_closed_go_rules().await;
                            self.model = previous.model;
                            self.effort = previous.effort;
                            self.mode = previous.mode;
                            self.applied = previous_applied;
                            self.instructions = previous.instructions;
                        }
                    } else {
                        self.restore_settings(previous);
                        self.applied = previous_applied;
                        if let Some(current) = self.http.clone()
                            && self.apply_mode(&current, self.mode).await.is_err()
                        {
                            self.fail_closed_go_rules().await;
                        }
                    }
                    self.exit_note = note_owed;
                } else {
                    self.restore_settings(previous);
                    self.exit_note = note_owed;
                    // Период без ввода не должен застать режим, который хаб не принял. Не вышло:
                    // правила остаются помеченными и ставятся перед следующим вводом.
                    let _ = self.apply_mode(&http, self.mode).await;
                }
                TransmitOutcome::Rejected(tag)
            }
            _ => {
                self.settled_pending = None;
                self.start_lookup(command);
                TransmitOutcome::Undetermined
            }
        }
    }

    // Кадр потерян, как при разрыве, но поток жив.
    fn recover_lost_frame(&mut self) {
        if let Some(translator) = self.translator.as_mut() {
            translator.on_gap();
        }
        self.start_resync(ResyncReason::LostEvent);
    }

    fn on_stream(&mut self, item: Option<StreamItem>) {
        match item {
            Some(StreamItem::Event(event)) => {
                self.live_catalog.note_skill_updated(&event);
                self.note_mcp_status_change(&event);
                let items = self
                    .translator
                    .as_mut()
                    .map(|translator| translator.feed(&event))
                    .unwrap_or_default();
                for item in items {
                    self.on_translated(item);
                }
            }
            Some(StreamItem::Undecodable { required }) => {
                self.diagnostic("unparsed_event", required);
                self.recover_lost_frame();
            }
            Some(StreamItem::Oversized) => {
                self.diagnostic("oversized_frame", false);
                self.recover_lost_frame();
            }
            Some(StreamItem::Ended) | None => self.on_stream_end(),
        }
    }

    #[cfg(feature = "synthetic-adapter")]
    pub fn native_session(&self) -> &str {
        &self.session
    }

    /// Разрыв потока по требованию теста с настоящим сервером: снаружи его не устроить.
    #[cfg(feature = "synthetic-adapter")]
    pub fn cut_stream(&mut self) {
        self.on_stream_end();
    }

    fn on_stream_end(&mut self) {
        // Разрыв потока во время фазы: доказательство снято, конец хода раньше сверки.
        if self.settled_finish.is_some() {
            self.clear_settled();
        }
        self.invalidate_live_catalog();
        self.stream = None;
        if let Some((status, _)) = self.exit.take() {
            self.finish_exit(status);
            return;
        }
        if let Some(translator) = self.translator.as_mut() {
            translator.on_gap();
        }
        self.resync = None;
        self.start_resync(ResyncReason::Reconnect);
    }

    fn finish_exit(&mut self, status: Option<ExitStatus>) {
        use std::os::unix::process::ExitStatusExt as _;
        let proven_exit = self.proc.as_ref().is_some_and(|proc| match status {
            Some(_) => proc.exit_verified(status),
            None => proc.finished() && proc.exit_verified(None),
        });
        self.settle_go_process_guard(proven_exit);
        self.clear_settled();
        self.live_catalog.reset_process();
        self.exited = true;
        self.delivery.native_steers.clear();
        self.db_retry = None;
        self.compact_lookup = None;
        self.reset_mcp_snapshot();
        self.events.push_back(AdapterEvent::ProcessExited {
            code: status.and_then(|status| status.code()),
            signal: status.and_then(|status| status.signal()),
        });
    }

    // Сервер уходит сам по EOF stdin; мягкая остановка ждёт этого, затем сигналы.
    async fn stop_server(&mut self, graceful: bool) -> Result<(), AdapterError> {
        use rustix::process::Signal;
        self.compact_lookup = None;
        self.live_catalog.reset_process();
        self.stream = None;
        let result = {
            let Some(proc) = self.proc.as_mut() else {
                return Ok(());
            };
            if proc.finished() {
                if proc.exit_verified(None) {
                    Ok(())
                } else {
                    Err(AdapterError::Deadline)
                }
            } else {
                proc.close_stdin();
                let mut gone = false;
                if graceful {
                    if let Ok(status) = tokio::time::timeout(self.stop_grace, proc.wait()).await {
                        gone = proc.exit_verified(status);
                    }
                    if !gone {
                        proc.signal(Signal::TERM);
                        if let Ok(status) = tokio::time::timeout(TERM_GRACE, proc.wait()).await {
                            gone = proc.exit_verified(status);
                        }
                    }
                }
                if !gone {
                    proc.signal(Signal::KILL);
                    match tokio::time::timeout(KILL_WAIT, proc.wait()).await {
                        Ok(status) if proc.exit_verified(status) => Ok(()),
                        _ => Err(AdapterError::Deadline),
                    }
                } else {
                    Ok(())
                }
            }
        };
        if result.is_ok() {
            self.settle_go_process_guard(true);
        }
        result
    }

    // Отмена безопасна: обработка синхронна, состояние в `self`.
    async fn pump_once(&mut self) {
        if self.exited {
            return std::future::pending().await;
        }
        self.settle_live_catalog();
        // Срок завершающей фазы истёк: задача снята, удержанный конец хода
        // выходит обычным путём. Проверка на входе в каждый круг: потоковый
        // трафик срок не продлевает и не откладывает бесконечно.
        if self
            .settled_task
            .as_ref()
            .is_some_and(|task| Instant::now() >= task.deadline)
        {
            self.clear_settled();
            return;
        }
        if let Some((status, until)) = self.exit {
            let stream = self.stream.as_mut();
            let item = async {
                match stream {
                    Some(stream) => stream.items.recv().await,
                    None => None,
                }
            };
            tokio::select! {
                item = item => self.on_stream(item),
                _ = tokio::time::sleep_until(until) => {
                    self.exit = None;
                    self.finish_exit(status);
                }
            }
            return;
        }
        // Смену статуса MCP читаем сразу, не дожидаясь ввода; HTTP идёт отдельной задачей.
        self.start_mcp_refresh();
        let stream = self.stream.as_mut();
        let (Some(proc), Some(broker)) = (self.proc.as_mut(), self.broker.as_mut()) else {
            // Без процесса захват всё равно дожимается в пределах того же срока:
            // иначе готовое доказательство висело бы за ранним ожиданием.
            if self.settled_task.is_some() {
                let deadline = self.settled_task.as_ref().map(|task| task.deadline);
                let done = settled::settled_branch(&mut self.settled_task, deadline).await;
                self.on_settled_capture_done(done);
                return;
            }
            return std::future::pending().await;
        };
        // Пока идёт сверка, поток ждёт: конец хода не должен обогнать потерянное.
        // Удержанная фаза поток не прячет: входящий прогон или разрыв снимают
        // доказательство flush-first в своих обработчиках, а не ждут срока.
        let reading = self.resync.is_none();
        let item = async {
            match stream {
                Some(stream) if reading => stream.items.recv().await,
                _ => std::future::pending().await,
            }
        };
        let lookup = &mut self.lookup;
        let compact_lookup = &mut self.compact_lookup;
        let steer_lookups = &mut self.steer_lookups;
        let shells = &mut self.shells;
        let resync = &mut self.resync;
        let db_retry = &mut self.db_retry;
        let settled_task = &mut self.settled_task;
        let settled_deadline = settled_task.as_ref().map(|task| task.deadline);
        let mcp_refresh = &mut self.mcp_refresh;
        let kill_at = self.kill_at;
        let http = self.http.clone();
        let auth_check = async {
            match http {
                Some(http) => login::check_needs_auth(&http).await,
                None => false,
            }
        };
        let escalate = async {
            match kill_at {
                Some(at) => tokio::time::sleep_until(at).await,
                None => std::future::pending().await,
            }
        };
        let catalog_notify = self.live_catalog.done_notify();
        let catalog_wake = async {
            match &catalog_notify {
                Some(notify) => notify.notified().await,
                None => std::future::pending().await,
            }
        };
        tokio::select! {
            biased;
            // Завершённая фаза захвата выходит раньше потока: доказательство обязано
            // стоять в слоте до возврата удержанного `RunFinished` из `next_event`.
            settled = settled::settled_branch(settled_task, settled_deadline) => {
                self.on_settled_capture_done(settled)
            }
            _ = catalog_wake => self.settle_live_catalog(),
            item = item => self.on_stream(item),
            refreshed = mcp_refresh_done(mcp_refresh) => self.on_mcp_refreshed(refreshed),
            event = broker.next() => self.on_broker(event),
            found = lookup_done(lookup) => self.on_lookup(found),
            result = compact_lookup_done(compact_lookup) => {
                self.compact_lookup = None;
                self.apply_compact_result(result);
            }
            found = steers_done(steer_lookups) => self.on_steer_lookup(found),
            list = shells_done(shells) => self.on_shells(list),
            done = resync_done(resync) => self.on_resynced(done),
            reply = retry_done(db_retry) => self.on_db_retry(reply),
            needs = auth_check, if self.needs_auth_check => {
                self.needs_auth_check = false;
                if needs {
                    tracing::warn!(
                        kind = "opencode_auth_required",
                        "OpenCode lost its sign-in; the catalog will be probed again"
                    );
                }
            }
            () = escalate => {
                self.kill_at = None;
                proc.signal(rustix::process::Signal::KILL);
            }
            status = proc.wait() => {
                if self.stream.is_none() {
                    self.finish_exit(status);
                } else {
                    self.exit = Some((status, Instant::now() + EXIT_DRAIN));
                }
            }
        }
    }

    async fn transmit_checked(
        &mut self,
        input: &Transmission,
        attachments: Option<&NativeAttachments>,
        group: &dyn Containment,
    ) -> TransmitOutcome {
        if self.native_go.is_some() && attachments.is_none() && !input.files.is_empty() {
            return TransmitOutcome::Rejected("attachment_unreadable".into());
        }
        self.invalidate_live_catalog();
        // Без потока, пока идёт подписка заново, ввод допустим: сервер жив, а что не придёт
        // событием, покажет сверка.
        if self.exited || self.exit.is_some() || (self.stream.is_none() && self.resync.is_none()) {
            return TransmitOutcome::Undetermined;
        }
        if let Some(reason) = self.native_invalidated() {
            return TransmitOutcome::Rejected(reason.into());
        }
        // Ход упал на входе, а вход с тех пор сменился (из приложения или терминала):
        // один перезапуск процесса, чтобы новый ввод пошёл на свежие учётные данные.
        if self.native_go.is_none() && self.login_relaunch {
            self.login_relaunch = false;
            let current = self
                .login_stamp
                .as_ref()
                .and_then(|stamp| std::fs::read_to_string(stamp).ok());
            if current != self.login_identity {
                let previous = self.applied.clone();
                if self.relaunch(&previous, group).await.is_ok() {
                    tracing::info!(
                        kind = "opencode_login_relaunch",
                        "OpenCode restarted after the sign-in changed"
                    );
                }
            }
        }
        self.transmit_inner(input, attachments, group).await
    }

    /// Влить ожидающее сообщение в идущий период (`delivery: "steer"`): сервер
    /// прерывает текущий шаг и перенаправляет сессию сразу. Живой прогон:
    /// сессия цела, очередь сервера согласована, влитое сообщение применяется
    /// следующим шагом; вливка между шагами ложится мягко, в шаг — с обрывом
    /// шага (`step.failed(aborted)` + `execution.interrupted`). Отсюда подпись
    /// в PWA: действие прерывает текущий шаг.
    async fn steer_checked(
        &mut self,
        input: &Transmission,
        attachments: Option<&NativeAttachments>,
    ) -> SteerOutcome {
        if self.native_go.is_some() && attachments.is_none() && !input.files.is_empty() {
            return SteerOutcome::Rejected("attachment_unreadable".into());
        }
        self.invalidate_live_catalog();
        let command = input.command_id;
        if self.delivery.active.is_none() {
            return SteerOutcome::NotApplicable("no_turn".into());
        }
        // Вливание в ход делает его смешанным: готовящееся доказательство снято.
        self.clear_settled();
        if let Some(reason) = input
            .settings
            .as_ref()
            .and_then(|change| self.settings_error(change))
        {
            return SteerOutcome::Rejected(reason.into());
        }
        let model = input
            .settings
            .as_ref()
            .and_then(|change| change.model.as_deref())
            .unwrap_or(&self.model);
        let images = self.image_models.get(model).copied().unwrap_or(false);
        let body = match input::prompt_body_steer(input, images) {
            Ok(body) => body,
            Err(reason) => return SteerOutcome::Rejected(reason.into()),
        };
        let native_permit = if self.native_go.is_some() {
            match self.native_prompt_permit(input, attachments).await {
                Ok(permit) => Some(permit),
                Err(reason) => return SteerOutcome::Rejected(reason.into()),
            }
        } else {
            None
        };
        let Some(http) = self.http.clone() else {
            return SteerOutcome::Undetermined;
        };
        let id = input::message_id(command);
        let path = format!("/api/session/{}/prompt", self.session);
        let posted = if let Some(permit) = native_permit {
            permit.post_once(&http, &path, &body, self.deadline).await
        } else {
            input::post_with_lock_retry(&http, &path, &body, self.deadline, &self.db_lock_delays)
                .await
        };
        let outcome = match posted {
            Ok(reply) if input::accepted_id(&reply) == Some(id.as_str()) => {
                SteerOutcome::Accepted(Proof {
                    command_id: command,
                    kind: input::PROOF_KIND,
                })
            }
            Err(HttpError::Status { status, tag, .. }) if input::is_rejection(status) => {
                SteerOutcome::Rejected(tag)
            }
            _ => {
                self.start_steer_lookup(command);
                SteerOutcome::Undetermined
            }
        };
        if self.native_go.is_some()
            && matches!(
                &outcome,
                SteerOutcome::Accepted(_) | SteerOutcome::Undetermined
            )
        {
            self.delivery.native_steers.insert(id);
        }
        outcome
    }
}

#[async_trait::async_trait]
impl Adapter for OpenCodeAdapter {
    fn isolates_mcp(&self) -> bool {
        true
    }
    fn inline_suggestion_revision(&self) -> u64 {
        self.inline_installed
    }

    fn take_late_settled_evidence(
        &mut self,
        command_id: Uuid,
        attempt: u32,
    ) -> Option<crate::adapter::LateSettledEvidence> {
        // Слот один и одноразовый: чужое доказательство сбрасывается забором,
        // а не ждёт следующего хода. Привязки слота к живому адаптеру заново
        // сверяет сам `take_settled_evidence`.
        let evidence = self.take_settled_evidence()?;
        (evidence.command_id == command_id && evidence.attempt == attempt)
            .then(|| settled::late_evidence_of(&evidence))
            .flatten()
    }

    fn capabilities(&self) -> Capabilities {
        Capabilities {
            streaming: Support::Supported,
            resume: Support::Supported,
            interrupt: Support::Supported,
            approvals: Support::Supported,
            questions: Support::Supported,
            background_work: Support::Supported,
            interrupt_keeps_process: true,
        }
    }

    /// Запрос живого каталога проекта OpenCode: ограниченный
    /// `GET /api/skill?location[directory]=…` к уже работающему серверу на
    /// простое; для холодной локации не более одного повторного чтения после
    /// связанного события. Второй сервер, промпт и команды не используются.
    fn request_session_catalog(&mut self, request: RequestSessionCatalog) -> SessionCatalogHandle {
        use SessionCatalogStatus::{Busy, Unavailable};
        self.settle_live_catalog();
        self.live_catalog.reap_stale();
        let identity_ok = request.harness == "opencode"
            && live_catalog::canonical_uuid(&request.request_id)
            && live_catalog::canonical_uuid(&request.conversation_id)
            && live_catalog::canonical_uuid(&request.execution_id)
            && self
                .live_catalog
                .execution()
                .is_some_and(|(execution, generation)| {
                    request.execution_id == execution.to_string()
                        && request.execution_generation == generation
                        && generation != 0
                });
        if !identity_ok {
            if !self.live_catalog.is_active() {
                self.live_catalog.clear_snapshot();
            }
            return SessionCatalogHandle::ready(session_catalog_refusal(request, Unavailable));
        }
        if self.live_catalog.is_active() {
            return SessionCatalogHandle::ready(session_catalog_refusal(request, Busy));
        }
        self.live_catalog.clear_snapshot();
        if self.catalog_busy_now() {
            return SessionCatalogHandle::ready(session_catalog_refusal(request, Busy));
        }
        let alive = self.catalog_live_identity().is_some()
            && !self.exited
            && self.exit.is_none()
            && !self.session.is_empty()
            && self.translator.is_some()
            && self.http.is_some()
            && !self.side
            && !self.isolate_mcp
            && self.mode != PermissionMode::ReadOnly;
        let Some(token) = self.live_catalog.current_token() else {
            return SessionCatalogHandle::ready(session_catalog_refusal(request, Unavailable));
        };
        let Some(http) = self.http.clone() else {
            return SessionCatalogHandle::ready(session_catalog_refusal(request, Unavailable));
        };
        if !alive {
            return SessionCatalogHandle::ready(session_catalog_refusal(request, Unavailable));
        }
        let request_clone = request.clone();
        match self
            .live_catalog
            .begin(request, token, http, self.catalog_timeout)
        {
            Ok(handle) => handle,
            Err(status) => {
                SessionCatalogHandle::ready(session_catalog_refusal(request_clone, status))
            }
        }
    }

    async fn start(
        &mut self,
        spec: &StartSpec,
        group: &dyn Containment,
    ) -> Result<Started, AdapterError> {
        if self.start_attempted {
            return Err(AdapterError::AlreadyStarted);
        }
        self.start_attempted = true;
        let result = self.start_inner(spec, group).await;
        if result.is_err()
            && self.abandon_server().await
            && let Some(runtime) = self.go_registry.as_mut()
        {
            runtime.release();
        }
        result
    }

    fn authorize_go_switch(&mut self, model: &str) -> Result<(), &'static str> {
        if let Some(native) = &self.native_go {
            return if model == native.model() {
                Ok(())
            } else {
                Err(go_profile::MODEL_DISALLOWED)
            };
        }
        match self.go_profile.as_mut() {
            Some(binding) => binding.allow_model(model),
            None => Err(go_profile::MODEL_DISALLOWED),
        }
    }

    fn native_input_ready_epoch(&self) -> Option<u64> {
        (self.native_go.is_some()
            && self.input_session_idle()
            && !self.native_observed_running
            && !self.native_unsettled_projection
            && self.steer_pending.is_empty()
            && self.settled_finish.is_none())
        .then_some(self.native_input_epoch)
    }

    fn validate_transmission(&self, input: &Transmission) -> Result<(), &'static str> {
        match input
            .settings
            .as_ref()
            .and_then(|change| self.settings_error(change))
        {
            Some(reason) => Err(reason),
            None => Ok(()),
        }
    }

    async fn transmit(&mut self, input: &Transmission, group: &dyn Containment) -> TransmitOutcome {
        self.transmit_checked(input, None, group).await
    }

    async fn transmit_native(
        &mut self,
        input: &Transmission,
        attachments: &NativeAttachments,
        group: &dyn Containment,
    ) -> TransmitOutcome {
        self.transmit_checked(input, Some(attachments), group).await
    }

    // Статус ответа и есть доказательство: запрос живёт в памяти сервера, отвечает он
    // синхронно. Обрыв не доказывает ничего, а повтора нет: `answered` уже стоит.
    async fn deliver_decision(
        &mut self,
        request_id: &str,
        decision: &DecisionPayload,
    ) -> DecisionOutcome {
        self.invalidate_live_catalog();
        let safe_denial = matches!(
            decision,
            DecisionPayload::Permission {
                behavior: PermissionBehavior::Deny,
                ..
            }
        );
        let native_permit = if self.native_go.is_some() && !safe_denial {
            if let Err(reason) = self.requests.can_answer(request_id, decision) {
                return DecisionOutcome::NotApplied(reason.into());
            }
            match self.native_authorize_mutation(None).await {
                Ok(permit) => Some(permit),
                Err(reason) => return DecisionOutcome::NotApplied(reason.into()),
            }
        } else {
            None
        };
        let reply = match self.requests.answer(request_id, decision) {
            Ok(reply) => reply,
            Err(reason) => return DecisionOutcome::NotApplied(reason.into()),
        };
        let Some(http) = self.http.clone() else {
            return DecisionOutcome::Undetermined;
        };
        let sent = if let Some(permit) = native_permit {
            permit.send_reply_once(&http, &reply).await
        } else {
            reply.send(&http).await
        };
        match sent {
            Ok(()) => {
                if !self.requests.has_open() {
                    let running = matches!(
                        decision,
                        DecisionPayload::Permission {
                            behavior: PermissionBehavior::Allow,
                            ..
                        }
                    );
                    self.events.push_back(AdapterEvent::Phase {
                        phase: if running {
                            Phase::RunningTool
                        } else {
                            Phase::Generating
                        },
                        tool_name: None,
                        summary: None,
                    });
                }
                DecisionOutcome::Applied(requests::proof(request_id, decision))
            }
            Err(HttpError::Status {
                status: 404 | 409, ..
            }) => {
                self.requests.forget(request_id);
                DecisionOutcome::NotApplied("request_not_pending".into())
            }
            Err(HttpError::Status { status: 400, .. }) => {
                self.requests.reopen(request_id);
                if let Some(reply) = self.requests.refuse(request_id, requests::REFUSED) {
                    self.send_refusal(reply);
                }
                DecisionOutcome::NotApplied("decision_invalid".into())
            }
            Err(_) => DecisionOutcome::Undetermined,
        }
    }

    async fn refuse_request(&mut self, request_id: &str, message: &str) {
        self.invalidate_live_catalog();
        if let Some(reply) = self.requests.refuse(request_id, message) {
            self.send_refusal(reply);
        }
    }

    async fn agent_call_result(&mut self, call_id: Uuid, result: AgentCallResult) {
        let result = crate::adapter::limits_fallback(&mut self.limits_calls, call_id, result);
        if let Some(broker) = self.broker.as_mut() {
            broker.answer_agent_tool(call_id, &result).await;
        }
    }

    // Карточки супервизор уже закрыл. Сервер снимает потомков вместе с родителем, а всё,
    // что он не снял, получает отказ: иначе вызовы ждали бы ответа вечно.
    /// Влить ожидающее сообщение в идущий период.
    async fn steer(&mut self, input: &Transmission) -> SteerOutcome {
        self.steer_checked(input, None).await
    }

    async fn steer_native(
        &mut self,
        input: &Transmission,
        attachments: &NativeAttachments,
    ) -> SteerOutcome {
        self.steer_checked(input, Some(attachments)).await
    }

    async fn interrupt(&mut self) -> InterruptOutcome {
        self.clear_settled();
        self.invalidate_live_catalog();
        let Some(http) = self.http.clone() else {
            return InterruptOutcome::NotApplicable;
        };
        // Пауза замка базы: сервер простаивает, а ход у супервизора идёт. Отложенный
        // `continue` снимается до запроса к серверу, иначе он возобновил бы ход после стопа.
        let paused = self.db_retry.take().map(|retry| retry.command);
        let path = format!("/api/session/{}/interrupt", self.session);
        let mut outcome = match http.post_empty(&path, INTERRUPT_WAIT).await {
            Ok(reply) => match reply.get("interrupted").and_then(Value::as_bool) {
                Some(true) => InterruptOutcome::Acknowledged,
                Some(false) => InterruptOutcome::NotApplicable,
                None => InterruptOutcome::Undetermined,
            },
            Err(HttpError::Status { status: 404, .. }) => InterruptOutcome::NotApplicable,
            Err(_) => InterruptOutcome::Undetermined,
        };
        if paused.is_some() && !matches!(outcome, InterruptOutcome::Acknowledged) {
            // Прерывать на сервере нечего: ход кончается здесь же как прерванный.
            for reply in self.requests.refuse_all(requests::REFUSED) {
                self.send_refusal(reply);
            }
            self.on_run_ended(RunOutcome::Interrupted);
            outcome = InterruptOutcome::Acknowledged;
        } else {
            match outcome {
                InterruptOutcome::Acknowledged => self.requests.drop_all(),
                // Сервер ничего не прервал: запросы на нём живы, а супервизор оставляет их
                // карточки открытыми, и ответ владельца должен дойти. Конец хода, если он уже
                // в пути, откажет оставшимся сам (`on_run_ended`).
                InterruptOutcome::NotApplicable => {}
                // Исход неизвестен, карточки супервизор закрыл: вызовы не должны ждать вечно.
                InterruptOutcome::Undetermined => {
                    for reply in self.requests.refuse_all(requests::REFUSED) {
                        self.send_refusal(reply);
                    }
                }
            }
        }
        outcome
    }

    // Идентификатор из команды: повтор доставки попадёт в тот же элемент очереди сервера.
    async fn compact(&mut self, command: Uuid) -> CompactOutcome {
        self.clear_settled();
        self.invalidate_live_catalog();
        if self.turn_running() || self.compaction.is_some() {
            return CompactOutcome::NotApplicable;
        }
        let native_permit = if self.native_go.is_some() {
            match self.native_authorize_mutation(None).await {
                Ok(permit) => Some(permit),
                Err(_) => return CompactOutcome::Failed,
            }
        } else {
            None
        };
        let Some(http) = self.http.clone() else {
            return CompactOutcome::NotApplicable;
        };
        let id = input::message_id(command);
        let path = format!("/api/session/{}/compact", self.session);
        let body = json!({"id": id, "delivery": "queue"});
        let posted = if let Some(permit) = native_permit {
            permit.post_once(&http, &path, &body, REQUEST_WAIT).await
        } else {
            http.post(&path, &body, REQUEST_WAIT).await
        };
        match posted {
            Ok(reply) if input::accepted_id(&reply) == Some(id.as_str()) => {
                self.compaction = Some(PendingCompaction {
                    session: self.session.clone(),
                    id,
                    command_anchor: self.delivery.last,
                    projection_effects_current: true,
                });
                CompactOutcome::Accepted
            }
            _ => CompactOutcome::Failed,
        }
    }

    fn set_stop_grace(&mut self, grace: Duration) {
        self.stop_grace = grace;
    }

    fn set_cli_version_probe(&mut self, deadline: Duration) {
        self.cli_version_probe = deadline;
    }

    fn set_cli_version_cache(&mut self, cache: Option<PathBuf>) {
        self.cli_version_cache = cache;
    }

    async fn next_event(&mut self) -> AdapterEvent {
        loop {
            self.settle_live_catalog();
            // Удержанная фаза: наружу выходят только события старше отметки
            // конца хода; удержанное и всё новое — после разрешения фазы.
            let older_open = self.settled_finish.is_none() || self.settled_older > 0;
            if older_open && let Some(event) = self.events.pop_front() {
                if self.settled_finish.is_some() {
                    self.settled_older -= 1;
                }
                return event;
            }
            self.pump_once().await;
        }
    }

    async fn close(
        &mut self,
        mode: CloseMode,
        _group: &dyn Containment,
    ) -> Result<(), AdapterError> {
        self.clear_settled();
        self.live_catalog.reset_process();
        if let Some(broker) = self.broker.as_mut() {
            broker.shutdown().await;
        }
        self.stop_server(matches!(mode, CloseMode::Graceful))
            .await?;
        if let Some(runtime) = self.go_registry.as_mut() {
            runtime.release();
        }
        self.exited = self.proc.is_some() || self.exited;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn native_steer_evidence_is_cleared_between_active_inputs() {
        let mut delivery = Delivery::default();
        delivery.set_active(Some(Uuid::now_v7()));
        delivery.native_steers.insert("steer_earlier".into());
        delivery.set_active(Some(Uuid::now_v7()));
        assert!(delivery.native_steers.is_empty());
        delivery.native_steers.insert("steer_current".into());
        delivery.set_active(None);
        assert!(delivery.native_steers.is_empty());
    }

    fn pending_compaction(root: &Path) -> OpenCodeAdapter {
        let mut adapter = OpenCodeAdapter::new(
            OpenCodeConfig::default(),
            root.join("exec"),
            Duration::from_secs(5),
        );
        adapter.session = "ses_test".into();
        adapter.translator = Some(Translator::new("ses_test", HashMap::new()));
        adapter.compaction = Some(PendingCompaction {
            session: adapter.session.clone(),
            id: "msg_a".into(),
            command_anchor: None,
            projection_effects_current: true,
        });
        adapter
    }

    fn compaction_event(adapter: &mut OpenCodeAdapter, kind: &str, data: Value) {
        adapter.on_stream(Some(StreamItem::Event(json!({"type": kind, "data": data}))));
    }

    fn compact_results(adapter: &OpenCodeAdapter) -> Vec<bool> {
        adapter
            .events
            .iter()
            .filter_map(|event| match event {
                AdapterEvent::Compacted { ok } => Some(*ok),
                _ => None,
            })
            .collect()
    }

    fn compact_snapshot(messages: Vec<Value>) -> Snapshot {
        Snapshot {
            running: false,
            inbox: Vec::new(),
            children: Vec::new(),
            permissions: Vec::new(),
            forms: Vec::new(),
            messages,
            truncated: false,
        }
    }

    #[test]
    fn g2_377_foreign_manual_failure_leaves_pending_compaction_for_matching_terminal() {
        let root = tempfile::tempdir().unwrap();
        let mut adapter = pending_compaction(root.path());
        for id in ["msg_b", "msg_a", "msg_a"] {
            compaction_event(
                &mut adapter,
                "session.compaction.failed",
                json!({
                    "sessionID": "ses_test", "reason": "manual", "inputID": id,
                    "error": {"type": "aborted", "message": "Compaction cancelled"}
                }),
            );
            if id == "msg_b" {
                assert_eq!(
                    adapter
                        .pending_compaction()
                        .map(|pending| pending.id.as_str()),
                    Some("msg_a")
                );
                assert!(compact_results(&adapter).is_empty());
                assert!(adapter.events.iter().any(|event| matches!(
                    event,
                    AdapterEvent::CompactionFinished {
                        manual: true,
                        ok: false,
                        ..
                    }
                )));
            }
        }
        assert_eq!(compact_results(&adapter), [false]);
    }

    #[test]
    fn g2_377_untrusted_manual_terminals_wait_for_authoritative_snapshot() {
        let root = tempfile::tempdir().unwrap();
        let mut adapter = pending_compaction(root.path());
        for data in [
            json!({"sessionID": "ses_test", "reason": "manual"}),
            json!({"sessionID": "ses_test", "reason": "manual", "inputID": 42}),
            json!({"reason": "manual", "inputID": "msg_a"}),
            json!({"sessionID": "ses_other", "reason": "manual", "inputID": "msg_a"}),
        ] {
            compaction_event(&mut adapter, "session.compaction.ended", data);
            assert_eq!(
                adapter
                    .pending_compaction()
                    .map(|pending| pending.id.as_str()),
                Some("msg_a")
            );
            assert!(compact_results(&adapter).is_empty());
        }
        adapter.on_stream(Some(StreamItem::Event(json!({
            "type": "session.compaction.ended",
            "durable": {"aggregateID": "ses_other", "seq": 26},
            "data": {"sessionID": "ses_test", "reason": "manual", "inputID": "msg_a"}
        }))));
        assert!(compact_results(&adapter).is_empty());
        compaction_event(
            &mut adapter,
            "session.execution.interrupted",
            json!({"sessionID": "ses_test", "reason": "user"}),
        );
        assert!(compact_results(&adapter).is_empty());

        for message in [
            json!({"id": "msg_b", "type": "compaction", "reason": "manual", "status": "completed"}),
            json!({"id": "msg_a", "type": "assistant", "reason": "manual", "status": "completed"}),
            json!({"id": "msg_a", "type": "compaction", "reason": "auto", "status": "completed"}),
            json!({"id": "msg_a", "type": "compaction", "reason": "manual", "status": "running"}),
        ] {
            adapter.settle_compaction(&compact_snapshot(vec![message]));
            assert!(compact_results(&adapter).is_empty());
        }
        let snapshot = compact_snapshot(vec![
            json!({"id": "msg_a", "type": "compaction", "reason": "manual", "status": "completed"}),
        ]);
        adapter.on_resynced(Some(Resynced {
            stream: None,
            snapshot,
        }));
        compaction_event(
            &mut adapter,
            "session.compaction.ended",
            json!({
                "sessionID": "ses_test", "reason": "manual", "inputID": "msg_a"
            }),
        );
        assert_eq!(compact_results(&adapter), [true]);
    }

    #[test]
    fn g2_377_automatic_compaction_keeps_pending_and_accounts_for_usage() {
        let root = tempfile::tempdir().unwrap();
        let mut adapter = pending_compaction(root.path());
        compaction_event(
            &mut adapter,
            "session.compaction.ended",
            json!({
                "sessionID": "ses_test", "reason": "auto", "inputID": "msg_a",
                "model": {"providerID": "fake", "id": "tiny"},
                "tokens": {"input": 70, "output": 15}
            }),
        );
        assert_eq!(
            adapter
                .pending_compaction()
                .map(|pending| pending.id.as_str()),
            Some("msg_a")
        );
        assert!(compact_results(&adapter).is_empty());
        assert!(adapter.events.iter().any(|event| matches!(
            event,
            AdapterEvent::CompactionFinished {
                manual: false,
                ok: true,
                ..
            }
        )));
        let AdapterEvent::RunFinished { usage, .. } = adapter
            .translator
            .as_mut()
            .unwrap()
            .finish_run(Uuid::nil(), RunEnd::Completed)
        else {
            panic!("expected run finish");
        };
        assert_eq!(usage[0].input_tokens, 70);
    }

    #[test]
    fn g2_377_matching_manual_success_settles_once() {
        let root = tempfile::tempdir().unwrap();
        let mut adapter = pending_compaction(root.path());
        for _ in 0..2 {
            compaction_event(
                &mut adapter,
                "session.compaction.ended",
                json!({
                    "sessionID": "ses_test", "reason": "manual", "inputID": "msg_a"
                }),
            );
        }
        assert_eq!(compact_results(&adapter), [true]);
    }

    #[test]
    fn g2_397_delayed_failed_projection_cannot_poison_newer_overflow_state() {
        let root = tempfile::tempdir().unwrap();
        let mut adapter = pending_compaction(root.path());
        let newer = Uuid::now_v7();
        adapter.delivery.active = Some(newer);
        adapter.on_run_ended(RunOutcome::Succeeded);
        let failure = RunFailure::from_error(Some(&json!({
            "type": "provider.invalid-request", "message": "prompt is too long"
        })));
        assert!(failure.overflow);
        adapter.apply_compact_result(Some(Err(failure)));
        assert_eq!(compact_results(&adapter), [false]);
        assert!(
            !adapter.overflowed,
            "a late projection poisoned the newer overflow state"
        );
    }

    #[test]
    fn g2_397_on_time_authoritative_success_clears_previous_failure_streak() {
        let root = tempfile::tempdir().unwrap();
        let mut adapter = pending_compaction(root.path());
        let failure = RunFailure::from_error(Some(&json!({
            "type": "provider.invalid-request", "message": "Same refusal"
        })));
        assert!(!adapter.stuck.on_failure(&failure));
        adapter.apply_compact_result(Some(Ok(())));
        assert_eq!(compact_results(&adapter), [true]);
        assert!(!adapter.stuck.on_failure(&failure));
    }

    #[test]
    fn g2_397_compaction_projection_cannot_settle_across_sessions() {
        let root = tempfile::tempdir().unwrap();
        let mut adapter = pending_compaction(root.path());
        adapter.session = "ses_other".into();
        adapter.settle_compaction(&compact_snapshot(vec![json!({
            "id": "msg_a", "type": "compaction", "reason": "manual", "status": "completed"
        })]));
        adapter.apply_compact_result(Some(Ok(())));
        assert!(compact_results(&adapter).is_empty());
        assert_eq!(adapter.compaction.unwrap().session, "ses_test");
    }

    #[test]
    fn g2_397_projection_does_not_repeat_an_observed_compaction_effect() {
        let root = tempfile::tempdir().unwrap();
        let mut adapter = pending_compaction(root.path());
        compaction_event(
            &mut adapter,
            "session.compaction.ended",
            json!({
                "sessionID": "ses_test", "reason": "manual"
            }),
        );
        let newer = RunFailure::from_error(Some(&json!({
            "type": "provider.invalid-request", "message": "Same refusal"
        })));
        assert!(!adapter.stuck.on_failure(&newer));
        adapter.apply_compact_result(Some(Ok(())));
        assert_eq!(compact_results(&adapter), [true]);
        assert!(adapter.stuck.on_failure(&newer));
    }

    fn seen(providers: &[&str]) -> BTreeSet<(String, String)> {
        providers
            .iter()
            .map(|provider| ((*provider).to_owned(), "model".to_owned()))
            .collect()
    }

    #[test]
    fn inline_provenance_is_claimed_only_for_a_fresh_session() {
        assert_eq!(inline_installed_on_launch(true, 7), 7);
        assert_eq!(inline_installed_on_launch(true, 0), 0);
        assert_eq!(inline_installed_on_launch(false, 7), 0, "resume or fork");
        assert_eq!(inline_installed_on_launch(false, 0), 0);
    }

    fn has_instruction(config: &Value, suffix: &str) -> bool {
        config["instructions"].as_array().is_some_and(|items| {
            items
                .iter()
                .any(|item| item.as_str().is_some_and(|path| path.ends_with(suffix)))
        })
    }

    #[tokio::test]
    async fn launch_env_injects_inline_only_when_requested() {
        let td = tempfile::tempdir().unwrap();
        let exec = td.path().join("exec");
        let mut adapter =
            OpenCodeAdapter::new(OpenCodeConfig::default(), exec, Duration::from_secs(5));
        adapter.relay_executable = Some(PathBuf::from("/bin/true"));
        adapter.inline_revision = 9;
        let spec = InstructionSpec {
            mode: InstructionMode::Clean,
            text: String::new(),
            preset_id: None,
            revision: 0,
            title: String::new(),
        };
        let config = |env: &[(OsString, OsString)]| -> Value {
            let text = env
                .iter()
                .find(|(key, _)| key.to_string_lossy() == "OPENCODE_CONFIG_CONTENT")
                .map(|(_, value)| value.to_string_lossy().into_owned())
                .expect("config layer");
            serde_json::from_str(&text).unwrap()
        };
        let (fresh, _) = adapter
            .launch_env(&spec, true, "fake/fake-1")
            .await
            .unwrap();
        let fresh_config = config(&fresh);
        assert!(
            has_instruction(&fresh_config, "dil-guidance.md"),
            "{fresh_config}"
        );
        assert!(
            has_instruction(&fresh_config, "inline-next-guidance.md"),
            "{fresh_config}"
        );
        let (resumed, _) = adapter
            .launch_env(&spec, false, "fake/fake-1")
            .await
            .unwrap();
        let resumed_config = config(&resumed);
        assert!(
            has_instruction(&resumed_config, "dil-guidance.md"),
            "{resumed_config}"
        );
        assert!(
            !has_instruction(&resumed_config, "inline-next-guidance.md"),
            "{resumed_config}"
        );
    }

    #[test]
    fn quiet_list_without_expected_go_ends_the_wait() {
        let providers = ["opencode".to_owned()];
        let long = Duration::from_secs(3600);
        assert!(!models_settled(&seen(&[]), &providers, long, false));
        assert!(!models_settled(
            &seen(&["opencode"]),
            &providers,
            Duration::ZERO,
            false
        ));
        assert!(models_settled(
            &seen(&["opencode"]),
            &providers,
            MODEL_QUIET,
            false
        ));
    }

    /// Выход из ожидания волн `/api/model`, когда Go ждут: затишье без него ничего не значит.
    #[test]
    fn quiet_list_ends_the_wait_only_after_expected_go_has_appeared() {
        let providers = ["opencode".to_owned(), "anthropic".to_owned()];
        let long = Duration::from_secs(3600);
        let short = Duration::ZERO;
        assert!(!models_settled(&seen(&[]), &providers, long, true));
        assert!(!models_settled(
            &seen(&["opencode"]),
            &providers,
            long,
            true
        ));
        assert!(!models_settled(
            &seen(&["opencode", "anthropic"]),
            &providers,
            long,
            true
        ));
        assert!(!models_settled(
            &seen(&["opencode", "opencode-go"]),
            &providers,
            short,
            true
        ));
        assert!(models_settled(
            &seen(&["opencode", "opencode-go"]),
            &providers,
            MODEL_QUIET,
            true
        ));
        assert!(models_settled(
            &seen(&["opencode", "anthropic", "opencode-go"]),
            &providers,
            short,
            true
        ));
    }
    #[test]
    fn go_catalog_readiness_waits_for_requested_model_not_marker() {
        let empty = json!({"data": []});
        let other = json!({"data": [{"providerID": "opencode", "id": "zen-1"}]});
        let later = json!({"data": [
            {"providerID": "opencode", "id": "zen-1"},
            {"providerID": "opencode-go", "id": "deepseek-v4.1-flash"}
        ]});
        assert!(!go_models_ready(&empty, "opencode-go/deepseek-v4.1-flash"));
        assert!(!go_models_ready(&other, "opencode-go/deepseek-v4.1-flash"));
        assert!(go_models_ready(&later, "opencode-go/deepseek-v4.1-flash"));
        assert!(!go_models_ready(&later, "opencode-go/subq-savant-1.4-free"));
    }
    #[test]
    fn named_dispatch_requires_requested_model_in_catalog() {
        assert!(named_dispatch_ready(false, false, None, "a/b"));
        assert!(!named_dispatch_ready(true, false, None, "a/b"));
        assert!(named_dispatch_ready(
            true,
            true,
            Some("opencode-go/deepseek-v4.1-flash"),
            "opencode-go/deepseek-v4.1-flash"
        ));
        assert!(!named_dispatch_ready(
            true,
            true,
            Some("opencode-go/deepseek-v4.1-flash"),
            "opencode-go/subq-savant-1.4-free"
        ));
    }

    async fn serve_model_waves(
        responses: Vec<(u16, Value)>,
        requests: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    ) -> String {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    break;
                };
                let mut buffer = [0u8; 2048];
                let _ = socket.read(&mut buffer).await;
                let index = requests.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let (status, body) = responses
                    .get(index)
                    .or_else(|| responses.last())
                    .cloned()
                    .unwrap_or((503, json!({"_tag": "Busy"})));
                let text = body.to_string();
                let reason = if status == 503 {
                    "Service Unavailable"
                } else {
                    "OK"
                };
                let reply = format!(
                    "HTTP/1.1 {status} {reason}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{text}",
                    text.len()
                );
                let _ = socket.write_all(reply.as_bytes()).await;
                let _ = socket.shutdown().await;
            }
        });
        format!("http://{address}")
    }

    #[tokio::test]
    async fn named_model_list_waits_for_requested_model_across_waves() {
        let requests = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let base = serve_model_waves(
            vec![
                (503, json!({"_tag": "Busy"})),
                (
                    200,
                    json!({"data": [{"providerID": "opencode", "id": "zen-1"}]}),
                ),
                (
                    200,
                    json!({"data": [
                        {"providerID": "opencode", "id": "zen-1"},
                        {"providerID": "opencode-go", "id": "deepseek-v4.1-flash"}
                    ]}),
                ),
            ],
            std::sync::Arc::clone(&requests),
        )
        .await;
        let http = Http::new(base, "synthetic-password".into()).await.unwrap();
        let models = go_model_list(
            &http,
            "opencode-go/deepseek-v4.1-flash",
            Duration::from_secs(5),
        )
        .await;
        assert!(go_models_ready(&models, "opencode-go/deepseek-v4.1-flash"));
        assert!(
            requests.load(std::sync::atomic::Ordering::SeqCst) >= 3,
            "must observe all model waves"
        );
    }

    #[tokio::test]
    async fn named_model_list_timeout_returns_partial_without_requested_readiness() {
        let requests = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let base = serve_model_waves(
            vec![(
                200,
                json!({"data": [{"providerID": "opencode", "id": "zen-1"}]}),
            )],
            std::sync::Arc::clone(&requests),
        )
        .await;
        let http = Http::new(base, "synthetic-password".into()).await.unwrap();
        let models = go_model_list(
            &http,
            "opencode-go/deepseek-v4.1-flash",
            Duration::from_millis(150),
        )
        .await;
        assert!(!models["data"].as_array().is_none_or(Vec::is_empty));
        assert!(!go_models_ready(&models, "opencode-go/deepseek-v4.1-flash"));
    }
}
