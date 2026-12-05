//! Пробы каталога харнессов: стартовая и повторные после сбоя.
//!
//! Сбой пробы на старте не должен убирать харнесс до перезапуска воркера: загрузка
//! машины проходит, и повтор возвращает каталог в живой поток управления.

use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
    sync::{Arc, Mutex},
    time::Duration,
};

use canterlot_proto::worker::v1::MachineReport;
use tokio::sync::watch;

use crate::{
    adapter::{
        HarnessCatalog,
        claude_code::version::{self as claude_version, CliVersion},
        cli_version,
        codex::{self, CodexCatalog},
        opencode::{self, OpenCodeCatalog, catalog::ModelEntry},
        pi::{self, PiCatalog},
    },
    config::{
        ClaudeCodeConfig, CodexConfig, MachineConfig, OpenCodeConfig, PiConfig, WorkerConfig,
    },
    machine::{
        cli_versions::{self, HarnessVersion, LatestVersions, NPM_REGISTRY},
        slash_catalog::{self, CatalogCache, CatalogEntry, Source},
    },
};

/// Первые паузы повторов, дальше раз в пять минут: сбой обычно кончается сам.
const RETRY_DELAYS: [Duration; 5] = [
    Duration::from_secs(15),
    Duration::from_secs(30),
    Duration::from_secs(60),
    Duration::from_secs(300),
    Duration::from_secs(300),
];
/// Пока проба не проходит, напоминаем о причине не чаще этого: иначе повторы её топят.
const FAILURE_WARN_EVERY: Duration = Duration::from_secs(30 * 60);

#[derive(Clone, Default)]
pub(super) struct CatalogState {
    claude_version: Option<CliVersion>,
    codex: Option<CodexCatalog>,
    opencode: Option<OpenCodeCatalog>,
    pi: Option<PiCatalog>,
    latest: BTreeMap<&'static str, String>,
    catalogs: BTreeMap<String, Vec<CatalogEntry>>,
}

impl CatalogState {
    pub(super) fn set(&mut self, slot: Slot) {
        match slot {
            Slot::Claude { version, latest } => {
                self.latest.insert("claude_code", latest);
                self.claude_version = Some(version);
            }
            Slot::Codex { catalog, latest } => {
                self.latest.insert("codex", latest);
                self.codex = Some(catalog);
            }
            Slot::OpenCode { catalog, latest } => {
                self.latest.insert("opencode", latest);
                self.opencode = Some(catalog);
            }
            Slot::Pi { catalog, latest } => {
                self.latest.insert("pi", latest);
                self.pi = Some(catalog);
            }
        }
    }

    fn harnesses(&self, config: &WorkerConfig) -> Vec<HarnessCatalog> {
        crate::adapter::catalog_with(
            config.claude_code.as_ref(),
            self.claude_version.as_ref(),
            self.codex.as_ref(),
            self.opencode.as_ref(),
            self.pi.as_ref(),
        )
    }

    /// Версии одним проходом по успешным пробам: минимум из кода, способ установки
    /// из разрешённого пути бинарника, последний выпуск из кэша реестра npm.
    fn versions(&self, config: &WorkerConfig) -> BTreeMap<String, HarnessVersion> {
        let mut versions = BTreeMap::new();
        let mut add = |harness: &'static str, executable: &Path, label: Option<&str>| {
            let Some(label) = label else { return };
            let resolved =
                cli_version::resolve(executable).unwrap_or_else(|| executable.to_owned());
            versions.insert(
                harness.to_owned(),
                HarnessVersion {
                    installed: label.to_owned(),
                    latest: self.latest.get(harness).cloned().unwrap_or_default(),
                    minimum: cli_versions::minimum(harness),
                    update_command: cli_versions::update_command(
                        harness,
                        cli_versions::install_method(&resolved),
                    ),
                },
            );
        };
        if let Some(cfg) = &config.claude_code {
            add(
                "claude_code",
                &cfg.executable,
                self.claude_version.as_ref().map(CliVersion::label),
            );
        }
        if let Some(cfg) = &config.codex {
            add(
                "codex",
                &cfg.executable,
                self.codex.as_ref().map(|c| c.version.label()),
            );
        }
        if let Some(cfg) = &config.opencode {
            add(
                "opencode",
                &cfg.executable,
                self.opencode.as_ref().map(|c| c.version.label()),
            );
        }
        if let Some(cfg) = &config.pi {
            add(
                "pi",
                &cfg.executable,
                self.pi.as_ref().map(|c| c.version.label()),
            );
        }
        versions
    }
}

/// Каталог одного харнесса из успешной пробы.
pub(super) enum Slot {
    Claude {
        version: CliVersion,
        latest: String,
    },
    Codex {
        catalog: CodexCatalog,
        latest: String,
    },
    OpenCode {
        catalog: OpenCodeCatalog,
        latest: String,
    },
    Pi {
        catalog: PiCatalog,
        latest: String,
    },
}

impl Slot {
    pub(super) fn version_label(&self) -> &str {
        match self {
            Self::Claude { version, .. } => version.label(),
            Self::Codex { catalog, .. } => catalog.version.label(),
            Self::OpenCode { catalog, .. } => catalog.version.label(),
            Self::Pi { catalog, .. } => catalog.version.label(),
        }
    }
}

async fn latest_version(
    npm: &LatestVersions,
    package: &str,
    cache: &Path,
    now: u64,
    container: bool,
) -> String {
    if container {
        String::new()
    } else {
        npm.fetch(package, NPM_REGISTRY, cache, now).await
    }
}

/// Настроенные харнессы. Выключенный в конфигурации харнесс сюда не попадает:
/// его не пробуют и не повторяют.
#[derive(Clone)]
pub(super) enum Probe {
    Claude(ClaudeCodeConfig),
    Codex(CodexConfig),
    OpenCode(OpenCodeConfig),
    Pi(PiConfig),
}

impl Probe {
    pub(super) fn configured(config: &WorkerConfig) -> Vec<Self> {
        let mut probes = Vec::new();
        if let Some(cfg) = &config.claude_code {
            probes.push(Self::Claude(cfg.clone()));
        }
        if let Some(cfg) = &config.codex {
            probes.push(Self::Codex(cfg.clone()));
        }
        if let Some(cfg) = &config.opencode {
            probes.push(Self::OpenCode(cfg.clone()));
        }
        if let Some(cfg) = &config.pi {
            probes.push(Self::Pi(cfg.clone()));
        }
        probes
    }

    pub(super) async fn discover(
        &self,
        data_dir: &Path,
        catalogs: &Catalogs,
        container: bool,
    ) -> Result<Slot, String> {
        let npm = catalogs.npm();
        let cache = data_dir.join(".cli-versions.json");
        let npm_cache = data_dir.join(".npm-latest.json");
        let now = crate::machine::now_ms();
        match self {
            Self::Claude(cfg) => match claude_version::check_with_cache(
                &cfg.executable,
                crate::adapter::cli_version::DEFAULT_PROBE_DEADLINE,
                Some(&cache),
            )
            .await
            {
                Ok(version) => Ok(Slot::Claude {
                    latest: latest_version(
                        npm,
                        cli_versions::npm_package("claude_code"),
                        &npm_cache,
                        now,
                        container,
                    )
                    .await,
                    version,
                }),
                Err(reason) => Err(format!("{reason:?}")),
            },
            Self::Codex(cfg) => {
                let scratch = data_dir.join(codex::sandbox::SCRATCH_DIR);
                match codex::discover_with_cache(cfg, Some(&cache), &scratch).await {
                    Ok(catalog) => Ok(Slot::Codex {
                        latest: latest_version(
                            npm,
                            cli_versions::npm_package("codex"),
                            &npm_cache,
                            now,
                            container,
                        )
                        .await,
                        catalog,
                    }),
                    Err(reason) => Err(format!("{reason:?}")),
                }
            }
            Self::OpenCode(cfg) => {
                match opencode::discover_with_cache(
                    cfg,
                    data_dir,
                    Some(&cache),
                    catalogs.has_opencode_go(),
                )
                .await
                {
                    Ok(catalog) => Ok(Slot::OpenCode {
                        latest: latest_version(
                            npm,
                            cli_versions::npm_package("opencode"),
                            &npm_cache,
                            now,
                            container,
                        )
                        .await,
                        catalog,
                    }),
                    Err(reason) => Err(format!("{reason:?}")),
                }
            }
            Self::Pi(cfg) => {
                let home = std::env::var_os("HOME")
                    .map(std::path::PathBuf::from)
                    .unwrap_or_default();
                let env = |name: &str| std::env::var_os(name);
                let install = pi::resolve(cfg, &home, &env).map_err(|error| error.to_string())?;
                let work = data_dir.join(format!("pi-probe-{}", uuid::Uuid::now_v7().simple()));
                let result = pi::catalog::probe(cfg, &install, &work).await;
                let _ = std::fs::remove_dir_all(&work);
                match result {
                    Ok(catalog) => Ok(Slot::Pi {
                        latest: latest_version(
                            npm,
                            cli_versions::npm_package("pi"),
                            &npm_cache,
                            now,
                            container,
                        )
                        .await,
                        catalog,
                    }),
                    Err(reason) => Err(reason.to_string()),
                }
            }
        }
    }

    pub(super) fn failure_kind(&self) -> &'static str {
        match self {
            Self::Claude(_) => "claude_code_unavailable",
            Self::Codex(_) => "codex_unavailable",
            Self::OpenCode(_) => "opencode_unavailable",
            Self::Pi(_) => "pi_unavailable",
        }
    }

    fn discovered_kind(&self) -> &'static str {
        match self {
            Self::Claude(_) => "claude_code_discovered",
            Self::Codex(_) => "codex_discovered",
            Self::OpenCode(_) => "opencode_discovered",
            Self::Pi(_) => "pi_discovered",
        }
    }

    pub(super) fn omitted(&self) -> &'static str {
        match self {
            Self::Claude(_) => "Claude Code omitted from catalog",
            Self::Codex(_) => "Codex omitted from catalog",
            Self::OpenCode(_) => "OpenCode omitted from catalog",
            Self::Pi(_) => "Pi omitted from catalog",
        }
    }

    fn title(&self) -> &'static str {
        match self {
            Self::Claude(_) => "Claude Code",
            Self::Codex(_) => "Codex",
            Self::OpenCode(_) => "OpenCode",
            Self::Pi(_) => "Pi",
        }
    }

    fn catalog_source(&self, data_dir: &std::path::Path) -> Source {
        match self {
            Self::Claude(cfg) => Source::Claude {
                executable: cfg.executable.clone(),
            },
            Self::Codex(cfg) => Source::Codex {
                executable: cfg.executable.clone(),
            },
            Self::OpenCode(cfg) => Source::OpenCode {
                cfg: cfg.clone(),
                data_dir: data_dir.to_owned(),
            },
            Self::Pi(cfg) => Source::Pi {
                cfg: cfg.clone(),
                data_dir: data_dir.to_owned(),
            },
        }
    }
}

/// Фоновая проба каталога: не задерживает старт сеанса и отчёт машины.
/// Каталог берётся из кэша по пути бинарника и версии; отказ означает «нет каталога».
pub(super) fn spawn_catalog_probe(
    probe: &Probe,
    version: &str,
    config: &WorkerConfig,
    catalogs: &Arc<Catalogs>,
    mut shutdown: watch::Receiver<bool>,
) -> tokio::task::JoinHandle<()> {
    let source = probe.catalog_source(&config.data_dir);
    let harness = source.harness().to_owned();
    let version = version.to_owned();
    let config = config.clone();
    let cache = catalogs.slash();
    let catalogs = catalogs.clone();
    tokio::spawn(async move {
        tokio::select! {
            _ = super::stopped(&mut shutdown) => {}
            _ = async {
                if let Some(entries) =
                    slash_catalog::load(&source, &version, &cache, &config.data_dir).await
                {
                    catalogs.publish_catalog(&config, &harness, entries);
                }
            } => {}
        }
    })
}

/// Текущий каталог машины и его последний отчёт для хаба.
pub(super) struct Catalogs {
    state: Mutex<CatalogState>,
    report: watch::Sender<Arc<MachineReport>>,
    npm: LatestVersions,
    slash: Arc<CatalogCache>,
}

impl Catalogs {
    pub(super) fn new() -> Self {
        Self {
            state: Mutex::new(CatalogState::default()),
            report: watch::channel(Arc::new(MachineReport::default())).0,
            npm: LatestVersions::default(),
            slash: Arc::new(CatalogCache::default()),
        }
    }

    pub(super) fn subscribe(&self) -> watch::Receiver<Arc<MachineReport>> {
        self.report.subscribe()
    }

    /// Есть ли в отфильтрованном каталоге Pi модели этого провайдера.
    pub(super) fn has_pi_provider(&self, provider: &str) -> bool {
        let state = self.state.lock().expect("catalog lock");
        state.pi.as_ref().is_some_and(|catalog| {
            catalog.models.iter().any(|model| {
                model
                    .id
                    .split_once('/')
                    .is_some_and(|(found, _)| found == provider)
            })
        })
    }

    pub(super) fn npm(&self) -> &LatestVersions {
        &self.npm
    }

    pub(super) fn slash(&self) -> Arc<CatalogCache> {
        Arc::clone(&self.slash)
    }

    /// Фоновая проба каталога обновляет только свой харнесс и пересылает отчёт.
    pub(super) fn publish_catalog(
        &self,
        config: &WorkerConfig,
        harness: &str,
        entries: Vec<CatalogEntry>,
    ) {
        self.state
            .lock()
            .expect("catalog lock")
            .catalogs
            .insert(harness.to_owned(), entries);
        self.emit(config);
    }

    pub(super) fn publish(&self, config: &WorkerConfig, state: CatalogState) {
        remember_opencode(config, state.opencode.as_ref());
        *self.state.lock().expect("catalog lock") = state;
        self.emit(config);
    }

    pub(super) fn insert(&self, config: &WorkerConfig, slot: Slot) {
        if let Slot::OpenCode { catalog, .. } = &slot {
            remember_opencode(config, Some(catalog));
        }
        self.state.lock().expect("catalog lock").set(slot);
        self.emit(config);
    }

    /// Есть ли Go в нынешнем каталоге OpenCode: тогда повторная проба ждёт его волну.
    fn has_opencode_go(&self) -> bool {
        let state = self.state.lock().expect("catalog lock");
        state
            .opencode
            .as_ref()
            .is_some_and(|catalog| opencode::has_go(&catalog.models))
    }

    /// Провайдеры, из-за пропажи которых эту повторную пробу надо отложить.
    fn held_back(&self, slot: &Slot, losses: u32) -> Option<Vec<String>> {
        let Slot::OpenCode { catalog, .. } = slot else {
            return None;
        };
        let state = self.state.lock().expect("catalog lock");
        match judge_reprobe(&state.opencode.as_ref()?.models, &catalog.models, losses) {
            Reprobe::Accept => None,
            Reprobe::Hold(lost) => Some(lost.into_iter().map(str::to_owned).collect()),
        }
    }

    /// Обновить слот после повторной пробы. Без изменений отчёт хабу не уходит:
    /// повторная проба того же каталога не шлёт новый отчёт машины.
    pub(super) fn insert_if_changed(&self, config: &WorkerConfig, slot: Slot) -> bool {
        let same = {
            let state = self.state.lock().expect("catalog lock");
            match &slot {
                Slot::Pi { catalog, latest } => {
                    state.pi.as_ref() == Some(catalog) && state.latest.get("pi") == Some(latest)
                }
                Slot::OpenCode { catalog, latest } => {
                    state.opencode.as_ref() == Some(catalog)
                        && state.latest.get("opencode") == Some(latest)
                }
                // Claude Code и Codex не повторяются: такой слот всегда новый.
                Slot::Claude { .. } | Slot::Codex { .. } => false,
            }
        };
        if same {
            return false;
        }
        self.insert(config, slot);
        true
    }

    fn emit(&self, config: &WorkerConfig) {
        let report = {
            let state = self.state.lock().expect("catalog lock");
            crate::machine::build_report_with_extras(
                config,
                &state.harnesses(config),
                &state.versions(config),
                &state.catalogs,
            )
        };
        self.report.send_replace(Arc::new(report));
    }
}

/// Принятый каталог OpenCode оставляет пометку о Go; без каталога прежняя пометка в силе.
fn remember_opencode(config: &WorkerConfig, catalog: Option<&OpenCodeCatalog>) {
    let Some(catalog) = catalog else { return };
    if let Err(error) = opencode::remember_go(&config.data_dir, &catalog.models) {
        tracing::warn!(
            kind = "opencode_go_marker_failed",
            reason = %error,
            "cannot remember whether the OpenCode catalog has Go"
        );
    }
}

pub(super) fn retry_delays() -> Vec<Duration> {
    RETRY_DELAYS.to_vec()
}

/// Повтор пробы до успеха. Останавливается вместе с воркером; брошенная проба
/// снимает свой процесс через `Drop`/SIGTERM, как и стартовая.
pub(super) async fn retry_until_discovered(
    probe: Probe,
    config: WorkerConfig,
    catalogs: Arc<Catalogs>,
    mut shutdown: watch::Receiver<bool>,
    delays: Vec<Duration>,
) {
    let mut attempt = 0usize;
    let mut warned_at = super::Instant::now();
    loop {
        let delay = delays.get(attempt).copied().unwrap_or_else(|| {
            delays
                .last()
                .copied()
                .unwrap_or(RETRY_DELAYS[RETRY_DELAYS.len() - 1])
        });
        attempt += 1;
        tokio::select! {
            _ = super::stopped(&mut shutdown) => return,
            _ = tokio::time::sleep(delay) => {}
        }
        let result = tokio::select! {
            _ = super::stopped(&mut shutdown) => return,
            result = probe.discover(&config.data_dir, &catalogs, config.container.enabled) => result,
        };
        match result {
            Ok(slot) => {
                let version = slot.version_label().to_owned();
                log_no_models(&probe, &slot);
                catalogs.insert(&config, slot);
                let _catalog_task =
                    spawn_catalog_probe(&probe, &version, &config, &catalogs, shutdown.clone());
                if let Some(refresh) = Refresh::for_probe(&probe, &config, &catalogs) {
                    let _refresh_task = tokio::spawn(refresh_loop(
                        refresh,
                        Schedule::from_config(&config),
                        catalogs,
                        config,
                        shutdown,
                    ));
                }
                tracing::info!(
                    kind = probe.discovered_kind(),
                    "{} discovered after retry",
                    probe.title()
                );
                return;
            }
            Err(reason) => {
                if warned_at.elapsed() >= FAILURE_WARN_EVERY {
                    warned_at = super::Instant::now();
                    tracing::warn!(
                        kind = probe.failure_kind(),
                        reason = %reason,
                        "{}",
                        probe.omitted()
                    );
                }
            }
        }
    }
}

pub(super) fn log_no_models(probe: &Probe, slot: &Slot) {
    let (kind, message) = match (probe, slot) {
        (Probe::OpenCode(_), Slot::OpenCode { catalog, .. }) if catalog.models.is_empty() => {
            ("opencode_no_models", "OpenCode has no available models")
        }
        (Probe::Pi(_), Slot::Pi { catalog, .. }) if catalog.models.is_empty() => {
            ("pi_no_models", "Pi has no available models")
        }
        _ => return,
    };
    tracing::warn!(kind, "{message}");
}

/// Как часто смотреть метаданные файлов входа и моделей Pi: два stat-вызова,
/// содержимое файлов воркер никогда не читает.
const WATCH_INTERVAL: Duration = Duration::from_secs(30);

/// Запуск пробы каталога: либо настоящий `Probe::discover`, либо двойник теста.
type Discover = Box<
    dyn FnMut() -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<Slot, String>> + Send>>
        + Send,
>;

/// Повторная проба одного харнесса: периодическая и по смене метаданных файлов
/// владельца. Цикл последовательный, поэтому двух проб одного харнесса одновременно
/// не бывает; сбой держит прежний каталог, как и неполный ответ OpenCode
/// (`judge_reprobe`).
pub(super) struct Refresh {
    probe: Probe,
    watch: Vec<std::path::PathBuf>,
    discover: Discover,
}

/// Периоды повторной пробы.
pub(super) struct Schedule {
    /// Периодическая проба: страховка на случай, когда смену файлов не заметили.
    pub interval: Duration,
    /// Как часто смотреть метаданные наблюдаемых файлов.
    pub watch_interval: Duration,
}

impl Schedule {
    pub(super) fn from_config(config: &WorkerConfig) -> Self {
        Self {
            interval: config.machine.catalog_refresh_interval(),
            watch_interval: WATCH_INTERVAL,
        }
    }
}

impl Refresh {
    /// Pi: `pi login` и смена моделей пишут `auth.json` и `models.json` каталога
    /// агента владельца; их смена запускает пробу раньше периода. OpenCode
    /// повторяется только по периоду. Claude Code и Codex не повторяются.
    pub(super) fn for_probe(
        probe: &Probe,
        config: &WorkerConfig,
        catalogs: &Arc<Catalogs>,
    ) -> Option<Self> {
        let watch = match probe {
            Probe::Pi(cfg) => {
                let home = std::env::var_os("HOME")
                    .map(std::path::PathBuf::from)
                    .unwrap_or_default();
                let env = |name: &str| std::env::var_os(name);
                let owner = pi::owner_agent_dir(cfg, &home, &env);
                vec![owner.join("auth.json"), owner.join("models.json")]
            }
            Probe::OpenCode(_) => Vec::new(),
            Probe::Claude(_) | Probe::Codex(_) => return None,
        };
        let probe = probe.clone();
        let data_dir = config.data_dir.clone();
        let catalogs = Arc::clone(catalogs);
        let task = probe.clone();
        let container = config.container.enabled;
        let discover = Box::new(move || {
            let probe = task.clone();
            let data_dir = data_dir.clone();
            let catalogs = Arc::clone(&catalogs);
            Box::pin(async move { probe.discover(&data_dir, &catalogs, container).await })
                as std::pin::Pin<Box<dyn std::future::Future<Output = Result<Slot, String>> + Send>>
        });
        Some(Self {
            probe,
            watch,
            discover,
        })
    }
}

/// Столько неполных проб подряд нужно, чтобы поверить, что провайдера правда нет.
const PROVIDER_LOSS_CONFIRMATIONS: u32 = 3;

/// Что делать с каталогом OpenCode из повторной пробы.
#[derive(Debug, PartialEq, Eq)]
enum Reprobe<'a> {
    Accept,
    /// Пропали эти провайдеры: держать прежний каталог и перепроверить скоро.
    Hold(Vec<&'a str>),
}

/// Под нагрузкой проба может не дождаться волны провайдера и вернуть каталог без него:
/// маршруты лишились бы моделей до следующего периода, а владелец получал бы «модели
/// удалены» и тут же «добавлены». Поэтому пропажа целого провайдера принимается только
/// на третьей пробе подряд (`losses` — сколько неполных уже было перед этой): настоящий
/// выход из провайдера пройдёт, но чуть позже. Модели внутри оставшегося провайдера
/// меняются сразу.
fn judge_reprobe<'a>(current: &'a [ModelEntry], new: &[ModelEntry], losses: u32) -> Reprobe<'a> {
    fn providers(entries: &[ModelEntry]) -> BTreeSet<&str> {
        entries
            .iter()
            .filter_map(|entry| entry.id.split_once('/'))
            .map(|(provider, _)| provider)
            .collect()
    }
    let found = providers(new);
    let lost: Vec<&str> = providers(current)
        .into_iter()
        .filter(|provider| !found.contains(provider))
        .collect();
    if lost.is_empty() || losses + 1 >= PROVIDER_LOSS_CONFIRMATIONS {
        Reprobe::Accept
    } else {
        Reprobe::Hold(lost)
    }
}

/// Метаданные (изменение, размер) наблюдаемых файлов: содержимое не читается.
fn metadata_snapshot(files: &[std::path::PathBuf]) -> Vec<(Option<std::time::SystemTime>, u64)> {
    files
        .iter()
        .map(|file| {
            std::fs::metadata(file)
                .map(|meta| (meta.modified().ok(), meta.len()))
                .unwrap_or((None, 0))
        })
        .collect()
}

/// Повторные пробы до остановки воркера. Смена метаданных и период дают одну
/// пробу за раз: новая идёт только после конца прежней, поэтому быстрые серии
/// записей сливаются в один запуск.
pub(super) async fn refresh_loop(
    refresh: Refresh,
    schedule: Schedule,
    catalogs: Arc<Catalogs>,
    config: WorkerConfig,
    mut shutdown: watch::Receiver<bool>,
) {
    let Refresh {
        probe,
        watch,
        mut discover,
    } = refresh;
    let mut meta = metadata_snapshot(&watch);
    let mut next_periodic = tokio::time::Instant::now() + schedule.interval;
    let mut next_watch = tokio::time::Instant::now() + schedule.watch_interval;
    let mut warned_at = tokio::time::Instant::now();
    // Сколько проб подряд вернули каталог без целого провайдера.
    let mut losses = 0;
    loop {
        let fire = tokio::select! {
            _ = super::stopped(&mut shutdown) => return,
            _ = tokio::time::sleep_until(next_periodic) => {
                next_periodic += schedule.interval;
                true
            }
            _ = tokio::time::sleep_until(next_watch), if !watch.is_empty() => {
                next_watch += schedule.watch_interval;
                let now = metadata_snapshot(&watch);
                let changed = now != meta;
                meta = now;
                changed
            }
        };
        if !fire {
            continue;
        }
        let result = tokio::select! {
            _ = super::stopped(&mut shutdown) => return,
            result = discover() => result,
        };
        match result {
            Ok(slot) => {
                if let Some(lost) = catalogs.held_back(&slot, losses) {
                    losses += 1;
                    next_periodic = tokio::time::Instant::now()
                        + schedule
                            .interval
                            .min(MachineConfig::MIN_CATALOG_REFRESH_INTERVAL);
                    tracing::warn!(
                        kind = "opencode_catalog_incomplete",
                        "OpenCode catalog re-probe lost provider {}; keeping the last catalog",
                        lost.join(", ")
                    );
                    continue;
                }
                losses = 0;
                if catalogs.insert_if_changed(&config, slot) {
                    tracing::info!(
                        kind = probe.discovered_kind(),
                        "{} catalog refreshed",
                        probe.title()
                    );
                }
            }
            Err(reason) => {
                // Сбой между неполными пробами рвёт их череду.
                losses = 0;
                // Прежний каталог остаётся: сбой входа или CLI не должен
                // скрывать харнесс до следующего успеха.
                if warned_at.elapsed() >= FAILURE_WARN_EVERY {
                    warned_at = tokio::time::Instant::now();
                    tracing::warn!(
                        kind = probe.failure_kind(),
                        reason = %reason,
                        "catalog re-probe failed; keeping the last catalog"
                    );
                }
            }
        }
    }
}

/// Тесты повторной пробы каталога: смена метаданных файлов владельца, только
/// реальные изменения идут в отчёт, сбой держит прежний каталог. Время паузное,
/// сигналы — счётчик проб и канал отчёта, без ожиданий на таймерах.
#[cfg(test)]
mod tests {
    use super::*;
    use crate::adapter::{
        cli_version::CliVersion,
        pi::{PiCatalog, PiInstall, PiModel},
    };
    use crate::config::PiConfig;
    use crate::machine::cli_versions::InstallMethod;
    use std::{
        collections::VecDeque,
        path::{Path, PathBuf},
        sync::{
            Mutex,
            atomic::{AtomicUsize, Ordering},
        },
    };
    use tokio::sync::Notify;

    fn pi_slot(ids: &[&str], latest: &str) -> Slot {
        Slot::Pi {
            catalog: PiCatalog {
                version: CliVersion::Verified("1.7.0".into()),
                install: PiInstall {
                    package_dir: PathBuf::from("/srv/pi-test/package"),
                    node: PathBuf::from("/usr/bin/node"),
                    version: (1, 7, 0),
                    version_label: "1.7.0".into(),
                    method: InstallMethod::Native,
                },
                models: ids
                    .iter()
                    .map(|id| PiModel {
                        id: (*id).to_owned(),
                        title: (*id).to_owned(),
                        efforts: vec!["off".to_owned()],
                        default_effort: "off".to_owned(),
                        images: false,
                        context_window: None,
                    })
                    .collect(),
                commands: Vec::new(),
            },
            latest: latest.to_owned(),
        }
    }

    fn opencode_entries(ids: &[&str]) -> Vec<ModelEntry> {
        ids.iter()
            .map(|id| ModelEntry {
                id: (*id).to_owned(),
                title: (*id).to_owned(),
                efforts: vec!["default".to_owned()],
                images: None,
                context_window: None,
            })
            .collect()
    }

    fn opencode_slot(ids: &[&str]) -> Slot {
        Slot::OpenCode {
            catalog: OpenCodeCatalog {
                version: CliVersion::Verified("2.4.1".into()),
                models: opencode_entries(ids),
            },
            latest: "2.4.1".to_owned(),
        }
    }

    fn test_config(root: &Path) -> WorkerConfig {
        toml::from_str(&format!(
            r#"
hub_url = "https://localhost:1"
ca_cert = "{0}/ca.pem"
token_file = "{0}/token"
machine_id = "00000000-0000-0000-0000-000000000001"
installation_id = "00000000-0000-0000-0000-000000000002"
restore_generation = "00000000-0000-0000-0000-000000000003"
data_dir = "{0}/store"
[pi]
executable = "/opt/pi"
[opencode]
executable = "/opt/opencode"
"#,
            root.display()
        ))
        .unwrap()
    }

    /// Проба двойника: считает вызовы, сигналит о каждом и отвечает по очереди.
    struct Rig {
        probes: Arc<AtomicUsize>,
        signal: Arc<Notify>,
        refresh: Refresh,
    }

    fn rig(watch: &[std::path::PathBuf], answers: Vec<Result<Slot, String>>) -> Rig {
        let probes = Arc::new(AtomicUsize::new(0));
        let signal = Arc::new(Notify::new());
        let answers = Arc::new(Mutex::new(VecDeque::from(answers)));
        let discover = {
            let probes = probes.clone();
            let signal = signal.clone();
            Box::new(move || {
                let answers = answers.clone();
                let probes = probes.clone();
                let signal = signal.clone();
                Box::pin(async move {
                    probes.fetch_add(1, Ordering::SeqCst);
                    signal.notify_one();
                    answers
                        .lock()
                        .expect("answers lock")
                        .pop_front()
                        .expect("scripted answer")
                })
                    as std::pin::Pin<
                        Box<dyn std::future::Future<Output = Result<Slot, String>> + Send>,
                    >
            })
        };
        Rig {
            probes,
            signal,
            refresh: Refresh {
                probe: Probe::Pi(PiConfig::default()),
                watch: watch.to_vec(),
                discover,
            },
        }
    }

    fn pi_models(report: &MachineReport) -> Vec<String> {
        models_of(report, "pi")
    }

    fn models_of(report: &MachineReport, name: &str) -> Vec<String> {
        report
            .harnesses
            .iter()
            .find(|harness| harness.harness == name)
            .map(|harness| {
                harness
                    .models
                    .iter()
                    .map(|model| model.id.clone())
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Смена `auth.json` даёт новую пробу и новый отчёт; неизменный каталог отчёт
    /// не повторяет; сбой пробы держит прежний каталог.
    #[tokio::test(start_paused = true)]
    async fn watch_change_reprobes_and_only_real_changes_are_reported() {
        let root = tempfile::TempDir::new().unwrap();
        let auth = root.path().join("auth.json");
        std::fs::write(&auth, "one").unwrap();
        let config = test_config(root.path());
        let catalogs = Arc::new(Catalogs::new());
        catalogs.insert(&config, pi_slot(&["mock/a"], "1.0"));
        let mut reports = catalogs.subscribe();
        reports.borrow_and_update();

        let rig = rig(
            std::slice::from_ref(&auth),
            vec![
                Ok(pi_slot(&["mock/a", "mock/b"], "1.0")),
                Ok(pi_slot(&["mock/a", "mock/b"], "1.0")),
                Err("probe failed".to_owned()),
            ],
        );
        let schedule = Schedule {
            interval: Duration::from_secs(3600),
            watch_interval: Duration::from_secs(30),
        };
        let (_stop, shutdown) = watch::channel(false);
        let task = tokio::spawn(refresh_loop(
            rig.refresh,
            schedule,
            catalogs.clone(),
            config.clone(),
            shutdown,
        ));

        // Без смены файла проба не идёт.
        tokio::time::advance(Duration::from_secs(30)).await;
        tokio::task::yield_now().await;
        assert_eq!(rig.probes.load(Ordering::SeqCst), 0);

        // Смена `auth.json` запускает пробу: отчёт несёт новую модель.
        std::fs::write(&auth, "two!").unwrap();
        tokio::time::advance(Duration::from_secs(30)).await;
        rig.signal.notified().await;
        assert_eq!(rig.probes.load(Ordering::SeqCst), 1);
        assert!(reports.has_changed().expect("report watch open"));
        let report = reports.borrow_and_update().clone();
        assert_eq!(pi_models(&report), ["mock/a", "mock/b"]);

        // Снова смена, но каталог тот же: отчёт не повторяется.
        std::fs::write(&auth, "three").unwrap();
        tokio::time::advance(Duration::from_secs(30)).await;
        rig.signal.notified().await;
        assert_eq!(rig.probes.load(Ordering::SeqCst), 2);
        assert!(!reports.has_changed().expect("report watch open"));
        assert_eq!(pi_models(&reports.borrow()), ["mock/a", "mock/b"]);

        // Сбой пробы держит прежний каталог и не шлёт отчёт.
        std::fs::write(&auth, "four!").unwrap();
        tokio::time::advance(Duration::from_secs(30)).await;
        rig.signal.notified().await;
        assert_eq!(rig.probes.load(Ordering::SeqCst), 3);
        assert!(!reports.has_changed().expect("report watch open"));
        assert_eq!(pi_models(&reports.borrow()), ["mock/a", "mock/b"]);

        task.abort();
        let _ = task.await;
    }

    #[test]
    fn pi_providers_are_seen_only_while_their_models_are_listed() {
        let root = tempfile::TempDir::new().unwrap();
        let config = test_config(root.path());
        let catalogs = Catalogs::new();
        assert!(!catalogs.has_pi_provider("kimi-coding"));
        catalogs.insert(&config, pi_slot(&["kimi-coding/k2"], "1.0"));
        assert!(catalogs.has_pi_provider("kimi-coding"));
        catalogs.insert(&config, pi_slot(&["mock/kimi-coding"], "1.0"));
        assert!(!catalogs.has_pi_provider("kimi-coding"));
    }

    /// Периодическая проба идёт без смены файлов и обновляет отчёт по сигналу.
    #[tokio::test(start_paused = true)]
    async fn periodic_reprobe_refreshes_the_report() {
        let root = tempfile::TempDir::new().unwrap();
        let config = test_config(root.path());
        let catalogs = Arc::new(Catalogs::new());
        catalogs.insert(&config, pi_slot(&["mock/a"], "1.0"));
        let mut reports = catalogs.subscribe();
        reports.borrow_and_update();

        let rig = rig(&[], vec![Ok(pi_slot(&["mock/a", "mock/c"], "1.0"))]);
        let schedule = Schedule {
            interval: Duration::from_secs(600),
            watch_interval: Duration::from_secs(30),
        };
        let (_stop, shutdown) = watch::channel(false);
        let task = tokio::spawn(refresh_loop(
            rig.refresh,
            schedule,
            catalogs.clone(),
            config.clone(),
            shutdown,
        ));

        tokio::time::advance(Duration::from_secs(600)).await;
        rig.signal.notified().await;
        assert_eq!(rig.probes.load(Ordering::SeqCst), 1);
        assert!(reports.has_changed().expect("report watch open"));
        let report = reports.borrow_and_update().clone();
        assert_eq!(pi_models(&report), ["mock/a", "mock/c"]);

        task.abort();
        let _ = task.await;
    }

    const BOTH: [&str; 3] = ["opencode/a", "opencode-go/b", "opencode-go/c"];
    const WITHOUT_GO: [&str; 1] = ["opencode/a"];

    #[test]
    fn a_lost_provider_is_held_until_the_third_probe_in_a_row() {
        let current = opencode_entries(&BOTH);
        let new = opencode_entries(&WITHOUT_GO);
        let held = Reprobe::Hold(vec!["opencode-go"]);
        assert_eq!(judge_reprobe(&current, &new, 0), held);
        assert_eq!(judge_reprobe(&current, &new, 1), held);
        assert_eq!(judge_reprobe(&current, &new, 2), Reprobe::Accept);
        // Пустой каталог — пропажа всех провайдеров.
        assert_eq!(
            judge_reprobe(&current, &[], 0),
            Reprobe::Hold(vec!["opencode", "opencode-go"])
        );
    }

    #[test]
    fn changes_that_keep_every_provider_are_accepted_at_once() {
        let current = opencode_entries(&BOTH);
        for new in [
            // Модель пропала или появилась внутри провайдера.
            &["opencode/a", "opencode-go/b"][..],
            &[
                "opencode/a",
                "opencode-go/b",
                "opencode-go/c",
                "opencode-go/d",
            ],
            // Провайдер появился; `/` в имени модели провайдера не меняет.
            &["opencode/a", "opencode-go/b", "anthropic/e/f"],
        ] {
            let new = opencode_entries(new);
            assert_eq!(judge_reprobe(&current, &new, 0), Reprobe::Accept);
        }
        assert_eq!(judge_reprobe(&[], &current, 0), Reprobe::Accept);
    }

    /// Пометка о Go пишется с принятым каталогом: при старте и при повторной пробе.
    #[test]
    fn the_accepted_opencode_catalog_remembers_whether_it_had_go() {
        let root = tempfile::TempDir::new().unwrap();
        let config = test_config(root.path());
        std::fs::create_dir_all(&config.data_dir).unwrap();
        let catalogs = Catalogs::new();
        assert!(!opencode::go_remembered(&config.data_dir));
        assert!(!catalogs.has_opencode_go());

        let mut startup = CatalogState::default();
        startup.set(opencode_slot(&BOTH));
        catalogs.publish(&config, startup);
        assert!(opencode::go_remembered(&config.data_dir));
        assert!(catalogs.has_opencode_go());

        // Проба при старте не прошла: каталога нет, и забывать нечего.
        Catalogs::new().publish(&config, CatalogState::default());
        catalogs.insert(&config, pi_slot(&["mock/a"], "1.0"));
        assert!(opencode::go_remembered(&config.data_dir));

        catalogs.insert(&config, opencode_slot(&WITHOUT_GO));
        assert!(!opencode::go_remembered(&config.data_dir));
        assert!(!catalogs.has_opencode_go());
        catalogs.insert(&config, opencode_slot(&BOTH));
        assert!(opencode::go_remembered(&config.data_dir));
    }

    /// Неполная проба держит прежний каталог и повторяется через минуту; вернувшийся
    /// провайдер обнуляет счёт; третья пропажа подряд принимается.
    #[tokio::test(start_paused = true)]
    async fn incomplete_opencode_reprobe_keeps_the_catalog_and_retries_soon() {
        let root = tempfile::TempDir::new().unwrap();
        let config = test_config(root.path());
        std::fs::create_dir_all(&config.data_dir).unwrap();
        let catalogs = Arc::new(Catalogs::new());
        catalogs.insert(&config, opencode_slot(&BOTH));
        let mut reports = catalogs.subscribe();
        reports.borrow_and_update();

        let mut rig = rig(
            &[],
            vec![
                Ok(opencode_slot(&WITHOUT_GO)),
                Ok(opencode_slot(&BOTH)),
                Ok(opencode_slot(&WITHOUT_GO)),
                Ok(opencode_slot(&WITHOUT_GO)),
                Ok(opencode_slot(&WITHOUT_GO)),
                Ok(opencode_slot(&WITHOUT_GO)),
            ],
        );
        rig.refresh.probe = Probe::OpenCode(OpenCodeConfig::default());
        let schedule = Schedule {
            interval: Duration::from_secs(600),
            watch_interval: Duration::from_secs(30),
        };
        let (_stop, shutdown) = watch::channel(false);
        let task = tokio::spawn(refresh_loop(
            rig.refresh,
            schedule,
            catalogs.clone(),
            config.clone(),
            shutdown,
        ));
        tokio::task::yield_now().await;

        // Шаг времени, ожидаемое число проб после него и ушёл ли новый отчёт.
        for (seconds, probes, reported) in [
            (600, 1, false), // пропажа: каталог держится
            (60, 2, false),  // провайдер вернулся
            (599, 2, false), // и повтор снова по периоду
            (1, 3, false),   // пропажа, счёт с начала
            (60, 4, false),
            (60, 5, true), // третья подряд принята
            (599, 5, false),
            (1, 6, false),
        ] {
            tokio::time::advance(Duration::from_secs(seconds)).await;
            tokio::task::yield_now().await;
            assert_eq!(rig.probes.load(Ordering::SeqCst), probes);
            assert_eq!(
                reports.has_changed().expect("report watch open"),
                reported,
                "after probe {probes}"
            );
            let expected: &[&str] = if probes < 5 { &BOTH } else { &WITHOUT_GO };
            assert_eq!(
                models_of(&reports.borrow_and_update(), "opencode"),
                expected
            );
            // Отложенная проба пометку не снимает: Go забывается вместе с принятым каталогом.
            assert_eq!(opencode::go_remembered(&config.data_dir), probes < 5);
            assert_eq!(catalogs.has_opencode_go(), probes < 5);
        }

        task.abort();
        let _ = task.await;
    }
}
