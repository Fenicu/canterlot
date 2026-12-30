//! Пробы каталога харнессов: стартовая и повторные после сбоя.
//!
//! Сбой пробы на старте не должен убирать харнесс до перезапуска воркера: загрузка
//! машины проходит, и повтор возвращает каталог в живой поток управления.

use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use canterlot_proto::limits::MAX_MESSAGE_BYTES;
use canterlot_proto::worker::v1::{
    ControlUp, GoNativeCatalog, MachineReport, OpenCodeCatalogOverview, OpenCodeModelFilter,
    OpenCodeProviderInfo, OpenCodeProviderPatterns, RequestOpenCodeCatalog, control_up,
};
use prost::Message as _;
use tokio::sync::watch;

use crate::{
    adapter::{
        HarnessCatalog,
        claude_code::version::{self as claude_version, CliVersion},
        cli_version,
        codex::{self, CodexCatalog, input::ModelEntry as CodexModel},
        opencode::{
            self, OpenCodeCatalog,
            catalog::{Filter, ModelEntry},
        },
        pi::{self, PiCatalog},
    },
    config::{
        ClaudeCodeConfig, CodexConfig, MachineConfig, OpenCodeConfig, PiConfig, WorkerConfig,
    },
    jobs::state::{read_json, write_json},
    machine::{
        cli_versions::{self, HarnessVersion, LatestVersions, NPM_REGISTRY},
        slash_catalog::{self, CatalogCache, CatalogEntry, Source},
    },
};

/// Настройка каталога из приложения в каталоге данных: с ней стартовая проба после
/// перезапуска не показывает список из worker.toml, пока хаб не прислал её снова.
fn proto_varint_len(mut value: usize) -> usize {
    let mut len = 1;
    while value >= 0x80 {
        value >>= 7;
        len += 1;
    }
    len
}

const FILTER_FILE: &str = ".opencode-filter.json";

pub(super) fn filter_from_message(message: OpenCodeModelFilter) -> Filter {
    Filter {
        providers: message.providers,
        provider_models: message
            .provider_models
            .into_iter()
            .map(|entry| (entry.provider, entry.patterns))
            .collect(),
        only_free: message.only_free,
        default_model: Some(message.default_model).filter(|model| !model.is_empty()),
    }
}

fn filter_message(filter: &Filter) -> OpenCodeModelFilter {
    OpenCodeModelFilter {
        providers: filter.providers.clone(),
        provider_models: filter
            .provider_models
            .iter()
            .map(|(provider, patterns)| OpenCodeProviderPatterns {
                provider: provider.clone(),
                patterns: patterns.clone(),
            })
            .collect(),
        only_free: filter.only_free,
        default_model: filter.default_model.clone().unwrap_or_default(),
    }
}

fn local_filter(config: &WorkerConfig) -> Filter {
    config
        .opencode
        .as_ref()
        .map(Filter::from_config)
        .unwrap_or_default()
}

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
                // Повторные пробы идут по периоду, поэтому пишется только смена вердикта.
                let known = self.codex.as_ref().map(|c| c.sandbox_unavailable);
                if !catalog.sandbox_unavailable.is_empty()
                    && known != Some(catalog.sandbox_unavailable)
                {
                    tracing::warn!(
                        kind = "codex_sandbox_unavailable",
                        reason = catalog.sandbox_unavailable,
                        "Codex sandbox is unavailable; read_only is not offered"
                    );
                }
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

    fn harnesses(&self, config: &WorkerConfig, filter: &Filter) -> Vec<HarnessCatalog> {
        let opencode = self.opencode.as_ref().map(|catalog| OpenCodeCatalog {
            version: catalog.version.clone(),
            models: opencode::catalog::select(&catalog.available, filter),
            available: Vec::new(),
            auth_required: catalog.auth_required.clone(),
        });
        crate::adapter::catalog_with(
            config.claude_code.as_ref(),
            self.claude_version.as_ref(),
            self.codex.as_ref(),
            opencode.as_ref(),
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
                let cfg = catalogs.with_filter(cfg);
                match opencode::discover_with_cache(
                    &cfg,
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
    /// Вердикт пробы песочницы Codex из того же каталога, что и отчёт: запуск сверяется с ним,
    /// а не с отчётом, который воркер ещё мог не отправить.
    codex_sandbox: watch::Sender<&'static str>,
    npm: LatestVersions,
    slash: Arc<CatalogCache>,
    /// Смена набора моделей Codex, которую проба принесла, но ещё не подтвердила.
    codex_pending: Mutex<Option<PendingModels>>,
    /// Настройка каталога OpenCode из приложения; `None` — значения worker.toml.
    opencode_filter: Mutex<Option<Filter>>,
    /// Растёт с каждой сменой настройки: повторная проба идёт, не дожидаясь периода.
    filter_changes: watch::Sender<u64>,
    /// Последние хорошие списки провайдеров с потерянным входом.
    opencode_auth: Mutex<opencode::auth::Retained>,
    /// Хаб согласовал `opencode_login_v1`: удержание списка и пометки включены.
    opencode_login: Mutex<bool>,
    /// Последний полный снимок объявлений именованных профилей Go.
    go_declarations: Mutex<Option<canterlot_proto::worker::v1::GoDeclarations>>,
    /// Снимок нативного каталога только для текущей эпохи соединения.
    go_native_catalog: Mutex<Option<(u64, Option<GoNativeCatalog>)>>,
    go_native_epoch: AtomicU64,
    /// Последний обычный отчёт без нативного поля: снимок для отправки
    /// собирается под замком в момент выдачи слота отправки.
    last_ordinary: Mutex<Arc<MachineReport>>,
    /// Сериализует окончательную проверку актуальности снимка и запись
    /// отчёта в watch; блокировки состояния и ФС под ним не удерживаются.
    report_lock: Mutex<()>,
    /// Монотонный номер запроса публикации: старый подготовленный отчёт не
    /// перетирает более новую публикацию.
    report_generation: AtomicU64,
    /// Растёт при каждом изменении нативного снимка (эпоха, запись, снятие).
    go_native_revision: AtomicU64,
    #[cfg(test)]
    report_gate: Mutex<Option<Box<dyn FnOnce() + Send>>>,
}

impl Catalogs {
    pub(super) fn new() -> Self {
        Self {
            state: Mutex::new(CatalogState::default()),
            report: watch::channel(Arc::new(MachineReport::default())).0,
            codex_sandbox: watch::channel("").0,
            npm: LatestVersions::default(),
            slash: Arc::new(CatalogCache::default()),
            codex_pending: Mutex::new(None),
            opencode_filter: Mutex::new(None),
            filter_changes: watch::channel(0).0,
            opencode_auth: Mutex::new(opencode::auth::Retained::default()),
            opencode_login: Mutex::new(false),
            go_declarations: Mutex::new(None),
            go_native_catalog: Mutex::new(None),
            go_native_epoch: AtomicU64::new(0),
            last_ordinary: Mutex::new(Arc::new(MachineReport::default())),
            report_lock: Mutex::new(()),
            report_generation: AtomicU64::new(0),
            go_native_revision: AtomicU64::new(0),
            #[cfg(test)]
            report_gate: Mutex::new(None),
        }
    }

    /// Запомнить полный снимок объявлений Go (или его отсутствие при отказе
    /// discovery) и переслать отчёт машины.
    pub(super) fn set_go_declarations(
        &self,
        config: &WorkerConfig,
        declarations: Option<canterlot_proto::worker::v1::GoDeclarations>,
    ) {
        let changed = {
            let mut slot = self.go_declarations.lock().expect("go declarations lock");
            if *slot == declarations {
                false
            } else {
                *slot = declarations;
                true
            }
        };
        if changed {
            self.emit(config);
        }
    }

    /// Начать нативное наблюдение нового согласованного соединения: поле
    /// отсутствует до первой устойчивой публикации, прежняя эпоха перестаёт
    /// быть текущей.
    pub(super) fn begin_native_view(&self, _config: &WorkerConfig) -> u64 {
        let epoch = self
            .go_native_epoch
            .fetch_add(1, Ordering::SeqCst)
            .wrapping_add(1);
        let _publication = self.report_lock.lock().expect("report publication lock");
        let had_visible = {
            let mut slot = self
                .go_native_catalog
                .lock()
                .expect("go native catalog lock");
            let had = slot
                .as_ref()
                .is_some_and(|(_, snapshot)| snapshot.is_some());
            *slot = Some((epoch, None));
            if had {
                self.go_native_revision.fetch_add(1, Ordering::SeqCst);
            }
            had
        };
        if had_visible {
            self.publish_combined_locked(None);
        }
        epoch
    }

    /// Начать снимок нативного каталога для нового соединения с явным снимком.
    /// Старые эпохи больше не могут публиковать.
    #[cfg(test)]
    pub(super) fn begin_native_catalog(
        &self,
        _config: &WorkerConfig,
        snapshot: GoNativeCatalog,
    ) -> u64 {
        let snapshot = if canterlot_proto::go_native_catalog::valid_native_catalog(&snapshot) {
            snapshot
        } else {
            canterlot_proto::go_native_catalog::empty_native_catalog()
        };
        let epoch = self
            .go_native_epoch
            .fetch_add(1, Ordering::SeqCst)
            .wrapping_add(1);
        let _publication = self.report_lock.lock().expect("report publication lock");
        {
            let mut slot = self
                .go_native_catalog
                .lock()
                .expect("go native catalog lock");
            *slot = Some((epoch, Some(snapshot.clone())));
            self.go_native_revision.fetch_add(1, Ordering::SeqCst);
        }
        self.publish_combined_locked(Some(snapshot));
        epoch
    }

    /// Заменить снимок нативного каталога целиком, только пока жива его эпоха.
    /// Устаревшее завершение фоновой сверки не может вернуть прежние записи.
    pub(super) fn publish_native_catalog(
        &self,
        _config: &WorkerConfig,
        epoch: u64,
        snapshot: GoNativeCatalog,
    ) -> bool {
        if !canterlot_proto::go_native_catalog::valid_native_catalog(&snapshot) {
            return false;
        }
        let _publication = self.report_lock.lock().expect("report publication lock");
        let changed = {
            let mut slot = self
                .go_native_catalog
                .lock()
                .expect("go native catalog lock");
            let Some((active, current)) = slot.as_mut() else {
                return false;
            };
            if *active != epoch {
                return false;
            }
            let changed = current.as_ref() != Some(&snapshot);
            if changed {
                *current = Some(snapshot.clone());
                self.go_native_revision.fetch_add(1, Ordering::SeqCst);
            }
            changed
        };
        if changed {
            self.publish_combined_locked(Some(snapshot));
        }
        true
    }

    /// Жива ли ещё эпоха нативного каталога. Проверка используется фоновыми
    /// завершениями перед записью личностей и публикацией.
    pub(super) fn native_epoch_active(&self, epoch: u64) -> bool {
        self.go_native_catalog
            .lock()
            .expect("go native catalog lock")
            .as_ref()
            .is_some_and(|(active, _)| *active == epoch)
    }

    #[cfg(test)]
    pub(super) fn active_native_epoch(&self) -> Option<u64> {
        self.go_native_catalog
            .lock()
            .expect("go native catalog lock")
            .as_ref()
            .map(|(epoch, _)| *epoch)
    }

    #[cfg(test)]
    pub(super) fn set_report_gate(&self, gate: impl FnOnce() + Send + 'static) {
        *self.report_gate.lock().expect("report gate lock") = Some(Box::new(gate));
    }

    /// Обновить одну запись текущей эпохи доказательством пробы. Поздний ответ
    /// прошлого соединения и испорченный снимок не публикуются.
    #[cfg(test)]
    pub(super) fn update_native_catalog_entry(
        &self,
        _config: &WorkerConfig,
        epoch: u64,
        profile_name: &str,
        evidence: &crate::machine::go_discovery::CatalogEvidence,
    ) -> bool {
        let _publication = self.report_lock.lock().expect("report publication lock");
        let published = {
            let mut slot = self
                .go_native_catalog
                .lock()
                .expect("go native catalog lock");
            let Some((active, Some(catalog))) = slot.as_mut() else {
                return false;
            };
            if *active != epoch {
                return false;
            }
            let changed =
                crate::machine::go_native::set_entry_evidence(catalog, profile_name, evidence)
                    && canterlot_proto::go_native_catalog::valid_native_catalog(catalog);
            if changed {
                self.go_native_revision.fetch_add(1, Ordering::SeqCst);
                Some(catalog.clone())
            } else {
                None
            }
        };
        if let Some(catalog) = published {
            self.publish_combined_locked(Some(catalog));
            true
        } else {
            false
        }
    }

    /// Отозвать готовность записи текущей эпохи при заметной смене метаданных.
    #[cfg(test)]
    pub(super) fn invalidate_native_catalog_entry(
        &self,
        _config: &WorkerConfig,
        epoch: u64,
        profile_name: &str,
    ) -> bool {
        let _publication = self.report_lock.lock().expect("report publication lock");
        let published = {
            let mut slot = self
                .go_native_catalog
                .lock()
                .expect("go native catalog lock");
            let Some((active, Some(catalog))) = slot.as_mut() else {
                return false;
            };
            if *active != epoch {
                return false;
            }
            if crate::machine::go_native::invalidate_entry(catalog, profile_name) {
                self.go_native_revision.fetch_add(1, Ordering::SeqCst);
                Some(catalog.clone())
            } else {
                None
            }
        };
        if let Some(catalog) = published {
            self.publish_combined_locked(Some(catalog));
            true
        } else {
            false
        }
    }

    /// Снять снимок при разрыве, отказе возможности или смене соединения.
    pub(super) fn end_native_catalog(&self, _config: &WorkerConfig, epoch: u64) {
        let _publication = self.report_lock.lock().expect("report publication lock");
        let had_visible = {
            let mut slot = self
                .go_native_catalog
                .lock()
                .expect("go native catalog lock");
            if slot.as_ref().is_some_and(|(active, _)| *active == epoch) {
                let visible = slot
                    .as_ref()
                    .is_some_and(|(_, snapshot)| snapshot.is_some());
                *slot = None;
                if visible {
                    self.go_native_revision.fetch_add(1, Ordering::SeqCst);
                }
                visible
            } else {
                false
            }
        };
        if had_visible {
            self.publish_combined_locked(None);
        }
    }

    /// Собрать `MachineReport` из последнего обычного отчёта и текущего
    /// нативного снимка под замком публикации и синхронно передать его в
    /// выданный слот отправки. Ни ожиданий, ни файловой работы под замком нет.
    pub(super) fn send_machine_report(
        &self,
        capabilities: &[String],
        connection_epoch: Option<u64>,
        updates: &mut watch::Receiver<Arc<MachineReport>>,
        send: impl FnOnce(ControlUp),
    ) -> Result<(), super::WorkerError> {
        let _publication = self.report_lock.lock().expect("report publication lock");
        // Между выбором отправки и получением слота могла завершиться проба.
        // Её результат уже войдёт в этот кадр. Под тем же замком отмечаем
        // уведомление прочитанным, иначе повтор сменит поколение билета Start.
        updates.borrow_and_update();
        let native = match connection_epoch {
            Some(epoch) => {
                let slot = self
                    .go_native_catalog
                    .lock()
                    .expect("go native catalog lock");
                slot.as_ref().and_then(|(active, snapshot)| {
                    (*active == epoch).then(|| snapshot.clone()).flatten()
                })
            }
            None => None,
        };
        let ordinary = self
            .last_ordinary
            .lock()
            .expect("ordinary report lock")
            .clone();
        let mut report = ordinary.as_ref().clone();
        report.go_native_catalog = native;
        let report = crate::machine::gated_report(report, capabilities);
        let report = crate::machine::fit_report_budget(report);
        let message = ControlUp {
            msg: Some(control_up::Msg::MachineReport(report)),
        };
        if message.encoded_len() > MAX_MESSAGE_BYTES {
            return Err(super::WorkerError::Protocol);
        }
        send(message);
        Ok(())
    }

    fn publish_combined_locked(&self, native: Option<GoNativeCatalog>) {
        let ordinary = self
            .last_ordinary
            .lock()
            .expect("ordinary report lock")
            .clone();
        let mut report = ordinary.as_ref().clone();
        report.go_native_catalog = native;
        let report = crate::machine::fit_report_budget(report);
        self.report.send_replace(Arc::new(report));
    }

    /// Задержанные списки с прошлого запуска: до первой пробы они уже должны быть.
    pub(super) fn restore_opencode_auth(&self, config: &WorkerConfig) {
        *self.opencode_auth.lock().expect("auth lock") =
            opencode::auth::Retained::load(&config.data_dir);
    }

    /// Версия CLI входа, проверенная T0: только на ней объявляется `opencode_login_v1`.
    pub(super) fn opencode_login_capable(&self, config: &WorkerConfig) -> bool {
        let version = {
            let state = self.state.lock().expect("catalog lock");
            state
                .opencode
                .as_ref()
                .map(|catalog| catalog.version.clone())
        };
        // Проба версии идёт раньше моделей: даже упавшая проба каталога оставляет версию.
        let version = version.or_else(|| {
            let cfg = config.opencode.as_ref()?;
            crate::adapter::cli_version::remembered(&cfg.executable)
        });
        let Some(CliVersion::Verified(label)) = version else {
            return false;
        };
        opencode::version::parse_version(&label).is_ok_and(|version| {
            matches!(
                version,
                (2, 4, 1) | (2, 4, 6) | (2, 6, 0) | (2, 6, 1) | (2, 6, 3) | (2, 6, 7)
            )
        })
    }

    /// Хаб согласовал возможность входа. Включение сразу применяет удержание к нынешнему
    /// каталогу: стартовая проба прошла до рукопожатия и могла вернуть пустой список.
    pub(super) fn set_opencode_login(&self, config: &WorkerConfig, enabled: bool) {
        {
            let mut current = self.opencode_login.lock().expect("login lock");
            if *current == enabled {
                return;
            }
            *current = enabled;
        }
        if !enabled {
            return;
        }
        {
            let mut state = self.state.lock().expect("catalog lock");
            if let Some(catalog) = state.opencode.as_mut() {
                self.retain_locked(config, catalog);
            }
        }
        self.emit(config);
    }

    /// Прежняя настройка из приложения; зовётся до стартовой пробы.
    pub(super) fn restore_opencode_filter(&self, config: &WorkerConfig) {
        *self.opencode_filter.lock().expect("filter lock") =
            read_json::<Filter>(&config.data_dir.join(FILTER_FILE))
                .filter(|filter| filter.check().is_ok());
    }

    /// Действующий фильтр каталога OpenCode.
    pub(super) fn opencode_filter(&self, config: &WorkerConfig) -> Filter {
        self.opencode_filter
            .lock()
            .expect("filter lock")
            .clone()
            .unwrap_or_else(|| local_filter(config))
    }

    /// Конфиг пробы: по провайдерам фильтра она ждёт волны моделей.
    pub(super) fn with_filter(&self, cfg: &OpenCodeConfig) -> OpenCodeConfig {
        let mut cfg = cfg.clone();
        if let Some(filter) = self.opencode_filter.lock().expect("filter lock").as_ref() {
            cfg.providers = filter.providers.clone();
            cfg.provider_models = filter.provider_models.clone();
            cfg.default_model = filter.default_model.clone();
        }
        cfg
    }

    /// Принять или снять настройку из приложения. Каталог пересобирается сразу из того,
    /// что уже отдал OpenCode. `false` — ничего не изменилось или фильтр негоден.
    pub(super) fn set_opencode_filter(
        &self,
        config: &WorkerConfig,
        filter: Option<Filter>,
    ) -> bool {
        if let Some(Err(_)) = filter.as_ref().map(Filter::check) {
            tracing::warn!(
                kind = "opencode_filter_invalid",
                site = "catalog_setting",
                "ignoring an invalid OpenCode catalog setting from the hub"
            );
            return false;
        }
        {
            let mut current = self.opencode_filter.lock().expect("filter lock");
            if *current == filter {
                return false;
            }
            current.clone_from(&filter);
        }
        let path = config.data_dir.join(FILTER_FILE);
        let stored = match &filter {
            Some(filter) => write_json(&path, filter),
            None => match std::fs::remove_file(&path) {
                Err(error) if error.kind() != std::io::ErrorKind::NotFound => Err(error),
                _ => Ok(()),
            },
        };
        if let Err(error) = stored {
            tracing::warn!(
                kind = "opencode_filter_store_failed",
                error_kind = ?error.kind(),
                "cannot remember the OpenCode catalog setting"
            );
        }
        // Пока проб не было, отчёт ещё пуст и пересылать нечего.
        if self.state.lock().expect("catalog lock").opencode.is_some() {
            self.emit(config);
        }
        self.filter_changes.send_modify(|revision| *revision += 1);
        true
    }

    /// Длина поля 6 (OpenCodeAgentCatalog) без копирования строк: полный кадр
    /// ControlUp с обёрткой и request_id проверяется до выделения доказательства.
    fn opencode_evidence_field_len(available: &[ModelEntry]) -> usize {
        let mut catalog_len = 0usize;
        for entry in available {
            let id_len = entry.id.len();
            // OpenCodeCatalogModel: string id = 1, optional bool free = 2.
            let mut model_len = 1 + proto_varint_len(id_len) + id_len;
            if entry.free.is_some() {
                model_len += 2;
            }
            // OpenCodeAgentCatalog: repeated OpenCodeCatalogModel models = 1.
            catalog_len += 1 + proto_varint_len(model_len) + model_len;
        }
        // OpenCodeCatalogOverview: OpenCodeAgentCatalog agent_catalog = 6.
        1 + proto_varint_len(catalog_len) + catalog_len
    }

    /// Провайдеры, значения worker.toml и каталог при фильтре предпросмотра. Считается по
    /// последней пробе, CLI не запускается.
    pub(super) fn opencode_overview(
        &self,
        config: &WorkerConfig,
        request: &RequestOpenCodeCatalog,
    ) -> OpenCodeCatalogOverview {
        let mut reply = OpenCodeCatalogOverview {
            request_id: request.request_id.clone(),
            ..Default::default()
        };
        if config.opencode.is_none() {
            reply.error = "not_configured".to_owned();
            return reply;
        }
        reply.local = Some(filter_message(&local_filter(config)));
        let filter = match &request.preview {
            Some(preview) => filter_from_message(preview.clone()),
            None if request.preview_local => local_filter(config),
            None => self.opencode_filter(config),
        };
        // worker.toml проверен при чтении, поэтому негодным бывает только предпросмотр.
        if filter.check().is_err() {
            reply.error = "invalid_filter".to_owned();
            return reply;
        }
        let state = self.state.lock().expect("catalog lock");
        let Some(catalog) = state.opencode.as_ref() else {
            reply.error = "catalog_unavailable".to_owned();
            return reply;
        };
        let mut providers: BTreeMap<&str, (u32, u32)> = BTreeMap::new();
        for entry in &catalog.available {
            if let Some((provider, _)) = entry.id.split_once('/') {
                let counts = providers.entry(provider).or_default();
                counts.0 += 1;
                counts.1 += u32::from(entry.free == Some(true));
            }
        }
        reply.providers = providers
            .into_iter()
            .map(|(id, (models, free))| OpenCodeProviderInfo {
                id: id.to_owned(),
                models,
                free,
            })
            .collect();
        reply.models = opencode::catalog::select(&catalog.available, &filter)
            .into_iter()
            .map(|entry| entry.id)
            .collect();
        let evidence_len = Self::opencode_evidence_field_len(&catalog.available);
        let overview_len = prost::Message::encoded_len(&reply) + evidence_len;
        // ControlUp.opencode_catalog = 25: ключ поля 25 — два байта varint.
        let control_up_len = 2 + proto_varint_len(overview_len) + overview_len;
        if control_up_len <= canterlot_proto::limits::MAX_MESSAGE_BYTES {
            reply.agent_catalog = Some(canterlot_proto::worker::v1::OpenCodeAgentCatalog {
                models: catalog
                    .available
                    .iter()
                    .map(|entry| canterlot_proto::worker::v1::OpenCodeCatalogModel {
                        id: entry.id.clone(),
                        free: entry.free,
                    })
                    .collect(),
            });
        }
        reply
    }

    pub(super) fn subscribe(&self) -> watch::Receiver<Arc<MachineReport>> {
        self.report.subscribe()
    }

    /// Вердикт песочницы Codex; пусто — работает или Codex на машине нет.
    pub(super) fn codex_sandbox(&self) -> watch::Receiver<&'static str> {
        self.codex_sandbox.subscribe()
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

    pub(super) fn publish(&self, config: &WorkerConfig, mut state: CatalogState) {
        if let Some(catalog) = state.opencode.as_mut() {
            self.prepare(config, catalog);
        }
        remember_opencode(config, state.opencode.as_ref());
        remember_codex(config, state.codex.as_ref());
        *self.state.lock().expect("catalog lock") = state;
        self.emit(config);
    }

    pub(super) fn insert(&self, config: &WorkerConfig, mut slot: Slot) {
        self.prepare_slot(config, &mut slot);
        if let Slot::OpenCode { catalog, .. } = &slot {
            remember_opencode(config, Some(catalog));
        }
        if let Slot::Codex { catalog, .. } = &slot {
            remember_codex(config, Some(catalog));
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
            .is_some_and(|catalog| opencode::has_go(&catalog.available))
    }

    /// Удержание списка провайдеров с потерянным входом. Зовётся до сверки потерь и
    /// записи слота: помеченный провайдер не считается пропавшим.
    fn prepare(&self, config: &WorkerConfig, catalog: &mut opencode::OpenCodeCatalog) {
        if !*self.opencode_login.lock().expect("login lock") {
            return;
        }
        self.retain_locked(config, catalog);
    }

    fn prepare_slot(&self, config: &WorkerConfig, slot: &mut Slot) {
        let Slot::OpenCode { catalog, .. } = slot else {
            return;
        };
        self.prepare(config, catalog);
    }

    /// Дописать задержанные модели помеченных провайдеров и обновить их последние
    /// хорошие списки. Пометку снимает проба без `needs_auth`; список моделей при этом
    /// остаётся, пока провайдер есть в каталоге.
    fn retain_locked(&self, config: &WorkerConfig, catalog: &mut opencode::OpenCodeCatalog) {
        let mut retained = self.opencode_auth.lock().expect("auth lock");
        let marked: BTreeMap<String, String> = catalog
            .auth_required
            .iter()
            .map(|mark| (mark.provider.clone(), mark.reason.clone()))
            .collect();
        let mut present: BTreeSet<String> = BTreeSet::new();
        let mut fresh: BTreeMap<String, Vec<ModelEntry>> = BTreeMap::new();
        for entry in &catalog.available {
            if let Some((provider, _)) = entry.id.split_once('/') {
                present.insert(provider.to_owned());
                fresh
                    .entry(provider.to_owned())
                    .or_default()
                    .push(entry.clone());
            }
        }
        for (provider, reason) in &marked {
            retained.mark(provider, reason);
            if !present.contains(provider) {
                let kept = retained.models(provider);
                if !kept.is_empty() {
                    present.insert(provider.clone());
                    catalog.available.extend(kept);
                }
            }
        }
        for (provider, models) in &fresh {
            if !marked.contains_key(provider) {
                retained.remember(provider, models.clone());
                if let Some(entry) = retained.providers.get_mut(provider) {
                    entry.reason.clear();
                }
            }
        }
        // Провайдер, пропавший без пометки, убирается как раньше: намеренный выход.
        retained
            .providers
            .retain(|provider, _| present.contains(provider) || marked.contains_key(provider));
        if let Err(error) = retained.save(&config.data_dir) {
            tracing::warn!(
                kind = "opencode_auth_store_failed",
                error_kind = ?error.kind(),
                "cannot remember the retained OpenCode model list"
            );
        }
    }

    /// Нынешний вердикт Codex о песочнице — не ответ о машине.
    fn codex_sandbox_unanswered(&self) -> bool {
        let state = self.state.lock().expect("catalog lock");
        state
            .codex
            .as_ref()
            .is_some_and(|catalog| codex::sandbox::is_transient(catalog.sandbox_unavailable))
    }

    /// Ждёт ли смена набора моделей Codex подтверждения следующей пробой.
    fn codex_models_pending(&self) -> bool {
        self.codex_pending.lock().expect("pending lock").is_some()
    }

    /// Не принимает смену набора моделей Codex, пока её не подтвердили
    /// `MODELS_CONFIRMATIONS` проб подряд: слот получает принятые модели, версия и
    /// вердикт песочницы из пробы остаются. Принятыми считаются модели нынешнего
    /// каталога, а на старте воркера, когда каталога ещё нет, — записанные на диск.
    /// Без них (первый запуск) принимается всё. Истина — `true`, если слот придержан.
    pub(super) fn hold_codex_models(&self, config: &WorkerConfig, slot: &mut Slot) -> bool {
        let Slot::Codex { catalog, .. } = slot else {
            return false;
        };
        let accepted = {
            let state = self.state.lock().expect("catalog lock");
            state.codex.as_ref().map(|known| known.models.clone())
        }
        .or_else(|| codex::recall_models(&config.data_dir));
        let Some(accepted) = accepted else {
            return false;
        };
        let mut pending = self.codex_pending.lock().expect("pending lock");
        if judge_models(&accepted, &catalog.models, &mut pending) {
            catalog.models = accepted;
            return true;
        }
        false
    }

    /// Провайдеры, из-за пропажи которых эту повторную пробу надо отложить.
    fn held_back(&self, config: &WorkerConfig, slot: &Slot, losses: u32) -> Option<Vec<String>> {
        let Slot::OpenCode { catalog, .. } = slot else {
            return None;
        };
        let filter = self.opencode_filter(config);
        let state = self.state.lock().expect("catalog lock");
        let current = opencode::catalog::select(&state.opencode.as_ref()?.available, &filter);
        let new = opencode::catalog::select(&catalog.available, &filter);
        match judge_reprobe(&current, &new, losses) {
            Reprobe::Accept => None,
            Reprobe::Hold(lost) => Some(lost.into_iter().map(str::to_owned).collect()),
        }
    }

    /// Обновить слот после повторной пробы. Без изменений отчёт хабу не уходит:
    /// повторная проба того же каталога не шлёт новый отчёт машины.
    pub(super) fn insert_if_changed(&self, config: &WorkerConfig, mut slot: Slot) -> bool {
        self.prepare_slot(config, &mut slot);
        let filter = self.opencode_filter(config);
        let same = {
            let mut state = self.state.lock().expect("catalog lock");
            match &slot {
                Slot::Pi { catalog, latest } => {
                    state.pi.as_ref() == Some(catalog) && state.latest.get("pi") == Some(latest)
                }
                // Отчёт зависит только от отобранного; остальное меняется молча и
                // запоминается для предпросмотра.
                Slot::OpenCode { catalog, latest } => {
                    let same = state.latest.get("opencode") == Some(latest)
                        && state.opencode.as_ref().is_some_and(|known| {
                            known.version == catalog.version
                                && opencode::catalog::select(&known.available, &filter)
                                    == opencode::catalog::select(&catalog.available, &filter)
                        });
                    if same {
                        state.opencode = Some(catalog.clone());
                    }
                    same
                }
                Slot::Codex { catalog, latest } => {
                    state.codex.as_ref() == Some(catalog)
                        && state.latest.get("codex") == Some(latest)
                }
                // Claude Code не повторяется: такой слот всегда новый.
                Slot::Claude { .. } => false,
            }
        };
        if same {
            return false;
        }
        self.insert(config, slot);
        true
    }

    /// Собрать обычный отчёт вне замка состояния и публикации: копия
    /// состояния берётся под замком, файловая работа идёт уже без него.
    fn prepare_report(&self, config: &WorkerConfig) -> MachineReport {
        let filter = self.opencode_filter(config);
        let state = {
            let state = self.state.lock().expect("catalog lock");
            // Под той же блокировкой, что и отчёт: вердикт запуска не расходится с отчётом хабу.
            self.codex_sandbox.send_replace(
                state
                    .codex
                    .as_ref()
                    .map(|catalog| catalog.sandbox_unavailable)
                    .unwrap_or_default(),
            );
            state.clone()
        };
        let harnesses = state.harnesses(config, &filter);
        let versions = state.versions(config);
        let mut report = crate::machine::build_report_with_extras(
            config,
            &harnesses,
            &versions,
            &state.catalogs,
        );
        report.go_declarations = self
            .go_declarations
            .lock()
            .expect("go declarations lock")
            .clone();
        report.go_native_catalog = None;
        crate::machine::fit_report_budget(report)
    }

    fn emit(&self, config: &WorkerConfig) {
        let generation = self
            .report_generation
            .fetch_add(1, Ordering::SeqCst)
            .wrapping_add(1);
        let report = self.prepare_report(config);
        #[cfg(test)]
        {
            let gate = self.report_gate.lock().expect("report gate lock").take();
            if let Some(gate) = gate {
                gate();
            }
        }
        let _publication = self.report_lock.lock().expect("report publication lock");
        if self.report_generation.load(Ordering::SeqCst) != generation {
            // Пока отчёт готовился, прошла более новая обычная публикация:
            // его владелец опубликует актуальное состояние сам.
            return;
        }
        *self.last_ordinary.lock().expect("ordinary report lock") = Arc::new(report);
        let native = {
            let slot = self
                .go_native_catalog
                .lock()
                .expect("go native catalog lock");
            slot.as_ref().and_then(|(_, snapshot)| snapshot.clone())
        };
        self.publish_combined_locked(native);
    }
}

/// Принятый каталог OpenCode оставляет пометку о Go; без каталога прежняя пометка в силе.
fn remember_opencode(config: &WorkerConfig, catalog: Option<&OpenCodeCatalog>) {
    let Some(catalog) = catalog else { return };
    if let Err(error) = opencode::remember_go(&config.data_dir, &catalog.available) {
        tracing::warn!(
            kind = "opencode_go_marker_failed",
            error_kind = ?error.kind(),
            "cannot remember whether the OpenCode catalog has Go"
        );
    }
}

/// Принятый каталог Codex оставляет запись о моделях: после перезапуска воркера по ней
/// отличают смену набора от неполного ответа первой пробы.
fn remember_codex(config: &WorkerConfig, catalog: Option<&CodexCatalog>) {
    let Some(catalog) = catalog else { return };
    if let Err(error) = codex::remember_models(&config.data_dir, &catalog.models) {
        tracing::warn!(
            kind = "codex_models_marker_failed",
            error_kind = ?error.kind(),
            "cannot remember the accepted Codex models"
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
            Ok(mut slot) => {
                catalogs.hold_codex_models(&config, &mut slot);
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

/// Как часто смотреть метаданные файлов входа и моделей: несколько stat-вызовов,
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
    /// агента владельца; их смена запускает пробу раньше периода. Codex: раньше
    /// периода пробу запускает замена самого CLI, иначе отчёт хранил бы вердикт о
    /// песочнице прежнего; период ловит смену версии за неизменной обёрткой.
    /// OpenCode: `canterlot-worker opencode auth` пишет метку входа в каталоге
    /// воркера, её смена запускает пробу; без входа каталог повторяется по периоду.
    /// Claude Code не повторяется.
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
            Probe::OpenCode(cfg) => {
                vec![
                    opencode::auth_cli::stamp_path(cfg, &config.data_dir),
                    opencode::auth::reprobe_path(cfg, &config.data_dir),
                ]
            }
            Probe::Codex(cfg) => vec![cfg.executable.clone()],
            Probe::Claude(_) => return None,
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

/// Столько проб подряд должны вернуть один и тот же иной набор моделей Codex.
const MODELS_CONFIRMATIONS: u32 = 3;
/// Через сколько перепроверять набор моделей, который ещё не подтверждён.
const MODELS_RECHECK: Duration = MachineConfig::MIN_CATALOG_REFRESH_INTERVAL;

/// Набор моделей Codex, отличный от принятого, и сколько проб подряд его вернули.
struct PendingModels {
    ids: BTreeSet<String>,
    seen: u32,
}

/// `model/list` Codex не отмечает, откуда список. Пока ответ облака не получен (сеть после
/// загрузки машины ещё не поднялась, вход не прочитан), app-server отдаёт встроенный
/// список своей версии: в нём модели, которых у аккаунта нет, а владелец получал «модели
/// добавлены» и через период «модели удалены». Поэтому иной набор идентификаторов
/// принимается, только когда его вернули `MODELS_CONFIRMATIONS` проб подряд с разрывом в
/// минуту; настоящая смена пройдёт, но чуть позже. Отличия названий и уровней рассуждения
/// у тех же моделей принимаются сразу. Истина — набор придержан.
fn judge_models(
    accepted: &[CodexModel],
    new: &[CodexModel],
    pending: &mut Option<PendingModels>,
) -> bool {
    let ids = |entries: &[CodexModel]| -> BTreeSet<String> {
        entries.iter().map(|entry| entry.id.clone()).collect()
    };
    let found = ids(new);
    if found == ids(accepted) {
        *pending = None;
        return false;
    }
    let seen = match pending {
        Some(known) if known.ids == found => known.seen + 1,
        _ => 1,
    };
    if seen >= MODELS_CONFIRMATIONS {
        *pending = None;
        return false;
    }
    *pending = Some(PendingModels { ids: found, seen });
    true
}

/// Метаданные наблюдаемых файлов, содержимое не читается. Путь берётся разрешённый (голое
/// имя ищется в `PATH`) вместе с inode: переставленная ссылка на файл того же размера и
/// времени тоже замена.
fn metadata_snapshot(
    files: &[std::path::PathBuf],
) -> Vec<Option<(std::path::PathBuf, cli_version::Identity)>> {
    files
        .iter()
        .map(|file| cli_version::identity(file))
        .collect()
}

/// Срок скорого повтора: те же паузы, что у повторов после неудачи на старте, не дольше
/// периода.
fn retry_soon(quick: &mut usize, interval: Duration) -> tokio::time::Instant {
    let delay = RETRY_DELAYS[(*quick).min(RETRY_DELAYS.len() - 1)];
    *quick += 1;
    tokio::time::Instant::now() + delay.min(interval)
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
    let mut filter_changes = catalogs.filter_changes.subscribe();
    let by_filter = matches!(probe, Probe::OpenCode(_));
    let mut meta = metadata_snapshot(&watch);
    let mut next_periodic = tokio::time::Instant::now() + schedule.interval;
    let mut next_watch = tokio::time::Instant::now() + schedule.watch_interval;
    let mut warned_at = tokio::time::Instant::now();
    // Сколько проб подряд вернули каталог без целого провайдера.
    let mut losses = 0;
    // Сколько скорых повторов подряд уже назначено: пауза растёт, как при старте.
    let mut quick = 0;
    // Стартовая проба могла не получить ответа о песочнице: период для этого долог.
    if matches!(probe, Probe::Codex(_)) && catalogs.codex_sandbox_unanswered() {
        next_periodic = retry_soon(&mut quick, schedule.interval);
    }
    // Стартовая проба могла принести набор моделей, который ещё надо подтвердить.
    if catalogs.codex_models_pending() {
        next_periodic = tokio::time::Instant::now() + schedule.interval.min(MODELS_RECHECK);
    }
    loop {
        let fire = tokio::select! {
            _ = super::stopped(&mut shutdown) => return,
            // Смена настройки могла добавить провайдера, которого прошлая проба не ждала.
            Ok(()) = filter_changes.changed(), if by_filter => true,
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
            Ok(mut slot) => {
                catalogs.prepare_slot(&config, &mut slot);
                if let Some(lost) = catalogs.held_back(&config, &slot, losses) {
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
                if catalogs.hold_codex_models(&config, &mut slot) {
                    next_periodic =
                        tokio::time::Instant::now() + schedule.interval.min(MODELS_RECHECK);
                    tracing::warn!(
                        kind = "codex_models_unconfirmed",
                        "Codex model list differs from the accepted one; keeping the accepted models until it repeats"
                    );
                }
                if matches!(&slot, Slot::Codex { catalog, .. }
                    if codex::sandbox::is_transient(catalog.sandbox_unavailable))
                {
                    next_periodic = retry_soon(&mut quick, schedule.interval);
                } else {
                    quick = 0;
                }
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
                // Codex после замены CLI нельзя оставлять со старым вердиктом до периода.
                if matches!(probe, Probe::Codex(_)) {
                    next_periodic = retry_soon(&mut quick, schedule.interval);
                }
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
    use crate::config::{CodexConfig, PiConfig};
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
                free: id.ends_with("-free").then_some(true),
            })
            .collect()
    }

    fn opencode_slot_version(version: CliVersion, ids: &[&str]) -> Slot {
        let latest = version.label().to_owned();
        Slot::OpenCode {
            catalog: OpenCodeCatalog {
                version,
                models: opencode_entries(ids),
                available: opencode_entries(ids),
                auth_required: Vec::new(),
            },
            latest,
        }
    }

    fn opencode_slot(ids: &[&str]) -> Slot {
        opencode_slot_version(CliVersion::Verified("2.4.1".into()), ids)
    }

    #[test]
    fn opencode_login_capable_accepts_verified_login_versions_only() {
        let root = tempfile::TempDir::new().unwrap();
        let config = test_config(root.path());
        std::fs::create_dir_all(&config.data_dir).unwrap();
        for (version, expected) in [
            (CliVersion::Verified("2.4.1".into()), true),
            (CliVersion::Verified("2.4.6".into()), true),
            (CliVersion::Verified("2.6.0".into()), true),
            (CliVersion::Verified("2.1.4".into()), false),
            (CliVersion::Verified("2.2.5".into()), false),
            (CliVersion::Verified("2.2.6".into()), false),
            (CliVersion::Verified("2.4.2".into()), false),
            (CliVersion::Verified("2.6.1".into()), true),
            (CliVersion::Verified("2.6.3".into()), true),
            (CliVersion::Verified("2.6.7".into()), true),
            (CliVersion::UntestedNewer("2.4.6".into()), false),
            (CliVersion::UntestedNewer("2.6.0".into()), false),
            (CliVersion::UntestedNewer("2.6.1".into()), false),
            (CliVersion::UntestedNewer("2.6.3".into()), false),
            (CliVersion::UntestedNewer("2.7.0".into()), false),
        ] {
            let catalogs = Catalogs::new();
            catalogs.insert(&config, opencode_slot_version(version.clone(), &[]));
            assert_eq!(
                catalogs.opencode_login_capable(&config),
                expected,
                "{version:?}"
            );
        }
    }

    #[tokio::test]
    async fn opencode_login_capable_reads_remembered_version_without_catalog() {
        use std::os::unix::fs::PermissionsExt as _;
        for (label, expected) in [
            ("2.4.6", true),
            ("2.2.6", false),
            ("2.6.0", true),
            ("2.6.1", true),
            ("2.6.3", true),
            ("2.6.7", true),
            ("2.7.0", false),
        ] {
            let root = tempfile::TempDir::new().unwrap();
            let exe = root.path().join("opencode-version");
            std::fs::write(
                &exe,
                format!("#!/bin/sh\nprintf '%s\\n' 'opencode v{label}'\n"),
            )
            .unwrap();
            std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o700)).unwrap();
            let version = crate::adapter::opencode::version::check(&exe, &[])
                .await
                .expect("version probe");
            assert_eq!(version.label(), label);
            let mut config = test_config(root.path());
            config.opencode.as_mut().unwrap().executable = exe;
            let catalogs = Catalogs::new();
            assert_eq!(
                catalogs.opencode_login_capable(&config),
                expected,
                "{label}: {version:?}"
            );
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
providers = ["opencode"]
[codex]
executable = "/opt/codex"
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

    /// Метка входа OpenCode даёт новую пробу: каталог подхватывает провайдера, в
    /// которого только что вошли, без перезапуска воркера.
    #[tokio::test(start_paused = true)]
    async fn opencode_sign_in_stamp_reprobes_the_catalog() {
        let root = tempfile::TempDir::new().unwrap();
        let config = test_config(root.path());
        let opencode_cfg = config
            .opencode
            .clone()
            .expect("[opencode] in the test config");
        let stamp = opencode::auth_cli::stamp_path(&opencode_cfg, &config.data_dir);
        std::fs::create_dir_all(stamp.parent().unwrap()).unwrap();
        std::fs::write(&stamp, "one").unwrap();

        let catalogs = Arc::new(Catalogs::new());
        catalogs.insert(&config, opencode_slot(&["opencode/a"]));
        let mut reports = catalogs.subscribe();
        reports.borrow_and_update();

        let mut refresh =
            Refresh::for_probe(&Probe::OpenCode(opencode_cfg.clone()), &config, &catalogs)
                .expect("OpenCode is probed again");
        assert_eq!(
            refresh.watch,
            vec![
                stamp.clone(),
                opencode::auth::reprobe_path(&opencode_cfg, &config.data_dir),
            ]
        );
        let rig = rig(&[], vec![Ok(opencode_slot(&["opencode/a", "opencode/b"]))]);
        refresh.discover = rig.refresh.discover;
        let schedule = Schedule {
            interval: Duration::from_secs(3600),
            watch_interval: Duration::from_secs(30),
        };
        let (_stop, shutdown) = watch::channel(false);
        let task = tokio::spawn(refresh_loop(
            refresh,
            schedule,
            catalogs.clone(),
            config.clone(),
            shutdown,
        ));

        // Без смены метки проба не идёт.
        tokio::time::advance(Duration::from_secs(30)).await;
        tokio::task::yield_now().await;
        assert_eq!(rig.probes.load(Ordering::SeqCst), 0);

        // Новый вход пишет метку: проба приносит модели нового провайдера.
        std::fs::write(&stamp, "two!").unwrap();
        tokio::time::advance(Duration::from_secs(30)).await;
        rig.signal.notified().await;
        assert_eq!(rig.probes.load(Ordering::SeqCst), 1);
        assert!(reports.has_changed().expect("report watch open"));
        assert_eq!(
            models_of(&reports.borrow_and_update(), "opencode"),
            ["opencode/a", "opencode/b"]
        );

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

    fn codex_slot(sandbox_unavailable: &'static str) -> Slot {
        Slot::Codex {
            catalog: CodexCatalog {
                version: CliVersion::Verified("0.172.0".into()),
                models: Vec::new(),
                sandbox_unavailable,
            },
            latest: "0.172.0".to_owned(),
        }
    }

    fn codex_sandbox_of(report: &MachineReport) -> String {
        report
            .harnesses
            .iter()
            .find(|harness| harness.harness == "codex")
            .expect("codex in the report")
            .sandbox_unavailable
            .clone()
    }

    /// Каталог с Codex, его вердикт о песочнице и повторная проба двойника.
    fn codex_rig(
        root: &Path,
        sandbox_unavailable: &'static str,
        watch: &[PathBuf],
        answers: Vec<Result<Slot, String>>,
    ) -> (Rig, WorkerConfig, Arc<Catalogs>) {
        let mut config = test_config(root);
        config.codex = Some(CodexConfig::default());
        let catalogs = Arc::new(Catalogs::new());
        catalogs.insert(&config, codex_slot(sandbox_unavailable));
        let mut rig = rig(watch, answers);
        rig.refresh.probe = Probe::Codex(CodexConfig::default());
        (rig, config, catalogs)
    }

    /// Прогоняет повторные пробы по паузному времени: шаг, число проб после него,
    /// ушёл ли отчёт и какой в нём вердикт.
    async fn codex_steps(
        refresh: Refresh,
        config: WorkerConfig,
        catalogs: Arc<Catalogs>,
        probes: Arc<AtomicUsize>,
        steps: &[(u64, usize, bool, &str)],
    ) {
        let mut reports = catalogs.subscribe();
        reports.borrow_and_update();
        let schedule = Schedule {
            interval: Duration::from_secs(600),
            watch_interval: Duration::from_secs(3600),
        };
        let (_stop, shutdown) = watch::channel(false);
        let task = tokio::spawn(refresh_loop(refresh, schedule, catalogs, config, shutdown));
        tokio::task::yield_now().await;
        for &(seconds, count, reported, verdict) in steps {
            tokio::time::advance(Duration::from_secs(seconds)).await;
            tokio::task::yield_now().await;
            assert_eq!(probes.load(Ordering::SeqCst), count, "after {seconds}s");
            assert_eq!(
                reports.has_changed().expect("report watch open"),
                reported,
                "after probe {count}"
            );
            assert_eq!(codex_sandbox_of(&reports.borrow_and_update()), verdict);
        }
        task.abort();
        let _ = task.await;
    }

    /// Запуск сверяется с вердиктом каталога, а не с отчётом, который воркер ещё мог не
    /// отправить: канал вердикта меняется вместе с каталогом.
    #[test]
    fn the_codex_sandbox_verdict_follows_the_catalog() {
        let root = tempfile::TempDir::new().unwrap();
        let config = test_config(root.path());
        let catalogs = Catalogs::new();
        let verdict = catalogs.codex_sandbox();
        assert_eq!(*verdict.borrow(), "");
        catalogs.insert(&config, codex_slot("bwrap_namespace_denied"));
        assert_eq!(*verdict.borrow(), "bwrap_namespace_denied");
        catalogs.insert(&config, codex_slot(""));
        assert_eq!(*verdict.borrow(), "");
    }

    /// Таймаут и сбой самой пробы — не ответ о машине: они повторяются скоро и с растущей
    /// паузой, а после ясного ответа проба идёт снова по периоду.
    #[tokio::test(start_paused = true)]
    async fn a_transient_codex_sandbox_verdict_is_retried_soon() {
        let root = tempfile::TempDir::new().unwrap();
        let (rig, config, catalogs) = codex_rig(
            root.path(),
            "sandbox_probe_timeout",
            &[],
            vec![
                Ok(codex_slot("sandbox_probe_failed")),
                Ok(codex_slot("")),
                Ok(codex_slot("")),
            ],
        );
        codex_steps(
            rig.refresh,
            config,
            catalogs,
            rig.probes,
            &[
                (14, 0, false, "sandbox_probe_timeout"),
                (1, 1, true, "sandbox_probe_failed"),
                (29, 1, false, "sandbox_probe_failed"),
                (1, 2, true, ""),
                (599, 2, false, ""),
                // Тот же каталог по периоду отчёт не повторяет.
                (1, 3, false, ""),
            ],
        )
        .await;
    }

    /// Ясный отказ повторяется только по периоду, а сорвавшаяся проба Codex — скоро.
    #[tokio::test(start_paused = true)]
    async fn a_failed_codex_reprobe_is_retried_soon_and_a_denial_is_not() {
        let root = tempfile::TempDir::new().unwrap();
        let denied = "bwrap_namespace_denied";
        let (rig, config, catalogs) = codex_rig(
            root.path(),
            denied,
            &[],
            vec![Err("model/list failed".to_owned()), Ok(codex_slot(denied))],
        );
        codex_steps(
            rig.refresh,
            config,
            catalogs,
            rig.probes,
            &[
                (599, 0, false, denied),
                (1, 1, false, denied),
                (15, 2, false, denied),
                (599, 2, false, denied),
            ],
        )
        .await;
    }

    /// Замена CLI под работающим воркером запускает новую пробу, даже если подменили только
    /// цель ссылки, а размер и время файла совпали.
    #[tokio::test(start_paused = true)]
    async fn a_replaced_codex_executable_is_probed_again() {
        let root = tempfile::TempDir::new().unwrap();
        let (old, new) = (root.path().join("codex-1"), root.path().join("codex-2"));
        let stamp = std::time::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        for path in [&old, &new] {
            std::fs::write(path, "same").unwrap();
            std::fs::File::options()
                .write(true)
                .open(path)
                .unwrap()
                .set_modified(stamp)
                .unwrap();
        }
        let link = root.path().join("codex");
        std::os::unix::fs::symlink(&old, &link).unwrap();
        let mut config = test_config(root.path());
        let codex = CodexConfig {
            executable: link.clone(),
            ..Default::default()
        };
        config.codex = Some(codex.clone());
        let catalogs = Arc::new(Catalogs::new());
        catalogs.insert(&config, codex_slot(""));
        let mut reports = catalogs.subscribe();
        reports.borrow_and_update();

        let mut refresh = Refresh::for_probe(&Probe::Codex(codex), &config, &catalogs)
            .expect("Codex is probed again");
        let rig = rig(&[], vec![Ok(codex_slot("bwrap_namespace_denied"))]);
        refresh.discover = rig.refresh.discover;
        let schedule = Schedule {
            interval: Duration::from_secs(3600),
            watch_interval: Duration::from_secs(30),
        };
        let (_stop, shutdown) = watch::channel(false);
        let task = tokio::spawn(refresh_loop(
            refresh,
            schedule,
            catalogs.clone(),
            config.clone(),
            shutdown,
        ));
        tokio::task::yield_now().await;
        tokio::time::advance(Duration::from_secs(30)).await;
        tokio::task::yield_now().await;
        assert_eq!(rig.probes.load(Ordering::SeqCst), 0);

        std::fs::remove_file(&link).unwrap();
        std::os::unix::fs::symlink(&new, &link).unwrap();
        tokio::time::advance(Duration::from_secs(30)).await;
        rig.signal.notified().await;
        tokio::task::yield_now().await;
        assert_eq!(
            codex_sandbox_of(&reports.borrow_and_update()),
            "bwrap_namespace_denied"
        );

        task.abort();
        let _ = task.await;
    }

    /// Модели аккаунта владельца и встроенный список CLI, который app-server отдаёт, пока ответ
    /// облака не получен: тот же набор плюс модели, которых у аккаунта нет.
    const ACCOUNT: [&str; 2] = ["gpt-6.2-sol", "gpt-6-sol"];
    const BUNDLED: [&str; 5] = [
        "gpt-6.2-sol",
        "gpt-6-sol",
        "gpt-5.5",
        "gpt-5.6-sol",
        "gpt-5.6-terra",
    ];
    const WITH_NEW: [&str; 3] = ["gpt-6.2-sol", "gpt-6-sol", "gpt-6.3-sol"];

    /// Страница `model/list` в форме ответа Codex, разобранная тем же кодом, что и проба.
    fn codex_entries(ids: &[&str]) -> Vec<CodexModel> {
        let data: Vec<_> = ids
            .iter()
            .enumerate()
            .map(|(index, id)| {
                serde_json::json!({
                    "id": id,
                    "model": id,
                    "displayName": id,
                    "hidden": false,
                    "isDefault": index == 0,
                    "supportedReasoningEfforts": [
                        {"reasoningEffort": "low", "description": ""},
                        {"reasoningEffort": "high", "description": ""},
                    ],
                    "inputModalities": ["text", "image"],
                })
            })
            .collect();
        codex::input::model_entries(&serde_json::json!({"data": data, "nextCursor": null}))
    }

    fn models_slot(ids: &[&str], version: &str) -> Slot {
        Slot::Codex {
            catalog: CodexCatalog {
                version: CliVersion::Verified(version.into()),
                models: codex_entries(ids),
                sandbox_unavailable: "",
            },
            latest: String::new(),
        }
    }

    fn codex_ids(slot: &Slot) -> Vec<&str> {
        let Slot::Codex { catalog, .. } = slot else {
            panic!("not a Codex slot")
        };
        catalog
            .models
            .iter()
            .map(|model| model.id.as_str())
            .collect()
    }

    /// Отчёт содержит такие модели Codex и сообщил о смене ровно столько раз, сколько ждали.
    fn assert_codex(
        reports: &mut watch::Receiver<Arc<MachineReport>>,
        reported: bool,
        expected: &[&str],
        step: &str,
    ) {
        assert_eq!(
            reports.has_changed().expect("report watch open"),
            reported,
            "{step}"
        );
        assert_eq!(
            models_of(&reports.borrow_and_update(), "codex"),
            expected,
            "{step}"
        );
    }

    /// Первая проба после загрузки машины вернула встроенный список, следующая — настоящий:
    /// владелец не получает ни «добавлены», ни «удалены».
    #[tokio::test(start_paused = true)]
    async fn a_transient_bundled_list_is_never_reported() {
        let root = tempfile::TempDir::new().unwrap();
        let config = test_config(root.path());
        let catalogs = Arc::new(Catalogs::new());
        catalogs.insert(&config, models_slot(&ACCOUNT, "0.172.0"));
        let mut reports = catalogs.subscribe();
        reports.borrow_and_update();

        let mut rig = rig(
            &[],
            vec![
                Ok(models_slot(&BUNDLED, "0.172.0")),
                Ok(models_slot(&ACCOUNT, "0.172.0")),
            ],
        );
        rig.refresh.probe = Probe::Codex(CodexConfig::default());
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

        // Шаг времени, число проб после него.
        for (seconds, probes) in [(600, 1), (59, 1), (1, 2), (599, 2)] {
            tokio::time::advance(Duration::from_secs(seconds)).await;
            tokio::task::yield_now().await;
            assert_eq!(rig.probes.load(Ordering::SeqCst), probes);
            assert_codex(&mut reports, false, &ACCOUNT, "after a probe");
        }

        task.abort();
        let _ = task.await;
    }

    /// Настоящая смена набора проходит с третьей пробы подряд: и новая модель, и пропавшая.
    #[tokio::test(start_paused = true)]
    async fn a_real_change_of_codex_models_is_reported_on_the_third_probe() {
        let root = tempfile::TempDir::new().unwrap();
        let config = test_config(root.path());
        let catalogs = Arc::new(Catalogs::new());
        catalogs.insert(&config, models_slot(&ACCOUNT, "0.172.0"));
        let mut reports = catalogs.subscribe();
        reports.borrow_and_update();

        let mut answers = Vec::new();
        for ids in [&WITH_NEW[..], &ACCOUNT[..]] {
            answers.extend((0..3).map(|_| Ok(models_slot(ids, "0.172.0"))));
        }
        let mut rig = rig(&[], answers);
        rig.refresh.probe = Probe::Codex(CodexConfig::default());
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

        // Шаг времени, число проб после него, ушёл ли отчёт и какие модели в нём.
        for (seconds, probes, reported, expected) in [
            (600, 1, false, &ACCOUNT[..]),
            (60, 2, false, &ACCOUNT[..]),
            (60, 3, true, &WITH_NEW[..]),
            (599, 3, false, &WITH_NEW[..]),
            (1, 4, false, &WITH_NEW[..]),
            (60, 5, false, &WITH_NEW[..]),
            (60, 6, true, &ACCOUNT[..]),
        ] {
            tokio::time::advance(Duration::from_secs(seconds)).await;
            tokio::task::yield_now().await;
            assert_eq!(rig.probes.load(Ordering::SeqCst), probes);
            assert_codex(&mut reports, reported, expected, "after a probe");
        }

        task.abort();
        let _ = task.await;
    }

    /// Первая проба после перезапуска воркера не имеет прежнего каталога в памяти: сверяется
    /// с записью на диске, придерживает чужой набор, но версию и вердикт песочницы берёт сразу.
    #[test]
    fn the_first_probe_after_start_is_judged_by_the_remembered_models() {
        let root = tempfile::TempDir::new().unwrap();
        let config = test_config(root.path());
        std::fs::create_dir_all(&config.data_dir).unwrap();

        // Первый запуск без записи: принимается всё.
        let first = Catalogs::new();
        let mut slot = models_slot(&BUNDLED, "0.172.0");
        assert!(!first.hold_codex_models(&config, &mut slot));
        first.insert(&config, slot);

        // Перезапуск воркера: каталога в памяти нет, запись на диске есть.
        let catalogs = Catalogs::new();
        let mut slot = models_slot(&BUNDLED, "0.173.0");
        assert!(!catalogs.hold_codex_models(&config, &mut slot));
        catalogs.insert(&config, models_slot(&ACCOUNT, "0.172.0"));

        let catalogs = Catalogs::new();
        let mut slot = models_slot(&BUNDLED, "0.173.0");
        assert!(catalogs.hold_codex_models(&config, &mut slot));
        assert_eq!(codex_ids(&slot), ACCOUNT);
        let Slot::Codex { catalog, .. } = &slot else {
            unreachable!()
        };
        assert_eq!(catalog.version.label(), "0.173.0");
        assert!(catalogs.codex_models_pending());

        // Настоящий список вернулся: ожидание сброшено, счёт идёт заново.
        let mut slot = models_slot(&ACCOUNT, "0.173.0");
        assert!(!catalogs.hold_codex_models(&config, &mut slot));
        assert!(!catalogs.codex_models_pending());
        for _ in 0..2 {
            let mut slot = models_slot(&BUNDLED, "0.173.0");
            assert!(catalogs.hold_codex_models(&config, &mut slot));
        }
        let mut slot = models_slot(&BUNDLED, "0.173.0");
        assert!(!catalogs.hold_codex_models(&config, &mut slot));
        assert_eq!(codex_ids(&slot), BUNDLED);
    }

    /// Стартовая проба принесла иной набор: повтор идёт через минуту, а не через период.
    #[tokio::test(start_paused = true)]
    async fn an_unconfirmed_first_probe_is_rechecked_within_a_minute() {
        let root = tempfile::TempDir::new().unwrap();
        let config = test_config(root.path());
        std::fs::create_dir_all(&config.data_dir).unwrap();
        codex::remember_models(&config.data_dir, &codex_entries(&ACCOUNT)).unwrap();

        let catalogs = Arc::new(Catalogs::new());
        let mut slot = models_slot(&BUNDLED, "0.172.0");
        assert!(catalogs.hold_codex_models(&config, &mut slot));
        let mut state = CatalogState::default();
        state.set(slot);
        catalogs.publish(&config, state);
        let mut reports = catalogs.subscribe();
        reports.borrow_and_update();

        let mut rig = rig(&[], vec![Ok(models_slot(&ACCOUNT, "0.172.0"))]);
        rig.refresh.probe = Probe::Codex(CodexConfig::default());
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

        for (seconds, probes) in [(59, 0), (1, 1)] {
            tokio::time::advance(Duration::from_secs(seconds)).await;
            tokio::task::yield_now().await;
            assert_eq!(rig.probes.load(Ordering::SeqCst), probes);
            assert_codex(&mut reports, false, &ACCOUNT, "after a probe");
        }

        task.abort();
        let _ = task.await;
    }

    const INVENTORY: [&str; 4] = [
        "opencode-go/pro",
        "opencode/zen-free",
        "openrouter/a-free",
        "openrouter/b",
    ];

    fn reported(catalogs: &Catalogs) -> Vec<String> {
        let report = catalogs.subscribe().borrow().clone();
        report
            .harnesses
            .iter()
            .find(|harness| harness.harness == "opencode")
            .expect("opencode harness")
            .models
            .iter()
            .map(|model| model.id.clone())
            .collect()
    }

    fn openrouter_free() -> Filter {
        Filter {
            providers: vec!["openrouter".to_owned()],
            only_free: true,
            ..Filter::default()
        }
    }

    #[test]
    fn the_app_setting_replaces_worker_toml_and_reset_returns_to_it() {
        let root = tempfile::TempDir::new().unwrap();
        let config = test_config(root.path());
        std::fs::create_dir_all(&config.data_dir).unwrap();
        let catalogs = Catalogs::new();
        catalogs.insert(&config, opencode_slot(&INVENTORY));
        assert_eq!(
            reported(&catalogs),
            ["opencode-go/pro", "opencode/zen-free"]
        );

        assert!(catalogs.set_opencode_filter(&config, Some(openrouter_free())));
        assert_eq!(
            reported(&catalogs),
            ["opencode-go/pro", "openrouter/a-free"]
        );
        // Тот же фильтр при переподключении ничего не меняет.
        assert!(!catalogs.set_opencode_filter(&config, Some(openrouter_free())));

        // Негодный фильтр не принимается: остаётся прежний.
        let mut bad = openrouter_free();
        bad.provider_models
            .insert("openrouter".to_owned(), vec!["gpt*mini".to_owned()]);
        assert!(!catalogs.set_opencode_filter(&config, Some(bad)));
        assert_eq!(
            reported(&catalogs),
            ["opencode-go/pro", "openrouter/a-free"]
        );

        assert!(catalogs.set_opencode_filter(&config, None));
        assert_eq!(
            reported(&catalogs),
            ["opencode-go/pro", "opencode/zen-free"]
        );
    }

    /// Отбор не теряет признак бесплатной модели по дороге в отчёт машины.
    #[test]
    fn the_filtered_report_keeps_the_free_mark() {
        let root = tempfile::TempDir::new().unwrap();
        let config = test_config(root.path());
        std::fs::create_dir_all(&config.data_dir).unwrap();
        let catalogs = Catalogs::new();
        catalogs.insert(&config, opencode_slot(&INVENTORY));
        let marks = |catalogs: &Catalogs| -> Vec<(String, Option<bool>)> {
            let report = catalogs.subscribe().borrow().clone();
            report.harnesses[0]
                .models
                .iter()
                .map(|model| (model.id.clone(), model.free))
                .collect()
        };
        assert_eq!(
            marks(&catalogs),
            [
                ("opencode-go/pro".to_owned(), None),
                ("opencode/zen-free".to_owned(), Some(true)),
            ]
        );
        catalogs.set_opencode_filter(&config, Some(openrouter_free()));
        assert_eq!(
            marks(&catalogs),
            [
                ("opencode-go/pro".to_owned(), None),
                ("openrouter/a-free".to_owned(), Some(true)),
            ]
        );
    }

    /// После перезапуска стартовая проба идёт уже с настройкой: иначе владелец получал бы
    /// «модели добавлены» и тут же «удалены».
    #[test]
    fn the_app_setting_survives_a_restart() {
        let root = tempfile::TempDir::new().unwrap();
        let config = test_config(root.path());
        std::fs::create_dir_all(&config.data_dir).unwrap();
        Catalogs::new().set_opencode_filter(&config, Some(openrouter_free()));

        let restarted = Catalogs::new();
        restarted.restore_opencode_filter(&config);
        assert_eq!(restarted.opencode_filter(&config), openrouter_free());
        let probed = restarted.with_filter(config.opencode.as_ref().unwrap());
        assert_eq!(probed.providers, ["openrouter"]);

        restarted.set_opencode_filter(&config, None);
        let again = Catalogs::new();
        again.restore_opencode_filter(&config);
        assert_eq!(again.opencode_filter(&config).providers, ["opencode"]);
    }

    #[test]
    fn the_overview_counts_providers_and_previews_a_filter() {
        let root = tempfile::TempDir::new().unwrap();
        let config = test_config(root.path());
        std::fs::create_dir_all(&config.data_dir).unwrap();
        let catalogs = Catalogs::new();
        let ask = |preview: Option<Filter>, local: bool| RequestOpenCodeCatalog {
            request_id: "r".to_owned(),
            preview: preview.as_ref().map(filter_message),
            preview_local: local,
        };
        let early = catalogs.opencode_overview(&config, &ask(None, false));
        assert_eq!(early.error, "catalog_unavailable");

        catalogs.insert(&config, opencode_slot(&INVENTORY));
        catalogs.set_opencode_filter(&config, Some(openrouter_free()));
        let current = catalogs.opencode_overview(&config, &ask(None, false));
        assert_eq!(current.request_id, "r");
        assert_eq!(current.error, "");
        assert_eq!(current.models, ["opencode-go/pro", "openrouter/a-free"]);
        let providers: Vec<(&str, u32, u32)> = current
            .providers
            .iter()
            .map(|info| (info.id.as_str(), info.models, info.free))
            .collect();
        assert_eq!(
            providers,
            [
                ("opencode", 1, 1),
                ("opencode-go", 1, 0),
                ("openrouter", 2, 1)
            ]
        );
        assert_eq!(current.local.unwrap().providers, ["opencode"]);
        let evidence = current
            .agent_catalog
            .as_ref()
            .expect("full catalog evidence");
        let evidence_ids: Vec<&str> = evidence.models.iter().map(|row| row.id.as_str()).collect();
        assert_eq!(evidence_ids, INVENTORY);
        assert_eq!(evidence.models[2].free, Some(true));
        assert_eq!(evidence.models[0].free, None);

        let mut wider = openrouter_free();
        wider.only_free = false;
        let preview = catalogs.opencode_overview(&config, &ask(Some(wider), false));
        assert_eq!(
            preview.models,
            ["opencode-go/pro", "openrouter/a-free", "openrouter/b"]
        );
        let local = catalogs.opencode_overview(&config, &ask(None, true));
        assert_eq!(local.models, ["opencode-go/pro", "opencode/zen-free"]);

        let mut bad = openrouter_free();
        bad.provider_models
            .insert("absent".to_owned(), vec!["*".to_owned()]);
        let refused = catalogs.opencode_overview(&config, &ask(Some(bad), false));
        assert_eq!(refused.error, "invalid_filter");

        let mut without = config.clone();
        without.opencode = None;
        let absent = catalogs.opencode_overview(&without, &ask(None, false));
        assert_eq!(absent.error, "not_configured");
    }

    #[test]
    fn overview_omits_evidence_that_would_not_fit_the_control_frame() {
        let root = tempfile::TempDir::new().unwrap();
        let config = test_config(root.path());
        std::fs::create_dir_all(&config.data_dir).unwrap();
        let catalogs = Catalogs::new();
        let available: Vec<ModelEntry> = (0..1200)
            .map(|index| ModelEntry {
                id: format!("excluded/{index:04}-{}", "x".repeat(880)),
                title: String::new(),
                efforts: Vec::new(),
                images: None,
                context_window: None,
                free: Some(index % 2 == 0),
            })
            .collect();
        catalogs.insert(
            &config,
            Slot::OpenCode {
                catalog: OpenCodeCatalog {
                    version: CliVersion::Verified("2.4.1".into()),
                    models: Vec::new(),
                    available: available.clone(),
                    auth_required: Vec::new(),
                },
                latest: "2.4.1".into(),
            },
        );
        let reply = catalogs.opencode_overview(
            &config,
            &RequestOpenCodeCatalog {
                request_id: "r".to_owned(),
                preview: Some(filter_message(&openrouter_free())),
                preview_local: false,
            },
        );
        assert_eq!(reply.error, "");
        assert!(reply.models.is_empty());
        assert_eq!(reply.providers.len(), 1);
        assert_eq!(reply.providers[0].id, "excluded");
        assert_eq!(reply.providers[0].models, 1200);
        assert_eq!(reply.providers[0].free, 600);
        assert!(
            reply.agent_catalog.is_none(),
            "oversized evidence must be left unknown instead of truncating the catalog"
        );

        let message = ControlUp {
            msg: Some(control_up::Msg::OpencodeCatalog(reply.clone())),
        };
        assert!(
            prost::Message::encoded_len(&message) <= MAX_MESSAGE_BYTES,
            "the reply without evidence must still fit one ControlUp frame"
        );
        let mut full = reply;
        full.agent_catalog = Some(canterlot_proto::worker::v1::OpenCodeAgentCatalog {
            models: available
                .iter()
                .map(|entry| canterlot_proto::worker::v1::OpenCodeCatalogModel {
                    id: entry.id.clone(),
                    free: entry.free,
                })
                .collect(),
        });
        let message = ControlUp {
            msg: Some(control_up::Msg::OpencodeCatalog(full)),
        };
        assert!(
            prost::Message::encoded_len(&message) > MAX_MESSAGE_BYTES,
            "full evidence should not fit the ControlUp frame"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_new_app_setting_probes_the_catalog_at_once() {
        let root = tempfile::TempDir::new().unwrap();
        let config = test_config(root.path());
        std::fs::create_dir_all(&config.data_dir).unwrap();
        let catalogs = Arc::new(Catalogs::new());
        catalogs.insert(&config, opencode_slot(&INVENTORY));
        let mut rig = rig(&[], vec![Ok(opencode_slot(&INVENTORY))]);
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
        // Подписка на смену настройки уже стоит, когда цикл дошёл до ожидания.
        tokio::task::yield_now().await;
        catalogs.set_opencode_filter(&config, Some(openrouter_free()));
        // Время паузное: срок в секунду истекает раньше периода в десять минут.
        tokio::time::timeout(Duration::from_secs(1), rig.signal.notified())
            .await
            .expect("probe before the periodic one");
        assert_eq!(rig.probes.load(Ordering::SeqCst), 1);
        task.abort();
    }

    fn opencode_marks_slot(ids: &[&str], marks: &[(&str, &str)]) -> Slot {
        let mut slot = opencode_slot(ids);
        if let Slot::OpenCode { catalog, .. } = &mut slot {
            catalog.auth_required = marks
                .iter()
                .map(|(provider, reason)| opencode::auth::AuthMark {
                    provider: (*provider).to_owned(),
                    reason: (*reason).to_owned(),
                })
                .collect();
        }
        slot
    }

    fn auth_marks(report: &MachineReport) -> Vec<(String, String)> {
        report
            .harnesses
            .iter()
            .find(|harness| harness.harness == "opencode")
            .map(|harness| {
                harness
                    .auth_required
                    .iter()
                    .map(|mark| (mark.provider.clone(), mark.reason.clone()))
                    .collect()
            })
            .unwrap_or_default()
    }

    /// `needs_auth` держит прошлый список с пометкой, и он переживает перезапуск воркера:
    /// вторая воркер-сессия читает список с диска, а не из памяти.
    #[test]
    fn a_lost_sign_in_keeps_the_last_models_with_a_mark_across_restarts() {
        let root = tempfile::TempDir::new().unwrap();
        let config = test_config(root.path());
        std::fs::create_dir_all(&config.data_dir).unwrap();
        let catalogs = Catalogs::new();
        catalogs.restore_opencode_auth(&config);
        catalogs.set_opencode_login(&config, true);
        catalogs.insert(&config, opencode_slot(&BOTH));
        assert_eq!(auth_marks(&catalogs.subscribe().borrow()), []);

        // Проба потеряла вход и модели Go: список держится, пометка есть.
        catalogs.insert(
            &config,
            opencode_marks_slot(&WITHOUT_GO, &[("opencode-go", "")]),
        );
        let report = catalogs.subscribe().borrow().clone();
        assert_eq!(models_of(&report, "opencode"), BOTH);
        assert_eq!(
            auth_marks(&report),
            [("opencode-go".to_owned(), String::new())]
        );

        // Перезапуск воркера: памяти нет, список и пометка читаются с диска.
        let restarted = Catalogs::new();
        restarted.restore_opencode_auth(&config);
        restarted.set_opencode_login(&config, true);
        restarted.insert(
            &config,
            opencode_marks_slot(&WITHOUT_GO, &[("opencode-go", "")]),
        );
        let report = restarted.subscribe().borrow().clone();
        assert_eq!(models_of(&report, "opencode"), BOTH);
        assert_eq!(auth_marks(&report).len(), 1);
    }

    /// Здоровый вход снимает пометку и оставляет свежий список; намеренный выход (нет
    /// подключения) убирает модели, как раньше.
    #[test]
    fn a_healthy_probe_clears_the_mark_and_a_sign_out_drops_the_models() {
        let root = tempfile::TempDir::new().unwrap();
        let config = test_config(root.path());
        std::fs::create_dir_all(&config.data_dir).unwrap();
        let catalogs = Catalogs::new();
        catalogs.restore_opencode_auth(&config);
        catalogs.set_opencode_login(&config, true);
        catalogs.insert(&config, opencode_slot(&BOTH));
        catalogs.insert(
            &config,
            opencode_marks_slot(&WITHOUT_GO, &[("opencode-go", "")]),
        );
        assert_eq!(auth_marks(&catalogs.subscribe().borrow()).len(), 1);

        // Вход вернулся: пометки нет, список свежий.
        catalogs.insert(&config, opencode_slot(&BOTH));
        let report = catalogs.subscribe().borrow().clone();
        assert!(auth_marks(&report).is_empty());
        assert_eq!(models_of(&report, "opencode"), BOTH);

        // Вышли намеренно: подключения нет, моделей нет — это не потеря входа.
        catalogs.insert(&config, opencode_slot(&[]));
        let report = catalogs.subscribe().borrow().clone();
        assert!(auth_marks(&report).is_empty());
        assert!(models_of(&report, "opencode").is_empty());
    }

    /// Со старым хабом всё как раньше: пометки нет в отчёте, а список не удерживается.
    #[test]
    fn an_old_hub_without_the_capability_sees_the_old_behaviour() {
        let root = tempfile::TempDir::new().unwrap();
        let config = test_config(root.path());
        std::fs::create_dir_all(&config.data_dir).unwrap();
        let catalogs = Catalogs::new();
        catalogs.restore_opencode_auth(&config);
        catalogs.insert(&config, opencode_slot(&BOTH));
        // Возможность не согласована: удержание выключено.
        catalogs.insert(
            &config,
            opencode_marks_slot(&WITHOUT_GO, &[("opencode-go", "")]),
        );
        let report = catalogs.subscribe().borrow().clone();
        assert_eq!(models_of(&report, "opencode"), WITHOUT_GO);
        let no_capabilities: &[String] = &[];
        let gated = crate::machine::gated_report((*report).clone(), no_capabilities);
        assert!(auth_marks(&gated).is_empty());

        // С возможностью пометка проходит.
        let report = catalogs.subscribe().borrow().clone();
        let gated = crate::machine::gated_report(
            (*report).clone(),
            &[crate::session::CAPABILITY_OPENCODE_LOGIN_V1.to_owned()],
        );
        assert_eq!(auth_marks(&gated).len(), 1);
    }

    #[test]
    fn native_catalog_is_epoch_fenced_replaced_explicitly_and_cleared_on_end() {
        let root = tempfile::TempDir::new().unwrap();
        let config = test_config(root.path());
        std::fs::create_dir_all(&config.data_dir).unwrap();
        let catalogs = Arc::new(Catalogs::new());
        let mut reports = catalogs.subscribe();
        reports.borrow_and_update();
        let entry = canterlot_proto::worker::v1::GoNativeCatalogEntry {
            profile_name: "main".into(),
            harness: "opencode".into(),
            native_profile_id: "00000000-0000-0000-0000-000000000050".into(),
            native_revision: "00000000-0000-0000-0000-000000000060".into(),
            usage_source: "go-main".into(),
            catalog_state: canterlot_proto::worker::v1::GoCatalogState::Uncertain as i32,
            models: Vec::new(),
        };
        let initial = canterlot_proto::worker::v1::GoNativeCatalog {
            pending_profiles: Vec::new(),
            schema_version: canterlot_proto::go_native_catalog::SCHEMA_VERSION,
            entries: vec![entry],
        };
        let first = catalogs.begin_native_catalog(&config, initial.clone());
        assert_eq!(
            reports.borrow_and_update().go_native_catalog.as_ref(),
            Some(&initial)
        );

        let ready = crate::machine::go_discovery::CatalogEvidence::Ready(vec![
            canterlot_proto::worker::v1::GoLaunchModel {
                model: "opencode-go/model".into(),
                efforts: vec!["default".into()],
                default_effort: "default".into(),
            },
        ]);
        assert!(catalogs.update_native_catalog_entry(&config, first, "main", &ready));
        let updated = reports
            .borrow_and_update()
            .go_native_catalog
            .clone()
            .unwrap();
        assert_eq!(
            updated.entries[0].catalog_state,
            canterlot_proto::worker::v1::GoCatalogState::Ready as i32
        );
        assert_eq!(updated.entries[0].models.len(), 1);

        // Поздний ответ прошлой эпохи не меняет снимок и не шлёт отчёт.
        reports.borrow_and_update();
        assert!(!catalogs.update_native_catalog_entry(&config, first + 1, "main", &ready));
        assert!(reports.has_changed().is_err() || !reports.has_changed().unwrap());

        assert!(catalogs.invalidate_native_catalog_entry(&config, first, "main"));
        let stale = reports
            .borrow_and_update()
            .go_native_catalog
            .clone()
            .unwrap();
        assert_eq!(
            stale.entries[0].catalog_state,
            canterlot_proto::worker::v1::GoCatalogState::Stale as i32
        );
        assert!(stale.entries[0].models.is_empty());

        // Явный пустой снимок заменяет прежние записи, а не означает отсутствие поля.
        let second = catalogs.begin_native_catalog(
            &config,
            canterlot_proto::go_native_catalog::empty_native_catalog(),
        );
        assert_ne!(second, first);
        let report = reports.borrow_and_update().clone();
        let empty = report
            .go_native_catalog
            .clone()
            .expect("explicit empty snapshot");
        assert!(empty.entries.is_empty());
        assert!(!catalogs.publish_native_catalog(&config, first, initial.clone()));
        assert!(
            reports
                .borrow()
                .go_native_catalog
                .as_ref()
                .is_some_and(|catalog| catalog.entries.is_empty()),
            "stale epoch cannot replace the newer empty snapshot"
        );
        assert!(!catalogs.update_native_catalog_entry(&config, first, "main", &ready));
        catalogs.end_native_catalog(&config, first);
        assert!(reports.borrow().go_native_catalog.is_some());
        catalogs.end_native_catalog(&config, second);
        assert!(reports.borrow().go_native_catalog.is_none());
    }

    fn ready_catalog() -> GoNativeCatalog {
        GoNativeCatalog {
            pending_profiles: Vec::new(),
            schema_version: canterlot_proto::go_native_catalog::SCHEMA_VERSION,
            entries: vec![canterlot_proto::worker::v1::GoNativeCatalogEntry {
                profile_name: "main".into(),
                harness: "opencode".into(),
                native_profile_id: "00000000-0000-0000-0000-000000000050".into(),
                native_revision: "00000000-0000-0000-0000-000000000060".into(),
                usage_source: "go-main".into(),
                catalog_state: canterlot_proto::worker::v1::GoCatalogState::Ready as i32,
                models: vec![canterlot_proto::worker::v1::GoLaunchModel {
                    model: "opencode-go/model".into(),
                    efforts: vec!["default".into()],
                    default_effort: "default".into(),
                }],
            }],
        }
    }

    #[test]
    fn g2_664_ready_in_first_report_consumes_its_pending_notification() {
        let root = tempfile::TempDir::new().unwrap();
        let config = test_config(root.path());
        let catalogs = Catalogs::new();
        let epoch = catalogs.begin_native_view(&config);
        let mut updates = catalogs.subscribe();
        updates.borrow_and_update();
        // Первая отправка уже выбрана. До сборки кадра завершилась проба.
        let ready = ready_catalog();
        assert!(catalogs.publish_native_catalog(&config, epoch, ready.clone()));
        assert!(updates.has_changed().unwrap());
        let capabilities = [
            crate::session::CAPABILITY_GO_DECLARATIONS_V1.into(),
            crate::session::CAPABILITY_GO_NATIVE_CATALOG_V1.into(),
        ];
        let mut sent = None;
        catalogs
            .send_machine_report(&capabilities, Some(epoch), &mut updates, |frame| {
                sent = frame.msg
            })
            .unwrap();
        let Some(control_up::Msg::MachineReport(report)) = sent else {
            panic!("expected first machine report");
        };
        assert_eq!(report.go_native_catalog, Some(ready));
        assert!(
            !updates.has_changed().unwrap(),
            "Ready already sent but its notification will issue a second report generation"
        );
        assert!(catalogs.invalidate_native_catalog_entry(&config, epoch, "main"));
        assert!(updates.has_changed().unwrap(), "lost later invalidation");
    }

    #[test]
    fn ordinary_emit_cannot_publish_old_ready_after_newer_invalidation() {
        let root = tempfile::TempDir::new().unwrap();
        let config = test_config(root.path());
        std::fs::create_dir_all(&config.data_dir).unwrap();
        let catalogs = Arc::new(Catalogs::new());
        let mut reports = catalogs.subscribe();
        reports.borrow_and_update();
        let ready = ready_catalog();
        let epoch = catalogs.begin_native_catalog(&config, ready);
        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        catalogs.set_report_gate(move || {
            entered_tx.send(()).unwrap();
            release_rx.recv().unwrap();
        });
        let emitting = Arc::clone(&catalogs);
        let emitting_config = config.clone();
        let handle = std::thread::spawn(move || {
            emitting.set_go_declarations(
                &emitting_config,
                Some(canterlot_proto::go_declarations::empty_declarations()),
            );
        });
        entered_rx.recv().unwrap();
        assert!(catalogs.invalidate_native_catalog_entry(&config, epoch, "main"));
        let after_stale = reports.borrow_and_update().clone();
        assert_eq!(
            after_stale.go_native_catalog.as_ref().unwrap().entries[0].catalog_state,
            canterlot_proto::worker::v1::GoCatalogState::Stale as i32
        );
        release_tx.send(()).unwrap();
        handle.join().unwrap();
        let final_report = reports.borrow_and_update().clone();
        let native = final_report.go_native_catalog.clone().unwrap();
        assert_eq!(
            native.entries[0].catalog_state,
            canterlot_proto::worker::v1::GoCatalogState::Stale as i32,
            "ordinary emit must not overwrite newer Stale publication with old Ready"
        );
        assert!(native.entries[0].models.is_empty());
        assert!(
            final_report.go_declarations.is_some(),
            "unrelated ordinary state remains in the published report"
        );
    }

    /// Здоровое подключение без моделей убирает список только на третьей пробе подряд,
    /// как и раньше: удержание тут не помогает.
    #[tokio::test(start_paused = true)]
    async fn a_healthy_connection_without_models_drops_the_list_after_three_probes() {
        let root = tempfile::TempDir::new().unwrap();
        let config = test_config(root.path());
        std::fs::create_dir_all(&config.data_dir).unwrap();
        let catalogs = Arc::new(Catalogs::new());
        catalogs.restore_opencode_auth(&config);
        catalogs.set_opencode_login(&config, true);
        catalogs.insert(&config, opencode_slot(&BOTH));
        let mut reports = catalogs.subscribe();
        reports.borrow_and_update();

        let mut rig = rig(
            &[],
            vec![
                Ok(opencode_slot(&[])),
                Ok(opencode_slot(&[])),
                Ok(opencode_slot(&[])),
                Ok(opencode_slot(&[])),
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

        for (seconds, probes, models) in [
            (600, 1, &BOTH[..]),
            (60, 2, &BOTH[..]),
            (60, 3, &[][..]),
            (599, 3, &[][..]),
        ] {
            tokio::time::advance(Duration::from_secs(seconds)).await;
            tokio::task::yield_now().await;
            assert_eq!(rig.probes.load(Ordering::SeqCst), probes);
            assert_eq!(models_of(&reports.borrow_and_update(), "opencode"), models);
        }

        task.abort();
        let _ = task.await;
    }
}
